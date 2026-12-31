#!/usr/bin/env python3
"""Refuse closing a PR whose exact head is not contained by its live base."""

from __future__ import annotations

import base64
import binascii
import difflib
import importlib.machinery
import importlib.util
import json
import os
import pathlib
import posixpath
import re
import subprocess
import sys
from collections import Counter
from collections.abc import Callable
from typing import Any, NamedTuple
from urllib.parse import parse_qs, quote, unquote, urlsplit


class GuardError(RuntimeError):
    """The guard could not obtain trustworthy closure evidence."""


class NotFound(GuardError):
    """GitHub reported that a pinned resource does not exist."""


class CloseRequest(NamedTuple):
    repo: str
    pr: int
    allow_non_pr: bool = False
    hostname: str | None = None


class ApiTarget(NamedTuple):
    path: str
    query: dict[str, list[str]]
    hostname: str | None = None


ApiJson = Callable[[str], dict[str, Any]]
TreeCache = dict[str, dict[str, tuple[str, str, str]]]


def option_values(args: list[str], names: set[str]) -> list[str]:
    values: list[str] = []
    for index, arg in enumerate(args):
        for name in names:
            if arg == name and index + 1 < len(args):
                values.append(args[index + 1])
                break
            if name.startswith("--") and arg.startswith(f"{name}="):
                values.append(arg.removeprefix(f"{name}="))
                break
            if len(name) == 2 and name.startswith("-") and arg.startswith(name) and len(arg) > 2:
                values.append(arg[len(name) :].removeprefix("="))
                break
    return values


def option_value(args: list[str], names: set[str]) -> str | None:
    values = option_values(args, names)
    return values[-1] if values else None


def field_values(args: list[str]) -> list[str]:
    return option_values(args, {"-f", "-F", "--field", "--raw-field"})


def graphql_document(args: list[str]) -> str:
    documents: list[str] = []
    for value in field_values(args):
        if not value.startswith("query="):
            continue
        query = value.removeprefix("query=")
        if query == "@-":
            raise GuardError("cannot inspect a GraphQL body read from stdin")
        if query.startswith("@"):
            try:
                documents.append(pathlib.Path(query[1:]).read_text(encoding="utf-8"))
            except OSError as error:
                raise GuardError(f"cannot inspect GraphQL query file: {error}") from error
        else:
            documents.append(query)
    path = option_value(args, {"--input"})
    if path == "-":
        raise GuardError("cannot inspect a GraphQL body read from stdin")
    if path:
        try:
            body = json.loads(pathlib.Path(path).read_text(encoding="utf-8"))
        except OSError as error:
            raise GuardError(f"cannot inspect GraphQL input file: {error}") from error
        except json.JSONDecodeError as error:
            raise GuardError(f"cannot inspect malformed GraphQL input: {error}") from error
        if not isinstance(body, dict) or not isinstance(body.get("query"), str):
            raise GuardError("GraphQL input must be a JSON object with a string query")
        documents.append(body["query"])
    return "\n".join(documents)


def api_target(args: list[str]) -> ApiTarget:
    hostname = option_value(args, {"--hostname"})
    if hostname is not None:
        hostname = hostname.lower()
        if hostname in {"github.com", "api.github.com"}:
            hostname = None
    value_options = {
        "--cache",
        "-F",
        "--field",
        "-H",
        "--header",
        "--hostname",
        "--input",
        "-q",
        "--jq",
        "-X",
        "--method",
        "-p",
        "--preview",
        "-f",
        "--raw-field",
        "-t",
        "--template",
    }
    skip_next = False
    for arg in args[1:]:
        if skip_next:
            skip_next = False
            continue
        if arg in value_options:
            skip_next = True
            continue
        if any(
            (name.startswith("--") and arg.startswith(f"{name}="))
            or (len(name) == 2 and arg.startswith(name) and len(arg) > 2)
            for name in value_options
        ):
            continue
        if arg.startswith("-"):
            continue
        parts = urlsplit(arg)
        path = parts.path
        if parts.scheme or parts.netloc:
            try:
                port = parts.port
            except ValueError as error:
                raise GuardError("cannot inspect absolute API endpoint") from error
            if (
                parts.scheme.lower() != "https"
                or parts.hostname is None
                or parts.hostname.lower() != "api.github.com"
                or port not in (None, 443)
                or parts.username is not None
                or parts.password is not None
            ):
                raise GuardError("cannot inspect absolute API endpoint")
        if re.search(r"%(?![0-9A-Fa-f]{2})", path):
            raise GuardError("cannot inspect malformed encoded API endpoint")
        path = posixpath.normpath(unquote(path)).lstrip("/")
        path = resolve_api_placeholders(path)
        return ApiTarget(path, parse_qs(parts.query, keep_blank_values=True), hostname)
    return ApiTarget("", {}, hostname)


def resolve_api_placeholders(path: str) -> str:
    if "{" not in path and "}" not in path:
        return path
    repo_parts = os.environ.get("GH_REPO", "").split("/")
    if len(repo_parts) >= 2:
        owner, repo = repo_parts[-2], repo_parts[-1]
    else:
        owner, repo = live_repo().split("/", 1)
    branch = ""
    if "{branch}" in path:
        try:
            branch = subprocess.run(
                ["git", "branch", "--show-current"],
                check=True,
                capture_output=True,
                text=True,
                timeout=10,
            ).stdout.strip()
        except (OSError, subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
            raise GuardError(f"cannot resolve API endpoint branch placeholder: {error}") from error
    for placeholder, value in {
        "{owner}": owner,
        "{repo}": repo,
        "{branch}": branch,
    }.items():
        if placeholder in path:
            if not value:
                raise GuardError(f"cannot resolve API endpoint placeholder {placeholder}")
            path = path.replace(placeholder, value)
    if "{" in path or "}" in path:
        raise GuardError("cannot resolve unknown API endpoint placeholder")
    return path


def compact_graphql(document: str) -> str:
    """Remove insignificant GraphQL text without mistaking comments for syntax."""
    without_comments: list[str] = []
    in_string = False
    escaped = False
    index = 0
    while index < len(document):
        char = document[index]
        if in_string:
            without_comments.append(char)
            if escaped:
                escaped = False
            elif char == "\\":
                escaped = True
            elif char == '"':
                in_string = False
            index += 1
            continue
        if char == '"':
            in_string = True
            without_comments.append(char)
            index += 1
            continue
        if char == "#":
            while index < len(document) and document[index] not in "\r\n":
                index += 1
            continue
        if char == ",":
            index += 1
            continue
        without_comments.append(char)
        index += 1
    return "".join("".join(without_comments).split()).lower()


def typed_field_closes_pr(args: list[str]) -> bool:
    for value in option_values(args, {"-F", "--field"}):
        if not value.startswith("state="):
            continue
        state = value.removeprefix("state=")
        if state == "@-":
            raise GuardError("cannot inspect a PR state field read from stdin")
        if state.startswith("@"):
            try:
                state = pathlib.Path(state[1:]).read_text(encoding="utf-8").strip()
            except OSError as error:
                raise GuardError(f"cannot inspect PR state field file: {error}") from error
        if state.lower() == "closed":
            return True
    return False


def parse_pr_number(value: str) -> int | None:
    if value.isdigit():
        return int(value)
    match = re.fullmatch(r"https://github\.com/([^/]+/[^/]+)/pull/(\d+)/?", value)
    if match:
        return int(match.group(2))
    return None


def repo_from_url(value: str) -> str | None:
    match = re.fullmatch(r"https://github\.com/([^/]+/[^/]+)/pull/\d+/?", value)
    return match.group(1) if match else None


def close_subcommand_index(args: list[str]) -> int | None:
    value_options = {"-R", "--repo"}
    skip_next = False
    for index, arg in enumerate(args[1:], start=1):
        if skip_next:
            skip_next = False
            continue
        if arg in value_options:
            skip_next = True
            continue
        if any(arg.startswith(f"{name}=") for name in value_options):
            continue
        if arg == "close":
            return index
        if arg.startswith("-"):
            continue
        return None
    return None


def pr_close_target(args: list[str], close_index: int) -> str:
    value_options = {"-c", "--comment", "-R", "--repo"}
    skip_next = False
    for arg in args[close_index + 1 :]:
        if skip_next:
            skip_next = False
            continue
        if arg in value_options:
            skip_next = True
            continue
        if any(arg.startswith(f"{name}=") for name in value_options):
            continue
        if arg.startswith("-"):
            continue
        return arg
    raise GuardError("PR close target is missing")


def repo_identity(value: str) -> tuple[str, str | None]:
    parts = value.removeprefix("https://github.com/").removesuffix(".git").strip("/").split("/")
    hostname = None
    if len(parts) == 3 and "." in parts[0]:
        hostname = parts[0].lower()
        parts = parts[1:]
    if len(parts) != 2 or not all(parts):
        raise GuardError(f"invalid repository identity: {value}")
    if hostname in {"github.com", "api.github.com"}:
        hostname = None
    return "/".join(parts), hostname


def normalize_repo(value: str) -> str:
    return repo_identity(value)[0]


def input_closes_pr(args: list[str], *, endpoint_kind: str) -> bool:
    path = option_value(args, {"--input"})
    if path is None:
        return False
    if path == "-":
        # The request stream cannot be inspected without consuming it before
        # gh receives the payload. An issues endpoint also serves pull
        # requests, so treat it as a possible close: the caller then proves
        # the number is a plain issue (allowed) or applies the PR close policy.
        if endpoint_kind == "issues":
            return True
        raise GuardError("cannot inspect a PR PATCH body read from stdin")
    try:
        value = json.loads(pathlib.Path(path).read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise GuardError(f"cannot inspect PR PATCH body: {error}") from error
    return isinstance(value, dict) and str(value.get("state", "")).lower() == "closed"


def close_request(args: list[str]) -> CloseRequest | None:
    close_index = close_subcommand_index(args) if args and args[0] in {"pr", "issue"} else None
    if close_index is not None:
        target = pr_close_target(args, close_index)
        pr = parse_pr_number(target)
        if pr is None:
            raise GuardError("PR close target must be a number or GitHub pull-request URL")
        repo = option_value(args, {"-R", "--repo"}) or repo_from_url(target)
        if repo is None:
            repo = live_repo()
        repo, hostname = repo_identity(repo)
        return CloseRequest(
            repo=repo,
            pr=pr,
            allow_non_pr=args[0] == "issue",
            hostname=hostname,
        )

    if len(args) >= 2 and args[0] == "api":
        target = api_target(args)
        endpoint = target.path
        if endpoint == "graphql":
            document = "\n".join([graphql_document(args), *target.query.get("query", [])])
            compact = compact_graphql(document)
            if "closepullrequest(" in compact:
                raise GuardError(
                    "raw closePullRequest mutation cannot bind integrated proof to a PR number"
                )
            return None
        method = (option_value(args, {"-X", "--method"}) or "GET").upper()
        match = re.fullmatch(r"repos/([^/]+/[^/]+)/(pulls|issues)/(\d+)", endpoint)
        if method == "PATCH" and match:
            closes = any(
                value.lower() == "state=closed" for value in field_values(args)
            ) or any(value.lower() == "closed" for value in target.query.get("state", []))
            closes = closes or typed_field_closes_pr(args) or input_closes_pr(
                args, endpoint_kind=match.group(2)
            )
        else:
            closes = False
        if closes and match:
            return CloseRequest(
                repo=normalize_repo(match.group(1)),
                pr=int(match.group(3)),
                allow_non_pr=match.group(2) == "issues",
                hostname=target.hostname,
            )
    return None


def real_gh() -> str:
    configured = os.environ.get("GHAPP_REAL_GH")
    if configured:
        return configured
    homebrew = pathlib.Path("/opt/homebrew/bin/gh")
    if homebrew.is_file():
        return str(homebrew)
    raise GuardError("GHAPP_REAL_GH is unset and /opt/homebrew/bin/gh is unavailable")


def command_json(arguments: list[str]) -> dict[str, Any]:
    try:
        result = subprocess.run(
            [real_gh(), *arguments],
            check=False,
            capture_output=True,
            text=True,
            timeout=30,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        raise GuardError(str(error)) from error
    if result.returncode != 0:
        detail = result.stderr.strip() or f"exit {result.returncode}"
        if "HTTP 404" in detail:
            raise NotFound(detail)
        raise GuardError(detail)
    try:
        value = json.loads(result.stdout)
    except json.JSONDecodeError as error:
        raise GuardError("GitHub returned malformed JSON") from error
    if not isinstance(value, dict):
        raise GuardError("GitHub returned a non-object response")
    return value


def api_json(endpoint: str) -> dict[str, Any]:
    return command_json(["api", endpoint])


def evidence_query(request: CloseRequest, fallback: ApiJson) -> ApiJson:
    if request.hostname is None:
        return fallback
    return lambda endpoint: command_json(
        ["api", "--hostname", request.hostname, endpoint]
    )


def live_repo() -> str:
    value = command_json(["repo", "view", "--json", "nameWithOwner"])
    repo = value.get("nameWithOwner")
    if not isinstance(repo, str) or repo.count("/") != 1:
        raise GuardError("repository identity is unavailable")
    return repo


def required_string(value: Any, path: str) -> str:
    if not isinstance(value, str) or not value.strip():
        raise GuardError(f"response missing {path}")
    return value


def required_count(value: Any, path: str) -> int:
    if not isinstance(value, int) or isinstance(value, bool) or value < 0:
        raise GuardError(f"response missing valid {path}")
    return value


def head_is_contained(comparison: dict[str, Any]) -> bool:
    """Interpret GitHub's `current-base...PR-head` comparison."""

    status = required_string(comparison.get("status"), "status").lower()
    ahead_by = required_count(comparison.get("ahead_by"), "ahead_by")
    behind_by = required_count(comparison.get("behind_by"), "behind_by")
    valid_shape = {
        "ahead": ahead_by > 0 and behind_by == 0,
        "behind": ahead_by == 0 and behind_by > 0,
        "identical": ahead_by == 0 and behind_by == 0,
        "diverged": ahead_by > 0 and behind_by > 0,
    }
    if status not in valid_shape or not valid_shape[status]:
        raise GuardError(
            f"contradictory comparison status={status} "
            f"ahead_by={ahead_by} behind_by={behind_by}"
        )
    return ahead_by == 0 and status in {"behind", "identical"}


def tree_entry_for_path(
    repo: str,
    commit_sha: str,
    path: str,
    query: ApiJson,
    cache: TreeCache,
) -> tuple[str, str, str] | None:
    tree_sha = commit_sha
    components = path.split("/")
    for index, component in enumerate(components):
        if tree_sha not in cache:
            value = query(f"repos/{repo}/git/trees/{tree_sha}")
            if value.get("truncated") is not False:
                raise GuardError("Git tree evidence is truncated or ambiguous")
            items = value.get("tree")
            if not isinstance(items, list):
                raise GuardError("Git tree response is missing entries")
            entries: dict[str, tuple[str, str, str]] = {}
            for item in items:
                if not isinstance(item, dict):
                    raise GuardError("Git tree contains a non-object entry")
                name = item.get("path")
                if not isinstance(name, str) or name == "":
                    raise GuardError("Git tree entry is missing path")
                entries[name] = (
                    required_string(item.get("mode"), f"tree.mode for {name}"),
                    required_string(item.get("type"), f"tree.type for {name}"),
                    required_string(item.get("sha"), f"tree.sha for {name}"),
                )
            cache[tree_sha] = entries
        entry = cache[tree_sha].get(component)
        if entry is None:
            return None
        mode, kind, sha = entry
        if index == len(components) - 1:
            return mode, kind, sha
        if kind != "tree":
            return None
        tree_sha = sha
    return None


def first_uncontained_path(
    repo: str,
    base_sha: str,
    head_sha: str,
    comparison: dict[str, Any],
    query: ApiJson,
) -> str | None:
    """Name the first changed path whose base-side blob differs from the PR head's.

    None means every changed path has its exact content on the base side."""

    files = comparison.get("files")
    if not isinstance(files, list):
        return "<unlisted files>"
    # GitHub caps compare-file output at 300 entries. Exactly 300 is therefore
    # ambiguous and cannot prove the complete patch is contained.
    if len(files) >= 300:
        return "<300 or more changed files>"
    tree_cache: TreeCache = {}
    for item in files:
        if not isinstance(item, dict):
            raise GuardError("comparison files contains a non-object entry")
        status = required_string(item.get("status"), "files.status").lower()
        filename = required_string(item.get("filename"), "files.filename")
        base_entry = tree_entry_for_path(repo, base_sha, filename, query, tree_cache)
        head_entry = tree_entry_for_path(repo, head_sha, filename, query, tree_cache)
        if status == "removed":
            if base_entry is not None or head_entry is not None:
                return filename
            continue
        if status == "renamed":
            previous = required_string(item.get("previous_filename"), "files.previous_filename")
            if previous != filename and tree_entry_for_path(
                repo, base_sha, previous, query, tree_cache
            ) is not None:
                return previous
        elif status not in {"added", "modified", "changed", "copied", "unchanged"}:
            raise GuardError(f"unsupported comparison file status: {status}")
        expected_sha = required_string(item.get("sha"), f"files.sha for {filename}")
        if head_entry is None or head_entry[2] != expected_sha or base_entry != head_entry:
            return filename
    return None


def changed_content_is_contained(
    repo: str,
    base_sha: str,
    head_sha: str,
    comparison: dict[str, Any],
    query: ApiJson,
) -> bool:
    return first_uncontained_path(repo, base_sha, head_sha, comparison, query) is None


def containment_evidence(request: CloseRequest, query: ApiJson) -> tuple[bool, str]:
    try:
        pull = query(f"repos/{request.repo}/pulls/{request.pr}")
    except NotFound:
        if request.allow_non_pr:
            issue = query(f"repos/{request.repo}/issues/{request.pr}")
            if "pull_request" not in issue:
                return True, "target is positively identified as an issue, not a pull request"
            raise GuardError("issue alias identifies a pull request that could not be inspected")
        raise
    head_object = pull.get("head")
    base_object = pull.get("base")
    if not isinstance(head_object, dict) or not isinstance(base_object, dict):
        raise GuardError("pull-request response missing head/base")
    head_sha = required_string(head_object.get("sha"), "head.sha")
    base_ref = required_string(base_object.get("ref"), "base.ref")
    base_commit = query(f"repos/{request.repo}/commits/{quote(base_ref, safe='')}")
    base_sha = required_string(base_commit.get("sha"), "base commit sha")

    # Direction is load-bearing: GitHub describes the second operand relative
    # to the first. Always ask current-base...PR-head. A status of `ahead`
    # therefore means the PR still owns unique commits and must stay open.
    comparison = query(f"repos/{request.repo}/compare/{base_sha}...{head_sha}")
    contained = head_is_contained(comparison)
    content_contained = contained or changed_content_is_contained(
        request.repo, base_sha, head_sha, comparison, query
    )
    status = required_string(comparison.get("status"), "status").lower()
    ahead_by = required_count(comparison.get("ahead_by"), "ahead_by")
    behind_by = required_count(comparison.get("behind_by"), "behind_by")
    detail = (
        f"base={base_sha} head={head_sha} status={status} "
        f"ahead_by={ahead_by} behind_by={behind_by}"
    )

    confirmation = query(f"repos/{request.repo}/pulls/{request.pr}")
    confirmed_head = confirmation.get("head")
    confirmed_base = confirmation.get("base")
    if not isinstance(confirmed_head, dict) or not isinstance(confirmed_base, dict):
        raise GuardError("confirmation response missing head/base")
    confirmed_head_sha = required_string(confirmed_head.get("sha"), "confirmed head.sha")
    confirmed_base_ref = required_string(confirmed_base.get("ref"), "confirmed base.ref")
    confirmed_base_commit = query(
        f"repos/{request.repo}/commits/{quote(confirmed_base_ref, safe='')}"
    )
    confirmed_base_sha = required_string(
        confirmed_base_commit.get("sha"), "confirmed base commit sha"
    )
    if (confirmed_head_sha, confirmed_base_ref, confirmed_base_sha) != (
        head_sha,
        base_ref,
        base_sha,
    ):
        raise GuardError("PR head or base moved during closure proof; retry")
    return content_contained, detail


MAX_SUCCESSOR_CANDIDATES = 10
SUPERSEDE_WORDS = re.compile(r"\b(?:supersedes|replaces)\b", re.IGNORECASE)


def body_names_pr(body: Any, repo: str, pr: int) -> bool:
    """True when one line pairs a Supersedes/Replaces keyword with this exact PR."""

    if not isinstance(body, str):
        return False
    reference = re.compile(
        rf"(?<![\w/])#{pr}(?!\d)|github\.com/{re.escape(repo)}/pull/{pr}(?!\d)",
        re.IGNORECASE,
    )
    return any(
        SUPERSEDE_WORDS.search(line) and reference.search(line)
        for line in body.splitlines()
    )


def pr_snapshot(request: CloseRequest, query: ApiJson) -> tuple[str, str, str]:
    pull = query(f"repos/{request.repo}/pulls/{request.pr}")
    head = pull.get("head")
    base = pull.get("base")
    if not isinstance(head, dict) or not isinstance(base, dict):
        raise GuardError("pull-request response missing head/base")
    base_ref = required_string(base.get("ref"), "base.ref")
    base_commit = query(f"repos/{request.repo}/commits/{quote(base_ref, safe='')}")
    return (
        required_string(head.get("sha"), "head.sha"),
        base_ref,
        required_string(base_commit.get("sha"), "base commit sha"),
    )


def successor_candidates(request: CloseRequest, query: ApiJson) -> list[int]:
    terms = quote(f"repo:{request.repo} is:pr is:merged #{request.pr} in:body", safe="")
    found = query(f"search/issues?q={terms}&per_page={MAX_SUCCESSOR_CANDIDATES}")
    items = found.get("items")
    if not isinstance(items, list):
        raise GuardError("successor search response is missing items")
    numbers = []
    for item in items:
        number = item.get("number") if isinstance(item, dict) else None
        if isinstance(number, int) and not isinstance(number, bool) and number != request.pr:
            numbers.append(number)
    return numbers[:MAX_SUCCESSOR_CANDIDATES]


def successor_contains_pr(
    request: CloseRequest,
    successor: int,
    head_sha: str,
    base_ref: str,
    base_sha: str,
    query: ApiJson,
) -> tuple[str | None, str]:
    """Return (proof, reason): proof text when a merged PR that names this one holds
    the PR head's exact content at every changed path, else why it does not."""

    pull = query(f"repos/{request.repo}/pulls/{successor}")
    not_a_successor = f"#{successor} is not a merged successor on this base that names #{request.pr}"
    if pull.get("merged") is not True or not isinstance(pull.get("merged_at"), str):
        return None, not_a_successor
    base = pull.get("base")
    if not isinstance(base, dict) or base.get("ref") != base_ref:
        return None, not_a_successor
    if not body_names_pr(pull.get("body"), request.repo, request.pr):
        return None, not_a_successor
    merge_sha = required_string(pull.get("merge_commit_sha"), "merge_commit_sha")
    # The successor's merge commit must be reachable from the live base, or its
    # tree says nothing about what the base now holds.
    reach = query(f"repos/{request.repo}/compare/{merge_sha}...{base_sha}")
    status = required_string(reach.get("status"), "status").lower()
    behind_by = required_count(reach.get("behind_by"), "behind_by")
    ahead_by = required_count(reach.get("ahead_by"), "ahead_by")
    if status not in {"ahead", "identical"} or behind_by != 0 or (
        (status == "identical") != (ahead_by == 0)
    ):
        return None, f"#{successor} merge commit {merge_sha} is not on the live base"
    comparison = query(f"repos/{request.repo}/compare/{merge_sha}...{head_sha}")
    if not head_is_contained(comparison):
        path = first_uncontained_path(
            request.repo, merge_sha, head_sha, comparison, query
        )
        if path is not None:
            return None, f"#{successor} does not hold the PR head's content at {path}"
    return f"merged successor #{successor} ({merge_sha}) names #{request.pr} and contains head {head_sha}", ""


def successor_evidence(request: CloseRequest, query: ApiJson) -> tuple[str | None, str]:
    """Prove a merged successor integrates the PR; (None, reasons) when none does."""

    first = pr_snapshot(request, query)
    head_sha, base_ref, base_sha = first
    proof = None
    reasons: list[str] = []
    for successor in successor_candidates(request, query):
        try:
            proof, reason = successor_contains_pr(
                request, successor, head_sha, base_ref, base_sha, query
            )
        except GuardError as error:
            reasons.append(f"#{successor}: {error}")
            continue
        if proof:
            break
        reasons.append(reason)
    if proof and pr_snapshot(request, query) != first:
        raise GuardError("PR head or base moved during successor proof; retry")
    return proof, "; ".join(reasons) or "no merged PR names it"


MAX_NAMED_SUCCESSORS = 5
SUPERSEDED_LABEL = "superseded"
TRUSTED_ASSOCIATIONS = frozenset({"OWNER", "MEMBER", "COLLABORATOR"})


def load_review_guard() -> Any:
    """The installed ``queue-arm-guard``: the one judge of an exact-head APPROVE."""

    directory = os.environ.get("SHIPYARD_GHAPP_GUARDS_DIR")
    path = (
        pathlib.Path(directory) if directory else pathlib.Path.home() / ".config/shipyard/guards"
    ) / "queue-arm-guard"
    if not path.is_file():
        raise GuardError("queue-arm-guard is not installed, so no approval can be proved")
    loader = importlib.machinery.SourceFileLoader("_ghapp_review_judge", str(path))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec is not None
    module = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    try:
        loader.exec_module(module)
    except Exception as error:  # noqa: BLE001 - no judge means no proof
        raise GuardError(f"queue-arm-guard cannot be loaded: {error}") from error
    return module


class OpenPull(NamedTuple):
    state: str
    head_sha: str
    head_ref: str
    head_repo: str
    base_repo: str
    labels: frozenset[str]


def open_pull(repo: str, pr: int, query: ApiJson) -> OpenPull:
    pull = query(f"repos/{repo}/pulls/{pr}")
    head = pull.get("head")
    base = pull.get("base")
    labels = pull.get("labels")
    if not isinstance(head, dict) or not isinstance(base, dict) or not isinstance(labels, list):
        raise GuardError(f"#{pr} response is missing head, base or labels")
    head_repo = head.get("repo")
    base_repo = base.get("repo")
    return OpenPull(
        required_string(pull.get("state"), "state"),
        required_string(head.get("sha"), "head.sha"),
        required_string(head.get("ref"), "head.ref"),
        required_string((head_repo or {}).get("full_name"), "head.repo.full_name").lower(),
        required_string((base_repo or {}).get("full_name"), "base.repo.full_name").lower(),
        frozenset(str(label.get("name")) for label in labels if isinstance(label, dict)),
    )


def named_successors(request: CloseRequest, comments: list[dict[str, Any]]) -> list[int]:
    """PR numbers a member's or an App's comment says this one is superseded by."""

    pattern = re.compile(
        r"(?<!not )\b(?:superseded|replaced) by[ \t]+"
        rf"(?:#|https://github\.com/{re.escape(request.repo)}/pull/)(\d+)(?!\d)",
        re.IGNORECASE,
    )
    numbers: list[int] = []
    for comment in reversed(comments):
        if not trusted_comment(comment):
            continue
        for found in pattern.findall(str(comment.get("body") or "")):
            number = int(found)
            if number != request.pr and number not in numbers:
                numbers.append(number)
    return numbers[:MAX_NAMED_SUCCESSORS]


def open_successor_holds(
    request: CloseRequest,
    closing: OpenPull,
    successor: int,
    judge: Any,
    query: ApiJson,
) -> tuple[str | None, str]:
    """Return (proof, reason) for one named open successor."""

    target = open_pull(request.repo, successor, query)
    repo = request.repo.lower()
    if target.state != "open":
        return None, f"#{successor} is not open"
    if target.head_repo != repo or target.base_repo != repo:
        return None, f"#{successor} is not a same-repository pull request"
    # `pr close --delete-branch` must never delete the successor's branch.
    if target.head_ref == closing.head_ref and closing.head_repo == repo:
        return None, f"#{successor} shares #{request.pr}'s head branch"
    # Is Q's head in P's history: compare P-head...Q-head owns no unique commit.
    ancestry = query(f"repos/{request.repo}/compare/{target.head_sha}...{closing.head_sha}")
    if not head_is_contained(ancestry):
        return None, f"#{successor} head does not contain head {closing.head_sha}"
    classification: dict[str, Any] = {
        "repo": request.repo,
        "pr": successor,
        "head": target.head_sha,
        "bound_head": target.head_sha,
    }
    allowed, message, _ = judge.review_gate(classification, request.repo, dry_run=True)
    approval = classification.get("approval")
    # `allowed` alone is not approval: a host or repository that requires no
    # review allows every head, and a carried approval names an older head.
    if (
        not allowed
        or not isinstance(approval, dict)
        or approval.get("approved_head") != target.head_sha.lower()
        or "rollup" in approval
    ):
        return None, f"#{successor} has no APPROVE of its exact head {target.head_sha} ({message})"
    if open_pull(request.repo, successor, query) != target or (
        open_pull(request.repo, request.pr, query) != closing
    ):
        raise GuardError("a pull request moved during the open-successor proof; retry")
    return (
        f"open successor #{successor}, approved at {target.head_sha}, contains head "
        f"{closing.head_sha}",
        "",
    )


def open_successor_evidence(request: CloseRequest, query: ApiJson) -> tuple[str | None, str]:
    """Prove a `superseded` PR's commits all live on an approved open successor."""

    if request.hostname is not None:
        return None, "approval cannot be proved on another host"
    closing = open_pull(request.repo, request.pr, query)
    if closing.state != "open" or SUPERSEDED_LABEL not in closing.labels:
        return None, f"#{request.pr} is not labelled `{SUPERSEDED_LABEL}`"
    reasons: list[str] = []
    try:
        judge = load_review_guard()
        comments, _ = judge.verdict_listing(request.repo, request.pr)
    except Exception as error:  # noqa: BLE001 - no evidence, no close
        return None, str(error)
    for successor in named_successors(request, comments):
        try:
            proof, reason = open_successor_holds(request, closing, successor, judge, query)
        except Exception as error:  # noqa: BLE001 - no evidence, no close
            proof, reason = None, f"#{successor}: {error}"
        if proof:
            return proof, ""
        reasons.append(reason)
    return None, "; ".join(reasons) or "no `superseded by #N` comment names a successor"


MAX_LANDED_COMMITS = 5
MAX_LANDED_BLOB_BYTES = 1_000_000
# difflib is quadratic in the worst case, so longer files prove nothing.
MAX_LANDED_LINES = 5_000
LANDED_LINE = re.compile(
    r"^[ \t]*content landed in commit `?([0-9a-f]{40})`?[ \t]*\.?[ \t]*\r?$",
    re.IGNORECASE | re.MULTILINE,
)


def trusted_comment(comment: dict[str, Any]) -> bool:
    """True for a comment from a repository member or a GitHub App."""

    user = comment.get("user") or {}
    return comment.get("author_association") in TRUSTED_ASSOCIATIONS or (
        user.get("type") == "Bot"
    )


def landed_commits(comments: list[dict[str, Any]]) -> list[str]:
    """Full commit SHAs that trusted comments say hold the content, newest first."""

    found: list[str] = []
    for comment in reversed(comments):
        if not trusted_comment(comment):
            continue
        for sha in LANDED_LINE.findall(str(comment.get("body") or "")):
            if sha.lower() not in found:
                found.append(sha.lower())
    return found[:MAX_LANDED_COMMITS]


def follows(repo: str, older: str, newer: str, query: ApiJson, *, same: bool) -> bool:
    """True when `older` is an ancestor of `newer`; `same` also allows equality."""

    comparison = query(f"repos/{repo}/compare/{older}...{newer}")
    status = required_string(comparison.get("status"), "status").lower()
    ahead_by = required_count(comparison.get("ahead_by"), "ahead_by")
    behind_by = required_count(comparison.get("behind_by"), "behind_by")
    if status == "identical":
        return same and ahead_by == 0 and behind_by == 0
    return status == "ahead" and ahead_by > 0 and behind_by == 0


def blob_lines(repo: str, sha: str, query: ApiJson) -> list[bytes]:
    blob = query(f"repos/{repo}/git/blobs/{sha}")
    if blob.get("encoding") != "base64" or not isinstance(blob.get("content"), str):
        raise GuardError(f"blob {sha} has no readable content")
    try:
        data = base64.b64decode("".join(blob["content"].split()), validate=True)
    except (binascii.Error, ValueError) as error:
        raise GuardError(f"blob {sha} is not valid base64") from error
    if len(data) != required_count(blob.get("size"), "blob.size"):
        raise GuardError(f"blob {sha} is truncated")
    if len(data) > MAX_LANDED_BLOB_BYTES or b"\0" in data:
        raise GuardError(f"blob {sha} is binary or too large to compare by line")
    lines = data.split(b"\n")
    if lines[-1] == b"":
        lines.pop()
    if len(lines) > MAX_LANDED_LINES:
        raise GuardError(f"blob {sha} has too many lines to compare")
    return lines


def missing_change(old: list[bytes], new: list[bytes], landed: list[bytes]) -> str | None:
    """Say why `landed` does not hold the change `old` -> `new`; None when it does.

    Every run of added lines must be there as one unbroken block. Counts are
    compared with `new`, not only presence: a line `old` already had elsewhere
    does not stand in for the added one, and a removed line must be gone."""

    added: list[list[bytes]] = []
    removed: list[bytes] = []
    matcher = difflib.SequenceMatcher(None, old, new, autojunk=False)
    for tag, old_start, old_end, new_start, new_end in matcher.get_opcodes():
        if tag != "equal":
            removed += old[old_start:old_end]
            if new_end > new_start:
                added.append(new[new_start:new_end])
    if not any(line.strip() for block in added for line in block):
        return "adds no text there, so only an identical file would prove it"
    wanted, held = Counter(new), Counter(landed)
    for line in (line for block in added for line in block):
        if line.strip() and held[line] < wanted[line]:
            return "lacks an added line"
    for line in removed:
        if line.strip() and held[line] > wanted[line]:
            return "still has a removed line"
    for block in added:
        size = len(block)
        if not any(
            landed[start : start + size] == block
            for start in range(len(landed) - size + 1)
        ):
            return "does not have the added lines as one block"
    return None


def landed_commit_holds(
    request: CloseRequest,
    commit: str,
    head_sha: str,
    base_sha: str,
    query: ApiJson,
) -> str | None:
    """Say why `commit` does not prove the PR landed; None when it does."""

    repo = request.repo
    comparison = query(f"repos/{repo}/compare/{base_sha}...{head_sha}")
    fork = comparison.get("merge_base_commit")
    fork_sha = required_string(
        fork.get("sha") if isinstance(fork, dict) else None, "merge_base_commit.sha"
    )
    files = comparison.get("files")
    if not isinstance(files, list) or not files or len(files) >= 300:
        return "the PR's list of changed files is empty or incomplete"
    if not follows(repo, commit, base_sha, query, same=True):
        return "it is not on the live base"
    # An older commit can hold text that the base dropped before the PR began.
    if not follows(repo, fork_sha, commit, query, same=False):
        return "it is not later than the commit the PR started from"
    cache: TreeCache = {}
    for item in files:
        if not isinstance(item, dict):
            raise GuardError("comparison files contains a non-object entry")
        status = required_string(item.get("status"), "files.status").lower()
        path = required_string(item.get("filename"), "files.filename")
        old, new, landed = (
            tree_entry_for_path(repo, sha, path, query, cache)
            for sha in (fork_sha, head_sha, commit)
        )
        if status == "removed":
            if new is not None or landed is not None:
                return f"{path} is not removed there"
            continue
        if status not in {"added", "modified"}:
            return f"{path} is {status}, which this proof does not cover"
        if new is None or (old is None) != (status == "added"):
            raise GuardError(f"tree evidence contradicts status {status} for {path}")
        if landed == new:
            continue
        if landed is None:
            return f"{path} is not there"
        if new[1] != "blob" or landed[:2] != new[:2] or (old and old[:2] != new[:2]):
            return f"{path} has another file mode or type"
        why = missing_change(
            blob_lines(repo, old[2], query) if old else [],
            blob_lines(repo, new[2], query),
            blob_lines(repo, landed[2], query),
        )
        if why:
            return f"{path} {why}"
    return None


def landed_commit_evidence(request: CloseRequest, query: ApiJson) -> tuple[str | None, str]:
    """Prove that a commit on the default branch holds the PR's whole change.

    For work that reached the branch by a direct commit, which no merged PR can
    name. The comment only points at the commit; its content is the proof."""

    if request.hostname is not None:
        return None, "comments cannot be read on another host"
    first = pr_snapshot(request, query)
    head_sha, base_ref, base_sha = first
    base = query(f"repos/{request.repo}/pulls/{request.pr}").get("base")
    base_repo = base.get("repo") if isinstance(base, dict) else None
    default = base_repo.get("default_branch") if isinstance(base_repo, dict) else None
    if required_string(default, "base.repo.default_branch") != base_ref:
        return None, f"its base {base_ref} is not the default branch"
    try:
        comments, _ = load_review_guard().verdict_listing(request.repo, request.pr)
    except Exception as error:  # noqa: BLE001 - no evidence, no close
        return None, str(error)
    reasons: list[str] = []
    for commit in landed_commits(comments):
        try:
            why = landed_commit_holds(request, commit, head_sha, base_sha, query)
        except GuardError as error:
            why = str(error)
        if why is None:
            if pr_snapshot(request, query) != first:
                raise GuardError("PR head or base moved during landed-commit proof; retry")
            return f"the change of head {head_sha} landed in {base_ref} commit {commit}", ""
        reasons.append(f"{commit}: {why}")
    return None, "; ".join(reasons) or "no `content landed in commit <sha>` comment"


def main(args: list[str], *, api_json: ApiJson = api_json) -> int:
    try:
        request = close_request(args)
    except GuardError as error:
        print(f"pr-close-guard: refusing ambiguous PR close: {error}", file=sys.stderr)
        return 1
    if request is None:
        return 0
    if os.environ.get("GHAPP_ALLOW_UNINTEGRATED_PR_CLOSE") == "1":
        print(
            "pr-close-guard: WARNING: explicit override permits closing a PR "
            "without integrated-head proof",
            file=sys.stderr,
        )
        return 0
    query = evidence_query(request, api_json)
    try:
        contained, detail = containment_evidence(request, query)
    except NotFound as error:
        print(
            f"pr-close-guard: refusing PR #{request.pr}; could not prove its exact "
            f"head is contained by the live base: {error}",
            file=sys.stderr,
        )
        return 1
    except GuardError as error:
        print(
            f"pr-close-guard: refusing PR #{request.pr}; could not prove its exact "
            f"head is contained by the live base: {error}",
            file=sys.stderr,
        )
        return 1
    if contained:
        return 0
    try:
        proof, why = successor_evidence(request, query)
        detail = f"{detail}; no successor proof ({why})"
    except GuardError as error:
        detail = f"{detail}; successor proof unavailable: {error}"
        proof = None
    if not proof:
        try:
            proof, why = open_successor_evidence(request, query)
            detail = f"{detail}; no open-successor proof ({why})"
        except GuardError as error:
            detail = f"{detail}; open-successor proof unavailable: {error}"
    if not proof:
        try:
            proof, why = landed_commit_evidence(request, query)
            detail = f"{detail}; no landed-commit proof ({why})"
        except GuardError as error:
            detail = f"{detail}; landed-commit proof unavailable: {error}"
    if proof:
        print(f"pr-close-guard: allowing PR #{request.pr}: {proof}", file=sys.stderr)
        return 0
    comparison = detail.split(" ")
    ahead = next(part.split("=", 1)[1] for part in comparison if part.startswith("ahead_by="))
    status = next(part.split("=", 1)[1] for part in comparison if part.startswith("status="))
    print(
        f"pr-close-guard: refusing PR #{request.pr}; current-base...PR-head is "
        f"{status} with {ahead} unique commit(s) on the PR head ({detail}). "
        "Use GHAPP_ALLOW_UNINTEGRATED_PR_CLOSE=1 only for an explicit "
        "abandonment or sequence-lock authority action.",
        file=sys.stderr,
    )
    return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
