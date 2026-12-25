from __future__ import annotations

import os
from pathlib import Path
import plistlib
import subprocess
import sys
import tempfile
import unittest

INSTALLER = Path(__file__).with_name("install_steward_tick_agent.py")
LABEL = "com.danielraffel.shipyard.steward-tick"

# `print` answers from $STATE, which `bootout` and `bootstrap` change.
# `bootstrap` fails while $FAIL holds a count above zero. The command named in
# $HANG gives no answer.
LAUNCHCTL = r"""#!/bin/sh
echo "$*" >> "$CALLS"
[ "$1" != "$(cat "$HANG")" ] || exec sleep 30
case "$1" in
  print)
    case "$(cat "$STATE")" in
      absent) exit 113 ;;
      unclear) exit 125 ;;
      running) printf 'gui = {\n\tstate = running\n\tpid = 42\n}\n' ;;
      idle) printf 'gui = {\n\tstate = not running\n\tendpoints = {\n\t\tstate = running\n\t}\n}\n' ;;
    esac ;;
  bootout) echo absent > "$STATE" ;;
  bootstrap)
    left=$(cat "$FAIL"); [ "$left" -gt 0 ] || { echo idle > "$STATE"; exit 0; }
    echo $((left - 1)) > "$FAIL"; echo "Bootstrap failed: 5" >&2; exit 5 ;;
esac
"""


class InstallStewardTickAgentTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.home = root / "home"
        self.plist = self.home / "Library/LaunchAgents" / f"{LABEL}.plist"
        self.plist.parent.mkdir(parents=True)
        self.tick = self.home / ".local/libexec/shipyard-steward-tick.sh"
        self.tick.parent.mkdir(parents=True)
        self.tick.write_text("#!/bin/bash\n")
        self.calls, self.state, self.fail = root / "calls", root / "state", root / "fail"
        self.hang = root / "hang"
        self.hang.write_text("nothing")
        self.calls.write_text("")
        self.state.write_text("idle")
        self.fail.write_text("0")
        fake = root / "launchctl"
        fake.write_text(LAUNCHCTL)
        fake.chmod(0o755)
        self.env = {**os.environ, "HOME": str(self.home), "SHIPYARD_LAUNCHCTL_BIN": str(fake),
                    "CALLS": str(self.calls), "STATE": str(self.state), "FAIL": str(self.fail),
                    "HANG": str(self.hang), "SHIPYARD_LAUNCHCTL_LIMIT_S": "1"}

    def run_installer(self, *args: str) -> subprocess.CompletedProcess:
        return subprocess.run([sys.executable, str(INSTALLER), *args], env=self.env,
                              capture_output=True, text=True, timeout=60)

    def by_hand(self, **extra) -> bytes:
        """The agent as it was first written by hand, without ProcessType."""
        agent = {"Label": LABEL, "ProgramArguments": ["/bin/bash", str(self.tick)],
                 "EnvironmentVariables": {"HOME": str(self.home)}, "RunAtLoad": True,
                 "StartInterval": 180, **extra}
        self.plist.write_bytes(plistlib.dumps(agent))
        return self.plist.read_bytes()

    def backups(self) -> list[Path]:
        return list(self.plist.parent.glob(f"{LABEL}.plist.bak-*"))

    def reloads(self) -> list[str]:
        return [line.split()[0] for line in self.calls.read_text().splitlines()
                if not line.startswith("print")]

    def test_default_changes_nothing(self) -> None:
        old = self.by_hand()
        done = self.run_installer()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("+\t<string>Interactive</string>", done.stdout)
        self.assertEqual(self.plist.read_bytes(), old)
        self.assertEqual(self.reloads(), [])

    def test_install_sets_the_priority_and_keeps_interval_and_switches(self) -> None:
        old = self.by_hand(EnvironmentVariables={"HOME": "/old", "SHIPYARD_STEWARD_PARALLEL": "1"})
        done = self.run_installer("--install")
        self.assertEqual(done.returncode, 0, done.stderr)
        agent = plistlib.loads(self.plist.read_bytes())
        self.assertEqual(agent["ProcessType"], "Interactive")
        self.assertEqual(agent["StartInterval"], 180)
        self.assertEqual(agent["EnvironmentVariables"],
                         {"HOME": str(self.home), "SHIPYARD_STEWARD_PARALLEL": "1"})
        self.assertEqual([p.read_bytes() for p in self.backups()], [old])
        self.assertEqual(self.reloads(), ["bootout", "bootstrap"])

        again = self.run_installer("--install")
        self.assertIn("current", again.stdout)
        self.assertEqual(self.reloads(), ["bootout", "bootstrap"])

    def test_a_first_install_needs_no_earlier_agent(self) -> None:
        self.state.write_text("absent")
        done = self.run_installer("--install")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(plistlib.loads(self.plist.read_bytes())["StartInterval"], 120)
        self.assertEqual(self.backups(), [])

    def test_an_agent_that_is_right_but_not_loaded_is_loaded(self) -> None:
        self.assertEqual(self.run_installer("--install").returncode, 0)
        self.state.write_text("absent")
        self.calls.write_text("")
        self.assertIn("installed", self.run_installer("--install").stdout)
        self.assertIn("bootstrap", self.reloads())

    def test_a_running_tick_is_never_unloaded(self) -> None:
        old = self.by_hand()
        self.state.write_text("running")
        done = self.run_installer("--install", "--wait-secs", "1")
        self.assertEqual(done.returncode, 1)
        self.assertIn("a tick is running", done.stderr)
        self.assertEqual(self.plist.read_bytes(), old)
        self.assertEqual(self.reloads(), [])

    def test_the_old_agent_comes_back_when_launchd_refuses(self) -> None:
        old = self.by_hand()
        self.fail.write_text("5")
        done = self.run_installer("--install")
        self.assertEqual(done.returncode, 1)
        self.assertIn("the agent is loaded", done.stderr)
        self.assertEqual(self.plist.read_bytes(), old)

    def test_says_so_when_no_agent_is_loaded_at_the_end(self) -> None:
        old = self.by_hand()
        self.fail.write_text("99")
        done = self.run_installer("--install")
        self.assertEqual(done.returncode, 1)
        self.assertIn("NOT loaded", done.stderr)
        self.assertEqual(self.plist.read_bytes(), old)

    def test_an_unclear_answer_is_not_taken_for_an_idle_job(self) -> None:
        old = self.by_hand()
        for unclear in ("state", "hang"):
            with self.subTest(unclear):
                self.state.write_text("unclear" if unclear == "state" else "idle")
                self.hang.write_text("print" if unclear == "hang" else "nothing")
                done = self.run_installer("--install")
                self.assertEqual(done.returncode, 1)
                self.assertIn("does not say", done.stderr)
                self.assertEqual(self.plist.read_bytes(), old)
                self.assertEqual(self.reloads(), [])

    def test_a_hanging_launchctl_still_ends_with_an_attempt_to_load(self) -> None:
        self.by_hand()
        self.hang.write_text("bootout")
        done = self.run_installer("--install")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("warning: bootout: launchctl bootout gave no answer", done.stderr)
        self.assertEqual(self.reloads(), ["bootout", "bootstrap"])

        old = self.by_hand()
        self.hang.write_text("bootstrap")
        done = self.run_installer("--install")
        self.assertEqual(done.returncode, 1)
        self.assertNotIn("Traceback", done.stderr)
        self.assertIn("NOT loaded", done.stderr)
        self.assertEqual(self.plist.read_bytes(), old)

    def test_refuses_without_the_tick_script_or_with_an_unreadable_agent(self) -> None:
        self.plist.write_text("not a plist")
        done = self.run_installer("--install")
        self.assertEqual((done.returncode, self.plist.read_text()), (1, "not a plist"))
        self.plist.unlink()
        self.tick.unlink()
        self.assertEqual(self.run_installer("--install").returncode, 1)
        self.assertEqual(self.reloads(), [])


if __name__ == "__main__":
    unittest.main()
