#!/usr/bin/env python3
"""Export validated Shipyard merge receipts and monitor the handoff freshness.

The export is deliberately local and read-only with respect to GitHub: it calls
Shipyard's existing repository-scoped export, then publishes a small health
sidecar. The sidecar gives an observer a durable producer timestamp and an
explicit failure state without manufacturing a merge receipt.
"""
from __future__ import annotations

import argparse
import base64
import datetime as dt
import hashlib
import json
import os
import pathlib
import re
import sqlite3
import subprocess
import sys
import tempfile
import time
from typing import Any

from git_object_id import is_full_object_id

SCHEMA = "shipyard-merge-receipt-handoff/v1"
EXIT_STALE = 3
MAX_FUTURE_SKEW_SECS = 300
DEFAULT_BASE_BRANCH = "main"
DEFAULT_TRANSPORT_RETRIES = 2
DEFAULT_TRANSPORT_RETRY_DELAY_SECONDS = 2.0
FRESHNESS_BASIS = "handoff_export_and_source_import"
_REPO = re.compile(r"^[^/\s]+/[^/\s]+$")
_HOST = re.compile(r"^[A-Za-z0-9._-]+$")
HEALTH_FIELDS = frozenset({
    "schema", "repo", "project", "base_branch", "file", "status", "checked_at",
    "exported_at", "latest_merged_at", "source_imported_at", "freshness_basis", "stale_after_seconds", "receipt_count",
    "handoff_bytes", "handoff_sha256", "producer", "source_host", "error",
})
REQUIRED_HEALTH_FIELDS = frozenset({
    "schema", "repo", "project", "base_branch", "file", "status", "checked_at",
    "exported_at", "latest_merged_at", "source_imported_at", "freshness_basis", "stale_after_seconds",
    "receipt_count", "handoff_bytes", "handoff_sha256", "producer",
})
PRODUCER_FIELDS = frozenset({"identity", "version", "executable_sha256"})

# The observer can run this small, standard-library-only helper over the
# managed SSH alias to a producer host.  It deliberately emits one JSON
# envelope and never asks GitHub for merge state or performs a merge action.
REMOTE_FETCH_SCRIPT = r'''import base64, datetime as dt, hashlib, json, pathlib, sqlite3, subprocess, sys, tempfile

def fail(message):
    print(json.dumps({"error": str(message)}))
    raise SystemExit(1)

try:
    config = json.loads(base64.b64decode(sys.argv[1]).decode("utf-8"))
    shipyard = pathlib.Path(config["shipyard"])
    state_dir = pathlib.Path(config["state_dir"])
    repo = config["repo"]
    base_branch = config["base_branch"]
    timeout = int(config["timeout_seconds"])
    if not shipyard.is_absolute() or not state_dir.is_absolute():
        fail("producer paths must be absolute")
    database = state_dir / "metrics" / "metrics.db"
    staged = tempfile.NamedTemporaryFile(prefix="shipyard-merge-receipts-", suffix=".jsonl", delete=False)
    staged_path = pathlib.Path(staged.name)
    staged.close()
    def read_imported_at():
        try:
            with sqlite3.connect(f"file:{database}?mode=ro", uri=True) as connection:
                columns = {row[1] for row in connection.execute("pragma table_info(merge_receipts)")}
                if "imported_at" not in columns:
                    fail("producer merge receipt store has no imported_at column")
                value = connection.execute(
                    "SELECT max(imported_at) FROM merge_receipts "
                    "WHERE lower(trim(repo)) = lower(trim(?1)) AND project = ?2 AND base_branch = ?3",
                    (repo, repo.rsplit("/", 1)[-1], base_branch)).fetchone()[0]
        except sqlite3.Error as error:
            fail(f"producer merge receipt source is unreadable: {error}")
        if not isinstance(value, str) or not value.strip():
            fail("producer merge receipt source has no imported_at for repository/base branch")
        try:
            parsed = dt.datetime.fromisoformat(value.replace("Z", "+00:00"))
            if parsed.tzinfo is None or parsed.utcoffset() is None:
                fail("producer source imported_at has no timezone")
            return parsed.astimezone(dt.timezone.utc).isoformat().replace("+00:00", "Z")
        except ValueError as error:
            fail(f"producer source imported_at is invalid: {error}")

    try:
        imported_before = read_imported_at()
        completed = subprocess.run(
            [str(shipyard), "--state-dir", str(state_dir), "metrics", "export",
             "merge-receipt", "--repo", repo, "--file", str(staged_path)],
            text=True, capture_output=True, timeout=timeout, check=False)
        if completed.returncode != 0:
            detail = (completed.stderr or completed.stdout or "producer export failed").strip()
            fail(detail[-500:])
        payload = staged_path.read_bytes()
        if not payload:
            fail("producer export was empty")
        imported_at = read_imported_at()
        if imported_at != imported_before:
            fail("producer merge receipt source changed during export")
        try:
            version_result = subprocess.run([str(shipyard), "--version"], text=True,
                                            capture_output=True, timeout=10, check=False)
            version = (version_result.stdout or "").strip().splitlines()
            if version_result.returncode != 0 or not version:
                fail("could not identify Shipyard producer version")
            producer = {"identity": "shipyard", "version": version[0],
                        "executable_sha256": hashlib.sha256(shipyard.read_bytes()).hexdigest()}
        except (OSError, subprocess.TimeoutExpired) as error:
            fail(f"could not identify Shipyard producer: {error}")
        exported = dt.datetime.now(dt.timezone.utc).isoformat().replace("+00:00", "Z")
        print(json.dumps({"handoff_b64": base64.b64encode(payload).decode("ascii"),
                          "exported_at": exported, "source_imported_at": imported_at,
                          "producer": producer}, sort_keys=True))
    finally:
        staged_path.unlink(missing_ok=True)
except (KeyError, IndexError, OSError, ValueError, json.JSONDecodeError) as error:
    fail(error)
'''


def now() -> dt.datetime:
    return dt.datetime.now(dt.timezone.utc)


def timestamp(value: dt.datetime) -> str:
    return value.astimezone(dt.timezone.utc).isoformat().replace("+00:00", "Z")


def parse_timestamp(value: Any, *, field: str) -> dt.datetime:
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"{field} must be an RFC3339 timestamp")
    text = value.strip()
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    try:
        parsed = dt.datetime.fromisoformat(text)
    except ValueError as exc:
        raise ValueError(f"{field} must be an RFC3339 timestamp") from exc
    if parsed.tzinfo is None or parsed.utcoffset() is None:
        raise ValueError(f"{field} must include a timezone")
    return parsed.astimezone(dt.timezone.utc)


def parse_duration(value: str) -> int:
    match = re.fullmatch(r"\s*(\d+(?:\.\d+)?)\s*([smhd])\s*", value)
    if not match:
        raise ValueError("duration must be a positive number followed by s, m, h, or d")
    amount = float(match.group(1))
    if amount <= 0:
        raise ValueError("duration must be positive")
    multiplier = {"s": 1, "m": 60, "h": 3600, "d": 86400}[match.group(2)]
    seconds = int(amount * multiplier)
    if seconds <= 0:
        raise ValueError("duration is too small")
    return seconds


def require_abs_path(path: pathlib.Path, name: str) -> pathlib.Path:
    if not path.is_absolute():
        raise ValueError(f"{name} must be an absolute path")
    return path


def atomic_write(path: pathlib.Path, payload: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile("w", encoding="utf-8", dir=path.parent,
                                     prefix=f".{path.name}.", delete=False) as handle:
        temporary = pathlib.Path(handle.name)
        handle.write(payload)
        handle.flush()
        os.fsync(handle.fileno())
    try:
        os.replace(temporary, path)
    except OSError:
        temporary.unlink(missing_ok=True)
        raise
    # The file fsync makes the new contents durable; syncing the containing
    # directory makes the rename durable as well. Some platforms do not
    # expose O_DIRECTORY, so retain the existing atomic-replace guarantee
    # there and use the stronger directory barrier where supported.
    directory_flag = getattr(os, "O_DIRECTORY", 0)
    if directory_flag:
        directory_fd = os.open(path.parent, os.O_RDONLY | directory_flag)
        try:
            os.fsync(directory_fd)
        finally:
            os.close(directory_fd)


RECEIPT_FIELDS = frozenset({
    "schema", "receipt_id", "repo", "project", "base_branch", "pr", "head_sha",
    "validated_head_sha", "merge_commit_sha", "merged_at", "safe_merge", "source",
    "required_checks", "gate_receipt_sha256", "evidence",
})


def validate_receipt_record(value: dict[str, Any], *, line_number: int, repo: str,
                            base_branch: str = DEFAULT_BASE_BRANCH,
                            now_value: dt.datetime | None = None) -> None:
    if set(value) != RECEIPT_FIELDS:
        missing = sorted(RECEIPT_FIELDS - set(value))
        extra = sorted(set(value) - RECEIPT_FIELDS)
        raise RuntimeError(f"handoff line {line_number} fields mismatch (missing={missing}, extra={extra})")
    if value["schema"] != "shipyard-merge-receipt/v1":
        raise RuntimeError(f"handoff line {line_number} has an unsupported receipt schema")
    if str(value["repo"]).strip().casefold() != repo.strip().casefold():
        raise RuntimeError(f"handoff line {line_number} names a repository other than {repo}")
    expected_project = repo.rsplit("/", 1)[-1].strip().casefold()
    if not isinstance(value["project"], str) or value["project"].strip().casefold() != expected_project:
        raise RuntimeError(f"handoff line {line_number} project is not bound to repository {repo}")
    if value["base_branch"] != base_branch:
        raise RuntimeError(f"handoff line {line_number} base_branch is not {base_branch}")
    for field in ("receipt_id", "repo", "project", "base_branch", "source", "evidence"):
        if not isinstance(value[field], str) or not value[field].strip():
            raise RuntimeError(f"handoff line {line_number} has an empty {field}")
    if isinstance(value["pr"], bool) or not isinstance(value["pr"], int) or value["pr"] <= 0:
        raise RuntimeError(f"handoff line {line_number} has an invalid pr")
    for field in ("head_sha", "validated_head_sha", "merge_commit_sha"):
        sha = value[field]
        if (not is_full_object_id(sha)
                or set(sha) == {"0"}):
            raise RuntimeError(f"handoff line {line_number} has an invalid {field}")
    if value["head_sha"] != value["validated_head_sha"]:
        raise RuntimeError(f"handoff line {line_number} has a head mismatch")
    if value["safe_merge"] is not True or value["source"] != "shipyard":
        raise RuntimeError(f"handoff line {line_number} is not a Shipyard safe merge")
    checks = value["required_checks"]
    if (not isinstance(checks, list) or not checks
            or any(not isinstance(check, str) or not check.strip() for check in checks)):
        raise RuntimeError(f"handoff line {line_number} has no required checks")
    digest = value["gate_receipt_sha256"]
    if (not isinstance(digest, str) or len(digest) != 64 or digest.lower() != digest
            or not all(char in "0123456789abcdef" for char in digest)
            or set(digest) == {"0"}):
        raise RuntimeError(f"handoff line {line_number} has an invalid gate receipt hash")
    merged_at = parse_timestamp(value["merged_at"], field="merged_at")
    if now_value is not None and merged_at > now_value + dt.timedelta(seconds=MAX_FUTURE_SKEW_SECS):
        raise RuntimeError(f"handoff line {line_number} merged_at is in the future")


def read_handoff(path: pathlib.Path, repo: str, *, base_branch: str = DEFAULT_BASE_BRANCH,
                 now_value: dt.datetime | None = None) -> tuple[list[dict[str, Any]], bytes]:
    try:
        payload = path.read_bytes()
        text = payload.decode("utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        raise RuntimeError(f"handoff is unreadable: {exc}") from exc
    records: list[dict[str, Any]] = []
    seen_ids: set[str] = set()
    by_pr: dict[tuple[str, int], tuple[str, str, str, str]] = {}
    for line_number, line in enumerate(text.splitlines(), 1):
        if not line.strip():
            continue
        try:
            value = json.loads(line)
        except json.JSONDecodeError as exc:
            raise RuntimeError(f"handoff line {line_number} is not JSON: {exc.msg}") from exc
        if not isinstance(value, dict):
            raise RuntimeError(f"handoff line {line_number} is not an object")
        validate_receipt_record(value, line_number=line_number, repo=repo, base_branch=base_branch,
                                now_value=now_value)
        receipt_id = value["receipt_id"]
        if receipt_id in seen_ids:
            raise RuntimeError(f"handoff line {line_number} duplicates receipt_id {receipt_id}")
        seen_ids.add(receipt_id)
        identity = (value["project"], value["base_branch"], value["head_sha"], value["merge_commit_sha"])
        pr_key = (value["repo"].strip().casefold(), value["pr"])
        prior = by_pr.get(pr_key)
        if prior is not None and prior != identity:
            raise RuntimeError(f"handoff line {line_number} conflicts with another receipt for PR {value['pr']}")
        by_pr[pr_key] = identity
        records.append(value)
    if not records:
        raise RuntimeError("handoff is empty")
    return records, payload


def read_receipts(path: pathlib.Path, repo: str, *, base_branch: str = DEFAULT_BASE_BRANCH,
                  now_value: dt.datetime | None = None) -> list[dict[str, Any]]:
    return read_handoff(path, repo, base_branch=base_branch, now_value=now_value)[0]


def payload_digest(payload: bytes) -> str:
    return hashlib.sha256(payload).hexdigest()


def producer_identity(shipyard: pathlib.Path) -> dict[str, str]:
    try:
        digest = payload_digest(shipyard.read_bytes())
        completed = subprocess.run([str(shipyard), "--version"], text=True,
                                   capture_output=True, timeout=10, check=False)
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise RuntimeError(f"could not identify Shipyard producer: {exc}") from exc
    version = (completed.stdout or "").strip().splitlines()
    if completed.returncode != 0 or not version:
        raise RuntimeError("could not identify Shipyard producer version")
    return {"identity": "shipyard", "version": version[0], "executable_sha256": digest}


def source_imported_at(state_dir: pathlib.Path, repo: str, base_branch: str) -> str | None:
    """Read the producer DB's newest receipt import time without mutating it."""
    database = state_dir / "metrics" / "metrics.db"
    try:
        with sqlite3.connect(f"file:{database}?mode=ro", uri=True) as connection:
            columns = {row[1] for row in connection.execute("pragma table_info(merge_receipts)")}
            if "imported_at" not in columns:
                raise RuntimeError("producer merge receipt store has no imported_at column")
            value = connection.execute(
                "SELECT max(imported_at) FROM merge_receipts "
                "WHERE lower(trim(repo)) = lower(trim(?1)) "
                "AND lower(trim(project)) = lower(trim(?2)) AND base_branch = ?3",
                (repo, repo.rsplit("/", 1)[-1], base_branch),
            ).fetchone()[0]
    except (OSError, sqlite3.Error) as exc:
        raise RuntimeError(f"producer merge receipt source is unreadable: {exc}") from exc
    if not isinstance(value, str) or not value.strip():
        return None
    try:
        return timestamp(parse_timestamp(value, field="source_imported_at"))
    except ValueError as exc:
        raise RuntimeError(str(exc)) from exc


def health_payload(*, repo: str, file: pathlib.Path, checked_at: dt.datetime,
                   base_branch: str = DEFAULT_BASE_BRANCH,
                   status: str, exported_at: dt.datetime | None = None,
                   source_imported_at: str | None = None,
                   stale_after_seconds: int | None = None,
                   receipts: list[dict[str, Any]] | None = None,
                   payload: bytes | None = None, producer: dict[str, str] | None = None,
                   source_host: str | None = None,
                   error: str | None = None) -> dict[str, Any]:
    payload: dict[str, Any] = {
        "schema": SCHEMA,
        "repo": repo,
        "project": repo.rsplit("/", 1)[-1],
        "base_branch": base_branch,
        "file": str(file),
        "status": status,
        "freshness_basis": FRESHNESS_BASIS,
        "checked_at": timestamp(checked_at),
        "receipt_count": len(receipts or []),
        "handoff_bytes": len(payload) if payload is not None else None,
        "handoff_sha256": payload_digest(payload) if payload is not None else None,
        "producer": producer or {"identity": "shipyard", "version": "unavailable", "executable_sha256": "unavailable"},
        "source_host": source_host,
    }
    if exported_at is not None:
        payload["exported_at"] = timestamp(exported_at)
    if source_imported_at is not None:
        payload["source_imported_at"] = source_imported_at
    if stale_after_seconds is not None:
        payload["stale_after_seconds"] = stale_after_seconds
    if receipts:
        payload["latest_merged_at"] = max(
            (parse_timestamp(record["merged_at"], field="merged_at") for record in receipts),
            default=checked_at,
        ).isoformat().replace("+00:00", "Z")
    if error:
        payload["error"] = error
    return payload


def write_health(path: pathlib.Path, payload: dict[str, Any]) -> None:
    atomic_write(path, json.dumps(payload, indent=2, sort_keys=True) + "\n")


def validate_producer_identity(producer: Any) -> None:
    if (not isinstance(producer, dict) or set(producer) != PRODUCER_FIELDS
            or producer.get("identity") != "shipyard"
            or not isinstance(producer.get("version"), str)
            or not producer["version"].strip()
            or producer["version"] == "unavailable"
            or not isinstance(producer.get("executable_sha256"), str)
            or len(producer["executable_sha256"]) != 64
            or producer["executable_sha256"].lower() != producer["executable_sha256"]
            or not all(char in "0123456789abcdef" for char in producer["executable_sha256"])
            or set(producer["executable_sha256"]) == {"0"}):
        raise RuntimeError("health sidecar has an unavailable or invalid producer identity")


def validate_source_host(host: str) -> str:
    if not isinstance(host, str) or not _HOST.fullmatch(host):
        raise ValueError("--source-host must be a plain fleet host name")
    return host


def is_transient_ssh_failure(completed: subprocess.CompletedProcess[str]) -> bool:
    """Recognize transport failures that are safe to retry without changing state."""
    if completed.returncode == 255:
        return True
    detail = f"{completed.stderr or ''}\n{completed.stdout or ''}".lower()
    return any(marker in detail for marker in (
        "connection refused", "connection timed out", "connection reset",
        "connection closed", "broken pipe", "no route to host", "network is unreachable",
        "temporary failure", "temporarily unavailable", "kex_exchange_identification",
    ))


def run_remote_fetch(command: list[str], *, input_text: str, timeout: int,
                     retries: int, retry_delay_seconds: float) -> subprocess.CompletedProcess[str]:
    """Run SSH with bounded transport retries; producer failures remain terminal."""
    attempts = retries + 1
    for attempt in range(attempts):
        try:
            completed = subprocess.run(
                command, input=input_text, text=True, capture_output=True, check=False,
                timeout=timeout,
            )
        except subprocess.TimeoutExpired:
            if attempt + 1 >= attempts:
                raise
            time.sleep(retry_delay_seconds * (2 ** attempt))
            continue
        if completed.returncode == 0 or not is_transient_ssh_failure(completed) or attempt + 1 >= attempts:
            return completed
        time.sleep(retry_delay_seconds * (2 ** attempt))
    raise RuntimeError("remote producer fetch exhausted transport retries")


def fetch(args: argparse.Namespace) -> int:
    """Fetch a producer export over SSH without weakening receipt checks."""
    source_host = validate_source_host(args.source_host)
    source_shipyard = require_abs_path(args.source_shipyard, "--source-shipyard")
    source_state_dir = require_abs_path(args.source_state_dir, "--source-state-dir")
    file = require_abs_path(args.file, "--file")
    health_file = require_abs_path(args.health_file, "--health-file")
    stale_after_seconds = parse_duration(args.stale_after)
    if not _REPO.fullmatch(args.repo):
        raise ValueError("--repo must be OWNER/REPO")
    file.parent.mkdir(parents=True, exist_ok=True)
    config = {
        "shipyard": str(source_shipyard),
        "state_dir": str(source_state_dir),
        "repo": args.repo,
        "base_branch": args.base_branch,
        "timeout_seconds": args.timeout_seconds,
    }
    encoded = base64.b64encode(json.dumps(config, sort_keys=True).encode("utf-8")).decode("ascii")
    transport_retries = getattr(args, "transport_retries", DEFAULT_TRANSPORT_RETRIES)
    retry_delay_seconds = getattr(args, "transport_retry_delay_seconds", DEFAULT_TRANSPORT_RETRY_DELAY_SECONDS)
    try:
        completed = run_remote_fetch(
            ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", source_host,
             "/usr/bin/python3", "-", encoded],
            input_text=REMOTE_FETCH_SCRIPT, timeout=args.timeout_seconds + 15,
            retries=transport_retries, retry_delay_seconds=retry_delay_seconds,
        )
        if completed.returncode != 0:
            detail = (completed.stderr or completed.stdout or "remote producer fetch failed").strip()
            raise RuntimeError(detail[-500:])
        try:
            envelope = json.loads(completed.stdout)
        except json.JSONDecodeError as exc:
            raise RuntimeError("remote producer fetch returned malformed JSON") from exc
        if not isinstance(envelope, dict):
            raise RuntimeError("remote producer fetch returned a non-object envelope")
        if "error" in envelope:
            raise RuntimeError(str(envelope["error"]))
        encoded_payload = envelope.get("handoff_b64")
        if not isinstance(encoded_payload, str) or not encoded_payload:
            raise RuntimeError("remote producer fetch omitted the handoff payload")
        try:
            payload = base64.b64decode(encoded_payload.encode("ascii"), validate=True)
        except (ValueError, UnicodeEncodeError) as exc:
            raise RuntimeError("remote producer fetch returned invalid payload encoding") from exc
        exported_at = parse_timestamp(envelope.get("exported_at"), field="exported_at")
        imported_at = parse_timestamp(envelope.get("source_imported_at"), field="source_imported_at")
        checked = now()
        for name, value in (("exported_at", exported_at), ("source_imported_at", imported_at)):
            if value > checked + dt.timedelta(seconds=MAX_FUTURE_SKEW_SECS):
                raise RuntimeError(f"remote {name} is in the future")
        producer = envelope.get("producer")
        validate_producer_identity(producer)
        payload.decode("utf-8")
        # Validate the exact bytes before replacing the observer's previous file.
        staged = tempfile.NamedTemporaryFile("wb", dir=file.parent, prefix=f".{file.name}.", delete=False)
        staged_path = pathlib.Path(staged.name)
        try:
            staged.write(payload)
            staged.flush()
            os.fsync(staged.fileno())
            staged.close()
            records, validated_payload = read_handoff(staged_path, args.repo,
                                                      base_branch=args.base_branch,
                                                      now_value=checked)
            health = health_payload(repo=args.repo, file=file, base_branch=args.base_branch,
                                    checked_at=checked, status="fresh", exported_at=exported_at,
                                    source_imported_at=timestamp(imported_at),
                                    stale_after_seconds=stale_after_seconds, receipts=records,
                                    payload=validated_payload, producer=producer,
                                    source_host=source_host)
            os.replace(staged_path, file)
            write_health(health_file, health)
        finally:
            staged_path.unlink(missing_ok=True)
        print(json.dumps(health, sort_keys=True))
        return 0
    except subprocess.TimeoutExpired as exc:
        error = f"remote producer fetch timed out after {args.timeout_seconds}s"
        write_health(health_file, health_payload(repo=args.repo, file=file, base_branch=args.base_branch,
                                                  checked_at=now(), status="error", source_host=source_host,
                                                  error=error))
        raise RuntimeError(error) from exc
    except (OSError, RuntimeError, ValueError, UnicodeDecodeError) as exc:
        write_health(health_file, health_payload(repo=args.repo, file=file, base_branch=args.base_branch,
                                                  checked_at=now(), status="error", source_host=source_host,
                                                  error=str(exc)))
        raise


def export(args: argparse.Namespace) -> int:
    shipyard = require_abs_path(args.shipyard, "--shipyard")
    state_dir = require_abs_path(args.state_dir, "--state-dir")
    file = require_abs_path(args.file, "--file")
    health_file = require_abs_path(args.health_file, "--health-file")
    stale_after_seconds = parse_duration(args.stale_after)
    if not shipyard.is_file() or not os.access(shipyard, os.X_OK):
        raise ValueError(f"Shipyard executable is unavailable: {shipyard}")
    if not _REPO.fullmatch(args.repo):
        raise ValueError("--repo must be OWNER/REPO")
    file.parent.mkdir(parents=True, exist_ok=True)
    staged = tempfile.NamedTemporaryFile("wb", dir=file.parent, prefix=f".{file.name}.", delete=False)
    staged_path = pathlib.Path(staged.name)
    staged.close()
    command = [str(shipyard), "--state-dir", str(state_dir), "metrics", "export",
               "merge-receipt", "--repo", args.repo, "--file", str(staged_path)]
    completed: subprocess.CompletedProcess[str] | None = None
    try:
        source_before = source_imported_at(state_dir, args.repo, args.base_branch)
        if source_before is None:
            health = health_payload(
                repo=args.repo, file=file, base_branch=args.base_branch, checked_at=now(),
                status="empty", source_host="local",
                error="producer has no merge receipt for repository/base branch",
            )
            write_health(health_file, health)
            print(json.dumps(health, sort_keys=True))
            return 0
        completed = subprocess.run(command, text=True, capture_output=True,
                                   timeout=args.timeout_seconds, check=False)
        if completed.returncode != 0:
            detail = (completed.stderr or completed.stdout).strip().splitlines()
            error = detail[-1] if detail else f"Shipyard export exited {completed.returncode}"
            raise RuntimeError(error)
        exported = now()
        receipts, payload = read_handoff(staged_path, args.repo, base_branch=args.base_branch,
                                         now_value=exported)
        imported_at = source_imported_at(state_dir, args.repo, args.base_branch)
        if imported_at is None:
            raise RuntimeError("producer merge receipt source became empty during export")
        if imported_at != source_before:
            raise RuntimeError("producer merge receipt source changed during export")
        producer = producer_identity(shipyard)
        health = health_payload(repo=args.repo, file=file, base_branch=args.base_branch,
                                checked_at=exported, status="fresh",
                                exported_at=exported, source_imported_at=imported_at,
                                stale_after_seconds=stale_after_seconds,
                                receipts=receipts, payload=payload,
                                producer=producer, source_host="local")
        # Validation completed against the staged payload; publish only after
        # both the exact receipt set and producer identity are known-good.
        os.replace(staged_path, file)
        write_health(health_file, health)
        print(json.dumps(health, sort_keys=True))
        return 0
    except subprocess.TimeoutExpired as exc:
        error = f"export timed out after {args.timeout_seconds}s"
        write_health(health_file, health_payload(repo=args.repo, file=file,
                                                  checked_at=now(), status="error", source_host="local",
                                                  error=error))
        raise RuntimeError(error) from exc
    except (OSError, RuntimeError, ValueError) as exc:
        # A launcher OSError or any preflight/source-database failure occurs
        # before `completed` is assigned, so it gets a durable error sidecar.
        # A non-zero producer command is also an observed producer error and
        # gets a sidecar. A zero-exit command whose staged payload, producer
        # identity, or post-export source validation is malformed leaves the
        # prior payload and health untouched, so observers cannot mistake a
        # rejected refresh for a new handoff.
        if completed is None or completed.returncode != 0:
            write_health(health_file, health_payload(repo=args.repo, file=file,
                                                      checked_at=now(), status="error", source_host="local",
                                                      error=str(exc)))
        raise
    finally:
        staged_path.unlink(missing_ok=True)


def check(args: argparse.Namespace) -> int:
    file = require_abs_path(args.file, "--file")
    health_file = require_abs_path(args.health_file, "--health-file")
    threshold = parse_duration(args.stale_after)
    checked = now()
    try:
        if not _REPO.fullmatch(args.repo):
            raise RuntimeError("requested repository must be OWNER/REPO")
        health = json.loads(health_file.read_text(encoding="utf-8"))
        if not isinstance(health, dict) or health.get("schema") != SCHEMA:
            raise RuntimeError("health sidecar has an unsupported schema")
        if health.get("status") != "fresh":
            raise RuntimeError(f"health sidecar status is {health.get('status', 'unknown')}")
        if not REQUIRED_HEALTH_FIELDS.issubset(health):
            raise RuntimeError("health sidecar is missing required fields")
        if health.get("stale_after_seconds") != threshold:
            raise RuntimeError("health sidecar freshness window does not match requested policy")
        repo = health.get("repo")
        if not isinstance(repo, str) or not _REPO.fullmatch(repo):
            raise RuntimeError("health sidecar has no valid repo")
        if repo.casefold() != args.repo.casefold():
            raise RuntimeError("health sidecar repository does not match requested repository")
        if health.get("project") != repo.rsplit("/", 1)[-1]:
            raise RuntimeError("health sidecar project is not bound to repository")
        recorded_file = health.get("file")
        if not isinstance(recorded_file, str) or pathlib.Path(recorded_file).resolve() != file.resolve():
            raise RuntimeError("health sidecar is bound to a different handoff file")
        if set(health) - HEALTH_FIELDS:
            raise RuntimeError("health sidecar contains unknown fields")
        if "source_host" in health and health["source_host"] is not None:
            try:
                validate_source_host(health["source_host"])
            except ValueError as exc:
                raise RuntimeError(str(exc)) from exc
        expected_source_host = getattr(args, "expect_source_host", None)
        if expected_source_host is not None:
            try:
                expected_source_host = validate_source_host(expected_source_host)
            except ValueError as exc:
                raise RuntimeError(str(exc)) from exc
            recorded_source_host = health.get("source_host")
            if not isinstance(recorded_source_host, str):
                raise RuntimeError("health sidecar is missing source_host provenance")
            if recorded_source_host.casefold() != expected_source_host.casefold():
                raise RuntimeError(
                    f"health sidecar source_host is {recorded_source_host}, expected {expected_source_host}"
                )
        if health.get("freshness_basis") != FRESHNESS_BASIS:
            raise RuntimeError("health sidecar has an unsupported freshness basis")
        expected_base = health.get("base_branch")
        if not isinstance(expected_base, str) or expected_base != args.base_branch:
            raise RuntimeError("health sidecar base branch does not match requested base")
        records, handoff_payload = read_handoff(file, repo, base_branch=expected_base, now_value=checked)
        checked_at = parse_timestamp(health.get("checked_at"), field="checked_at")
        if checked_at > checked + dt.timedelta(seconds=MAX_FUTURE_SKEW_SECS):
            raise RuntimeError("health sidecar checked_at is in the future")
        exported_at = parse_timestamp(health.get("exported_at"), field="exported_at")
        source_at = parse_timestamp(health.get("source_imported_at"), field="source_imported_at")
        if exported_at > checked + dt.timedelta(seconds=MAX_FUTURE_SKEW_SECS):
            raise RuntimeError("health sidecar exported_at is in the future")
        if source_at > checked + dt.timedelta(seconds=MAX_FUTURE_SKEW_SECS):
            raise RuntimeError("health sidecar source_imported_at is in the future")
        latest = parse_timestamp(health.get("latest_merged_at"), field="latest_merged_at")
        expected_latest = max(parse_timestamp(record["merged_at"], field="merged_at") for record in records)
        if latest != expected_latest:
            raise RuntimeError("health sidecar latest_merged_at does not match handoff")
        expected_bytes = health.get("handoff_bytes")
        expected_sha = health.get("handoff_sha256")
        if isinstance(expected_bytes, bool) or not isinstance(expected_bytes, int) or expected_bytes != len(handoff_payload):
            raise RuntimeError("health sidecar byte count does not match handoff")
        if not isinstance(expected_sha, str) or expected_sha != payload_digest(handoff_payload):
            raise RuntimeError("health sidecar digest does not match handoff")
        if health.get("receipt_count") != len(records):
            raise RuntimeError("health sidecar record count does not match handoff")
        producer = health.get("producer")
        if isinstance(producer, dict) and set(producer) != PRODUCER_FIELDS:
            raise RuntimeError("health sidecar producer contains unknown fields")
        validate_producer_identity(producer)
        freshness_at = min(exported_at, source_at)
        status = "fresh" if (checked - freshness_at).total_seconds() <= threshold else "stale"
        payload = dict(health)
        payload.update({"status": status, "checked_at": timestamp(checked),
                        "age_seconds": max(0, int((checked - freshness_at).total_seconds())),
                        "stale_after_seconds": threshold,
                        "receipt_count": len(records)})
    except (OSError, json.JSONDecodeError, RuntimeError, ValueError) as exc:
        payload = {"schema": SCHEMA, "status": "error", "checked_at": timestamp(checked),
                   "file": str(file), "health_file": str(health_file), "error": str(exc),
                   "stale_after_seconds": threshold}
        print(json.dumps(payload, sort_keys=True))
        return EXIT_STALE
    print(json.dumps(payload, sort_keys=True))
    return 0 if payload["status"] == "fresh" else EXIT_STALE


def parser() -> argparse.ArgumentParser:
    root = argparse.ArgumentParser(description=__doc__)
    commands = root.add_subparsers(dest="command", required=True)
    export_parser = commands.add_parser("export", help="run the local Shipyard export and publish health")
    export_parser.add_argument("--shipyard", type=pathlib.Path, required=True)
    export_parser.add_argument("--state-dir", type=pathlib.Path, required=True)
    export_parser.add_argument("--repo", required=True)
    export_parser.add_argument("--base-branch", default=DEFAULT_BASE_BRANCH)
    export_parser.add_argument("--stale-after", default="2h")
    export_parser.add_argument("--file", type=pathlib.Path, required=True)
    export_parser.add_argument("--health-file", type=pathlib.Path, required=True)
    export_parser.add_argument("--timeout-seconds", type=int, default=300)
    export_parser.set_defaults(handler=export)
    fetch_parser = commands.add_parser(
        "fetch", help="fetch a producer export over SSH and publish observer health"
    )
    fetch_parser.add_argument("--source-host", required=True)
    fetch_parser.add_argument("--source-shipyard", type=pathlib.Path, required=True)
    fetch_parser.add_argument("--source-state-dir", type=pathlib.Path, required=True)
    fetch_parser.add_argument("--repo", required=True)
    fetch_parser.add_argument("--base-branch", default=DEFAULT_BASE_BRANCH)
    fetch_parser.add_argument("--stale-after", default="2h")
    fetch_parser.add_argument("--file", type=pathlib.Path, required=True)
    fetch_parser.add_argument("--health-file", type=pathlib.Path, required=True)
    fetch_parser.add_argument("--timeout-seconds", type=int, default=300)
    fetch_parser.add_argument("--transport-retries", type=int, default=DEFAULT_TRANSPORT_RETRIES)
    fetch_parser.add_argument("--transport-retry-delay-seconds", type=float,
                              default=DEFAULT_TRANSPORT_RETRY_DELAY_SECONDS)
    fetch_parser.set_defaults(handler=fetch)
    check_parser = commands.add_parser("check", help="check a handoff and its producer health sidecar")
    check_parser.add_argument("--file", type=pathlib.Path, required=True)
    check_parser.add_argument("--repo", required=True)
    check_parser.add_argument("--base-branch", default=DEFAULT_BASE_BRANCH)
    check_parser.add_argument("--health-file", type=pathlib.Path, required=True)
    check_parser.add_argument("--stale-after", default="2h")
    check_parser.add_argument("--expect-source-host",
                              help="require health provenance from this managed fleet host")
    check_parser.set_defaults(handler=check)
    return root


def main(argv: list[str] | None = None) -> int:
    args = parser().parse_args(argv)
    if getattr(args, "timeout_seconds", 1) <= 0:
        parser().error("--timeout-seconds must be positive")
    if getattr(args, "transport_retries", 0) < 0:
        parser().error("--transport-retries must not be negative")
    if getattr(args, "transport_retry_delay_seconds", 0) < 0:
        parser().error("--transport-retry-delay-seconds must not be negative")
    try:
        return args.handler(args)
    except (OSError, RuntimeError, ValueError) as exc:
        print(f"merge receipt handoff failed: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
