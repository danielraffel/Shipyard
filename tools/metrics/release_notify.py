#!/usr/bin/env python3
"""Release notify: tell the lead sessions when a release is blocked.

Run as `python3 -I tools/metrics/release_notify.py --tick`; the steward tick on
m3 starts it detached every tick and it acts at most every `--interval`
seconds. Standard library only. See docs/release-watchdog.md.

The release watchdog (`scripts/release_watchdog.py`, run by GitHub Actions)
keeps every release-chain problem in an open issue labelled `release-blocked`.
An issue alone wakes nobody, so this reads the open ones with one `ghapp api`
call and sends a cmux agent message to every target in the targets file:

- when an issue opens, or its `release-blocked-key` marker (the version and
  the failing steps) changes;
- once more when an issue it reported is no longer open (fixed or superseded).

A delivery that fails is retried on the next pass. After three consecutive
failures to one target it comments on the issue instead, logs one line, and
stops; if even the comment cannot be posted it stops after 24 hours. The tick
never waits on this and it exits 0.

Fleet alerts (default off). With `enabled: true` in
~/.config/shipyard/fleet-alerts.json (or SHIPYARD_FLEET_ALERTS=on, or
`--alerts`), each pass also reads an allowlist of existing detectors and posts
one comment per normalized condition key on the coordination thread, once when
the condition opens and once when its detector clears. The sources include
drain-watch's `base_held` (the base-poison hold past its bound) and, for the
repositories in `observatory_budget_repos`, Vellum's observatory pending-count
warning (`observatory_budget`, an early warning read with ghread). See
docs/release-watchdog.md, "Fleet alerts".

Targets file (`--targets`, else ~/.config/shipyard/release-notify-targets,
else release-notify-targets.txt next to this script), one per line:

    <host> <cmux target> [<cmux socket>]

`<host>` is `local` or an ssh host; `<cmux target>` is a stable id (a
surface or agent UUID), never a `surface:N` ref, which changes after a reboot. Values may only use [A-Za-z0-9._:/@+-]
and may not start with "-", so nothing reaches a remote shell unquoted or is
read as an option.
"""
from __future__ import annotations

import argparse
import datetime as dt
import fcntl
import json
import os
import copy
import re
import subprocess
import sys
import time
import uuid

REPO = "danielraffel/Shipyard"
LABEL = "release-blocked"
SENDER = "shipyard-release-watch"
# No leading "-": a field must never be read as an ssh or cmux option.
SAFE = re.compile(r"^[A-Za-z0-9._:/@+][A-Za-z0-9._:/@+-]*$")
KEY = re.compile(r"<!--\s*release-blocked-key:\s*(.*?)\s*-->")
HERE = os.path.dirname(os.path.abspath(__file__))
FALLBACK_AFTER = 3  # consecutive failed sends before the issue comment
GIVE_UP_AFTER = 24 * 3600  # stop retrying a message nobody can receive


def home(*p: str) -> str:
    return os.path.join(os.path.expanduser("~"), *p)


# ----------------------------------------------------------------- decisions

def parse_targets(text: str) -> tuple[list[dict], list[str]]:
    """Targets and the lines refused (unsafe or malformed)."""
    targets, refused = [], []
    for raw in text.splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        parts = line.split()
        if len(parts) not in (2, 3) or not all(SAFE.match(p) for p in parts):
            refused.append(line)
            continue
        targets.append({"host": parts[0], "target": parts[1],
                        "socket": parts[2] if len(parts) == 3 else ""})
    return targets, refused


def issue_key(issue: dict) -> str:
    m = KEY.search(issue.get("body") or "")
    return f"#{issue['number']}:{m.group(1) if m else 'open'}"


def summary_lines(body: str, limit: int = 6) -> list[str]:
    """The failing-step bullets of a tracker body, else its first prose lines."""
    lines = [ln.strip() for ln in (body or "").splitlines()]
    steps = [ln for ln in lines if ln.startswith("- **")]
    if steps:
        return steps[:limit]
    return [ln for ln in lines if ln and not ln.startswith(("<!--", "_"))][:limit]


def plan(issues: list[dict], state: dict, targets: list[dict]) -> list[dict]:
    """Messages owed: one per (event, target) not yet delivered."""
    out = []
    reported = state.get("reported", {})
    open_numbers = {str(i["number"]) for i in issues}
    for issue in issues:
        key = issue_key(issue)
        text = "\n".join([
            f"Release blocked: {issue.get('title', '')}",
            issue.get("html_url", ""),
            *summary_lines(issue.get("body", "")),
            "Next: read the issue, fix the named step, re-run the failed job. "
            "It closes itself on the next green pass.",
        ])
        out += [{"key": key, "number": str(issue["number"]), "text": text, "to": t}
                for t in targets]
    for number, last in reported.items():
        if number in open_numbers:
            continue
        key = f"#{number}:resolved"
        text = (f"Release issue closed (fixed or superseded): {last.get('title', '')} "
                f"(#{number}). The watchdog judges the next version on its own.")
        out += [{"key": key, "number": number, "text": text, "to": t, "resolved": True}
                for t in targets]
    delivered = state.get("delivered", {})
    return [m for m in out if dest(m["to"]) not in delivered.get(m["key"], [])]


def dest(t: dict) -> str:
    return f"{t['host']}/{t['target']}/{t['socket']}"


def command(t: dict, cmux: str = "cmux") -> list[str]:
    cmd = [cmux]
    if t["socket"]:
        cmd += ["--socket", t["socket"]]
    cmd += ["agent", "message", t["target"], "--from", SENDER, "--", "-"]
    if t["host"] == "local":
        return cmd
    return ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "--", t["host"], *cmd]


def record(state: dict, msg: dict, issues: list[dict]) -> None:
    state.setdefault("delivered", {}).setdefault(msg["key"], []).append(dest(msg["to"]))
    reported = state.setdefault("reported", {})
    if msg.get("resolved"):
        return
    title = next((i.get("title", "") for i in issues if str(i["number"]) == msg["number"]), "")
    reported[msg["number"]] = {"title": title}


def prune(state: dict, issues: list[dict], targets: list[dict]) -> None:
    """Forget a closed issue once every target has its resolved message."""
    open_numbers = {str(i["number"]) for i in issues}
    want = {dest(t) for t in targets}
    for number in list(state.get("reported", {})):
        key = f"#{number}:resolved"
        if number not in open_numbers and want <= set(state.get("delivered", {}).get(key, [])):
            del state["reported"][number]
            for k in [k for k in state.get("delivered", {}) if k.startswith(f"#{number}:")]:
                del state["delivered"][k]


# ----------------------------------------------------------------------- I/O

def load_state(path: str) -> dict:
    try:
        with open(path) as fh:
            return json.load(fh)
    except (OSError, ValueError):
        return {}


def save_state(path: str, state: dict) -> None:
    os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
    tmp = f"{path}.tmp.{os.getpid()}"
    with open(tmp, "w") as fh:
        json.dump(state, fh, indent=1, sort_keys=True)
    os.replace(tmp, path)


def read_targets(path: str | None) -> tuple[list[dict], list[str], str]:
    for candidate in (path, home(".config", "shipyard", "release-notify-targets"),
                      os.path.join(HERE, "release-notify-targets.txt")):
        if candidate and os.path.isfile(candidate):
            with open(candidate) as fh:
                targets, refused = parse_targets(fh.read())
            return targets, refused, candidate
    return [], [], ""


def open_issues(ghapp: str, repo: str) -> list[dict]:
    out = subprocess.run([ghapp, "api", f"repos/{repo}/issues?labels={LABEL}&state=open&per_page=50"],
                         capture_output=True, text=True, timeout=60)
    if out.returncode != 0:
        raise RuntimeError(f"ghapp exit {out.returncode}: {out.stderr.strip()[:160]}")
    return [i for i in json.loads(out.stdout) if "pull_request" not in i]


def send(msg: dict, cmux: str) -> tuple[bool, str]:
    try:
        out = subprocess.run(command(msg["to"], cmux), input=msg["text"], capture_output=True,
                             text=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return False, str(exc)[:160]
    return out.returncode == 0, (out.stderr or out.stdout).strip()[:160]


AMBIGUOUS = "ambiguous: "  # prefix of a failed post whose outcome is unknown


def comment(ghapp: str, repo: str, number: str, body: str) -> tuple[bool, str]:
    try:
        out = subprocess.run([ghapp, "api", "-X", "POST",
                              f"repos/{repo}/issues/{number}/comments", "-f", f"body={body}"],
                             capture_output=True, text=True, timeout=60)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return False, AMBIGUOUS + str(exc)[:140]  # the POST may have landed
    detail = (out.stderr or out.stdout).strip()[:160]
    if out.returncode == 0:
        return True, detail
    code = re.search(r"\bHTTP (\d{3})\b", detail)
    if code and code.group(1)[0] == "4" and code.group(1) not in ("408", "429"):
        return False, detail  # a client error refused the POST: it did not land
    return False, AMBIGUOUS + detail  # 5xx, a reset, a client-side timeout: it may have landed


def on_failure(state: dict, msg: dict, issues: list[dict], detail: str, now: float,
               stamp: str, a: argparse.Namespace) -> list[str]:
    """Count consecutive failures for this message and target. After
    FALLBACK_AFTER, say it on the issue instead (one comment) and stop; if even
    that fails for GIVE_UP_AFTER seconds, stop anyway. One log line each."""
    fails = state.setdefault("failures", {})
    k = f"{msg['key']}@{dest(msg['to'])}"
    f = fails.setdefault(k, {"count": 0, "first": now})
    f["count"] += 1
    if f["count"] < FALLBACK_AFTER:
        return []
    who = dest(msg["to"])
    ok, why = comment(a.ghapp, a.repo, msg["number"],
                      f"release-notify could not reach `{who}` over cmux after {f['count']} "
                      f"tries ({detail}). The message it carried:\n\n{msg['text']}\n\n"
                      "Fix the target in tools/metrics/release-notify-targets.txt or the "
                      "host's ~/.config/shipyard/release-notify-targets.")
    if ok:
        record(state, msg, issues)
        del fails[k]
        return [f"{stamp} release-notify ERROR {who} unreachable after {FALLBACK_AFTER} tries "
                f"({detail}); commented on #{msg['number']} instead"]
    if now - f["first"] >= GIVE_UP_AFTER:
        record(state, msg, issues)
        del fails[k]
        return [f"{stamp} release-notify ERROR gave up on {msg['key']} to {who} after 24 h: "
                f"send {detail}; comment {why}"]
    return []


# --------------------------------------------------------------- fleet alerts
# Delivery of conditions that existing detectors already find. No new
# detection, no ack, no decision parser, nothing here acts on a condition.

THREAD = 1608
BOT_USER_ID = 288178668  # shipyard-local[bot], the author of every thread comment
DAILY_CAP = 10  # comments a day in total; the last slot is kept for the overflow summary
FRESH = 30 * 60  # a source older than this is unknown, never "cleared"
EPISODES = "~/.tartci/state/serving-truth/serving-truth-episodes.json"
DRAIN_KINDS = ("stuck_approved", "base_stalled", "base_held", "merge_group_stalled",
               "merge_group_never_started")
# Vellum's observatory pending-count warning, read from its own scheduled job's issue
# (tools/provenance/deadline_warning.py on the default branch, posted by GITHUB_TOKEN).
OBSERVATORY_TITLE = "Observatory events due for classification within 24 hours"
OBSERVATORY_AUTHOR = "github-actions[bot]"
OBSERVATORY_LABEL = "shipyard:needs-agent"
OBSERVATORY_PRESSURE = re.compile(r"(\d+) observations are pending, at or above the warning level "
                                  r"(\d+) of the limit (\d+)\.")
OBSERVATORY_PAGES = 5
MARK = re.compile(r"<!--\s*fleet-alert key=(\S+) event=(open|close|overflow)"
                  r"(?: source=(\S+))?(?: id=(\S+))?\s*-->")
MAX_PAGES = 30
REPO_NAME = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_.-]*/[A-Za-z0-9_.][A-Za-z0-9_.-]*$")
UNSAFE = re.compile(r"[^A-Za-z0-9._:/#@+=-]")
DEPLOY = re.compile(r"^(\d{8}T\d{6}Z) fleet-deploy (?:INCIDENT )?unit=pass-runner (refused|installed) rev=([0-9a-f]{7,64})\b(.*)")
INVARIANT = re.compile(r"^(\d{8}T\d{6}Z) (\S+) rc=.*? invariants=(\S+)")


def alert_key(*parts: object) -> str:
    """A stable key: condition, host or repo, subject. Never a head SHA or an hour."""
    return UNSAFE.sub("_", ":".join(str(p) for p in parts))


def episode_conditions(data: object, host: str) -> list[dict]:
    """Open serving-truth episodes (`fixed_at` unset). A fixed episode leaves the file."""
    out = []
    episodes = data.get("episodes") if isinstance(data, dict) else None
    for ep in (episodes or {}).values():
        if not isinstance(ep, dict) or ep.get("fixed_at") or not ep.get("rule"):
            continue
        h = ep.get("host") or host
        out.append({"key": alert_key("serving_truth", ep["rule"], h), "source": f"serving_truth:{host}",
                    "title": f"serving-truth {ep['rule']} on {h}",
                    "lines": [f"detected {ep.get('detected_at', '?')}, symptom since {ep.get('symptom_at', '?')}",
                              f"episode issue: {ep['issue']}" if ep.get("issue") else
                              "episode issue: none (detector runs in shadow)"]})
    return out


def normalize_drain_key(key: str) -> str:
    """Drop the head SHA that drain-watch keys carry: one PR or base is one condition."""
    kind, _, rest = key.partition(":")
    if kind in ("stuck_approved", "base_stalled"):
        rest = rest.split("@", 1)[0]
    return alert_key(kind, rest)


def drain_conditions(data: object, open_keys: set | frozenset = frozenset()) -> list[dict]:
    """Allowlisted findings. A new alert needs two sightings (drain-watch's own bar
    for an issue); an alert already open stays true while any finding for its
    normalized key is present, whatever its run count or head."""
    out, seen = [], set()
    findings = data.get("findings") if isinstance(data, dict) else None
    if not isinstance(findings, dict):
        raise ValueError("drain-watch state has no findings object")
    for key, st in findings.items():
        if key.split(":", 1)[0] not in DRAIN_KINDS or not isinstance(st, dict):
            continue
        norm = normalize_drain_key(key)
        if st.get("runs", 0) < 2 and norm not in open_keys:
            continue
        if norm in seen:
            continue
        seen.add(norm)
        lines = [str(e)[:200] for e in (st.get("evidence") or [])[:3]]
        if kind_of(key) == "base_held" and st.get("detail"):
            # How long and how many PRs change every run; the evidence keeps first sightings.
            lines = [str(st["detail"])[:600], *lines[1:]]
        if st.get("issue"):
            lines.append(f"drain-watch issue: https://github.com/danielraffel/Shipyard/issues/{st['issue']}")
        out.append({"key": normalize_drain_key(key), "source": "drain_watch",
                    "title": f"drain-watch {key.split(':', 1)[0]} {normalize_drain_key(key).split(':', 1)[1]}",
                    "lines": lines})
    return out


def kind_of(key: str) -> str:
    return key.split(":", 1)[0]


def observatory_condition(repo: str, issues: list[dict]) -> list[dict]:
    """The observatory_budget early warning for `repo`, from its own warning issue: the
    pending count at or above the warning level, before the limit fails pushes to main.
    Only an open issue with the exact title, written by GitHub Actions, counts. An issue
    that names pending pressure in words this does not parse is an error, never a clear."""
    out = []
    for issue in issues:
        user = issue.get("user") or {}
        if (issue.get("title") != OBSERVATORY_TITLE or "pull_request" in issue
                or user.get("login") != OBSERVATORY_AUTHOR or user.get("type") != "Bot"):
            continue
        body = issue.get("body") or ""
        m = OBSERVATORY_PRESSURE.search(body)
        if not m:
            if "observations are pending" in body:
                raise ValueError(f"{repo}#{issue.get('number')}: pending-count sentence not recognised")
            continue
        count, warning, limit = (int(x) for x in m.groups())
        over = (f"over the limit {limit}: pushes to main and release tags fail provenance-verify"
                if count > limit else f"under the limit {limit}: classify before pushes to main fail")
        out.append({"key": alert_key("observatory_budget", repo), "source": f"observatory_budget:{repo}",
                    "title": f"observatory_budget on {repo}: {count} pending events, warning level {warning}",
                    "lines": ["cause: observatory_budget (pending observation events at or above the warning level)",
                              over,
                              "next_action: open classification PRs (a disposition per pending event, "
                              "provenance/pulp-observatory/README.md)",
                              f"warning issue: {issue.get('html_url', '')}"]})
        break
    return out


def read_repo_issues(ghread: str, ghapp: str, repo: str) -> list[dict]:
    """The open issues of `repo` carrying the warning issue's label. Generous-Corp reads go through ghread (its own budget);
    ghread refuses other owners (exit 75), which fall back to ghapp, as does a host
    without ghread. A full last page is
    an incomplete read."""
    out: list[dict] = []
    for page in range(1, OBSERVATORY_PAGES + 1):
        # deadline_warning.py labels its issue on every create and edit: one page a pass.
        path = f"repos/{repo}/issues?state=open&labels={OBSERVATORY_LABEL}&per_page=100&page={page}"
        try:
            r = subprocess.run([ghread, "api", path], capture_output=True, text=True, timeout=60)
        except FileNotFoundError:  # no ghread on this host
            r = subprocess.CompletedProcess([ghread], 75, "", "")
        if r.returncode == 75:
            r = subprocess.run([ghapp, "api", path], capture_output=True, text=True, timeout=60)
        if r.returncode != 0:
            raise RuntimeError(f"issues read exit {r.returncode}: {r.stderr.strip()[:120]}")
        batch = json.loads(r.stdout)
        if not isinstance(batch, list):
            raise ValueError("issues read is not a list")
        out += batch
        if len(batch) < 100:
            return out
    raise RuntimeError(f"open issues incomplete after {OBSERVATORY_PAGES} pages")


def split_ids(value: str) -> list[str]:
    """Split `a(x,y),b` on the commas outside parentheses."""
    out, depth, cur = [], 0, ""
    for ch in value:
        depth += (ch == "(") - (ch == ")")
        if ch == "," and depth <= 0:
            out.append(cur)
            cur = ""
        else:
            cur += ch
    return out + [cur] if cur else out


def invariant_conditions(text: str, now: float) -> tuple[list[dict], set[str], list[str]]:
    """Conditions from the newest `invariants=` field of each repo in the tick's
    summary.log, and the sources it read cleanly (a repo whose newest line is
    stale or says ERROR is unknown, so its open alerts stay open)."""
    newest: dict[str, tuple[str, str]] = {}
    for line in text.splitlines():
        m = INVARIANT.match(line)
        if m:
            newest[m.group(2)] = (m.group(1), m.group(3))
    out, ok, bad = [], set(), []
    for repo, (stamp, value) in newest.items():
        try:
            at = dt.datetime.strptime(stamp, "%Y%m%dT%H%M%SZ").replace(tzinfo=dt.timezone.utc).timestamp()
        except ValueError:
            bad.append(f"invariants:{repo}: unparseable stamp")
            continue
        if now - at > FRESH or not (value in ("ok", "off") or value.startswith("FAIL:")):
            bad.append(f"invariants:{repo}: " + ("stale" if now - at > FRESH else f"unreadable ({value[:20]})"))
            continue
        ok.add(f"invariants:{repo}")
        for item in split_ids(value[5:]) if value.startswith("FAIL:") else []:
            ident = item.split("(", 1)[0]
            out.append({"key": alert_key("invariant", repo, ident), "source": f"invariants:{repo}",
                        "title": f"steward invariant {ident} failing on {repo}",
                        "lines": [f"summary.log {stamp}: {item[:200]}"]})
    return out, ok, bad


def deploy_conditions(text: str) -> tuple[list[dict], bool]:
    """A pass-runner revision that fleet-deploy last refused to install (a failed
    self-test or its time limit), from the tick's summary.log, and whether the
    log says anything about it. The host stays on the old code meanwhile. The
    revision is part of the key: one alert per revision, however often the
    install is tried again, and one more when a revision is installed."""
    last, tries = None, {}
    for line in text.splitlines():
        m = DEPLOY.match(line)
        if m:
            last = m
            if m.group(2) == "refused":
                tries.setdefault(m.group(3), m.group(1))
    if last is None:
        return [], False
    if last.group(2) == "installed":
        return [], True
    rev = last.group(3)[:12]
    # The thread is public and the line can hold a home path or a command, so only a fixed word leaves the host.
    cause = re.match(r" (?:reason=(timeout)(?= |$)|(rc=\d{1,3})\b)", last.group(4))
    cause = next(filter(None, cause.groups())) if cause else "other"
    return [{"key": alert_key("deploy_refused", "pass-runner", rev), "source": "fleet_deploy",
             "title": f"fleet-deploy cannot install pass-runner {rev}; this host runs older code",
             "lines": [f"refused {last.group(1)}, cause: {cause}; details are in this host's summary.log",
                       f"first refused {tries[last.group(3)]}; every steward tick may try again"]}], True


def parse_marker(c: dict, bot_id: int) -> dict | None:
    """The marker of a comment the loop posted: marker and the bot's numeric id
    both match. Anyone else's lookalike is not ours."""
    user = c.get("user") or {}
    m = MARK.search(c.get("body") or "")
    if m and user.get("id") == bot_id:
        return {"key": m.group(1), "event": m.group(2), "source": m.group(3) or "unknown",
                "id": m.group(4) or ""}
    return None


def own_marker(c: dict, bot_id: int) -> tuple[str, str] | None:
    p = parse_marker(c, bot_id)
    return (p["key"], p["event"]) if p else None


def one_line(text: object) -> str:
    """Detector text on one line, with nothing that could close the marker comment."""
    return " ".join(str(text).split()).replace("-->", "--\u200b>")


def alert_body(event: str, cond: dict, nonce: str = "") -> str:
    key = cond["key"]
    head = {"open": "Fleet alert opened", "close": "Fleet alert cleared"}[event]
    note = ("It will be reported once more when the detector clears."
            if event == "open" else "The detector no longer reports it.")
    src = UNSAFE.sub("_", cond.get("source", "unknown"))
    return "\n".join([f"<!-- fleet-alert key={key} event={event} source={src} id={nonce} -->",
                      f"**{head}:** {one_line(cond['title'])}",
                      f"Key: `{key}`", *[f"- {one_line(ln)}" for ln in cond.get("lines", [])], "", note])


def overflow_body(keys: list[str], day: str, nonce: str = "") -> str:
    shown = ", ".join(f"`{k}`" for k in keys[:12]) + (" ..." if len(keys) > 12 else "")
    return "\n".join([f"<!-- fleet-alert key=overflow:{day} event=overflow source=none id={nonce} -->",
                      f"**Fleet alerts over the daily limit ({DAILY_CAP}):** {len(keys)} change(s) "
                      "were not posted individually today.", shown,
                      "They stay owed and post when the budget resets, if still true."])


def load_alert_config(path: str | None) -> dict:
    cfg = {"enabled": False, "thread": THREAD, "bot_user_id": BOT_USER_ID, "daily_cap": DAILY_CAP,
           "serving_truth_hosts": ["local"], "observatory_budget_repos": []}
    try:
        with open(path or home(".config", "shipyard", "fleet-alerts.json")) as fh:
            loaded = json.load(fh)
        if isinstance(loaded, dict):
            cfg.update({k: v for k, v in loaded.items() if k in cfg})
    except (OSError, ValueError):
        pass
    env = os.environ.get("SHIPYARD_FLEET_ALERTS", "")
    if env == "on":
        cfg["enabled"] = True
    elif env == "off":
        cfg["enabled"] = False
    cfg["serving_truth_hosts"] = [h for h in cfg["serving_truth_hosts"]
                                  if isinstance(h, str) and SAFE.match(h)]
    repos = cfg["observatory_budget_repos"]
    cfg["observatory_budget_repos"] = [r for r in (repos if isinstance(repos, list) else [])
                                       if isinstance(r, str) and REPO_NAME.match(r)]
    return cfg


def check_episodes(data: object) -> object:
    if not isinstance(data, dict) or not isinstance(data.get("episodes"), dict):
        raise ValueError("serving-truth file has no episodes object")
    return data


def read_episode_file(host: str, now: float | None = None) -> object:
    """The host's episode file, fresh within FRESH, or an error: a missing,
    unreadable or stale file is an unread source, never an empty one. Read over
    ssh BatchMode like watch_inputs, never events.jsonl. The remote age uses the
    remote clock, so host clock skew does not matter."""
    if host == "local":
        path = os.path.expanduser(EPISODES)
        return check_episodes(json.loads(read_fresh(path, time.time() if now is None else now)))
    script = (f"f={EPISODES}; [ -f \"$f\" ] || exit 3; date +%s; "
              "stat -c %Y \"$f\" 2>/dev/null || stat -f %m \"$f\"; cat \"$f\"")
    out = subprocess.run(["ssh", "-n", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "--", host, script],
                         capture_output=True, text=True, timeout=30)
    if out.returncode != 0:
        raise RuntimeError(f"{host}: ssh exit {out.returncode}")
    first, second, body = out.stdout.split("\n", 2)
    if int(first) - int(second) > FRESH:
        raise RuntimeError(f"{host}: episode file is stale")
    return check_episodes(json.loads(body))


def read_fresh(path: str, now: float, tail: int = 0) -> str:
    if now - os.path.getmtime(path) > FRESH:
        raise RuntimeError(f"{os.path.basename(path)} is stale")
    with open(path, "rb") as fh:
        if tail:
            fh.seek(0, os.SEEK_END)
            fh.seek(max(0, fh.tell() - tail))
        return fh.read().decode("utf-8", "replace")


def gather(cfg: dict, a: argparse.Namespace, now: float,
           open_keys: set | frozenset = frozenset()) -> tuple[list[dict], set[str], list[str]]:
    """Conditions now true, the sources read cleanly, and one error per failed source."""
    conds, ok, errors = [], set(), []
    for host in cfg["serving_truth_hosts"]:
        try:
            conds += episode_conditions(read_episode_file(host, now), host)
            ok.add(f"serving_truth:{host}")
        except (OSError, ValueError, RuntimeError, IndexError, subprocess.TimeoutExpired) as exc:
            errors.append(f"serving_truth:{host}: {str(exc)[:100]}")
    try:
        conds += drain_conditions(json.loads(read_fresh(a.drain_state, now)), open_keys)
        ok.add("drain_watch")
    except (OSError, ValueError, RuntimeError) as exc:
        errors.append(f"drain_watch: {str(exc)[:100]}")
    for repo in cfg.get("observatory_budget_repos") or []:
        try:
            issues = read_repo_issues(getattr(a, "ghread", "ghread"), getattr(a, "ghapp", "ghapp"), repo)
            conds += observatory_condition(repo, issues)
            ok.add(f"observatory_budget:{repo}")
        except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as exc:
            errors.append(f"observatory_budget:{repo}: {str(exc)[:100]}")
    try:
        found, seen, bad = invariant_conditions(read_fresh(a.summary, now, tail=512 * 1024), now)
        conds, ok = conds + found, ok | seen
        errors += bad
        found, told = deploy_conditions(read_fresh(a.summary, now, tail=8 * 1024 * 1024))
        conds, ok = conds + found, ok | ({"fleet_deploy"} if told else set())
    except (OSError, RuntimeError) as exc:
        errors.append(f"invariants: {str(exc)[:100]}")
    return conds, ok, errors


def thread_comments(ghapp: str, repo: str, number: int) -> list[dict]:
    out, page = [], 1
    while page <= MAX_PAGES:
        r = subprocess.run([ghapp, "api", f"repos/{repo}/issues/{number}/comments?per_page=100&page={page}"],
                           capture_output=True, text=True, timeout=60)
        if r.returncode != 0:
            raise RuntimeError(f"ghapp exit {r.returncode}: {r.stderr.strip()[:120]}")
        batch = json.loads(r.stdout)
        out += batch
        if len(batch) < 100:
            return out
        page += 1
    raise RuntimeError(f"thread history incomplete after {MAX_PAGES} pages")


def bootstrap(al: dict, comments: list[dict], bot_id: int) -> None:
    """Rebuild the ledger from our own earlier comments, so a lost state file
    does not re-post what the thread already says. Each restored alert keeps the
    source its marker names, and may close only once that source is read fresh."""
    latest: dict[str, dict] = {}
    for c in comments:
        mark = parse_marker(c, bot_id)
        if not mark:
            continue
        day = (c.get("created_at") or "")[:10]
        al["posts"][day] = al["posts"].get(day, 0) + 1
        if mark["event"] == "overflow":
            al["overflow"][day] = True
        else:
            latest[mark["key"]] = {"event": mark["event"], "source": mark["source"],
                                   "since": c.get("created_at", "")}
    al["open"] = {k: {"source": v["source"], "since": v["since"]} for k, v in latest.items()
                  if v["event"] == "open"}
    al["bootstrapped"] = True


def apply_event(al: dict, event: str, key: str, source: str, day: str, stamp: str) -> None:
    al["posts"][day] = al["posts"].get(day, 0) + 1
    if event == "overflow":
        al["overflow"][day] = True
    elif event == "open":
        al["open"][key] = {"source": source, "since": stamp}
    else:
        al["open"].pop(key, None)


def reconcile(al: dict, comments: list[dict], bot_id: int, stamp: str) -> None:
    """An intent record means a post may or may not have landed. The thread
    decides: our marker with that nonce there means it did (apply it); absent
    means it did not (the event is owed again). Either way the intent ends."""
    intent = al.pop("intent", None)
    if not intent:
        return
    for c in comments:
        mark = parse_marker(c, bot_id)
        if mark and mark["id"] == intent["id"]:
            apply_event(al, intent["event"], intent["key"], intent["source"], intent["day"], stamp)
            return


def run_alerts(a: argparse.Namespace, state: dict, now: float, stamp: str) -> list[str]:
    """Post the opens and closes owed. A failure is one log line and a retry on
    the next pass; it never becomes a condition of its own. An alert closes only
    when its source was read fresh and complete this pass and the key is absent."""
    cfg = load_alert_config(a.alerts_config)
    if a.alerts:
        cfg["enabled"] = True
    if not cfg["enabled"]:
        return []
    lines: list[str] = []
    bot_id, thread, cap = cfg["bot_user_id"], cfg["thread"], int(cfg["daily_cap"])
    day = dt.datetime.fromtimestamp(now, dt.timezone.utc).strftime("%Y-%m-%d")
    saved = state.get("alerts", {})
    al = copy.deepcopy(saved) if a.dry_run else state.setdefault("alerts", {})
    for k in ("open", "posts", "overflow", "failures"):
        al.setdefault(k, {})
    try:
        if not al.get("bootstrapped"):
            al.pop("intent", None)  # the thread read below already holds any such post
            bootstrap(al, thread_comments(a.ghapp, a.repo, thread), bot_id)
        elif al.get("intent"):
            reconcile(al, thread_comments(a.ghapp, a.repo, thread), bot_id, stamp)
            if not a.dry_run:
                save_state(a.state, state)
        conds, ok, errors = gather(cfg, a, now, frozenset(al["open"]))
    except (RuntimeError, OSError, ValueError, subprocess.TimeoutExpired) as exc:
        return [f"{stamp} fleet-alerts read: {str(exc)[:160]}"]
    lines += [f"{stamp} fleet-alerts source unread, its alerts stay as they are: {e}" for e in errors]
    current = {c["key"]: c for c in conds}
    for key, rec in al["open"].items():
        if rec.get("source") == "unknown" and key in current:
            rec["source"] = current[key]["source"]  # a marker without a source, adopted when seen
    owed = [("close", {"key": k, "title": f"{k} (detector cleared)", "lines": [], "source": rec.get("source", "unknown")})
            for k, rec in sorted(al["open"].items()) if k not in current and rec.get("source") in ok]
    owed += [("open", current[k]) for k in sorted(current) if k not in al["open"]]

    halted: list[str] = []

    def deliver(event: str, key: str, source: str, body_for) -> tuple[bool, str]:
        nonce = uuid.uuid4().hex[:12]
        al["intent"] = {"id": nonce, "event": event, "key": key, "source": source, "day": day}
        save_state(a.state, state)  # before the POST: an ambiguous delivery is reconciled, not repeated
        good, why = comment(a.ghapp, a.repo, str(thread), body_for(nonce))
        if good:
            al.pop("intent", None)
            apply_event(al, event, key, source, day, stamp)
            save_state(a.state, state)
        elif why.startswith(AMBIGUOUS):
            halted.append(why)  # timeout or OSError: keep the intent; next pass reconciles it from the thread
            save_state(a.state, state)
        else:
            al.pop("intent", None)  # a refused POST did not land
            save_state(a.state, state)
        return good, why

    deferred: list[str] = []
    for event, cond in owed:
        if halted:
            break  # one intent at a time: the unknown outcome is settled on the next pass first
        if al["posts"].get(day, 0) >= cap - 1:
            deferred.append(cond["key"])
            continue
        if a.dry_run:
            lines.append(f"{stamp} fleet-alerts would post {event} {cond['key']} on #{thread}")
            al["posts"][day] = al["posts"].get(day, 0) + 1
            continue
        good, why = deliver(event, cond["key"], cond["source"], lambda n, e=event, c=cond: alert_body(e, c, n))
        if not good:
            n = al["failures"][cond["key"]] = al["failures"].get(cond["key"], 0) + 1
            if n == 1 or n % 36 == 0:
                lines.append(f"{stamp} fleet-alerts post failed for {cond['key']} ({n}x): {why[:100]}")
        else:
            al["failures"].pop(cond["key"], None)
    if deferred and not halted and not al["overflow"].get(day) and al["posts"].get(day, 0) < cap:
        if a.dry_run:
            lines.append(f"{stamp} fleet-alerts would post overflow summary for {len(deferred)} change(s)")
        else:
            good, why = deliver("overflow", f"overflow:{day}", "none", lambda n: overflow_body(deferred, day, n))
            if not good:
                lines.append(f"{stamp} fleet-alerts overflow summary failed: {why[:100]}")
    for old in sorted(al["posts"])[:-14]:
        al["posts"].pop(old, None)
        al["overflow"].pop(old, None)
    if owed or errors:
        lines.append(f"{stamp} fleet-alerts open={len(al['open'])} owed={len(owed)} deferred={len(deferred)}")
    return lines


def run(a: argparse.Namespace, now: float | None = None) -> list[str]:
    """One pass. Returns the summary lines it wrote (or would write)."""
    now = time.time() if now is None else now
    stamp = dt.datetime.fromtimestamp(now, dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    state = load_state(a.state)
    if not a.force and now - state.get("last_run", 0) < a.interval:
        return []
    state["last_run"] = now
    lines = []
    targets, refused, source = read_targets(a.targets)
    for line in refused:
        lines.append(f"{stamp} release-notify ERROR refused target line: {line[:80]}")
    try:
        issues = open_issues(a.ghapp, a.repo)
    except (RuntimeError, OSError, ValueError, subprocess.TimeoutExpired) as exc:
        lines.append(f"{stamp} release-notify ERROR read: {str(exc)[:160]}")
        issues = None
    if issues is not None:
        if not targets and issues:
            lines.append(f"{stamp} release-notify ERROR no targets file; "
                         f"{len(issues)} release-blocked issue(s) unannounced")
        owed = plan(issues, state, targets)
        sent = failed = 0
        for msg in owed:
            if a.dry_run:
                lines.append(f"{stamp} release-notify would send {msg['key']} to {dest(msg['to'])}")
                continue
            ok, detail = send(msg, a.cmux)
            if ok:
                record(state, msg, issues)
                state.get("failures", {}).pop(f"{msg['key']}@{dest(msg['to'])}", None)
                sent += 1
            else:
                failed += 1
                lines += on_failure(state, msg, issues, detail, now, stamp, a)
        if not a.dry_run:
            prune(state, issues, targets)
            # A count belongs to a message still owed; a superseded key or a
            # closed issue must not carry old failures into a later message.
            owed_now = {f"{m['key']}@{dest(m['to'])}" for m in plan(issues, state, targets)}
            state["failures"] = {k: v for k, v in state.get("failures", {}).items()
                                 if k in owed_now}
        if sent or failed:
            lines.append(f"{stamp} release-notify sent={sent} failed={failed} "
                         f"open={len(issues)} targets={source or 'none'}")
    try:
        lines += run_alerts(a, state, now, stamp)
    except Exception as exc:  # delivery trouble must not break the release notifier
        lines.append(f"{stamp} fleet-alerts internal error: {repr(exc)[:120]}")
    if not a.dry_run:
        save_state(a.state, state)
        if lines:
            with open(a.summary, "a") as fh:
                fh.write("\n".join(lines) + "\n")
    return lines


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--tick", action="store_true", help="steward-tick mode: always exit 0")
    ap.add_argument("--log-dir", default=home("Library", "Logs", "shipyard-steward-tick"))
    ap.add_argument("--state")
    ap.add_argument("--summary")
    ap.add_argument("--targets")
    ap.add_argument("--repo", default=REPO)
    ap.add_argument("--interval", type=float, default=600)
    ap.add_argument("--ghapp", default=os.environ.get("RELEASE_NOTIFY_GHAPP", "ghapp"))
    ap.add_argument("--ghread", default=os.environ.get("RELEASE_NOTIFY_GHREAD", "ghread"),
                    help="read-only GitHub client for other repositories (observatory_budget)")
    ap.add_argument("--cmux", default=os.environ.get("RELEASE_NOTIFY_CMUX", "cmux"))
    ap.add_argument("--alerts", action="store_true", help="enable fleet alerts for this run")
    ap.add_argument("--alerts-config", help="default ~/.config/shipyard/fleet-alerts.json")
    ap.add_argument("--drain-state", help="drain-watch state file, default <log-dir>/drain-watch-state.json")
    ap.add_argument("--force", action="store_true", help="ignore --interval")
    ap.add_argument("--dry-run", action="store_true", help="print what would be sent, change nothing")
    a = ap.parse_args(argv)
    a.state = a.state or os.path.join(a.log_dir, "release-notify-state.json")
    a.summary = a.summary or os.path.join(a.log_dir, "summary.log")
    a.drain_state = a.drain_state or os.path.join(a.log_dir, "drain-watch-state.json")
    lock_path = os.path.join(a.log_dir, "release-notify.lock")
    try:
        os.makedirs(a.log_dir, exist_ok=True)
        with open(lock_path, "w") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError:
                return 0  # another pass is running
            for line in run(a):
                print(line)
    except Exception as exc:  # the tick must never fail on this
        if not a.tick:
            raise
        print(f"release-notify ERROR {exc!r}"[:200], file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
