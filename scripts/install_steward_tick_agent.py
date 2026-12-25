#!/usr/bin/env python3
"""Install the launchd agent that runs the steward tick.

Prints the change and does nothing else unless --install is given. The tick
script itself is installed and updated by tools/fleet-deploy.

ProcessType is Interactive on purpose. For a job with ProcessType Standard, or
without the key, launchd lowers the CPU priority to 20, while builds started
from a terminal or over ssh run at 31. On a host full of builds, unpacking a
fetch took 65 s instead of 5 s that way, and approved pull requests were not
queued.
"""
from __future__ import annotations

import argparse
import datetime
import difflib
import os
from pathlib import Path
import plistlib
import re
import subprocess
import sys
import tempfile
import time

LABEL = "com.danielraffel.shipyard.steward-tick"
LAUNCHCTL = os.environ.get("SHIPYARD_LAUNCHCTL_BIN", "/bin/launchctl")
LAUNCHCTL_LIMIT_S = float(os.environ.get("SHIPYARD_LAUNCHCTL_LIMIT_S", "60"))
NO_SUCH_SERVICE = 113
TIMED_OUT = 124


def wanted(home: Path, interval: int, installed: dict) -> dict:
    """The agent, keeping the host's own SHIPYARD_* switches."""
    log = str(home / "Library/Logs/shipyard-steward-tick/launchd.log")
    return {
        "Label": LABEL,
        "ProgramArguments": ["/bin/bash", str(home / ".local/libexec/shipyard-steward-tick.sh")],
        "EnvironmentVariables": {**installed.get("EnvironmentVariables", {}), "HOME": str(home)},
        "ProcessType": "Interactive",
        "RunAtLoad": True,
        "StartInterval": interval,
        "StandardOutPath": log,
        "StandardErrorPath": log,
    }


def launchctl(*args: str) -> subprocess.CompletedProcess:
    command = [LAUNCHCTL, *args]
    try:
        return subprocess.run(command, capture_output=True, text=True, timeout=LAUNCHCTL_LIMIT_S)
    except subprocess.TimeoutExpired:
        error = f"launchctl {args[0]} gave no answer in {LAUNCHCTL_LIMIT_S:.0f} s"
        return subprocess.CompletedProcess(command, TIMED_OUT, "", error)


def tick_state(service: str) -> str:
    """`absent`, `idle`, `running`, or `unknown` when launchd does not say."""
    shown = launchctl("print", service)
    if shown.returncode == NO_SUCH_SERVICE:
        return "absent"
    if shown.returncode != 0:
        return "unknown"
    # Only the service's own keys are indented by one tab.
    return "running" if re.search(r"(?m)^\t(?:pid = \d+|state = running)$", shown.stdout) else "idle"


def wait_until_idle(service: str, seconds: int) -> str:
    deadline = time.monotonic() + seconds
    while (state := tick_state(service)) in ("running", "unknown") and time.monotonic() < deadline:
        time.sleep(1)
    return state


def load(domain: str, plist: Path) -> str | None:
    """Load the agent; the error text when it is not loaded afterwards."""
    for attempt in range(5):
        done = launchctl("bootstrap", domain, str(plist))
        if done.returncode == 0:
            return None
        if done.returncode == TIMED_OUT:
            break
        # launchd may still be removing the old job.
        time.sleep(0.2 * (attempt + 1))
    return done.stderr.strip() or f"exit {done.returncode}"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--interval", type=int, help="seconds between ticks (default: keep, or 120)")
    parser.add_argument("--wait-secs", type=int, default=0,
                        help="wait this long for a running tick to end (default 0)")
    parser.add_argument("--install", action="store_true", help="write the agent and reload it")
    args = parser.parse_args()

    home = Path(os.environ["HOME"])
    plist = home / "Library/LaunchAgents" / f"{LABEL}.plist"
    installed: dict = {}
    if plist.exists():
        try:
            installed = plistlib.loads(plist.read_bytes())
        except (plistlib.InvalidFileException, ValueError) as error:
            print(f"refused: cannot read {plist}: {error}", file=sys.stderr)
            return 1
    interval = args.interval or installed.get("StartInterval", 120)
    if interval < 60:
        parser.error("--interval must be at least 60 seconds")
    agent = wanted(home, interval, installed)
    if not Path(agent["ProgramArguments"][1]).is_file():
        print("refused: the tick script is not installed; run tools/fleet-deploy first", file=sys.stderr)
        return 1

    domain = f"gui/{os.getuid()}"
    service = f"{domain}/{LABEL}"
    if installed == agent and tick_state(service) != "absent":
        print("current: nothing to change")
        return 0
    before = plistlib.dumps(installed).decode().splitlines() if installed else []
    print("\n".join(difflib.unified_diff(before, plistlib.dumps(agent).decode().splitlines(),
                                         "installed", "wanted", lineterm="", n=1)))
    if not args.install:
        print("dry run: pass --install to apply")
        return 0

    # Unloading the job ends a running tick, and with it a pass in the middle
    # of a mutation.
    state = wait_until_idle(service, args.wait_secs)
    if state == "running":
        print("refused: a tick is running; pass --wait-secs", file=sys.stderr)
        return 1
    if state == "unknown":
        print("refused: launchctl does not say whether a tick is running", file=sys.stderr)
        return 1
    old = plist.read_bytes() if installed else None
    plist.parent.mkdir(parents=True, exist_ok=True)
    if old is not None:
        stamp = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
        plist.with_name(f"{plist.name}.bak-{stamp}").write_bytes(old)
    write(plist, plistlib.dumps(agent))
    if state == "idle":
        unloaded = launchctl("bootout", service)
        if unloaded.returncode != 0:
            # Loading below still decides; it fails while the old job is there.
            print(f"warning: bootout: {unloaded.stderr.strip() or unloaded.returncode}", file=sys.stderr)
    error = load(domain, plist)
    if error is None:
        print(f"installed: {LABEL}, every {interval} s")
        return 0
    print(f"failed: {error}", file=sys.stderr)
    if old is not None:
        write(plist, old)
        load(domain, plist)
        print("the previous file is back", file=sys.stderr)
    loaded = {"absent": "NOT loaded: no steward tick will run",
              "unknown": "in an unknown state: check it with launchctl print"}
    print(f"the agent is {loaded.get(tick_state(service), 'loaded')}", file=sys.stderr)
    return 1


def write(path: Path, content: bytes) -> None:
    with tempfile.NamedTemporaryFile(dir=path.parent, prefix=f".{path.name}.", delete=False) as staged:
        staged.write(content)
    os.chmod(staged.name, 0o644)
    os.replace(staged.name, path)


if __name__ == "__main__":
    sys.exit(main())
