#!/bin/bash
# Deploy merged fleet scripts to this host.
#
# Units:
#   tick         Shipyard tools/steward-tick/shipyard-steward-tick.sh -> FLEET_DEPLOY_TICK_DEST
#   deploy       Shipyard tools/fleet-deploy/fleet-deploy.sh          -> FLEET_DEPLOY_SELF_DEST
#   pass-runner  fleet-handbook scripts/pass-runner, through its own scripts/install-pass-runner.sh
#   fleet-loop   fleet-handbook scripts/fleet-loop (+ pass-runner/pr_trust.py), through its own
#                scripts/fleet-loop/install-fleet-loop.sh; only on a host that already runs it
#   launcher     a staged, signed ShipyardLauncher.app      -> FLEET_DEPLOY_LAUNCHER_DEST,
#                then activated once the owner's Full Disk Access grant is in place
#
# These scripts used to be copied to a host by hand, so a merged fix could sit
# undeployed with nothing noticing (2026-11-12: m3 ran a steward tick from
# 11-09 and a reviewer runner missing three merged fixes). The steward tick
# calls this at its start; it acts at most every FLEET_DEPLOY_INTERVAL_S.
#
# Deploy validates replacements, installs them by atomic rename, and keeps a
# dated backup. A running script keeps reading the old file. Refusals go to
# the tick summary and are retried on the next run.
# A preserved pass-runner hot patch is logged as an incident and exits nonzero.
#
# Off switch: SHIPYARD_FLEET_DEPLOY=off.
set -uo pipefail
[ "${SHIPYARD_FLEET_DEPLOY:-on}" = off ] && exit 0

action=""
action_file=""
if [ "$#" -ne 0 ]; then
  if [ "$#" -ne 2 ] || { [ "$1" != --force-overwrite ] && [ "$1" != --retire-hot-patch ]; } || ! [[ "$2" =~ ^[a-zA-Z0-9_][a-zA-Z0-9_.-]*$ ]]; then
    printf 'usage: %s [--force-overwrite FILE | --retire-hot-patch FILE]\n' "$0" >&2
    exit 2
  fi
  action=$1
  action_file=$2
fi

root="${FLEET_DEPLOY_ROOT:-$HOME/.local/share/shipyard-steward/deploy}"
log="${FLEET_DEPLOY_LOG:-$HOME/Library/Logs/shipyard-steward-tick/summary.log}"
interval="${FLEET_DEPLOY_INTERVAL_S:-600}"
shipyard_remote="${FLEET_DEPLOY_SHIPYARD_REMOTE:-git@github.com:danielraffel/Shipyard.git}"
handbook_remote="${FLEET_DEPLOY_HANDBOOK_REMOTE:-git@github.com:danielraffel/fleet-handbook.git}"
tick_dest="${FLEET_DEPLOY_TICK_DEST:-$HOME/.local/libexec/shipyard-steward-tick.sh}"
self_dest="${FLEET_DEPLOY_SELF_DEST:-$HOME/.local/libexec/shipyard-fleet-deploy.sh}"
keep_backups="${FLEET_DEPLOY_KEEP_BACKUPS:-5}"
launcher_staged="${FLEET_DEPLOY_LAUNCHER_STAGED:-$HOME/.local/share/shipyard/launcher/staged/ShipyardLauncher.app}"
launcher_dest="${FLEET_DEPLOY_LAUNCHER_DEST:-$HOME/.local/libexec/ShipyardLauncher.app}"
export GIT_SSH_COMMAND="${GIT_SSH_COMMAND:-ssh -o BatchMode=yes -o ConnectTimeout=15}"
stamp=$(date -u +%Y%m%dT%H%M%SZ)

say() { echo "$stamp fleet-deploy $*" >> "$log" 2>/dev/null || true; }

if ! mkdir -p "$root" 2>/dev/null; then
  [ -z "$action_file" ] && exit 0
  printf 'fleet-deploy could not create the deploy directory\n' >&2
  exit 2
fi
now=$(date +%s)
last=$(cat "$root/last-run" 2>/dev/null || echo 0)
case "$last" in ''|*[!0-9]*) last=0 ;; esac
[ -z "$action_file" ] && [ $((now - last)) -lt "$interval" ] && exit 0
if ! mkdir "$root/lock" 2>/dev/null; then
  [ -z "$action_file" ] && exit 0
  printf 'fleet-deploy could not acquire the deploy lock\n' >&2
  exit 2
fi
trap 'rmdir "$root/lock" 2>/dev/null' EXIT
echo "$now" > "$root/last-run"

# sync_clone NAME REMOTE: a private clone at origin/main, detached. Prints HEAD.
sync_clone() {
  local dir="$root/$1"
  if [ ! -d "$dir/.git" ]; then
    git clone -q "$2" "$dir" >/dev/null 2>&1 || return 1
  fi
  git -C "$dir" fetch -q origin main >/dev/null 2>&1 || return 1
  git -C "$dir" checkout -q --detach --force origin/main >/dev/null 2>&1 || return 1
  git -C "$dir" rev-parse --short=12 HEAD
}

prune_backups() {
  local dest=$1 n=0 f
  for f in $(ls -1t "$dest".bak-* 2>/dev/null); do
    n=$((n + 1))
    [ "$n" -gt "$keep_backups" ] && rm -f "$f"
  done
}

# install_file UNIT SRC DEST REV: bash -n, then atomic replace with a backup.
install_file() {
  local unit=$1 src=$2 dest=$3 rev=$4 tmp
  if [ ! -f "$src" ]; then say "unit=$unit refused rev=$rev reason=source_missing"; return 0; fi
  if [ -f "$dest" ] && cmp -s "$src" "$dest"; then return 0; fi
  if ! bash -n "$src" 2>/dev/null; then say "unit=$unit refused rev=$rev reason=syntax"; return 0; fi
  mkdir -p "$(dirname "$dest")" 2>/dev/null || { say "unit=$unit refused rev=$rev reason=dest_dir"; return 0; }
  tmp="$dest.tmp.$$"
  if ! cp "$src" "$tmp" || ! chmod 0755 "$tmp"; then
    rm -f "$tmp"; say "unit=$unit refused rev=$rev reason=copy"; return 0
  fi
  [ -f "$dest" ] && cp -p "$dest" "$dest.bak-$stamp" 2>/dev/null
  if ! mv -f "$tmp" "$dest"; then
    rm -f "$tmp"; say "unit=$unit refused rev=$rev reason=install"; return 0
  fi
  prune_backups "$dest"
  say "unit=$unit installed rev=$rev dest=$dest"
}

# bounded SECONDS CMD...: CMD's stdout and exit status; killed and exit 124
# after SECONDS, so a hung launcher or check can never hold the deploy lock.
bounded() {
  /usr/bin/python3 -c '
import math, os, signal, subprocess, sys

def reap_killed(proc):
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    proc.communicate()

try:
    timeout = float(sys.argv[1])
    if not math.isfinite(timeout) or timeout <= 0:
        raise ValueError
except (TypeError, ValueError, OverflowError):
    sys.exit(125)

proc = None
try:
    proc = subprocess.Popen(sys.argv[2:], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                            stdin=subprocess.DEVNULL, start_new_session=True)
    try:
        out, _ = proc.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        reap_killed(proc)
        sys.exit(124)
except OSError:
    if proc is not None:
        reap_killed(proc)
    sys.exit(126)
except Exception:
    if proc is not None:
        reap_killed(proc)
    sys.exit(125)
sys.stdout.buffer.write(out)
sys.exit(proc.returncode)
' "$@"
}
launcher_timeout="${FLEET_DEPLOY_LAUNCHER_TIMEOUT_S:-45}"
launcher_floor="$root/launcher.version-floor"

# launcher_version BUNDLE: its integer CFBundleVersion, or nothing.
launcher_version() {
  bounded "$launcher_timeout" /usr/bin/python3 "$root/Shipyard/tools/shipyard-launcher/shipyard-launcher-check" --bundle-version "$1"
}

# say_once UNIT LINE: log a standing state (nothing staged, already current, a
# refusal) once when it changes, not on every run.
say_once() {
  local file="$root/$1.state"
  [ "$(cat "$file" 2>/dev/null)" = "$2" ] && return 0
  printf '%s\n' "$2" > "$file"
  say "$2"
}

# install_launcher REV: ShipyardLauncher.app (tools/shipyard-launcher/README.md).
# It is built, signed and notarized on the maintainer's Mac, never here, and
# staged on this host by hand. A staged bundle is installed only when
# shipyard-launcher-check --verify-bundle accepts it: Developer ID signed by
# the pinned team, with the launcher's bundle identifier, and
# notarized. The copy is verified again before it replaces the installed
# bundle, and the previous bundle is kept as <dest>.bak-<stamp>. Installing
# alone never routes anything: activate_launcher below activates only once the
# owner's Full Disk Access grant is in place.
install_launcher() {
  local rev=$1 check="$root/Shipyard/tools/shipyard-launcher/shipyard-launcher-check" tmp out
  [ "$(uname -s)" = Darwin ] || return 0
  if [ ! -d "$launcher_staged" ]; then
    say_once launcher "unit=launcher absent staged=$launcher_staged"
    return 0
  fi
  if [ -d "$launcher_dest" ] && diff -rq "$launcher_staged" "$launcher_dest" >/dev/null 2>&1; then
    say_once launcher "unit=launcher current dest=$launcher_dest"
    return 0
  fi
  if ! out=$(bounded 180 /usr/bin/python3 "$check" --verify-bundle "$launcher_staged"); then
    say_once launcher "unit=launcher refused rev=$rev reason=$(printf '%s' "$out" | head -c 200 | tr '\n' ' ')"
    return 0
  fi
  # Never downgrade: the staged CFBundleVersion must be at least the installed
  # one and the highest this host ever installed (launcher.version-floor).
  local staged_v installed_v floor
  staged_v=$(launcher_version "$launcher_staged") || staged_v=""
  floor=$(cat "$launcher_floor" 2>/dev/null || echo 0)
  case "$floor" in ''|*[!0-9]*) floor=0 ;; esac
  if [ -d "$launcher_dest" ]; then
    installed_v=$(launcher_version "$launcher_dest") || installed_v=""
    case "$installed_v" in ''|*[!0-9]*) ;; *) [ "$installed_v" -gt "$floor" ] && floor=$installed_v ;; esac
  fi
  case "$staged_v" in
    ''|*[!0-9]*) say_once launcher "unit=launcher refused rev=$rev reason=staged_version_unreadable"; return 0 ;;
  esac
  if [ "$staged_v" -lt "$floor" ]; then
    say_once launcher "unit=launcher refused rev=$rev reason=downgrade staged=$staged_v installed_floor=$floor"
    return 0
  fi
  tmp="$launcher_dest.tmp.$$"
  if ! mkdir -p "$(dirname "$launcher_dest")" || ! ditto "$launcher_staged" "$tmp" \
    || ! bounded 180 /usr/bin/python3 "$check" --verify-bundle "$tmp" >/dev/null 2>&1; then
    rm -rf "$tmp"; say "unit=launcher refused rev=$rev reason=copy"; return 0
  fi
  if [ -d "$launcher_dest" ] && ! mv "$launcher_dest" "$launcher_dest.bak-$stamp"; then
    rm -rf "$tmp"; say "unit=launcher refused rev=$rev reason=backup"; return 0
  fi
  if ! mv "$tmp" "$launcher_dest"; then
    [ -d "$launcher_dest.bak-$stamp" ] && mv "$launcher_dest.bak-$stamp" "$launcher_dest"
    rm -rf "$tmp"; say "unit=launcher refused rev=$rev reason=install"; return 0
  fi
  local n=0 old
  for old in $(ls -1dt "$launcher_dest".bak-* 2>/dev/null); do
    n=$((n + 1))
    [ "$n" -gt "$keep_backups" ] && rm -rf "$old"
  done
  printf '%s\n' "$staged_v" > "$launcher_floor"
  say "unit=launcher installed rev=$rev version=$staged_v dest=$launcher_dest"
  printf '%s\n' "unit=launcher current dest=$launcher_dest" > "$root/launcher.state"
}

# activate_launcher: when the installed launcher is not active, try
# shipyard-launcher-check --activate. It writes the activation record only
# when the bundle verifies and the launcher already holds Full Disk Access
# (the owner's one-time grant); checking the grant never prompts. So a new or
# reinstalled bundle (a new cdhash) becomes active without anyone running a
# command, and a host without the grant just logs that it waits for it.
# SHIPYARD_LAUNCHER_AUTO_ACTIVATE=off turns it off.
activate_launcher() {
  local check="$root/Shipyard/tools/shipyard-launcher/shipyard-launcher-check"
  local exe="$launcher_dest/Contents/MacOS/shipyard-launcher" out why
  [ "$(uname -s)" = Darwin ] || return 0
  [ "${SHIPYARD_LAUNCHER_AUTO_ACTIVATE:-on}" = off ] && return 0
  [ -x "$exe" ] || return 0
  # Never activate a bundle older than the highest version this host installed.
  local installed_v floor
  installed_v=$(launcher_version "$launcher_dest") || installed_v=""
  floor=$(cat "$launcher_floor" 2>/dev/null || echo 0)
  case "$floor" in ''|*[!0-9]*) floor=0 ;; esac
  case "$installed_v" in
    ''|*[!0-9]*) say_once launcher-activation "unit=launcher-activation waiting reason=installed_version_unreadable"; return 0 ;;
  esac
  if [ "$installed_v" -lt "$floor" ]; then
    say_once launcher-activation "unit=launcher-activation waiting reason=downgraded installed=$installed_v floor=$floor"
    return 0
  fi
  if [ "$(bounded "$launcher_timeout" "$exe" --launcher-active | /usr/bin/python3 -c '
import json, sys
try:
    print(json.load(sys.stdin).get("active") is True)
except (ValueError, AttributeError):
    print(False)
' 2>/dev/null)" = True ]; then
    say_once launcher-activation "unit=launcher-activation active"
    return 0
  fi
  # Room for the check tool's 120 s access wait plus its codesign and spctl calls.
  if out=$(bounded 300 /usr/bin/python3 "$check" --activate --json); then
    say "unit=launcher-activation activated"
    printf '%s\n' "unit=launcher-activation active" > "$root/launcher-activation.state"
    return 0
  fi
  why=$(printf '%s' "$out" | /usr/bin/python3 -c '
import json, sys
try:
    report = json.load(sys.stdin)
except ValueError:
    print("unreadable"); sys.exit(0)
failed = [name + "=" + str(check.get("state", "fail")) for name, check in report.get("checks", {}).items() if not check.get("ok")]
print(",".join(failed) or report.get("activation", "unknown"))
' 2>/dev/null)
  say_once launcher-activation "unit=launcher-activation waiting reason=${why:-unknown}"
}

# bind_tick: record the SHA-256 of the installed steward tick in the launcher's
# activation record, so the launcher runs it under its identity. The check
# tool binds only when the installed file is byte-identical to the tick on
# main that this script installs; any other content stays unbound, and the
# launcher then hands the tick to plain /bin/bash (launcher-script-mismatch).
bind_tick() {
  local check="$root/Shipyard/tools/shipyard-launcher/shipyard-launcher-check" out
  [ "$(uname -s)" = Darwin ] || return 0
  [ -f "$HOME/.local/share/shipyard/launcher/activation.json" ] || return 0
  if out=$(bounded 60 /usr/bin/python3 "$check" --bind-script \
      "steward-tick=$root/Shipyard/tools/steward-tick/shipyard-steward-tick.sh"); then
    case "$out" in
      bound*) say "unit=launcher-bind $out" ;;
      *) say_once launcher-bind "unit=launcher-bind current" ;;
    esac
  else
    say_once launcher-bind "unit=launcher-bind refused reason=installed tick differs from main or no record"
  fi
}

install_pass_runner() {
  /usr/bin/python3 - "$root" "$log" "$stamp" "$1" "$action" "$action_file" <<'PYPASS'
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile

root, log = map(Path, sys.argv[1:3])
stamp, rev, action, target = sys.argv[3:]
force = target if action == "--force-overwrite" else ""
retire = target if action == "--retire-hot-patch" else ""
repo = root / "fleet-handbook"
source = repo / "scripts/pass-runner"
live = Path(os.environ.get("FLEET_PASS_LIVE") or Path.home() / ".local/share/shipyard-steward/pass-runner")
manifest = live / ".fleet-deploy.json"
active = live / ".fleet-deploy-active"
generation_prefix = ".fleet-deploy-generation-"
migration = root / "pass-runner.migrated"
revision = root / "pass-runner.rev"
installer = ["bash", "scripts/install-pass-runner.sh"]
try:
    pass_runner_timeout = float(os.environ.get("FLEET_DEPLOY_PASS_RUNNER_TIMEOUT_S", "900"))
except ValueError:
    raise ValueError("invalid FLEET_DEPLOY_PASS_RUNNER_TIMEOUT_S")
if pass_runner_timeout <= 0:
    raise ValueError("FLEET_DEPLOY_PASS_RUNNER_TIMEOUT_S must be positive")


def log_line(message, visible=False):
    line = f"{stamp} fleet-deploy {message}"
    try:
        with log.open("a") as out:
            print(line, file=out)
    except OSError:
        visible = True
    if visible:
        print(line, file=sys.stderr)


def run_pass_runner(command, **kwargs):
    try:
        return subprocess.run(command, timeout=pass_runner_timeout, **kwargs)
    except subprocess.TimeoutExpired as error:
        raise TimeoutError(
            f"pass-runner command timed out after {pass_runner_timeout:g}s: {command}"
        ) from error


def sha(path):
    try:
        mode = path.lstat().st_mode
    except FileNotFoundError:
        return None
    if not stat.S_ISREG(mode):
        raise ValueError(f"expected a regular file at {path}")
    return hashlib.sha256(path.read_bytes()).hexdigest()


link_prefix = "symlink:"


def live_fingerprint(path):
    if path.is_symlink():
        return link_prefix + os.readlink(path)
    return sha(path)


def is_link(fingerprint):
    return fingerprint is not None and fingerprint.startswith(link_prefix)


def write_atomic(path, content):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as out:
        temp = Path(out.name)
        try:
            out.write(content)
            out.close()
            temp.replace(path)
        finally:
            temp.unlink(missing_ok=True)


def active_generation():
    if not active.is_symlink():
        if active.exists():
            raise ValueError(f"expected a generation link at {active}")
        return None
    name = os.readlink(active)
    if not re.fullmatch(re.escape(generation_prefix) + r"[a-zA-Z0-9_]+", name):
        raise ValueError(f"invalid pass-runner generation: {name}")
    path = live / name
    if path.is_symlink() or not path.is_dir():
        raise ValueError(f"missing pass-runner generation: {path}")
    return path


def live_file(name):
    path = live / name
    if path.is_symlink() and os.readlink(path) == f"{active.name}/{name}":
        return active / name
    return path


def set_link(path, target):
    with tempfile.TemporaryDirectory(prefix=".fleet-deploy-link-", dir=live) as tmp:
        link = Path(tmp) / "link"
        link.symlink_to(target)
        link.replace(path)


def manifest_bytes(state):
    return (json.dumps(state, sort_keys=True, indent=2) + "\n").encode()


def new_generation():
    return Path(tempfile.mkdtemp(prefix=generation_prefix, dir=live))


def publish(candidate, generation, snapshot, recorded, baseline):
    if recorded is None:
        write_atomic(manifest, manifest_bytes(baseline))
    if not migration.exists():
        write_atomic(migration, b"1\n")

    if generation is None:
        generation = new_generation()
        generation.chmod(stat.S_IMODE(live.stat().st_mode))
        set_link(active, generation.name)

    # Each alias serves the old entry until the generation pointer moves.
    snapshot = snapshot.copy()
    for name, before in snapshot.items():
        path = live / name
        backing = live_file(name)
        if live_fingerprint(backing) != before:
            raise ValueError(f"pass-runner file changed during deploy: {name}")
        if backing != path or (is_link(before) and not (candidate / name).exists()):
            continue
        if before is None:
            if not (candidate / name).exists():
                continue
            (generation / name).unlink(missing_ok=True)
        elif is_link(before):
            link_target = before[len(link_prefix):]
            if not os.path.isabs(link_target):
                link_target = "../" + link_target
            set_link(generation / name, link_target)
            snapshot[name] = link_prefix + link_target
        else:
            with tempfile.TemporaryDirectory(prefix=".fleet-deploy-link-", dir=live) as tmp:
                entry = Path(tmp) / name
                os.link(path, entry)
                entry.replace(generation / name)
        set_link(path, f"{active.name}/{name}")
    if live_file(manifest.name) == manifest:
        shutil.copy2(manifest, generation / manifest.name)
        set_link(manifest, f"{active.name}/{manifest.name}")
    for name, before in snapshot.items():
        if live_fingerprint(live_file(name)) != before:
            raise ValueError(f"pass-runner file changed during deploy: {name}")
    candidate.chmod(stat.S_IMODE(live.stat().st_mode))
    set_link(active, candidate.name)


def deploy():
    if live.is_symlink() or not live.is_dir():
        raise ValueError(f"expected a pass-runner live directory at {live}")
    generation = active_generation()
    recorded = sha(live_file(manifest.name))
    if recorded is None and (migration.exists() or generation is not None):
        raise ValueError(f"pass-runner manifest missing after migration: {manifest}; restore a verified backup")
    previous = revision.read_text().strip() if revision.exists() else ""
    listing = run_pass_runner([*installer, "--print-lists"], cwd=repo, capture_output=True, text=True, check=True)
    files = [line[6:] for line in listing.stdout.splitlines() if line.startswith("FILES ")]
    valid_name = r"[a-zA-Z0-9_][a-zA-Z0-9_.-]*"
    if not files or len(files) != len(set(files)) or any(not re.fullmatch(valid_name, name) for name in files):
        raise ValueError("invalid pass-runner install list")
    if force and force not in files:
        raise ValueError(f"--force-overwrite target is absent from the install list: {force}")

    sources = {name: sha(source / name) for name in files}
    if None in sources.values():
        raise ValueError("pass-runner install list contains a missing source")
    state = {"installed": {}, "hot_patches": {}, "pending": {}}
    if recorded is not None:
        state = json.loads(live_file(manifest.name).read_text())
        if not isinstance(state, dict) or any(
            not isinstance(state.get(key), dict)
            or any(not re.fullmatch(valid_name, name) for name in state[key])
            for key in ("installed", "hot_patches", "pending")
        ):
            raise ValueError("invalid pass-runner manifest")
        previous = state.get("revision", previous)
        if any(not isinstance(note, dict) for note in state["hot_patches"].values()):
            raise ValueError("invalid pass-runner hot-patch notes")
    if previous and (not isinstance(previous, str) or not re.fullmatch(r"[0-9a-f]{12,64}", previous)):
        raise ValueError("invalid previous pass-runner revision")
    installed, hot_patches, pending = (state[key] for key in ("installed", "hot_patches", "pending"))
    if recorded is None and previous:
        old_files = subprocess.check_output(
            ["git", "ls-tree", "--name-only", f"{previous}:scripts/pass-runner"], cwd=repo, text=True
        ).splitlines()
        for name in sources.keys() & set(old_files):
            old = subprocess.check_output(["git", "show", f"{previous}:scripts/pass-runner/{name}"], cwd=repo)
            installed[name] = hashlib.sha256(old).hexdigest()

    snapshot = {name: live_fingerprint(live_file(name)) for name in dict.fromkeys([*files, *installed, *hot_patches])}
    if retire and (retire in sources or retire not in hot_patches or snapshot[retire] is not None):
        raise ValueError(f"--retire-hot-patch requires an incident with no upstream or live file: {retire}")

    if recorded is None and not previous:
        installed.update({name: have for name, have in snapshot.items() if have is not None})
        hot_patches.update({name: {"live": have, "source": sources[name], "baseline_unverified": True}
                            for name, have in snapshot.items() if have is not None and have != sources[name]})
        content = manifest_bytes(state)
        write_atomic(manifest, content)
        recorded = hashlib.sha256(content).hexdigest()
        write_atomic(migration, b"1\n")

    changes, preserved = {}, {}
    for name, have in snapshot.items():
        want = sources.get(name)
        unverified = hot_patches.get(name, {}).get("baseline_unverified", False)
        if name == retire:
            installed.pop(name, None)
        elif want is None:
            if name in hot_patches or (have is not None and have != installed.get(name)):
                preserved[name] = {"live": have, "source": None}
        elif have == want:
            installed[name] = want
        elif (have is None or name == force or (not is_link(have)
              and (have == pending.get(name) or (not unverified and have == installed.get(name))))):
            changes[name] = have
        else:
            preserved[name] = {"live": have, "source": want}
        if unverified and name in preserved:
            preserved[name]["baseline_unverified"] = True
    state["hot_patches"] = preserved
    state["pending"] = {}

    def notes(published):
        if published:
            for name in sorted(hot_patches.keys() - preserved.keys()):
                log_line(f"hot-patch cleared {name}")
        for name, note in preserved.items():
            detail = f"hot-patch preserved {name} live={note['live'] or 'missing'} source={note['source'] or 'removed'}"
            log_line(detail)
            log_line(f"INCIDENT {detail}", visible=True)

    needs_alias = any(have is not None and not is_link(have)
                      and live_file(name) == live / name for name, have in snapshot.items())
    if rev == previous and not changes and not retire and not needs_alias and live_file(manifest.name) != manifest:
        content = manifest_bytes(state)
        if sha(live_file(manifest.name)) != recorded:
            raise ValueError(f"pass-runner manifest changed during deploy: {manifest}")
        if hashlib.sha256(content).hexdigest() != recorded:
            write_atomic(live_file(manifest.name), content)
        if not revision.exists() or revision.read_text().strip() != rev:
            write_atomic(revision, f"{rev}\n".encode())
        notes(published=True)
        return 1 if preserved else 0

    out = root / f"pass-runner-install-{stamp}.log"
    baseline = {**state, "installed": installed.copy(), "hot_patches": hot_patches, "pending": pending}
    candidate = new_generation()
    try:
        with tempfile.TemporaryDirectory(prefix="pass-runner-stage-", dir=root) as stage_dir, out.open("w") as output:
            stage = Path(stage_dir)
            try:
                run = run_pass_runner(installer, cwd=repo,
                                      env={**os.environ, "FLEET_PASS_LIVE": stage_dir},
                                      stdout=output, stderr=subprocess.STDOUT)
            except TimeoutError as error:
                log_line(f"unit=pass-runner refused rev={rev} reason=timeout detail={error}", visible=True)
                notes(published=False)
                return 1 if preserved or action else 0
            if run.returncode:
                log_line(f"unit=pass-runner refused rev={rev} rc={run.returncode} installed={previous or 'none'} log={out}")
                notes(published=False)
                return 1 if preserved or action else 0
            if any(sha(stage / name) != want for name, want in sources.items()):
                raise ValueError(f"staged pass-runner files differ from source, log={out}")
            expected = {}
            for name, before in snapshot.items():
                backing = live_file(name)
                if live_fingerprint(backing) != before:
                    raise ValueError(f"pass-runner file changed during deploy: {name}")
                if name in changes:
                    shutil.copy2(stage / name, candidate / name)
                    installed[name] = expected[name] = sources[name]
                elif before is not None and (not is_link(before) or backing != live / name):
                    shutil.copy2(backing, candidate / name, follow_symlinks=False)
                    expected[name] = before
            if expected != sources:
                validation = stage / "validation"
                subprocess.run(["git", "clone", "-q", "--shared", str(repo.resolve()), str(validation)],
                               stdout=output, stderr=subprocess.STDOUT, check=True)
                test_source = validation / "scripts/pass-runner"
                for entry in candidate.iterdir():
                    if not entry.is_symlink():
                        shutil.copy2(entry, test_source / entry.name)
                output.flush()
                run = run_pass_runner([*installer, "--self-test-only"], cwd=validation,
                                      env={**os.environ, "FLEET_PASS_LIVE": stage_dir},
                                      stdout=output, stderr=subprocess.STDOUT)
                if run.returncode:
                    notes(published=False)
                    raise ValueError(f"assembled pass-runner self-test failed, log={out}")

            smoke = stage / "installed"
            smoke.mkdir()
            for entry in candidate.iterdir():
                if not entry.is_symlink():
                    shutil.copy2(entry, smoke / entry.name)
            smoke_home = stage / "smoke-home"
            smoke_home.mkdir()
            smoke_env = {**os.environ, "HOME": str(smoke_home), "FLEET_PASS_LIVE": str(smoke),
                         "STATE_DIR": str(smoke_home / "state"),
                         "FLEET_PASS_STATE": str(smoke_home / "state"),
                         "FLEET_PASS_LOGDIR": str(smoke_home / "logs"),
                         "FLEET_SESSION_ROOT": str(smoke_home / "sessions")}
            smoke_env.pop("PYTHONPATH", None)
            for path in ("state", "logs", "sessions"):
                (smoke_home / path).mkdir()
            run = run_pass_runner(["bash", "fleet-pass.sh", "--selftest"], cwd=smoke,
                                  env=smoke_env, capture_output=True, text=True)
            output.write(run.stdout + run.stderr)
            if run.returncode or run.stdout.splitlines()[-1:] != ["SELFTEST OK"]:
                notes(published=False)
                raise ValueError(f"installed pass-runner smoke test failed, log={out}")

            if ({entry.name for entry in candidate.iterdir()} != set(expected)
                    or any(live_fingerprint(candidate / name) != want for name, want in expected.items())):
                raise ValueError(f"assembled pass-runner files changed during validation, log={out}")
            if sha(live_file(manifest.name)) != recorded:
                raise ValueError(f"pass-runner manifest changed during deploy: {manifest}")
            for name, before in changes.items():
                if before is not None and not is_link(before):
                    backup = live / f"{name}.bak-{stamp}"
                    if backup.exists():
                        with tempfile.NamedTemporaryFile(prefix=backup.name + "-", dir=live, delete=False) as unique:
                            backup = Path(unique.name)
                    shutil.copy2(live_file(name), backup)
            state["revision"] = rev
            write_atomic(candidate / manifest.name, manifest_bytes(state))
            publish(candidate, generation, snapshot, recorded, baseline)
        write_atomic(revision, f"{rev}\n".encode())
        if force in changes:
            log_line(f"pass-runner overwritten {force} live={changes[force]} source={sources[force]} reason=--force-overwrite")
        log_line(f"unit=pass-runner installed rev={rev} from={previous or 'none'}")
        notes(published=True)
    finally:
        current = active_generation()
        if candidate != current:
            shutil.rmtree(candidate)
        else:
            backups = sorted((p for p in live.glob(generation_prefix + "*")
                              if p != current and p.is_dir() and not p.is_symlink()),
                             key=lambda p: p.stat().st_mtime_ns, reverse=True)
            for old in backups[5:]:
                shutil.rmtree(old)
        logs = sorted(root.glob("pass-runner-install-*.log"), reverse=True)
        for old_log in logs[20:]:
            old_log.unlink()
    return 1 if preserved else 0


try:
    sys.exit(deploy())
except (OSError, ValueError, subprocess.CalledProcessError) as error:
    log_line(f"INCIDENT unit=pass-runner refused rev={rev} reason={error}", visible=True)
    sys.exit(2)
PYPASS
}

if rev=$(sync_clone Shipyard "$shipyard_remote"); then
  install_file tick "$root/Shipyard/tools/steward-tick/shipyard-steward-tick.sh" "$tick_dest" "$rev"
  install_file deploy "$root/Shipyard/tools/fleet-deploy/fleet-deploy.sh" "$self_dest" "$rev"
  install_launcher "$rev"
  activate_launcher
  bind_tick
else
  say "unit=tick refused reason=fetch_failed"
fi

pass_status=0
if rev=$(sync_clone fleet-handbook "$handbook_remote"); then
  install_pass_runner "$rev" || pass_status=$?
else
  say "unit=pass-runner refused reason=fetch_failed"
  [ -z "$action_file" ] || pass_status=2
fi

# fleet-loop: the loop's modules are installed by a separate owner-step script, so
# a merged fix to them (2026-11-15: pair conflicts, m3 ran the 11-14 copy) never
# reached the host. Run that script when its inputs change, on a host that
# already has a fleet-loop config (the installer keeps it; its mode and webhook
# choices are read back from the host, never defaulted). Last, because the
# installer waits for a running pre-queue worker; the wait is bounded here.
fleet_loop_cfg="${FLEET_DEPLOY_FLEET_LOOP_CONFIG:-$HOME/.config/fleet-loop/config.json}"
fleet_loop_webhook="${FLEET_DEPLOY_FLEET_LOOP_WEBHOOK_PLIST:-$HOME/Library/LaunchAgents/com.danielraffel.fleet-loop.webhook.plist}"
fleet_loop_timeout="${FLEET_DEPLOY_FLEET_LOOP_TIMEOUT_S:-2400}"
if [ "${FLEET_DEPLOY_FLEET_LOOP:-on}" != off ] && [ -f "$root/fleet-handbook/scripts/fleet-loop/install-fleet-loop.sh" ] \
   && [ -f "$fleet_loop_cfg" ]; then
  hb="$root/fleet-handbook"
  want=$(printf '%s:%s' "$(git -C "$hb" rev-parse HEAD:scripts/fleet-loop 2>/dev/null)" \
         "$(git -C "$hb" rev-parse HEAD:scripts/pass-runner/pr_trust.py 2>/dev/null)")
  have=$(cat "$root/fleet-loop.rev" 2>/dev/null || echo none)
  if [ "$want" != "$have" ]; then
    # Validate the role and return only a single safe hostname for a backup.
    host=$(/usr/bin/python3 - "$fleet_loop_cfg" <<'PYCONFIG' 2>/dev/null
import json, re, sys
with open(sys.argv[1]) as f:
    c = json.load(f)
if not isinstance(c, dict) or c.get("mode") not in ("primary", "backup"):
    sys.exit(1)
if c["mode"] == "backup":
    host = c.get("primary_host")
    if not isinstance(host, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", host):
        sys.exit(1)
    print(host)
PYCONFIG
    ) || host="__unreadable__"
    if [ "$host" = "__unreadable__" ]; then
      say "unit=fleet-loop refused reason=config_unreadable"
    else
      args=()
      [ -n "$host" ] && args+=(--backup-for "$host")
      [ -f "$fleet_loop_webhook" ] && args+=(--webhook)
      out="$root/fleet-loop-install-$stamp.log"
      export OUT="$out"
      bounded "$fleet_loop_timeout" /bin/bash -c 'cd "$1" && shift && bash scripts/fleet-loop/install-fleet-loop.sh "$@" >"$OUT" 2>&1' \
        _ "$hb" ${args[@]+"${args[@]}"} >/dev/null 2>&1
      rc=$?
      if [ "$rc" = 0 ]; then
        echo "$want" > "$root/fleet-loop.rev"
        say "unit=fleet-loop installed rev=$(git -C "$hb" rev-parse --short=12 HEAD) args=[${args[*]-}]"
      else
        say "unit=fleet-loop refused rc=$rc log=$out"
      fi
      for f in $(ls -1t "$root"/fleet-loop-install-*.log 2>/dev/null | tail -n +21); do rm -f "$f"; done
    fi
  fi
fi
exit "$pass_status"
