#!/usr/bin/env python3
"""Stamp every issue or pull-request comment with its posting identity.

``ghapp`` runs this before native ``gh``. When the request posts or edits a
comment, its body gets one canonical hidden identity marker. Verdicts retain
the legacy session marker as well because existing guards read it. When the
request posts or edits a pull-request comment whose last non-blank line is a verdict marker
(``verdict: APPROVE|HOLD head:<sha>`` or ``reviewed: <sha>``) or an
adversary's ruling (``adversarial-ruling: OK|FIX-FIRST|BLOCK head:<sha>``,
which no guard ever counts as a verdict), the body gets
one more line just above that marker::

    <!-- shipyard-identity: agent=<name> session=<id> host=<host> provider=<claude|codex> -->

A comment with a ``repair-claim-taken:`` line gets the same stamp above its
last non-blank line, so a take of someone else's live repair claim names the
session that took it (``docs/claim-fence.md``).

``<session>`` is ``SHIPYARD_STAMP_SESSION_ID``, else ``CLAUDE_CODE_SESSION_ID``,
else the Codex session variables, else ``unattributed``; ``agent`` is
``SHIPYARD_AGENT_ID`` when set, otherwise ``unknown``. The marker
stays the last line, so every verdict reader is unchanged. ``queue-arm-guard``
refuses an arm whose agent id equals the deciding approval's, and only warns
when just the session matches (every agent of one team shares it).

Wrappers requesting protocol 3 receive ``SHIPYARD-STAMP-V3``, the rewritten argv,
``SHIPYARD-STAMP-OWN`` and the stamp line this run wrote (empty when none),
``SHIPYARD-STAMP-IDENT`` and the identity marker every comment text in the
argv now carries (``-`` when the request carried no comment text), then
``SHIPYARD-STAMP-END``. Every item is NUL-terminated. Older wrappers receive
the V2 frame with only the legacy session marker in verdict bodies. The stamper
refuses a comment it cannot mark. ``ghapp`` uses the
rewritten argv only when that whole answer arrives, reading for at most 30
seconds; the stamper stops itself a second before that (25 s at most), and
a verdict it did not answer for is refused, never posted unstamped. Whatever happens
here, ``ghapp`` then checks the final request and every body source gh will
read, and refuses any stamp text other than the one line named after
``SHIPYARD-STAMP-OWN``.
Handled: ``pr comment``, ``issue comment`` and ``pr review`` with
``--body``/``-b``, or with ``--body-file``/``-F <file>``, which becomes a
``--body`` (no file is written); ``pr close``/``issue close`` with
``--comment``/``-c``; ``api`` on an issue-comment endpoint (after dropping a
host, query and trailing slash) with every ``-f``/``-F``/``--field``/
``--raw-field body=...`` (a typed ``body=@<file>`` is read) and an
``--input <file>`` holding a ``{"body": ...}`` object, which becomes a
``--raw-field body=...``. ``ghapp`` spools a body read from stdin to a private
file first, so stdin takes the file path. Every stamp already in any comment
body, verdict or not, is removed, repeatedly until none is left, and only a
verdict gets this session's; what counts as a verdict is queue-arm-guard's
own ``marker_verdict``.
"""

from __future__ import annotations

import datetime
import importlib.machinery
import importlib.util
import json
from urllib.parse import unquote
import os
import pathlib
import re
import signal
import socket
import sys
from typing import Any, Callable, Optional, Tuple

# A body that is not valid UTF-8 is read and written back byte for byte, so
# one stray byte cannot crash the stamper and post a foreign stamp unstripped
# (Python reads argv the same way).
BODY_ERRORS = "surrogateescape"
SENTINEL = "SHIPYARD-STAMP-V3"
LEGACY_SENTINEL = "SHIPYARD-STAMP-V2"
IDENT = "SHIPYARD-STAMP-IDENT"
# IDENT names this run's canonical identity marker when the request carried
# comment text, and this when it carried none (a delete, a bare close).
NO_BODY = "-"
# Precedes the stamp line this run wrote (empty when it wrote none): ghapp
# lets that one line through its stamp-text check and nothing else.
OWN = "SHIPYARD-STAMP-OWN"
END = "SHIPYARD-STAMP-END"
REFUSE = "SHIPYARD-STAMP-REFUSE"
# Below ghapp's own 30 s wait for the answer, so the stamper gives up first.
# ghapp passes a lower wait in SHIPYARD_STAMP_DEADLINE_SECONDS (tests).
DEADLINE_SECONDS = 25
DEADLINE_ENV = "SHIPYARD_STAMP_DEADLINE_SECONDS"


def deadline_seconds() -> int:
    """This run's deadline: ghapp's wait less one second, at most 25."""
    try:
        wait = int(os.environ.get(DEADLINE_ENV, ""))
    except ValueError:
        return DEADLINE_SECONDS
    return max(1, min(DEADLINE_SECONDS, wait - 1))


def hostname() -> str:
    """Return the posting host from the system lookup."""
    return socket.gethostname().split(".")[0]
# A dedicated id first: Claude Code sets CLAUDE_CODE_SESSION_ID itself inside its
# tool subprocesses, so a scheduled reviewer run (fleet-pass) cannot override
# it; it exports SHIPYARD_STAMP_SESSION_ID instead, the per-run id a base lists
# in `[auto_merge] reviewer_stamp_sessions`.
SESSION_ENVS = ("SHIPYARD_STAMP_SESSION_ID", "CLAUDE_CODE_SESSION_ID",
                "CODEX_COMPANION_SESSION_ID")
AGENT_ENV = "SHIPYARD_AGENT_ID"
# Same pattern as queue-arm-guard's _MARKER and src/head_approval.rs marker_verdict.
# Used only when queue-arm-guard's own marker_verdict cannot be loaded.
_MARKER = re.compile(
    r"^[ \t]*(?:reviewed:[ \t]*((?:[0-9a-f]{64}|[0-9a-f]{40}))"
    r"|verdict:[ \t]*(APPROVE|HOLD)[ \t]+head:[ \t]*((?:[0-9a-f]{64}|[0-9a-f]{40})))[ \t]*$"
)
# Same pattern as queue-arm-guard's _RULING: the adversary's ruling, stamped so
# must-review can trust who ruled, and a verdict to no guard. Used only when
# queue-arm-guard's own marker_ruling cannot be loaded.
_RULING = re.compile(
    r"^[ \t]*adversarial-ruling:[ \t]*(OK|FIX-FIRST|BLOCK)[ \t]+head:[ \t]*((?:[0-9a-f]{64}|[0-9a-f]{40}))[ \t]*$"
)
# Any stamp already in a body, whole line or inline. The stamper replaces it:
# the arm guard checks the stamp's host against the `session:` line, so a
# stamp written by hand (or copied with the rest of a verdict) must not stand.
_STAMPED = re.compile(r"<!--\s*session\s*:.*?-->", re.DOTALL | re.IGNORECASE)
# A claim take, which gets the legacy stamp above its last line.
# A line meant as a repair claim, and the one form every reader understands
# (`claim_acts` in src/work_claim.rs).
_CLAIM_LINE = re.compile(r"^[ \t]*[*_]*repair-claim[*_]*[ \t]*:", re.IGNORECASE)
_CLAIM = re.compile(
    r"^[ \t]*"
    r"repair-claim:[ \t]*(\S+)(?:[ \t]+\([^)]*\))?[ \t]+until[ \t]+"
    r"(\d{4}-\d\d-\d\d[T ]\d\d:\d\d(?::\d\d(?:\.\d+)?)?(?:[ \t]*(?:Z|UTC|[+-]\d\d:\d\d))?\.?|\S+)")
_CLAIM_TIME = re.compile(
    r"^\d{4}-\d\d-\d\d[T ]\d\d:\d\d"
    r"(?::\d\d(?:\.\d+)?)?(?:[ \t]*(?:Z|UTC|[+-]\d\d:\d\d))?\.?$")
_ATTRIBUTED = re.compile(r"^[ \t]*repair-claim-taken[ \t]*:", re.MULTILINE | re.IGNORECASE)
_COMMENT_ENDPOINT = re.compile(
    r"^repos/[^/]+/[^/]+/(?:issues/[0-9]+/comments|issues/comments/[0-9]+|"
    r"pulls/(?:[0-9]+/(?:comments(?:/[0-9]+(?:/replies)?)?|reviews(?:/[0-9]+(?:/events)?)?)|"
    r"comments/[0-9]+))$")
_ISSUE_COMMENT_ENDPOINT = re.compile(r"^repos/[^/]+/[^/]+/issues/(?:[0-9]+/comments|comments/[0-9]+)$")
_API_HOST = re.compile(r"^[a-z][a-z0-9+.-]*://[^/]*(?:/api/v3)?", re.IGNORECASE)
# The pull-request and issue commands that post a comment, with the options
# that carry its text and the options that name a file holding it.
COMMENT_COMMANDS = {
    ("pr", "comment"): (("--body", "-b"), ("--body-file", "-F")),
    ("issue", "comment"): (("--body", "-b"), ("--body-file", "-F")),
    ("pr", "review"): (("--body", "-b"), ("--body-file", "-F")),
    ("pr", "close"): (("--comment", "-c"), ()),
    ("issue", "close"): (("--comment", "-c"), ()),
    ("pr", "reopen"): (("--comment", "-c"), ()),
    ("issue", "reopen"): (("--comment", "-c"), ()),
}


def api_path(argument: str) -> str:
    """An `api` endpoint as GitHub routes it: no scheme and host (or
    `/api/v3`), query, fragment, or leading and trailing slashes."""
    path = _API_HOST.sub("", argument.split("#", 1)[0].split("?", 1)[0])
    return path.strip("/")


_IDENTITY_VALUE = re.compile(r"^[A-Za-z0-9._:@/-]+$")


def _value(label: str, value: str) -> str:
    """``value`` when it is safe inside a stamp, else an error: a value with
    `-->`, a space or `key=` would forge another stamp or another field."""
    if not _IDENTITY_VALUE.match(value):
        raise ValueError(f"{label} {value!r} is not made of [A-Za-z0-9._:@/-]")
    return value


CODEX_SESSION_ENVS = ("CODEX_THREAD_ID", "CODEX_SESSION_ID")


def _session_id() -> str:
    return next((os.environ[name].strip() for name in SESSION_ENVS + CODEX_SESSION_ENVS
                 if os.environ.get(name, "").strip()), "unattributed")


def stamp() -> str:
    session = _session_id()
    agent = os.environ.get(AGENT_ENV, "").strip()
    tail = f" agent: {_value('agent', agent)}" if agent else ""
    host = _value("host", hostname())
    return f"<!-- session: {host}/{_value('session', session)}{tail} -->"


IDENTITY_STAMP = "<!-- shipyard-identity: agent={agent} session={session} host={host} provider={provider} -->"
_IDENTITY_STAMPED = re.compile(r"<!--\s*shipyard-identity\s*:.*?-->", re.DOTALL | re.IGNORECASE)


def identity() -> str:
    session = _session_id()
    agent = os.environ.get(AGENT_ENV, "").strip() or "unknown"
    if os.environ.get("CLAUDE_CODE_SESSION_ID", "").strip():
        provider = "claude"
    elif any(os.environ.get(name, "").strip()
             for name in ("CODEX_THREAD_ID", "CODEX_SESSION_ID", "CODEX_COMPANION_SESSION_ID")):
        provider = "codex"
    else:
        provider = os.environ.get("SHIPYARD_PROVIDER", "unknown").strip() or "unknown"
    host = hostname()
    return IDENTITY_STAMP.format(agent=_value("agent", agent), session=_value("session", session),
                                 host=_value("host", host), provider=_value("provider", provider))


def _local_marker_verdict(body: str) -> Optional[Tuple[str, str]]:
    """queue-arm-guard's ``marker_verdict``, for a host where it cannot be
    loaded: the last non-blank line by ``str.splitlines``."""
    lines = [line for line in body.splitlines() if line.strip()]
    match = _MARKER.match(lines[-1]) if lines else None
    if match is None:
        return None
    return ("APPROVE", match.group(1)) if match.group(1) else (match.group(2), match.group(3))


def _local_marker_ruling(body: str) -> Optional[Tuple[str, str]]:
    """queue-arm-guard's ``marker_ruling``, for a host whose guard cannot be
    loaded or predates rulings: the last non-blank line by ``str.splitlines``."""
    lines = [line for line in body.splitlines() if line.strip()]
    match = _RULING.match(lines[-1]) if lines else None
    return (match.group(1), match.group(2)) if match else None


_GUARD_MARKER: Optional[Callable[[str], Any]] = None
_GUARD_RULING: Optional[Callable[[str], Any]] = None
# The sibling guard once loaded (None: not tried yet; False: not loadable).
_GUARD_MODULE: Any = None


def marker_verdict(body: str) -> Optional[Tuple[str, str]]:
    """The verdict the arm guard reads in ``body``. The stamper decides what
    is a verdict with the guard's own parser, loaded from the sibling
    queue-arm-guard, so a body the guard counts is never one the stamper
    passes over (a `\\r\\n` ending once was)."""
    global _GUARD_MARKER
    if _GUARD_MARKER is None:
        _GUARD_MARKER = _load_guard_function("marker_verdict") or _local_marker_verdict
    return _GUARD_MARKER(body)


def marker_ruling(body: str) -> Optional[Tuple[str, str]]:
    """The adversary's ruling in ``body``, read with the guard's own
    ``marker_ruling`` so the two agree; the local copy serves a host whose
    installed guard predates rulings. Never a verdict: ``marker_verdict`` is
    ``None`` for the same body, in the guard and here."""
    global _GUARD_RULING
    if _GUARD_RULING is None:
        _GUARD_RULING = _load_guard_function("marker_ruling") or _local_marker_ruling
    return _GUARD_RULING(body)


def _load_guard_module() -> Any:
    """The sibling queue-arm-guard as a module, loaded once; ``None`` when no
    candidate loads or the one that loads has no ``marker_verdict``."""
    global _GUARD_MODULE
    if _GUARD_MODULE is not None:
        return _GUARD_MODULE or None
    _GUARD_MODULE = False
    here = pathlib.Path(__file__).resolve().parent
    for name in ("ghapp_queue_arm_guard.py", "queue-arm-guard"):
        candidate = here / name
        if not candidate.is_file():
            continue
        loader = importlib.machinery.SourceFileLoader("_ghapp_arm_guard", str(candidate))
        spec = importlib.util.spec_from_loader(loader.name, loader)
        if spec is None:
            continue
        module = importlib.util.module_from_spec(spec)
        try:
            loader.exec_module(module)
        except Exception:  # noqa: BLE001 - fall back to the local copy
            continue
        if callable(getattr(module, "marker_verdict", None)):
            _GUARD_MODULE = module
            return module
    return None


def _load_guard_function(name: str) -> Optional[Callable[[str], Any]]:
    function = getattr(_load_guard_module(), name, None)
    return function if callable(function) else None


def _load_guard_marker() -> Optional[Callable[[str], Any]]:
    return _load_guard_function("marker_verdict")


def strip_stamps(body: str) -> str:
    """``body`` with every stamp removed, repeated until none is left: one
    pass can join the pieces around a removed stamp into a new one."""
    while True:
        lines = [line for line in body.split("\n")
                 if not (_STAMPED.search(line) and not _STAMPED.sub("", line).strip())]
        stripped = _STAMPED.sub("", "\n".join(lines))
        stripped = _IDENTITY_STAMPED.sub("", stripped)
        if stripped == body:
            return body
        body = stripped


def attributed(body: str) -> bool:
    """Whether ``body`` takes a repair claim (``repair-claim-taken:``) on a
    line of its own. It is no verdict; the stamp only names the session that
    took the claim. (``repaired:`` is deliberately not stamped here: it would
    wake fleet-handbook readers of stamped repairs; see docs/claim-fence.md.)"""
    return _ATTRIBUTED.search(body) is not None


def _claim_expiry(until: str) -> datetime.datetime | None:
    """Parse a claim expiry with the same timestamp forms as work_claim.rs."""
    text = until.strip().rstrip(".").rstrip()
    if text.endswith("UTC"):
        text = text[:-3].rstrip()
    elif text.endswith("Z"):
        text = text[:-1]
    text = text.replace(" ", "T", 1)
    if not _CLAIM_TIME.fullmatch(until.strip()):
        return None
    try:
        return datetime.datetime.fromisoformat(text)
    except ValueError:
        return None


def unreadable_claim(body: str) -> str | None:
    """The first ``repair-claim:`` line outside a code block that names no
    owner or no time, or None. No reader sees such a claim, so a second repair
    would start on the same pull request."""
    lines = body.splitlines()
    for index, line in enumerate(lines):
        if not _CLAIM_LINE.match(line) or _open_fence("\n".join(lines[:index])):
            continue
        claim = _CLAIM.match(line)
        if not claim or _claim_expiry(claim.group(2)) is None:
            return line.strip()
    return None


_BODIES = [0]  # comment texts stamped by this run (see main)
_CARRIED = [0]  # of those, the ones holding exactly one identity marker
_LEGACY_RESPONSE = [False]
_FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})")
_HOLD_HOOK_LINE = re.compile(r"\s*verdict:\s*HOLD\s+head:\s*(?:[0-9a-fA-F]{64}|[0-9a-fA-F]{40})\s*")


def _open_fence(text: str) -> str | None:
    """The fence still open at the end of ``text`` (its delimiter), or None."""
    opened: str | None = None
    for line in text.splitlines():
        match = _FENCE.match(line)
        if not match:
            continue
        mark = match.group(1)
        if opened is None:
            opened = mark
        elif mark[0] == opened[0] and len(mark) >= len(opened) and not line.strip().strip(mark[0]):
            opened = None
    return opened


def _count_identity(text: str) -> str:
    """``text`` itself, counted as carrying the identity marker when it holds
    exactly one (see ``main``)."""
    if len(_IDENTITY_STAMPED.findall(text)) == 1 and identity() in text:
        _CARRIED[0] += 1
    return text


def stamped(body: str, comment: bool = False) -> str | None:
    """``body`` without any stamp it carried and, when it is a verdict or an
    adversarial ruling, with this session's stamp above its marker line;
    when it takes a claim (``attributed``), the same way,
    so its last line stays last for any reader; ``None`` when there is
    nothing to change (none of these, and no stamp). A comment that is none
    of those gets its identity marker AFTER everything, outside the original
    block: a marker above its last line would split a trailing table or
    paragraph, and one in front would hide a protocol first line."""
    clean = strip_stamps(body)
    claim = unreadable_claim(clean) if comment else None
    if claim is not None:
        now = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(hours=1)
        raise ValueError(f"nobody can read this claim, so it was not posted: {claim[:120]!r}. "
                         f"Write `repair-claim: OWNER until {now:%Y-%m-%dT%H:%MZ}`, or run "
                         "`shipyard claim post --pr N --owner OWNER --until 60m`")
    verdictish = marker_verdict(clean) is not None or marker_ruling(clean) is not None \
        or attributed(clean)
    if not verdictish and not comment:
        return clean if clean != body else None
    lines = clean.splitlines()
    index = max((i for i, line in enumerate(lines) if line.strip()), default=len(lines))
    # The HOLD hook reads the final line and accepts uppercase heads.
    hook_hold = index < len(lines) and _HOLD_HOOK_LINE.fullmatch(lines[index]) is not None
    if comment:
        _BODIES[0] += 1
    if comment and not verdictish and not hook_hold:
        if _LEGACY_RESPONSE[0]:
            return clean
        text = clean.rstrip("\r\n")
        opened = _open_fence(text)
        if opened is not None:
            # One left open is closed first, so the marker is outside it.
            text += "\n" + opened
        sep = "\n\n" if text else ""
        return _count_identity(text + sep + identity()
                               + ("\n" if clean[-1:] in ("\n", "\r") else ""))
    # A body that was only stamp text is empty now; the markers stand alone.
    markers = []
    if comment and not _LEGACY_RESPONSE[0]:
        markers.append(identity())
    if verdictish:
        markers.append(stamp())
    out = "\n".join([*lines[:index], *markers, *lines[index:]])
    if clean[-1:] in ("\n", "\r"):
        out += "\n"
    return _count_identity(out) if comment and not _LEGACY_RESPONSE[0] else out


def _field_body(flag: str, value: str) -> Optional[str]:
    """The comment body a ``body=`` field sends: a typed field (``-F``,
    ``--field``) reads ``@<file>`` from that file."""
    value = value[len("body="):]
    if flag in ("-F", "--field") and value.startswith("@") and value != "@-":
        with open(value[1:], encoding="utf-8", errors=BODY_ERRORS) as handle:
            return handle.read()
    return value


def _rewrite_field(args: list[str], comment: bool = False) -> bool:
    """Every `body=` field stamped or stripped in place."""
    changed = False
    for i, arg in enumerate(args[:-1]):
        if arg in ("-f", "-F", "--field", "--raw-field") and args[i + 1].startswith("body="):
            body = _field_body(arg, args[i + 1])
            new = stamped(body, comment=comment) if body is not None else None
            if new is not None:
                args[i:i + 2] = ["--raw-field", "body=" + new]
                changed = True
    for i, arg in enumerate(args):
        for flag in ("--field=", "--raw-field="):
            if arg.startswith(flag + "body="):
                body = _field_body(flag[:-1], arg[len(flag):])
                new = stamped(body, comment=comment) if body is not None else None
                if new is not None:
                    args[i] = "--raw-field=body=" + new
                    changed = True
    return changed


def _rewrite_input(args: list[str], comment: bool = False, issue_endpoint: bool = False,
                   review_endpoint: bool = False) -> bool:
    for i, arg in enumerate(args):
        if arg == "--input" and i + 1 < len(args):
            path, span = args[i + 1], 2
        elif arg.startswith("--input="):
            path, span = arg[len("--input="):], 1
        else:
            continue
        if path == "-":
            raise ValueError("--input - is not stampable; ghapp spools stdin first")
        with open(path, encoding="utf-8", errors=BODY_ERRORS) as handle:
            payload = json.load(handle)
        if not isinstance(payload, dict):
            raise ValueError("--input must be a JSON object")
        if any(any(c in str(key) for c in "=[]") for key in payload) or "comments" in payload:
            raise ValueError("--input has a `comments` key or a key containing `=`, `[` or `]` "
                             "(gh reads those as field syntax)")
        fields = []
        if "body" in payload:
            if not isinstance(payload["body"], str):
                raise ValueError("--input body is not a string")
            new = stamped(payload["body"], comment=comment)
            if new is None:
                return False
            fields = ["--raw-field", "body=" + new]
        elif not (review_endpoint and payload.get("event") == "APPROVE"
                  and set(payload) <= {"event", "commit_id"}
                  and all(isinstance(value, str) for value in payload.values())):
            return False
        if not issue_endpoint:
            for key, value in payload.items():
                if key == "body":
                    continue
                if isinstance(value, bool):
                    fields += ["-F", f"{key}={'true' if value else 'false'}"]
                elif isinstance(value, int):
                    fields += ["-F", f"{key}={value}"]
                elif isinstance(value, str):
                    fields += ["--raw-field", f"{key}={value}"]
                else:
                    raise ValueError(f"--input key {key!r} is not a scalar; send it as a field")
        args[i:i + span] = fields
        return True
    return False


def _rewrite_command(out: list[str], text_flags: tuple[str, ...],
                     file_flags: tuple[str, ...], comment: bool = True) -> None:
    options = _canonical(out, 2, *_CMD_FLAGS[(out[0], out[1])])
    i = 2
    for flag, value in options:
        if out[i] == "--":
            break
        span = 1 if flag == "pos" or value is None else 2
        if flag in file_flags:
            if value == "-":
                i += 2
                continue
            with open(value, encoding="utf-8", errors=BODY_ERRORS) as handle:
                body = handle.read()
            new = stamped(body, comment=comment)
            if new is not None:
                out[i:i + span] = [text_flags[0], new]
        elif flag in text_flags:
            new = stamped(value, comment=comment)
            if new is not None:
                out[i + 1] = new
        i += span


_VALUE_LONG = {"--method", "--field", "--raw-field", "--header", "--input", "--jq",
               "--template", "--preview", "--hostname", "--cache"}
_VALUE_SHORT = {"-X", "-f", "-F", "-H", "-q", "-t", "-p"}
_BODY_FLAGS = {"-f", "-F", "--field", "--raw-field", "--input"}
_METHODS = {"GET", "POST", "PUT", "PATCH", "DELETE"}
# Each comment command's own flags: (flags that take a value, flags that
# do not). A boolean must never swallow the next argument, so the sets are
# per subcommand (`pr review -c` is a boolean, `pr close -c` takes a comment).
_CMD_FLAGS: dict[tuple[str, str], tuple[frozenset[str], frozenset[str]]] = {
    ("pr", "comment"): (frozenset({"-b", "--body", "-F", "--body-file", "-R", "--repo"}),
                        frozenset({"-e", "--edit-last", "--create-if-none", "--delete-last",
                                   "--yes", "-w", "--web", "-h", "--help"})),
    ("issue", "comment"): (frozenset({"-b", "--body", "-F", "--body-file", "-R", "--repo"}),
                           frozenset({"-e", "--edit-last", "--create-if-none", "--delete-last",
                                      "--yes", "-w", "--web", "-h", "--help"})),
    ("pr", "review"): (frozenset({"-b", "--body", "-F", "--body-file", "-R", "--repo"}),
                       frozenset({"-a", "--approve", "-c", "--comment", "-r", "--request-changes",
                                  "-h", "--help"})),
    ("pr", "close"): (frozenset({"-c", "--comment", "-R", "--repo"}),
                      frozenset({"-d", "--delete-branch", "-h", "--help"})),
    ("issue", "close"): (frozenset({"-c", "--comment", "-r", "--reason", "-R", "--repo",
                                    "--duplicate-of"}), frozenset({"-h", "--help"})),
    ("pr", "reopen"): (frozenset({"-c", "--comment", "-R", "--repo"}), frozenset({"-h", "--help"})),
    ("issue", "reopen"): (frozenset({"-c", "--comment", "-R", "--repo"}),
                          frozenset({"-h", "--help"})),
}
_API_BOOLEAN = frozenset({"-i", "--include", "--paginate", "--silent", "--slurp", "--verbose",
                          "-h", "--help"})
_API_BOOL_VALUES = frozenset({"1", "t", "T", "true", "TRUE", "True",
                             "0", "f", "F", "false", "FALSE", "False"})


def _canonical(args: list[str], start: int, value_flags: frozenset[str] | set[str],
               boolean_flags: frozenset[str] | set[str], *,
               api_boolean_values: bool = False) -> list[tuple[str, str | None]]:
    """Read canonical options and the API's unambiguous attached boolean values."""
    out: list[tuple[str, str | None]] = []
    i = start
    while i < len(args):
        arg = args[i]
        i += 1
        if arg == "--":
            out.extend(("pos", rest) for rest in args[i:])
            break
        option, separator, attached = arg.partition("=")
        if api_boolean_values and separator and option in boolean_flags:
            if option == "-h" or attached not in _API_BOOL_VALUES:
                raise ValueError(f"{option} has an invalid boolean value")
            out.append((option, None))
            continue
        if arg.startswith("--"):
            if "=" in arg:
                raise ValueError(f"{arg.split('=', 1)[0]}=...: write the flag and its value as two "
                                 "arguments")
            flag = arg
        elif arg.startswith("-") and len(arg) > 1 and not arg[1].isdigit():
            if len(arg) > 2:
                raise ValueError(f"{arg[:3]!r}: write each short flag alone, with its value as "
                                 "the next argument")
            flag = arg
        else:
            out.append(("pos", arg))
            continue
        if flag in value_flags:
            if i >= len(args):
                raise ValueError(f"{flag} needs a value")
            out.append((flag, args[i]))
            i += 1
        elif flag in boolean_flags:
            out.append((flag, None))
        else:
            raise ValueError(f"unknown option {flag} for this command")
    return out


class ApiCall:
    """An `api` request as gh reads it: its endpoint, method, fields and inputs."""

    def __init__(self, args: list[str]) -> None:
        self.endpoint = ""
        self.method = ""
        self.body_flags = 0
        self.inputs: list[str] = []
        self.texts: list[str] = []  # field values, for GraphQL
        self.fields: list[tuple[str, str]] = []  # (flag, `key=value`) in order
        self.files: list[str] = []  # files named by `=@path` or `--input`
        for flag, value in _canonical(args, 1, _VALUE_LONG | _VALUE_SHORT, _API_BOOLEAN,
                                      api_boolean_values=True):
            if flag == "pos":
                if self.endpoint:
                    raise ValueError("ambiguous API endpoint")
                self.endpoint = value or ""
                continue
            value = value or ""
            if flag in ("-X", "--method"):
                self.method = value.upper()
                if self.method not in _METHODS:
                    raise ValueError(f"method {value!r} is not one of {sorted(_METHODS)}")
            if flag in _BODY_FLAGS:
                self.body_flags += 1
            if flag == "--input":
                self.inputs.append(value)
                self.files.append(value)
            elif flag in ("-f", "-F", "--field", "--raw-field"):
                self.texts.append(value)
                self.fields.append((flag, value))
                if flag in ("-F", "--field") and "=@" in value:
                    self.files.append(value.split("=@", 1)[1])

    @property
    def write(self) -> bool:
        """Anything but a GET, or a request that sends a body without a method."""
        if self.method:
            return self.method != "GET"
        return self.body_flags > 0


_REPO = r"repos/[^/]+/[^/]+/"
# Writes that reach no comment text, enumerated from what the fleet sends.
# A write to a path in neither this list nor the stamped list is refused.
_NON_COMMENT_WRITES = tuple(re.compile(pattern) for pattern in (
    r"^repos/[^/]+/[^/]+$",
    _REPO + r"(?:labels|milestones)(?:/[^/]+)?$",
    _REPO + r"issues(?:/[0-9]+(?:/(?:labels|assignees|lock|reactions)(?:/[^/]+)?)?)?$",
    _REPO + r"pulls(?:/[0-9]+(?:/(?:merge|requested_reviewers|update-branch))?)?$",
    _REPO + r"statuses/[^/]+$",
    _REPO + r"check-(?:runs|suites)(?:/[0-9]+(?:/rerequest)?)?$",
    _REPO + r"git/(?:refs|trees|commits|blobs|tags)(?:/.+)?$",
    _REPO + r"contents/.+$",
    _REPO + r"actions/.+$",
    _REPO + r"(?:dispatches|merges|merge-upstream|forks|topics|pages|autolinks|keys)$",
    _REPO + r"(?:releases|hooks|rulesets|environments|collaborators|deployments)(?:/.+)?$",
    _REPO + r"branches/[^/]+(?:/.+)?$",
    _REPO + r"(?:code-scanning|dependabot|secret-scanning|properties)/.+$",
    r"^(?:orgs|enterprises)/[^/]+/.+$",
    r"^user(?:/.+)?$",
    r"^app(?:/.+)?$",
    r"^installation(?:/.+)?$",
    r"^applications/[^/]+/.+$",
))
# Words that make a path a comment surface no stamp reaches.
_COMMENT_SURFACE = re.compile(r"comments|reviews|dismissals|discussions|replies|events",
                              re.IGNORECASE)
_QUEUE_MUTATIONS = {"enablePullRequestAutoMerge", "disablePullRequestAutoMerge",
                    "enqueuePullRequest", "dequeuePullRequest", "mergePullRequest"}
_MUTATION_WORD = re.compile(r"\bmutation\b")
_NAME = re.compile(r"[_A-Za-z][_0-9A-Za-z]*")
_ADD_COMMENT_BODY = re.compile(r"^\(\s*input\s*:\s*\{[^{}]*\bbody\s*:\s*\$body\b[^{}]*\}\s*\)$")


def api_endpoint(endpoint: str, write: bool = False) -> str:
    """Normalize a route for policy checks."""
    if write and "?" in endpoint.split("#", 1)[0]:
        raise ValueError("a write endpoint may not carry a query string; send fields")
    path = api_path(endpoint)
    label = re.match(r"^(repos/[^/]+/[^/]+/issues/[0-9]+/labels/)([^/]+)$", path)
    if label and "%" in label.group(2):
        name = unquote(label.group(2))
        # GitHub routes `PARKED%2FmacOS` as one label name, so a slash the
        # caller encoded is one segment; the name may still not be a dot
        # segment or hold control characters, a backslash or a second encoding.
        if any(ord(c) < 32 for c in name) or "\\" in name or "%" in name \
                or any(part in (".", "..") for part in name.split("/")):
            raise ValueError("an encoded label name may not hide a route")
        path = label.group(1) + "x"
    if "%" in path or "//" in path or any(part in (".", "..") for part in path.split("/")):
        raise ValueError(f"endpoint {endpoint!r} hides its route")
    return path


def _gql_clean(text: str) -> str:
    """``text`` without strings, `#` comments and commas (all ignored by
    GraphQL outside a string), so only its structure is left to read."""
    out: list[str] = []
    i, n = 0, len(text)
    while i < n:
        c = text[i]
        if text.startswith('"""', i):
            # A block string ends at the first `"""` that is not `\"""`.
            j = i + 3
            while j < n and not (text.startswith('"""', j) and text[j - 1] != "\\"):
                j += 1
            i = n if j >= n else j + 3
            out.append('""')
        elif c == '"':
            i += 1
            while i < n and text[i] != '"':
                i += 2 if text[i] == "\\" else 1
            i += 1
            out.append('""')
        elif c == "#":
            while i < n and text[i] not in "\r\n":
                i += 1
        else:
            out.append(" " if c == "," else c)
            i += 1
    return "".join(out)


def _gql_mutation_roots(clean: str) -> list[tuple[str, str]] | None:
    """Every root field of every mutation in a cleaned document, as
    (name, argument text); ``None`` when a mutation uses a fragment or
    spread, which hides its fields."""
    roots: list[tuple[str, str]] = []
    i, n = 0, len(clean)
    depth = paren = 0
    fresh = True  # the next name at depth 0 is an operation type
    header = 0  # where the current operation's header (its variables) begins
    in_mutation = False
    while i < n:
        c = clean[i]
        if c in "{}" and paren > 0:
            # An object literal inside variable definitions or arguments.
            i += 1
        elif c == "{":
            if depth == 0 and in_mutation and ("=" in clean[header:i] or "{" in clean[header:i]):
                return None  # a variable default or object literal in the header
            depth += 1
            i += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                in_mutation = False
                fresh = True
            i += 1
        elif c == "(":
            paren += 1
            i += 1
        elif c == ")":
            paren -= 1
            i += 1
        elif clean.startswith("...", i):
            if in_mutation:
                return None
            i += 3
        elif c == "@":
            match = _NAME.match(clean, i + 1)
            i = match.end() if match else i + 1
        else:
            match = _NAME.match(clean, i)
            if not match:
                i += 1
                continue
            name, end = match.group(), match.end()
            if depth == 0 and paren == 0:
                if fresh:
                    in_mutation = name == "mutation"
                    header = end
                    fresh = False
            elif in_mutation and depth == 1 and paren == 0 and not clean[end:].lstrip().startswith(":"):
                arguments = ""
                rest = clean[end:].lstrip()
                if rest.startswith("("):
                    start = end + (len(clean[end:]) - len(rest))
                    level, k = 0, start
                    while k < n:
                        level += clean[k] == "("
                        level -= clean[k] == ")"
                        k += 1
                        if level == 0:
                            break
                    arguments = clean[start:k]
                roots.append((name, arguments))
            i = end
    return roots


def _gql_balanced(clean: str) -> bool:
    depth = {"{": 0, "(": 0, "[": 0}
    pairs = {"}": "{", ")": "(", "]": "["}
    for c in clean:
        if c in depth:
            depth[c] += 1
        elif c in pairs:
            depth[pairs[c]] -= 1
            if depth[pairs[c]] < 0:
                return False
    return not any(depth.values())


def _gql_documents(call: ApiCall) -> list[str]:
    """The GraphQL documents a request sends: its `query` field (a typed
    `-F query=@file` reads that file; a raw `-f` value is the text itself), or
    the `query` of its `--input` JSON, which holds nothing else. A file that
    is not a regular file (a pipe, a device) cannot be read twice and is
    refused."""
    documents: list[str] = []
    for flag, text in call.fields:
        key, _, value = text.partition("=")
        if key != "query":
            continue
        if value.startswith("@") and flag in ("-F", "--field"):
            path = value[1:]
            if not os.path.isfile(path):
                raise ValueError(f"query file {path!r} is not a regular file")
            with open(path, encoding="utf-8", errors=BODY_ERRORS) as handle:
                value = handle.read()
        documents.append(value)
    for path in call.inputs:
        if not os.path.isfile(path):
            raise ValueError(f"--input {path!r} is not a regular file")
        with open(path, encoding="utf-8", errors=BODY_ERRORS) as handle:
            payload = json.load(handle)
        if not isinstance(payload, dict):
            raise ValueError("a GraphQL --input must be a JSON object")
        if set(payload) - {"query"}:
            raise ValueError("a GraphQL --input may hold only `query`; send variables as fields")
        if not isinstance(payload.get("query"), str):
            raise ValueError("a GraphQL --input must hold a string `query`")
        documents.append(payload["query"])
    if len(documents) > 1:
        raise ValueError("more than one GraphQL query in one request")
    return documents


def _pin_graphql_document(args: list[str], document: str) -> None:
    """Send exactly the document that was judged. A raw `query` field is the
    text itself and stays; a typed `query` field (`-F`, which reads a file
    and expands placeholders) and an `--input` (a caller-owned file native gh
    would read again, after the check) become a raw field holding the judged
    text, in the same place."""
    i = 0
    while i < len(args):
        arg = args[i]
        if arg in ("-F", "--field") and i + 1 < len(args) \
                and args[i + 1].partition("=")[0] == "query":
            args[i:i + 2] = ["--raw-field", "query=" + document]
        elif arg == "--input" and i + 1 < len(args):
            args[i:i + 2] = ["--raw-field", "query=" + document]
        i += 2 if arg.startswith("-") and arg in _VALUE_LONG | _VALUE_SHORT else 1


def _check_graphql(call: ApiCall, args: list[str], marker: str | None = None) -> None:
    """Judge a GraphQL request by its operation type. A query passes, whatever
    words its arguments hold. A mutation passes when every root field is one
    the fleet sends: the queue mutations, `removeLabelsFromLabelable`,
    `updatePullRequest` with no `body` in its input, and `addComment` whose
    body is the `$body` variable (stamped here)."""
    documents = _gql_documents(call)
    for document in documents:
        clean = _gql_clean(document)
        # A block string is lexed above (`\"""` does not end one), but the
        # word `mutation` is also looked for in the raw document, so a
        # document the cleaner mis-lexes in any way is still caught.
        if '"""' in document and (_MUTATION_WORD.search(clean) or _MUTATION_WORD.search(document)):
            raise ValueError("a GraphQL mutation may not use block strings")
        if _MUTATION_WORD.search(clean):
            if not _gql_balanced(clean):
                raise ValueError("a GraphQL mutation with unbalanced braces cannot be read")
            if call.inputs:
                raise ValueError("a GraphQL mutation may not be sent with --input; use -f fields")
        roots = _gql_mutation_roots(clean)
        if roots is None:
            raise ValueError("a GraphQL mutation with a fragment or spread cannot be read")
        for name, arguments in roots:
            if name in _QUEUE_MUTATIONS or name == "removeLabelsFromLabelable":
                continue
            if name == "updatePullRequest":
                if not re.match(r"^\(\s*input\s*:\s*\{", arguments) \
                        or re.search(r"\bbody\b", arguments):
                    raise ValueError("updatePullRequest passes only with a literal input "
                                     "that has no `body`")
                continue
            if name == "addComment":
                if not _ADD_COMMENT_BODY.match(arguments) or len(roots) != 1 \
                        or len(re.findall(r"\bbody\s*:", arguments)) != 1:
                    raise ValueError("addComment passes only as the one root field, with "
                                     "`body:$body` in a literal input")
                if marker is None:
                    if not _rewrite_field(args, comment=True):
                        raise ValueError("addComment needs its `body` sent as a field")
                else:
                    bodies = [text for _, text in call.fields
                              if text.partition("=")[0].split("[", 1)[0] == "body"]
                    if marker != identity() or len(bodies) != 1 or not bodies[0].startswith("body=") \
                            or bodies[0][5:].splitlines().count(marker) != 1:
                        raise ValueError("addComment's body must carry the comment identity marker")
                    return
                continue
            raise ValueError(f"GraphQL mutation {name} is not on the stamper's allowlist")
        _pin_graphql_document(args, document)
    if marker is not None and marker != NO_BODY:
        raise ValueError("the request does not send an addComment body")


# Options that shape no request body: an output filter, a header, a cache
# lifetime, a host, a preview name. The wrapper admits them attached.
_ATTACHED_READ_FLAGS = ("--jq", "--template", "--header", "--cache", "--hostname", "--preview")


def _normalize_api_options(args: list[str], rest_read: bool = False) -> list[str]:
    """Split attached options into a flag and a value. REST reads also
    accept attached request options. Leave each option's value untouched."""
    out: list[str] = []
    take_value = False
    for arg in args:
        if take_value:
            out.append(arg)
            take_value = False
            continue
        flag, equals, value = arg.partition("=")
        if rest_read and arg.startswith("-") and not arg.startswith("--") and len(arg) > 2:
            if arg[:2] in _VALUE_SHORT:
                flag, equals, value = arg[:2], "=", arg[2:].removeprefix("=")
        if equals and (flag in _ATTACHED_READ_FLAGS or
                       (rest_read and flag in _VALUE_LONG | _VALUE_SHORT)):
            out.extend([flag, value])
            continue
        out.append(arg)
        take_value = arg in _VALUE_LONG or arg in _VALUE_SHORT
    return out


def _rewrite_api(out: list[str]) -> list[str]:
    candidate = _normalize_api_options(out, rest_read=True)
    try:
        read = ApiCall(candidate)
    except ValueError:
        read = None
    if read is not None and not read.write and len(read.inputs) <= 1 \
            and api_path(read.endpoint) != "graphql":
        return candidate
    out[:] = _normalize_api_options(out)
    call = ApiCall(out)
    if len(call.inputs) > 1:
        raise ValueError("more than one --input")
    if api_path(call.endpoint) == "graphql":
        _check_graphql(call, out)
        return out
    if not call.write:
        return out
    path = api_endpoint(call.endpoint, write=True)
    if _COMMENT_ENDPOINT.match(path):
        if call.method == "DELETE" and not call.body_flags:
            return out
        if call.inputs and call.body_flags > len(call.inputs):
            # With `--input`, gh sends fields as query parameters; rewritten
            # into the JSON body they would become review fields (`event`).
            raise ValueError("a comment or review write may not mix --input with fields; "
                             "send everything in the JSON body or everything as fields")
        for text in call.texts:
            if re.match(r"^comments\[", text):
                raise ValueError("a review's `comments[]` bodies cannot be stamped; "
                                 "post them as comments")
            if any(c in text.partition("=")[0] for c in "[]"):
                raise ValueError("a comment or review field key may not use `[` or `]` "
                                 "(gh reads those as structured fields)")
        _rewrite_field(out, comment=True)
        _rewrite_input(out, comment=True, issue_endpoint=bool(_ISSUE_COMMENT_ENDPOINT.match(path)),
                       review_endpoint=bool(re.fullmatch(_REPO + r"pulls/[0-9]+/reviews", path)))
        return out
    if (not path.startswith("repos/") and _COMMENT_SURFACE.search(path)) \
            or not any(rule.match(path) for rule in _NON_COMMENT_WRITES):
        raise ValueError(f"an `api` write to {path!r} is not on the stamper's allowlist "
                         "(scripts/ghapp_verdict_session_stamp.py _NON_COMMENT_WRITES); add the "
                         "endpoint there if it posts no comment text")
    return out


def rewrite(args: list[str]) -> list[str]:
    """``args`` with every comment body stamped (a verdict) or stripped of
    stamps; unchanged otherwise. A write it cannot vouch for is an error."""
    out = list(args)
    if len(out) >= 2 and (out[0], out[1]) in COMMENT_COMMANDS:
        _rewrite_command(out, *COMMENT_COMMANDS[(out[0], out[1])], comment=True)
        return out
    if out and out[0] == "api":
        return _rewrite_api(out)
    return out


def _give_up(_signum: int, _frame: object) -> None:
    os._exit(0)


def main(args: list[str]) -> int:
    # The deadline covers this call only. It is cancelled, and the previous
    # handler put back, however the call ends: an alarm left pending would
    # end whatever process imported this module, with status 0, seconds later.
    alarm = hasattr(signal, "SIGALRM")
    previous = signal.signal(signal.SIGALRM, _give_up) if alarm else None
    if alarm:
        signal.alarm(deadline_seconds())
    try:
        _BODIES[0] = 0
        _CARRIED[0] = 0
        protocol = os.environ.get("SHIPYARD_STAMP_PROTOCOL")
        _LEGACY_RESPONSE[0] = protocol is None
        try:
            if protocol not in (None, "3"):
                raise ValueError("unsupported stamp protocol")
            result = rewrite(args)
        except Exception as error:  # noqa: BLE001 - a request it cannot vouch for is refused
            # A refusal is an answer: ghapp enforces it for every request.
            # Silence (a timeout or crash) is not, and ghapp treats it as
            # "stamper unavailable".
            print(f"shipyard identity stamp refused: {error}", file=sys.stderr)
            sys.stdout.buffer.write(
                b"".join(item.encode("utf-8", BODY_ERRORS) + b"\0"
                         for item in [REFUSE, str(error)[:400], END]))
            return 2
        if args[:1] == ["--verify-graphql-comment"]:
            try:
                marker, *outgoing = args[1:]
                call = ApiCall(outgoing)
                if call.files or api_path(call.endpoint) != "graphql":
                    return 2
                _check_graphql(call, outgoing, marker)
            except ValueError:
                return 2
            print("SHIPYARD-STAMP-VERIFIED")
            return 0
        if any("\0" in item for item in result):
            # NUL delimits the answer's frames; a rewritten argument that
            # holds one (decoded JSON, a body file) would read as extra
            # arguments after the request was judged.
            message = "a request argument holds a NUL byte"
            print(f"shipyard identity stamp refused: {message}", file=sys.stderr)
            sys.stdout.buffer.write(
                b"".join(item.encode("utf-8", BODY_ERRORS) + b"\0"
                         for item in [REFUSE, message, END]))
            return 2
        try:
            own = stamp()
            identity_line = "" if _LEGACY_RESPONSE[0] else identity()
        except ValueError:
            # No marker was written (a stamp would have refused above), so
            # there is no own stamp to name.
            own, identity_line = "", ""
        # The marker counts only on a comment text this run handled, exactly
        # once in each; the same text in any other argument vouches for nothing.
        carried = identity_line if identity_line and _BODIES[0] and _CARRIED[0] == _BODIES[0] \
            else ""
        if _BODIES[0] and not carried and not _LEGACY_RESPONSE[0]:
            # A comment text was handled and the marker is not on it.
            message = "the comment identity marker could not be written"
            print(f"shipyard identity stamp refused: {message}", file=sys.stderr)
            sys.stdout.buffer.write(
                b"".join(item.encode("utf-8", BODY_ERRORS) + b"\0"
                         for item in [REFUSE, message, END]))
            return 2
        if not any(own in arg for arg in result):
            own = carried
        if not _LEGACY_RESPONSE[0]:
            frames = [SENTINEL, *result, OWN, own, IDENT, carried or NO_BODY, END]
        else:
            # An older wrapper can still read a stamper installed during an upgrade.
            frames = [LEGACY_SENTINEL, *result, OWN, own, END]
        sys.stdout.buffer.write(
            b"".join(item.encode("utf-8", BODY_ERRORS) + b"\0" for item in frames))
        return 0
    finally:
        _LEGACY_RESPONSE[0] = False
        if alarm:
            signal.alarm(0)
            signal.signal(signal.SIGALRM, previous)


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
