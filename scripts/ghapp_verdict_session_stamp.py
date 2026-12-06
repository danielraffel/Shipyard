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

Output: ``SHIPYARD-STAMP-V2``, the (possibly rewritten) argv,
``SHIPYARD-STAMP-OWN`` and the stamp line this run wrote (empty when none),
then ``SHIPYARD-STAMP-END``, every item NUL-terminated. ``ghapp`` uses the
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

import importlib.machinery
import importlib.util
import json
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
SENTINEL = "SHIPYARD-STAMP-V2"
# Precedes the stamp line this run wrote (empty when it wrote none): ghapp
# lets that one line through its stamp-text check and nothing else.
OWN = "SHIPYARD-STAMP-OWN"
END = "SHIPYARD-STAMP-END"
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


def stamp() -> str:
    session = next((os.environ[name].strip() for name in SESSION_ENVS
                    if os.environ.get(name, "").strip()), "unattributed")
    agent = os.environ.get(AGENT_ENV, "").strip()
    tail = f" agent: {_value('agent', agent)}" if agent else ""
    host = _value("host", socket.gethostname().split(".")[0])
    return f"<!-- session: {host}/{_value('session', session)}{tail} -->"


IDENTITY_STAMP = "<!-- shipyard-identity: agent={agent} session={session} host={host} provider={provider} -->"
_IDENTITY_STAMPED = re.compile(r"<!--\s*shipyard-identity\s*:.*?-->", re.DOTALL | re.IGNORECASE)


def identity() -> str:
    session = next((os.environ[name].strip() for name in SESSION_ENVS +
                    ("CODEX_THREAD_ID", "CODEX_SESSION_ID")
                    if os.environ.get(name, "").strip()), "unattributed")
    agent = os.environ.get(AGENT_ENV, "").strip() or "unknown"
    if os.environ.get("CLAUDE_CODE_SESSION_ID", "").strip():
        provider = "claude"
    elif any(os.environ.get(name, "").strip()
             for name in ("CODEX_THREAD_ID", "CODEX_SESSION_ID", "CODEX_COMPANION_SESSION_ID")):
        provider = "codex"
    else:
        provider = os.environ.get("SHIPYARD_PROVIDER", "unknown").strip() or "unknown"
    host = socket.gethostname().split(".")[0]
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


def stamped(body: str, comment: bool = False) -> str | None:
    """``body`` without any stamp it carried and, when it is a verdict or an
    adversarial ruling, with this session's stamp above its marker line;
    when it takes a claim (``attributed``), the same way,
    so its last line stays last for any reader; ``None`` when there is
    nothing to change (none of these, and no stamp)."""
    clean = strip_stamps(body)
    if marker_verdict(clean) is None and marker_ruling(clean) is None and not attributed(clean) and not comment:
        return clean if clean != body else None
    lines = clean.splitlines()
    # A body that was only stamp text is empty now; the markers stand alone.
    index = max((i for i, line in enumerate(lines) if line.strip()), default=len(lines))
    markers = []
    if comment:
        markers.append(identity())
    if marker_verdict(clean) is not None or marker_ruling(clean) is not None or attributed(clean):
        markers.append(stamp())
    out = "\n".join([*lines[:index], *markers, *lines[index:]])
    if clean[-1:] in ("\n", "\r"):
        out += "\n"
    return out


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
        for flag in ("--field=", "--raw-field=", "-f", "-F"):
            if arg.startswith(flag + "body="):
                body = _field_body(flag.rstrip("=") if flag.startswith("--") else flag, arg[len(flag):])
                new = stamped(body, comment=comment) if body is not None else None
                if new is not None:
                    args[i] = "--raw-field=body=" + new
                    if not flag.startswith("--"):
                        args[i:i + 1] = ["--raw-field", "body=" + new]
                    changed = True
    return changed


def _refuse_unparsed_shapes(args: list[str]) -> None:
    """Request shapes the stamper cannot stamp are refused, not posted."""
    for i, arg in enumerate(args):
        value = ""
        if arg in ("-f", "-F", "--field", "--raw-field") and i + 1 < len(args):
            value = args[i + 1]
        elif arg.startswith(("--field=", "--raw-field=")):
            value = arg.split("=", 1)[1]
        elif arg[:2] in ("-f", "-F") and len(arg) > 2 and not arg.startswith("--"):
            value = arg[2:]
        if re.match(r"^comments\[", value):
            raise ValueError("a review's `comments[]` bodies cannot be stamped; post them as comments")


def _rewrite_input(args: list[str], comment: bool = False) -> bool:
    for i, arg in enumerate(args):
        if arg == "--input" and i + 1 < len(args):
            path, span = args[i + 1], 2
        elif arg.startswith("--input="):
            path, span = arg[len("--input="):], 1
        else:
            continue
        if path == "-":
            return False
        with open(path, encoding="utf-8", errors=BODY_ERRORS) as handle:
            payload = json.load(handle)
        if not isinstance(payload, dict) or not isinstance(payload.get("body"), str):
            return False
        new = stamped(payload["body"], comment=comment)
        if new is None:
            return False
        # The same request as a field: nothing to write, so nothing to clean
        # up. An issue comment takes only `body`, so other keys are dropped.
        # A review or review comment needs its other keys (`event`, `path`,
        # `line`), so scalars become fields and anything nested is refused
        # rather than posted as a different request.
        if any("=" in str(key) for key in payload):
            raise ValueError("--input has a key containing `=`")
        fields = ["--raw-field", "body=" + new]
        if not any(_ISSUE_COMMENT_ENDPOINT.match(api_path(arg)) for arg in args):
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
    """Every comment text in a pull-request or issue command, stamped or
    stripped in place; a text file becomes the first text option."""
    i = 0
    while i < len(out):
        arg, value, span, is_file = out[i], None, 0, False
        for flag in (*text_flags, *file_flags):
            if arg == flag and i + 1 < len(out):
                value, span, is_file = out[i + 1], 2, flag in file_flags
            elif flag.startswith("--") and arg.startswith(flag + "="):
                value, span, is_file = arg[len(flag) + 1:], 1, flag in file_flags
            if span:
                break
        if not span:
            i += 1
            continue
        if is_file:
            if value == "-":
                i += span
                continue
            with open(value, encoding="utf-8", errors=BODY_ERRORS) as handle:
                body = handle.read()
            new = stamped(body, comment=comment)
            if new is not None:
                out[i:i + span] = [text_flags[0], new]
                span = 2
        else:
            new = stamped(value, comment=comment)
            if new is not None:
                out[i:i + span] = [out[i], new] if span == 2 else [f"{arg.split('=', 1)[0]}={new}"]
        i += span


_GRAPHQL_COMMENT = re.compile(
    r"(?:add|update|delete|submit|resolve|unresolve|minimize|unminimize)"
    r"(?:Pull ?Request)?(?:Review|Comment|Thread|Reply)|addDiscussion|updateDiscussion|"
    r"createCommitComment|updateCommitComment", re.IGNORECASE)


def _refuse_graphql_comment(args: list[str]) -> None:
    """A GraphQL comment mutation carries no stamp, so it is refused."""
    texts = list(args)
    for i, arg in enumerate(args):
        path = ""
        if arg == "--input" and i + 1 < len(args):
            path = args[i + 1]
        elif arg.startswith("--input="):
            path = arg[len("--input="):]
        elif "=@" in arg:
            path = arg.split("=@", 1)[1]
        elif i and args[i - 1] in ("-F", "--field") and arg.startswith("@"):
            path = arg[1:]
        if path and path != "-" and os.path.isfile(path):
            with open(path, encoding="utf-8", errors=BODY_ERRORS) as handle:
                texts.append(handle.read())
    if any("mutation" in text.lower() and _GRAPHQL_COMMENT.search(text) for text in texts):
        raise ValueError("a GraphQL comment mutation cannot carry an identity stamp; "
                         "use `gh pr comment` or the REST comment endpoint")


def rewrite(args: list[str]) -> list[str]:
    """``args`` with every comment body stamped (a verdict) or stripped of
    stamps; unchanged otherwise."""
    out = list(args)
    if len(out) >= 2 and (out[0], out[1]) in COMMENT_COMMANDS:
        _rewrite_command(out, *COMMENT_COMMANDS[(out[0], out[1])], comment=True)
        return out
    if out and out[0] == "api":
        if "graphql" in (api_path(arg) for arg in out[1:] if not arg.startswith("-")):
            _refuse_graphql_comment(out)
        if not any(_COMMENT_ENDPOINT.match(api_path(arg))
                   for arg in out[1:] if not arg.startswith("-")):
            return out
        # Both: gh sends `--input` as the request body and the fields as the
        # query, so a clean field must not hide a stamped input.
        _refuse_unparsed_shapes(out)
        _rewrite_field(out, comment=True)
        _rewrite_input(out, comment=True)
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
        try:
            result = rewrite(args)
        except Exception as error:  # noqa: BLE001 - ghapp fails closed on writes
            print(f"shipyard identity stamp failed: {error}", file=sys.stderr)
            return 2
        try:
            own = stamp()
            identity_line = identity()
        except ValueError as error:
            print(f"shipyard identity stamp failed: {error}", file=sys.stderr)
            return 2
        if not any(identity_line in arg for arg in result):
            identity_line = ""
        if identity_line and not any(stamp() in arg for arg in result):
            own = identity_line
        sys.stdout.buffer.write(
            b"".join(item.encode("utf-8", BODY_ERRORS) + b"\0"
                     for item in [SENTINEL, *result, OWN, own, END]))
        return 0
    finally:
        if alarm:
            signal.alarm(0)
            signal.signal(signal.SIGALRM, previous)


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
