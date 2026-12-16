#!/usr/bin/env python3
"""Run the release cargo build under a hard wall-clock limit.

On 2026-11-28 the v0.464.0 release build sat at 0% CPU with no open sockets
for over an hour on a self-hosted Mac, inside a step whose only bound was the
115-minute step timeout, and nothing recorded why. A day earlier the same build
failed on a crates.io "transfer too slow" error. This module runs the build
with:

- a hard limit (``SHIPYARD_RELEASE_BUILD_TIMEOUT_MINUTES``, default 20);
- cargo network retries and an explicit low-speed window, so a slow crates.io
  transfer is retried rather than fatal;
- stdin from /dev/null and ``GIT_TERMINAL_PROMPT=0``, so no prompt can wait;
- timestamped output with cargo's progress bar off, so the log shows where
  time went.

When the limit is hit it records, before killing anything, the build's own
process tree, its open files and sockets, a ``sample`` of the stuck processes,
the last output lines and the default keychain's state, into the job log and
``SHIPYARD_RELEASE_BUILD_DIAGNOSTICS_DIR``. Only the build's own processes are
listed (never the whole host), and every line is redacted.
"""

from __future__ import annotations

import collections
import contextlib
import json
import os
import signal
import subprocess
import sys
import threading
import time
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Callable, Dict, Iterable, List, Optional

DEFAULT_TIMEOUT_MINUTES = 20.0
TIMEOUT_ENV = "SHIPYARD_RELEASE_BUILD_TIMEOUT_MINUTES"
DIAGNOSTICS_ENV = "SHIPYARD_RELEASE_BUILD_DIAGNOSTICS_DIR"
TAIL_LINES = 200
# Per-command caps for the diagnostics. Their sum, plus the kill grace, is the
# budget the workflow step timeout leaves above the build limit
# (scripts/test_release_workflow.py checks it).
PS_TIMEOUT_SECS = 15
LSOF_TIMEOUT_SECS = 60
SAMPLE_SECONDS = 3
SAMPLE_TIMEOUT_SECS = 30
MAX_SAMPLED = 4
SECURITY_TIMEOUT_SECS = 15
KILL_GRACE_SECS = 5.0
KILL_WAIT_SECS = 30.0
READER_JOIN_SECS = 10.0
DIAGNOSTICS_BUDGET_SECS = (
    PS_TIMEOUT_SECS
    + LSOF_TIMEOUT_SECS
    + MAX_SAMPLED * SAMPLE_TIMEOUT_SECS
    + 3 * SECURITY_TIMEOUT_SECS
    + KILL_GRACE_SECS
    + KILL_WAIT_SECS
    + READER_JOIN_SECS
)

# Defaults only: a value the operator set in the environment wins.
# cargo's own defaults are 3 retries and a 30 s window under 10 bytes/s; the
# v0.461.0 failure was that window tripping once on a slow crates.io transfer.
CARGO_NETWORK_ENV = {
    "CARGO_NET_RETRY": "10",
    "CARGO_HTTP_TIMEOUT": "60",
    "CARGO_HTTP_LOW_SPEED_LIMIT": "10",
    # crates.io's sparse index (the default since Rust 1.70) fetches only the
    # index files the lockfile needs; set explicitly so no runner config can
    # put the release back on a full git clone of the index.
    "CARGO_REGISTRIES_CRATES_IO_PROTOCOL": "sparse",
    "CARGO_TERM_PROGRESS_WHEN": "never",
    "CARGO_TERM_COLOR": "never",
    "GIT_TERMINAL_PROMPT": "0",
}


class BuildTimedOut(SystemExit):
    """The build hit its wall-clock limit; diagnostics were written first."""


class BuildFailed(SystemExit):
    """The build exited non-zero."""


@dataclass(frozen=True)
class ProcessRow:
    pid: int
    ppid: int
    pgid: int
    line: str


def timeout_seconds(environ: dict[str, str] | None = None) -> float:
    environ = os.environ if environ is None else environ
    raw = environ.get(TIMEOUT_ENV, "").strip()
    if not raw:
        return DEFAULT_TIMEOUT_MINUTES * 60
    try:
        minutes = float(raw)
    except ValueError as error:
        raise SystemExit(f"{TIMEOUT_ENV} must be a number of minutes, got {raw!r}") from error
    if minutes <= 0:
        raise SystemExit(f"{TIMEOUT_ENV} must be positive, got {raw!r}")
    return minutes * 60


def build_env(base: dict[str, str] | None = None) -> dict[str, str]:
    env = dict(os.environ if base is None else base)
    for name, value in CARGO_NETWORK_ENV.items():
        env.setdefault(name, value)
    return env


def with_verbose(args: list[str]) -> list[str]:
    """Add cargo's ``-v`` right after the subcommand so each step is named."""
    if len(args) >= 2 and Path(args[0]).name == "cargo" and "-v" not in args:
        return [args[0], args[1], "-v", *args[2:]]
    return list(args)


def parse_ps(output: str) -> list[ProcessRow]:
    rows: list[ProcessRow] = []
    for raw in output.splitlines():
        parts = raw.split(None, 3)
        if len(parts) < 3:
            continue
        try:
            pid, ppid, pgid = (int(p) for p in parts[:3])
        except ValueError:
            continue
        rows.append(ProcessRow(pid, ppid, pgid, raw.rstrip()))
    return rows


def build_tree(rows: Iterable[ProcessRow], root: int) -> list[ProcessRow]:
    """``root`` and every descendant, plus orphans left in its process group.

    Nothing else on the host is returned: a shared runner runs other users'
    jobs, whose command lines may carry credentials.
    """
    rows = list(rows)
    children: dict[int, list[ProcessRow]] = collections.defaultdict(list)
    for row in rows:
        children[row.ppid].append(row)
    keep: dict[int, ProcessRow] = {}
    stack = [row for row in rows if row.pid == root]
    while stack:
        row = stack.pop()
        if row.pid in keep:
            continue
        keep[row.pid] = row
        stack.extend(children.get(row.pid, []))
    for row in rows:
        if row.pgid == root and row.pid not in keep:
            keep[row.pid] = row
    return [keep[pid] for pid in sorted(keep)]


def sample_targets(tree: list[ProcessRow], root: int, limit: int = MAX_SAMPLED) -> list[int]:
    """Leaves first (a build script, cc, ld or xcrun waiting on something), then the root."""
    parents = {row.ppid for row in tree}
    leaves = [row.pid for row in tree if row.pid not in parents and row.pid != root]
    targets = leaves[:limit]
    if len(targets) < limit and any(row.pid == root for row in tree):
        targets.append(root)
    return targets


def _stamp(started: float) -> str:
    now = datetime.now(timezone.utc).strftime("%H:%M:%SZ")
    return f"[{now} +{time.monotonic() - started:7.1f}s]"


def _real_home() -> str:
    # `pwd` exists only on POSIX; package_release.py imports this module on
    # Windows packaging jobs too.
    try:
        import pwd

        return pwd.getpwuid(os.getuid()).pw_dir
    except (ImportError, KeyError, AttributeError):
        return os.environ.get("HOME", "/")


# typing aliases, not PEP 604 syntax: this line is evaluated at import time.
Runner = Callable[[List[str], float, Optional[Dict[str, str]]], str]


def _run_diagnostic(args: list[str], timeout: float, env: dict[str, str] | None = None) -> str:
    try:
        result = subprocess.run(
            args,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            errors="replace",
            timeout=timeout,
            env=env,
            check=False,
        )
    except FileNotFoundError:
        return f"{args[0]}: not available on this host\n"
    except subprocess.TimeoutExpired:
        return f"{args[0]}: no answer within {timeout:.0f}s\n"
    except OSError as error:
        return f"{args[0]}: could not run: {error}\n"
    out = result.stdout
    if result.stderr:
        out += result.stderr
    if result.returncode != 0:
        out += f"({args[0]} exited {result.returncode})\n"
    return out


def capture_diagnostics(
    root: int,
    tail: Iterable[str],
    out_dir: Path,
    *,
    redact: Callable[[str], str],
    run: Runner = _run_diagnostic,
    elapsed: float = 0.0,
) -> Path:
    """Write the stall report for process group ``root`` and echo it to stdout.

    Each section is written and printed as soon as it is collected, so a step
    killed part-way through still keeps everything gathered so far. The
    cheapest and most telling sections (the last output, the process tree)
    come first.
    """
    out_dir.mkdir(parents=True, exist_ok=True)
    path = out_dir / "stall-report.txt"
    with path.open("w", encoding="utf-8") as report:

        def emit(title: str | None, body: str) -> None:
            text = body if title is None else f"===== {title} =====\n{body}"
            if not text.endswith("\n"):
                text += "\n"
            text = redact(text)
            report.write(text)
            report.flush()
            print(text, end="", flush=True)

        emit(None, f"release build stalled: no exit after {elapsed:.0f}s; root pid {root}")
        emit("last output lines", "".join(tail))
        ps_out = run(
            ["ps", "-A", "-o", "pid=,ppid=,pgid=,stat=,etime=,%cpu=,command="],
            PS_TIMEOUT_SECS,
            None,
        )
        tree = build_tree(parse_ps(ps_out), root)
        header = "  PID  PPID  PGID STAT     ELAPSED %CPU COMMAND"
        emit("process tree", "\n".join([header, *(row.line for row in tree)]))
        pids = [row.pid for row in tree]
        if pids:
            emit("lsof", run(["lsof", "-n", "-P", "-p", ",".join(map(str, pids))], LSOF_TIMEOUT_SECS, None))
        for pid in sample_targets(tree, root):
            # `sample` needs no sudo for the user's own processes; spindump does.
            sample_file = out_dir / f"sample-{pid}.txt"
            status = run(["sample", str(pid), str(SAMPLE_SECONDS), "-mayDie", "-file", str(sample_file)],
                         SAMPLE_TIMEOUT_SECS, None)
            text = ""
            with contextlib.suppress(OSError):
                text = sample_file.read_text(encoding="utf-8", errors="replace")
                sample_file.write_text(redact(text), encoding="utf-8")
            shown = "\n".join(text.splitlines()[:60])
            emit(f"sample {pid} (full: {sample_file.name})", f"{status}{shown}")
        security_env = dict(os.environ)
        security_env["HOME"] = _real_home()
        emit("default keychain", "".join(
            run(cmd, SECURITY_TIMEOUT_SECS, security_env)
            for cmd in (
                ["security", "default-keychain"],
                ["security", "list-keychains"],
                ["security", "show-keychain-info"],
            )
        ))
    return path


def _is_windows() -> bool:
    return os.name == "nt"


TASKKILL_TIMEOUT_SECS = 30


def _popen_group_kwargs() -> dict:
    """Start the build as its own process group, the portable way."""
    if _is_windows():
        return {"creationflags": getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0x00000200)}
    return {"start_new_session": True}


def _stop_tree_windows(proc: subprocess.Popen) -> None:
    """Kill the build and every descendant on Windows (no process groups or signals)."""
    try:
        subprocess.run(["taskkill", "/T", "/F", "/PID", str(proc.pid)], stdin=subprocess.DEVNULL,
                       capture_output=True, text=True, timeout=TASKKILL_TIMEOUT_SECS, check=False)
    except (OSError, subprocess.TimeoutExpired):
        pass
    # taskkill missing or stuck: at least the build process itself goes.
    with contextlib.suppress(OSError):
        proc.kill()
    with contextlib.suppress(subprocess.TimeoutExpired):
        proc.wait(timeout=KILL_WAIT_SECS)


def _stop_group(proc: subprocess.Popen) -> None:
    """Stop the build and everything it started.

    POSIX: SIGTERM the build's process group, then SIGKILL it after the grace
    period whether or not the leader exited, so a child that ignores SIGTERM
    does not outlive the build. Windows: ``taskkill /T /F``, then the
    process's own kill.
    """
    if _is_windows():
        _stop_tree_windows(proc)
        return
    with contextlib.suppress(ProcessLookupError, PermissionError):
        os.killpg(proc.pid, signal.SIGTERM)
    with contextlib.suppress(subprocess.TimeoutExpired):
        proc.wait(timeout=KILL_GRACE_SECS)
    with contextlib.suppress(ProcessLookupError, PermissionError):
        os.killpg(proc.pid, signal.SIGKILL)
    # Still alive after SIGKILL means stuck in the kernel; do not block on it.
    with contextlib.suppress(subprocess.TimeoutExpired):
        proc.wait(timeout=KILL_WAIT_SECS)


def run_bounded(
    args: list[str],
    *,
    cwd: Path,
    timeout: float,
    diagnostics_dir: Path,
    redact: Callable[[str], str] = lambda text: text,
    env: dict[str, str] | None = None,
    diagnose: Callable[..., Path] = capture_diagnostics,
) -> None:
    """Run ``args`` with closed stdin, timestamped output and a hard limit.

    Raises BuildTimedOut after writing diagnostics, or BuildFailed on a
    non-zero exit. The full output is kept in ``diagnostics_dir/cargo-build.log``.
    """
    diagnostics_dir.mkdir(parents=True, exist_ok=True)
    log_path = diagnostics_dir / "cargo-build.log"
    tail: collections.deque[str] = collections.deque(maxlen=TAIL_LINES)
    started = time.monotonic()
    shown = " ".join(redact(a) for a in args)
    print(f"{_stamp(started)} running (limit {timeout:.0f}s): {shown}", flush=True)
    try:
        proc = subprocess.Popen(
            args,
            cwd=cwd,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            encoding="utf-8",
            errors="replace",
            **_popen_group_kwargs(),
        )
    except OSError as error:
        raise BuildFailed(f"could not start {shown}: {error}") from error
    log = log_path.open("w", encoding="utf-8")

    def pump() -> None:
        assert proc.stdout is not None
        for line in proc.stdout:
            line = f"{_stamp(started)} {redact(line)}"
            tail.append(line)
            with contextlib.suppress(Exception):
                log.write(line)
                log.flush()
                sys.stdout.write(line)
                sys.stdout.flush()

    reader = threading.Thread(target=pump, daemon=True)
    reader.start()
    try:
        try:
            returncode = proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            elapsed = time.monotonic() - started
            try:
                report = diagnose(proc.pid, list(tail), diagnostics_dir, redact=redact, elapsed=elapsed)
            finally:
                _stop_group(proc)
            raise BuildTimedOut(
                f"release build exceeded {timeout:.0f}s and was killed; "
                f"diagnostics: {report} (set {TIMEOUT_ENV} to change the limit)"
            )
        except BaseException:
            _stop_group(proc)
            raise
    finally:
        reader.join(timeout=READER_JOIN_SECS)
        # A reader still blocked holds the pipe's lock; leave that pipe to it.
        if not reader.is_alive() and proc.stdout is not None:
            proc.stdout.close()
        with contextlib.suppress(Exception):
            log.close()
    elapsed = time.monotonic() - started
    print(f"{_stamp(started)} exited {returncode} after {elapsed:.0f}s", flush=True)
    if returncode != 0:
        raise BuildFailed(f"command failed ({returncode}): {shown}")


# The release build's only network use is downloading the locked crates. It is
# its own step with retries, so a slow crates.io path (v0.461.0 and v0.467.0 on
# Shipyard-m1-01) costs a retry instead of the release, and the build step can
# then run with CARGO_NET_OFFLINE=true inside its own limit.
FETCH_ATTEMPTS = 4
FETCH_ATTEMPT_TIMEOUT_SECS = 5 * 60
FETCH_BACKOFF_SECS = (30.0, 90.0, 180.0)


def _no_diagnostics(_pid: int, _tail: list[str], diagnostics_dir: Path, **_kwargs: object) -> Path:
    # A stalled download needs no process sample; its output is in the log.
    return diagnostics_dir


def fetch_with_retries(
    *,
    cwd: Path,
    diagnostics_dir: Path,
    attempts: int = FETCH_ATTEMPTS,
    attempt_timeout: float = FETCH_ATTEMPT_TIMEOUT_SECS,
    backoff: tuple[float, ...] = FETCH_BACKOFF_SECS,
    env: dict[str, str] | None = None,
    sleep: Callable[[float], None] = time.sleep,
    runner: Callable[..., None] = run_bounded,
    args: list[str] | None = None,
) -> int:
    """``cargo fetch --locked`` with a hard limit per attempt, retried with backoff.

    Returns the attempt that succeeded. Every crate the lockfile names is
    downloaded and checksum-verified against ``Cargo.lock`` by cargo, for every
    platform, so the build that follows needs no network. ``args`` replaces
    the cargo command (``cargo vendor`` uses the same retries).
    """
    args = list(args) if args else ["cargo", "fetch", "--locked"]
    failures: list[str] = []
    for attempt in range(1, attempts + 1):
        print(f"crate fetch attempt {attempt}/{attempts}", flush=True)
        try:
            runner(
                args,
                cwd=cwd,
                timeout=attempt_timeout,
                diagnostics_dir=diagnostics_dir / f"fetch-attempt-{attempt}",
                env=build_env(env),
                diagnose=_no_diagnostics,
            )
            return attempt
        except (BuildFailed, BuildTimedOut) as error:
            failures.append(f"attempt {attempt}: {error}")
            print(f"crate fetch {failures[-1]}", flush=True)
        if attempt < attempts:
            delay = backoff[min(attempt - 1, len(backoff) - 1)] if backoff else 0.0
            print(f"retrying the crate fetch in {delay:.0f}s", flush=True)
            sleep(delay)
    raise BuildFailed(
        f"{' '.join(args[:3])} failed after {attempts} attempts:\n  " + "\n  ".join(failures)
    )


# The signing job rebuilds on a self-hosted runner whose path to crates.io can
# stall (v0.517.0: "Updating crates.io index", 0 bytes, twice). A GitHub-hosted
# job in the same run vendors the locked crates once; the signing job builds
# from that directory and fetches from crates.io only when it is missing.
CRATES_IO_SOURCE = "registry+https://github.com/rust-lang/crates.io-index"
VENDOR_DIR_NAME = "vendor"


def lock_sources(lock_text: str) -> set[str]:
    return {
        line.split("=", 1)[1].strip().strip('"')
        for line in lock_text.splitlines()
        if line.startswith("source = ")
    }


def require_crates_io_only(cwd: Path) -> None:
    """Refuse a Cargo.lock naming any source but crates.io.

    Both the producer and the signing job's seed (vendored or fallback fetch)
    enforce it, so a lockfile that makes vendoring fail cannot reach the
    signed build through the network instead.
    """
    other = lock_sources((cwd / "Cargo.lock").read_text(encoding="utf-8")) - {CRATES_IO_SOURCE}
    if other:
        raise BuildFailed(f"Cargo.lock has non-crates.io sources, refusing to build a release: {sorted(other)}")


def vendor_archive(*, cwd: Path, archive: Path, diagnostics_dir: Path,
                   runner: Callable[..., None] = run_bounded,
                   sleep: Callable[[float], None] = time.sleep) -> str:
    """Vendor every locked crate into ``archive`` (a tar.gz) and return its SHA-256.

    Only crates.io sources are allowed, so the consumer's fixed source
    replacement covers the whole lockfile.
    """
    import hashlib
    import tarfile
    import tempfile

    require_crates_io_only(cwd)
    with tempfile.TemporaryDirectory(dir=archive.parent) as staging:
        vendor = Path(staging) / VENDOR_DIR_NAME
        fetch_with_retries(cwd=cwd, diagnostics_dir=diagnostics_dir, runner=runner, sleep=sleep,
                           args=["cargo", "vendor", "--locked", "--versioned-dirs", str(vendor)])
        if not vendor.is_dir() or not any(vendor.iterdir()):
            raise BuildFailed(f"cargo vendor left no crates in {vendor}")
        with tarfile.open(archive, "w:gz") as tar:
            tar.add(vendor, arcname=VENDOR_DIR_NAME)
    return hashlib.sha256(archive.read_bytes()).hexdigest()


def source_replacement(vendor_dir: Path) -> str:
    # Written by this job, never taken from the artifact: a cargo config can
    # name a rustc wrapper or linker, which would run inside the signed build.
    return (
        "\n[source.crates-io]\n"
        'replace-with = "shipyard-vendored"\n'
        "[source.shipyard-vendored]\n"
        f"directory = {json.dumps(str(vendor_dir))}\n"
    )


def warn(message: str) -> None:
    print(f"::warning title=Release crates fetched from crates.io::{message}", flush=True)


def seed_crates(*, cwd: Path, archive: Path, sha256: str, dest: Path, cargo_home: str,
                diagnostics_dir: Path, fetch: Callable[..., int] = fetch_with_retries) -> str:
    """Point cargo at the vendored crates from ``archive``, or fall back to a fetch.

    Returns ``"vendored"`` or ``"fetched"``. A digest mismatch is fatal: that
    is not a missing artifact but different bytes than the producer recorded.
    Cargo still checks every vendored crate against Cargo.lock under --locked.
    """
    import hashlib
    import tarfile

    if not cargo_home:
        raise BuildFailed("CARGO_HOME is not set; refusing to write a shared cargo config")
    require_crates_io_only(cwd)
    sha256 = sha256.strip().lower()
    if not archive.is_file() or not sha256:
        why = "no vendored crate archive from this run" if not archive.is_file() else "no recorded digest"
        warn(f"{why} ({archive}); fetching the locked crates from crates.io instead")
        fetch(cwd=cwd, diagnostics_dir=diagnostics_dir)
        return "fetched"
    actual = hashlib.sha256(archive.read_bytes()).hexdigest()
    if actual != sha256:
        raise BuildFailed(f"vendored crate archive digest {actual} does not match the recorded {sha256}")
    dest.mkdir(parents=True, exist_ok=True)
    with tarfile.open(archive, "r:gz") as tar:
        members = tar.getmembers()
        for member in members:
            parts = Path(member.name).parts
            if (member.name.startswith("/") or ".." in parts or not parts
                    or parts[0] != VENDOR_DIR_NAME or not (member.isfile() or member.isdir())):
                raise BuildFailed(f"vendored crate archive has an unexpected entry: {member.name!r}")
        tar.extractall(dest, members=members)
    vendor = (dest / VENDOR_DIR_NAME).resolve()
    if not vendor.is_dir() or not any(vendor.iterdir()):
        raise BuildFailed(f"vendored crate archive has no {VENDOR_DIR_NAME}/ directory")
    config = Path(cargo_home) / "config.toml"
    config.parent.mkdir(parents=True, exist_ok=True)
    with config.open("a", encoding="utf-8") as handle:
        handle.write(source_replacement(vendor))
    print(f"building from vendored crates in {vendor} (digest {sha256})", flush=True)
    return "vendored"


def main(argv: list[str] | None = None) -> int:
    import argparse

    parser = argparse.ArgumentParser(description="Release build helpers")
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("fetch", help="cargo fetch --locked with bounded retries")
    vendor = sub.add_parser("vendor", help="vendor the locked crates into a tar.gz")
    vendor.add_argument("--archive", required=True, type=Path)
    vendor.add_argument("--github-output", type=Path)
    seed = sub.add_parser("seed", help="use vendored crates, or fetch when they are missing")
    seed.add_argument("--archive", required=True, type=Path)
    seed.add_argument("--sha256", default="")
    seed.add_argument("--dest", required=True, type=Path)
    args = parser.parse_args(argv)
    root = Path(__file__).resolve().parents[1]
    diagnostics = os.environ.get(DIAGNOSTICS_ENV)
    diagnostics_dir = Path(diagnostics) if diagnostics else root / "dist" / "build-diagnostics"
    if args.command == "vendor":
        digest = vendor_archive(cwd=root, archive=args.archive, diagnostics_dir=diagnostics_dir)
        print(f"vendored crate archive {args.archive} sha256 {digest}", flush=True)
        if args.github_output:
            with args.github_output.open("a", encoding="utf-8") as handle:
                handle.write(f"sha256={digest}\n")
    elif args.command == "seed":
        seed_crates(cwd=root, archive=args.archive, sha256=args.sha256, dest=args.dest,
                    cargo_home=os.environ.get("CARGO_HOME", ""), diagnostics_dir=diagnostics_dir)
    else:
        fetch_with_retries(cwd=root, diagnostics_dir=diagnostics_dir)
    return 0


if __name__ == "__main__":
    sys.exit(main())
