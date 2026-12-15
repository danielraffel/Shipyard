#!/usr/bin/env python3
"""Post ``review-verdict`` from a host, as a dedicated GitHub App, with no Actions.

The decision is ``review_verdict_status.judge``, the one the workflow posts.
Each pass reads the open pull requests of every configured repository, judges
a head again when its pull request changed, a HOLD for it shows up in the
event feed, or ``rejudge_seconds`` passed, and posts only where the verdict
differs from the App's own newest status or check run. It never re-runs a
workflow and never holds ``actions: write``.

It refuses to run unless the key is a 0600 file in a 0700 directory owned by
this user, the App is neither GitHub Actions nor the App that opens pull
requests, ``GET /app`` names the configured App with no write beyond statuses
and checks, and every file it runs or trusts is owned by root or this user
and writable by no one else.

Usage: ``review_verdict_poster.py --config <path> [--dry-run | --check]``.
One pass: exit 0 when every head was judged and posted, 1 when a read or
post failed (the next pass retries), 2 when the setup is refused. See
docs/review-verdict-status.md, "The host poster".
"""

from __future__ import annotations

import argparse
import contextlib
import importlib.machinery
import importlib.util
import json
import os
import pathlib
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from types import ModuleType
from typing import Any, Iterator

SCRIPTS = pathlib.Path(__file__).resolve().parent
STATUS_SCRIPT = SCRIPTS / "review_verdict_status.py"
MINTER_SCRIPT = SCRIPTS / "shipyard-github-app-token"
TABLE = "review_verdict_poster"
CHECK_NAME = "review-verdict"
# Apps that must never be the verdict App: their tokens are held by every
# workflow, or by every agent that opens pull requests.
REFUSED_APP_IDS = {15368: "GitHub Actions", 3878000: "shipyard-local, the App that opens pull requests"}
PUBLISH_MODES = frozenset({"check_run", "status", "both"})
# The only permissions the verdict App may hold. Reads are needed because the
# rule reads the pull request, its comments, reviews, timeline, check runs
# and the base's config; writes only for what it posts.
ALLOWED_PERMISSIONS = {
    "metadata": {"read"}, "contents": {"read"}, "pull_requests": {"read"},
    "issues": {"read"}, "actions": {"read"}, "checks": {"read", "write"},
    "statuses": {"read", "write"},
}
READ_PERMISSIONS = ("contents", "pull_requests", "issues", "actions", "checks", "statuses")
BOT_LOGIN = re.compile(r"[a-z0-9][a-z0-9-]{0,33}\[bot\]")
REPO = re.compile(r"[A-Za-z0-9][A-Za-z0-9-]{0,38}/[A-Za-z0-9_.-]{1,100}")
# A HOLD candidate from the event feed is kept this long: past it, the
# head's status history (``held_in_history``) is the record.
HOLD_EVENT_DAYS = 30
HOLD_EVENT_CAP = 500


class PosterError(Exception):
    """The setup is refused: nothing is posted."""


@dataclass(frozen=True)
class Config:
    app_id: int
    bot_login: str
    private_key: pathlib.Path
    repos: tuple[str, ...]
    publish: str
    state_dir: pathlib.Path
    gh: pathlib.Path
    rejudge_seconds: int
    api_url: str


def load_module(name: str, path: pathlib.Path) -> ModuleType:
    loader = importlib.machinery.SourceFileLoader(name, str(path))
    spec = importlib.util.spec_from_loader(name, loader)
    assert spec is not None
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


def absolute(table: dict[str, Any], key: str) -> pathlib.Path:
    value = table.get(key)
    if not isinstance(value, str) or not value.startswith("/"):
        raise PosterError(f"[{TABLE}] {key} must be an absolute path")
    return pathlib.Path(value)


def load_config(path: pathlib.Path) -> Config:
    """``[review_verdict_poster]`` from ``path``; refuses anything unexpected."""
    import tomllib  # 3.11+, as the rule itself needs
    try:
        table = tomllib.loads(path.read_text(encoding="utf-8")).get(TABLE)
    except (OSError, tomllib.TOMLDecodeError) as error:
        raise PosterError(f"{path} is unreadable: {error}") from error
    if not isinstance(table, dict):
        raise PosterError(f"{path} has no [{TABLE}] table")
    known = {"app_id", "bot_login", "private_key", "repos", "publish", "state_dir", "gh",
             "rejudge_seconds", "api_url"}
    if set(table) - known:
        raise PosterError(f"[{TABLE}] has unknown keys: {', '.join(sorted(set(table) - known))}")
    app_id = table.get("app_id")
    if not isinstance(app_id, int) or isinstance(app_id, bool) or app_id <= 0:
        raise PosterError(f"[{TABLE}] app_id must be the verdict App's positive id")
    if app_id in REFUSED_APP_IDS:
        raise PosterError(f"[{TABLE}] app_id {app_id} is {REFUSED_APP_IDS[app_id]}; "
                          "it must be the dedicated verdict App")
    bot_login = table.get("bot_login")
    if not isinstance(bot_login, str) or not BOT_LOGIN.fullmatch(bot_login):
        raise PosterError(f"[{TABLE}] bot_login must be the App's '<slug>[bot]'")
    repos = table.get("repos")
    if (not isinstance(repos, list) or not repos
            or not all(isinstance(r, str) and REPO.fullmatch(r) for r in repos)
            or len(set(repos)) != len(repos)):
        raise PosterError(f"[{TABLE}] repos must list distinct OWNER/REPO slugs")
    publish = table.get("publish", "check_run")
    if publish not in PUBLISH_MODES:
        raise PosterError(f"[{TABLE}] publish must be one of {sorted(PUBLISH_MODES)}")
    rejudge = table.get("rejudge_seconds", 900)
    if not isinstance(rejudge, int) or isinstance(rejudge, bool) or not 60 <= rejudge <= 86400:
        raise PosterError(f"[{TABLE}] rejudge_seconds must be 60..86400")
    api_url = table.get("api_url", "https://api.github.com")
    if not isinstance(api_url, str) or not api_url.startswith("https://"):
        raise PosterError(f"[{TABLE}] api_url must be https")
    return Config(app_id, bot_login, absolute(table, "private_key"), tuple(repos), publish,
                  absolute(table, "state_dir"), absolute(table, "gh"), rejudge,
                  api_url.rstrip("/"))


def check_trusted(path: pathlib.Path, uid: int | None = None) -> None:
    """Refuse ``path`` unless it and every directory above it are owned by
    root or this user and writable by no one else.

    Anyone who can write a file this process executes, or a directory above
    it, can run code as this user and read the key."""
    uid = os.geteuid() if uid is None else uid
    resolved = path.resolve(strict=True)
    for part in (resolved, *resolved.parents):
        info = part.lstat()
        if info.st_uid not in (0, uid):
            raise PosterError(f"{part} is owned by uid {info.st_uid}, not root or this user; "
                              f"another user could change {path}")
        if stat.S_IMODE(info.st_mode) & 0o022:
            raise PosterError(f"{part} is writable by group or others; "
                              f"another user could change {path}")


def check_tree(root: pathlib.Path, uid: int | None = None) -> None:
    """``check_trusted`` for ``root`` and every entry below it: the rule
    loads sibling files by path, so a hand list would miss the next one."""
    uid = os.geteuid() if uid is None else uid
    check_trusted(root, uid)
    for entry in root.rglob("*"):
        if entry.is_symlink():
            check_trusted(entry, uid)
            continue
        info = entry.lstat()
        if info.st_uid not in (0, uid) or stat.S_IMODE(info.st_mode) & 0o022:
            raise PosterError(f"{entry} is writable by, or owned by, another user; "
                              f"another user could change the code in {root}")


def check_key(minter: ModuleType, key: pathlib.Path) -> None:
    """The token helper's own key check: a 0600 regular file owned by this
    user, in a directory owned by this user with no group or other access."""
    try:
        minter.validate_private_key(key)
    except minter.HelperError as error:
        raise PosterError(f"the verdict App key is refused: {error}") from error


def check_app(app: Any, config: Config) -> dict[str, str]:
    """``GET /app`` with the key's JWT: it must be the configured App, and
    hold no write permission beyond what it posts. Its permissions."""
    if not isinstance(app, dict) or app.get("id") != config.app_id:
        got = app.get("id") if isinstance(app, dict) else None
        raise PosterError(f"the key belongs to App {got}, not the configured {config.app_id}")
    if f"{app.get('slug')}[bot]" != config.bot_login:
        raise PosterError(f"the App's bot is {app.get('slug')}[bot], not {config.bot_login}")
    permissions = app.get("permissions")
    if not isinstance(permissions, dict):
        raise PosterError("the App's permissions are unreadable")
    extra = sorted(f"{name}: {level}" for name, level in permissions.items()
                   if level not in ALLOWED_PERMISSIONS.get(name, set()))
    if extra:
        raise PosterError(f"the verdict App holds more than it needs ({', '.join(extra)}); "
                          "remove those permissions")
    needed = {"check_run": ["checks"], "status": ["statuses"],
              "both": ["checks", "statuses"]}[config.publish]
    missing = [name for name in needed if permissions.get(name) != "write"]
    if missing:
        raise PosterError(f"publish = {config.publish!r} needs {', '.join(missing)}: write")
    return permissions


def which(name: str) -> pathlib.Path:
    found = shutil.which(name)
    if not found:
        raise PosterError(f"{name} is not on PATH")
    return pathlib.Path(found)


def check_setup(config: Config, config_path: pathlib.Path, minter: ModuleType) -> None:
    check_tree(SCRIPTS)
    for path in (pathlib.Path(sys.executable), pathlib.Path(os.__file__), config.gh,
                 which("git"), minter.resolve_openssl(), config_path):
        check_trusted(path)
    check_key(minter, config.private_key)


def mint(minter: ModuleType, config: Config, jwt: str, repo: str,
         permissions: dict[str, str]) -> str:
    """A token for ``repo`` alone, narrowed to ``permissions`` (checked by
    the helper: GitHub's answer may grant nothing more)."""
    installation = minter.lookup_repo_installation(config.api_url, jwt, repo)
    scope = minter.token_scope(repo, True, [f"{k}={v}" for k, v in sorted(permissions.items())])
    token = minter.create_installation_token(config.api_url, jwt, installation, scope).get("token")
    if not isinstance(token, str) or not token.strip():
        raise PosterError(f"no token was minted for {repo}")
    return token


@contextlib.contextmanager
def locked_state(state_dir: pathlib.Path) -> Iterator[dict[str, Any]]:
    """The poster's private state, under an exclusive lock, saved on exit."""
    import fcntl
    state_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    info = state_dir.lstat()
    if (not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid()
            or stat.S_IMODE(info.st_mode) & 0o077):
        raise PosterError(f"{state_dir} must be a 0700 directory owned by this user")
    with open(state_dir / "lock", "a+", encoding="utf-8") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        path = state_dir / "state.json"
        try:
            state = json.loads(path.read_text(encoding="utf-8"))
        except FileNotFoundError:
            state = {}
        if not isinstance(state, dict):
            raise PosterError(f"{path} is not a JSON object")
        yield state
        fd, temp = tempfile.mkstemp(dir=state_dir, prefix=".state-")
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            json.dump(state, handle, indent=1, sort_keys=True)
        os.replace(temp, path)


def gh_post(config: Config, token: str, arguments: list[str]) -> None:
    """One write as the verdict App; the token is never printed."""
    completed = subprocess.run([str(config.gh), *arguments], check=False, capture_output=True,
                               text=True, timeout=60, env=dict(os.environ, GH_TOKEN=token))
    if completed.returncode != 0:
        tail = completed.stderr.replace(token, "***").strip()[-200:]
        raise RuntimeError(f"gh exit {completed.returncode}: {tail}")


def own_status(guard: ModuleType, repo: str, head: str, bot_login: str) -> tuple[str, str] | None:
    """The App's newest ``review-verdict`` status on ``head`` (state,
    description). A status of that name from anyone else is not ours: a
    forged ``success`` never stands in for the App's own post."""
    for page in guard.run_real_gh(["api", "--paginate", "--slurp",
                                   f"repos/{repo}/commits/{head}/statuses?per_page=100"]):
        if not isinstance(page, list):
            raise guard.GuardError(f"the statuses on {head[:12]} are unreadable")
        for row in page:
            creator = row.get("creator") if isinstance(row, dict) else None
            login = creator.get("login") if isinstance(creator, dict) else None
            if (row.get("context") == CHECK_NAME and isinstance(login, str)
                    and login.lower() == bot_login.lower()):
                return row.get("state"), row.get("description") or ""
    return None


def own_check_run(guard: ModuleType, repo: str, head: str, app_id: int) -> tuple[Any, ...] | None:
    """The App's newest ``review-verdict`` check run on ``head`` (status,
    conclusion, title). Runs from any other App are ignored, whatever the
    query's ``app_id`` filter returned."""
    answer = guard.run_real_gh(["api", f"repos/{repo}/commits/{head}/check-runs"
                                f"?check_name={CHECK_NAME}&app_id={app_id}&per_page=100"])
    runs = answer.get("check_runs") if isinstance(answer, dict) else None
    if not isinstance(runs, list):
        raise guard.GuardError(f"the check runs on {head[:12]} are unreadable")
    ours = [r for r in runs if isinstance(r, dict) and r.get("name") == CHECK_NAME
            and (r.get("app") or {}).get("id") == app_id and isinstance(r.get("id"), int)]
    if not ours:
        return None
    newest = max(ours, key=lambda r: r["id"])
    return newest.get("status"), newest.get("conclusion"), (newest.get("output") or {}).get("title")


def check_run_fields(state: str, text: str) -> tuple[str, str | None]:
    """(status, conclusion) for a verdict. Awaiting is an in-progress run:
    a ``neutral`` or ``skipped`` conclusion would satisfy a required check."""
    if state == "success":
        return "completed", "success"
    if state == "pending":
        return "in_progress", None
    return "completed", "failure"


def publish(guard: ModuleType, config: Config, token: str, repo: str, head: str,
            state: str, text: str) -> list[str]:
    """Post the verdict where it differs from the App's own newest one; what
    was posted. A refusal that cannot be posted is retried once, then raised:
    the App's earlier ``success`` would otherwise stand on a refused head."""
    posted = []
    for kind in ("status", "check_run"):
        if config.publish not in (kind, "both"):
            continue
        if kind == "status":
            if own_status(guard, repo, head, config.bot_login) == (state, text):
                continue
            arguments = ["api", "-X", "POST", f"repos/{repo}/statuses/{head}",
                         "-f", f"state={state}", "-f", f"context={CHECK_NAME}",
                         "-f", f"description={text}"]
        else:
            status, conclusion = check_run_fields(state, text)
            if own_check_run(guard, repo, head, config.app_id) == (status, conclusion, text):
                continue
            arguments = ["api", "-X", "POST", f"repos/{repo}/check-runs",
                         "-f", f"name={CHECK_NAME}", "-f", f"head_sha={head}",
                         "-f", f"status={status}", "-f", f"output[title]={text}",
                         "-f", f"output[summary]={state}: {text}"]
            if conclusion:
                arguments += ["-f", f"conclusion={conclusion}"]
        for attempt in (1, 2):
            try:
                gh_post(config, token, arguments)
                break
            except (OSError, RuntimeError, subprocess.TimeoutExpired) as error:
                if attempt == 2 or state == "success":
                    raise RuntimeError(f"could not post {kind} {state} on {head}: {error}") from error
        posted.append(f"{kind}={state}")
    return posted


def feed_payload(payload: dict[str, Any]) -> dict[str, Any]:
    """A feed ``IssueCommentEvent`` payload in the webhook's shape.

    The feed's comment carries no ``author_association``. It is filled with
    ``NONE``, the least trusted value: the guard counts the fleet App's HOLD
    whatever its association, and a human's only with a trusted one, so a
    human HOLD deleted before any pass read it is not recovered from here."""
    comment = payload.get("comment")
    if isinstance(comment, dict) and "author_association" not in comment:
        payload = dict(payload, comment=dict(comment, author_association="NONE"))
    return payload


def hold_events(guard: ModuleType, repo: str, state: dict[str, Any], now: float) -> set[int]:
    """Keep every comment event in the repository's feed that mentions a
    HOLD; the pull requests a new one names.

    The feed keeps a comment's body after the comment is deleted, so a HOLD
    posted and deleted between two passes is still judged (the workflow had
    the event payload for this). GitHub can deliver feed events minutes
    late (GitHub documents 30 seconds to 6 hours), so this narrows that gap
    without closing it."""
    kept = state.setdefault("hold_events", {})
    fresh: set[int] = set()
    events = guard.run_real_gh(["api", f"repos/{repo}/events?per_page=100"])
    if not isinstance(events, list):
        raise guard.GuardError(f"the event feed of {repo} is unreadable")
    for event in events:
        payload = event.get("payload") if isinstance(event, dict) else None
        if not isinstance(payload, dict) or event.get("type") != "IssueCommentEvent":
            continue
        bodies = [(payload.get("comment") or {}).get("body"),
                  ((payload.get("changes") or {}).get("body") or {}).get("from")]
        number = (payload.get("issue") or {}).get("number")
        if (str(event.get("id")) in kept or not isinstance(number, int)
                or not any(isinstance(b, str) and "HOLD" in b for b in bodies)):
            continue
        kept[str(event["id"])] = {"at": now, "number": number, "payload": feed_payload(payload)}
        fresh.add(number)
    cutoff = now - HOLD_EVENT_DAYS * 86400
    for key in [k for k, v in kept.items() if v.get("at", 0) < cutoff]:
        del kept[key]
    for key in sorted(kept, key=lambda k: kept[k]["at"])[:-HOLD_EVENT_CAP]:
        del kept[key]
    return fresh


def recorded_holds(status: ModuleType, guard: ModuleType, repo: str, number: int, head: str,
                   state: dict[str, Any]) -> list[str]:
    """Counted HOLDs naming ``head`` that the kept feed events carry.

    A kept event that cannot be read holds ``head`` when it carries a
    ``verdict: HOLD head:<head>`` line: it may be a trusted HOLD, and only a
    new push clears a held head."""
    marker = re.compile(rf"(?im)^\s*verdict:\s*HOLD\s+head:\s*{re.escape(head.lower())}\b")
    holds: list[str] = []
    for record in state.get("hold_events", {}).values():
        if record.get("number") != number:
            continue
        try:
            found = status.removed_holds(guard, repo, number, head, "issue_comment",
                                         record["payload"])
        except guard.GuardError as error:
            comment = record["payload"].get("comment")
            body = comment.get("body") if isinstance(comment, dict) else None
            if not isinstance(body, str) or not marker.search(body):
                continue
            found = [f"an unreadable feed event naming the head ({error})"]
        holds.extend(what for what in found if what not in holds)
    return holds


def run_repo(status: ModuleType, guard: ModuleType, config: Config, write_token: str | None,
             repo: str, state: dict[str, Any], now: float) -> bool:
    """One pass over ``repo``; whether every head was judged and posted."""
    repo_state = state.setdefault(repo, {})
    seen = repo_state.setdefault("pulls", {})
    fresh = hold_events(guard, repo, repo_state, now)
    pulls = [pull for page in guard.run_real_gh(
        ["api", "--paginate", "--slurp", f"repos/{repo}/pulls?state=open&per_page=100"])
        for pull in page]
    if not all(isinstance(p, dict) and status.is_number(p.get("number"))
               and status.is_sha40((p.get("head") or {}).get("sha")) for p in pulls):
        raise guard.GuardError(f"the open pull requests of {repo} are unreadable")
    ok = True
    for pull in pulls:
        number, head = pull["number"], pull["head"]["sha"]
        fingerprint = f"{head}@{pull.get('updated_at')}"
        last = seen.get(str(number), {})
        if (number not in fresh and last.get("fingerprint") == fingerprint
                and now - last.get("judged_at", 0) < config.rejudge_seconds):
            continue
        try:
            targets = [(n, head) for n in sorted(set(status.open_pulls_on(guard, repo, head))
                                                  | {number})]
            removed = recorded_holds(status, guard, repo, number, head, repo_state)
            verdict = status.judge(guard, repo, number, head, targets, "host_poll", {},
                                   removed=removed)
            outcome, text, judged = verdict.state, verdict.text, True
        except Exception as error:  # noqa: BLE001 - judged as refused, never skipped
            # Fail closed: an earlier App success must not stand on a head
            # that cannot be judged. The head is judged again next pass.
            print(f"review-verdict-poster: {repo}#{number} {head[:12]}: error: {error}",
                  file=sys.stderr)
            ok, judged = False, False
            outcome, text = "failure", status.describe(False, f"cannot be judged: {error}")
        try:
            posted = (publish(guard, config, write_token, repo, head, outcome, text)
                      if write_token else ["dry-run"])
        except Exception as error:  # noqa: BLE001 - reported; the next pass retries
            print(f"review-verdict-poster: {repo}#{number} {head[:12]}: error: {error}",
                  file=sys.stderr)
            ok = False
            continue
        if judged:
            seen[str(number)] = {"fingerprint": fingerprint, "judged_at": now}
        print(f"review-verdict-poster: {repo}#{number} {head[:12]}: {outcome}: "
              f"{text} [{', '.join(posted) or 'unchanged'}]")
    open_numbers = {str(pull["number"]) for pull in pulls}
    for key in [k for k in seen if k not in open_numbers]:
        del seen[key]
    return ok


def prepare_environment(config: Config, status: ModuleType) -> None:
    """The same repository-side switches the workflow pins (``run``), and
    nothing from this host's guard files."""
    os.environ.update({
        "SHIPYARD_REVIEW_BEFORE_ARM": "1", "SHIPYARD_REBASE_CARRY": "1",
        "SHIPYARD_SIGNERS_FROM_BASE": "1",
        "SHIPYARD_GHAPP_GUARDS_DIR": tempfile.mkdtemp(prefix="review-verdict-guards-"),
        "GHAPP_REAL_GH": str(config.gh), "GH_PROMPT_DISABLED": "1",
        "GH_NO_UPDATE_NOTIFIER": "1",
        # The App's own HOLD failures hold a head, as github-actions' do.
        status.APP_BOT_ENV: config.bot_login,
    })
    for name in ("GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN", status.APP_ID_ENV, status.APP_TOKEN_ENV):
        os.environ.pop(name, None)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--config", required=True, type=pathlib.Path)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--dry-run", action="store_true", help="judge and print; post nothing")
    mode.add_argument("--check", action="store_true", help="check the setup and exit")
    args = parser.parse_args(argv)
    minter = load_module("shipyard_github_app_token", MINTER_SCRIPT)
    try:
        config = load_config(args.config)
        check_setup(config, args.config, minter)
        jwt = minter.build_jwt(str(config.app_id), config.private_key)
        permissions = check_app(minter.api_get(config.api_url, "/app", jwt), config)
    except (PosterError, minter.HelperError) as error:
        print(f"review-verdict-poster: refused: {error}", file=sys.stderr)
        return 2
    if args.check:
        print(f"review-verdict-poster: setup ok for App {config.app_id} ({config.bot_login}), "
              f"publishing {config.publish} on {', '.join(config.repos)}")
        return 0
    status = load_module("review_verdict_status", STATUS_SCRIPT)
    prepare_environment(config, status)
    guard = status.load_guard()
    status.install_read_retries(guard)
    reads = {name: "read" for name in READ_PERMISSIONS if name in permissions}
    writes = {name: "write" for name, kind in (("statuses", "status"), ("checks", "check_run"))
              if config.publish in (kind, "both")}
    ok = True
    now = time.time()
    try:
        with locked_state(config.state_dir) as state:
            for repo in config.repos:
                try:
                    os.environ["GH_TOKEN"] = mint(minter, config, jwt, repo, reads)
                    write_token = (None if args.dry_run
                                   else mint(minter, config, jwt, repo, writes))
                    ok = run_repo(status, guard, config, write_token, repo,
                                  state.setdefault("repos", {}), now) and ok
                except Exception as error:  # noqa: BLE001 - the next repo still runs
                    print(f"review-verdict-poster: {repo}: error: {error}", file=sys.stderr)
                    ok = False
                finally:
                    os.environ.pop("GH_TOKEN", None)
    except BlockingIOError:
        print("review-verdict-poster: another pass holds the lock", file=sys.stderr)
        return 1
    except PosterError as error:
        print(f"review-verdict-poster: refused: {error}", file=sys.stderr)
        return 2
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
