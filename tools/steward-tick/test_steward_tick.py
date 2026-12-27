import json
import os
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest
from pathlib import Path


SCRIPT = Path(__file__).with_name("shipyard-steward-tick.sh")
REQUEST_WAKE = SCRIPT.with_name("request-cold-wake.sh")


class StewardTickArchiveTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.home = Path(self.tmp.name)
        local = self.home / ".local" / "bin"
        clones = self.home / ".local" / "share" / "shipyard-steward" / "repo"
        local.mkdir(parents=True)
        clones.mkdir(parents=True)
        (clones / ".git").mkdir()
        (self.home / ".local" / "share" / "shipyard-steward" / "fleet-repos.txt").write_text("acme/repo\n")
        (local / "gh").write_text("#!/bin/bash\nexit 0\n")
        (local / "ghapp").write_text("#!/bin/bash\nif [ \"$1\" = api ]; then echo 1000; fi\n")
        (local / "shipyard").write_text(
            "#!/bin/bash\n"
            "if [ \"$1\" = --version ]; then echo 'shipyard 1.0'; exit 0; fi\n"
            "printf '%s\\n' '{\"repos\":[]}'\n"
        )
        (local / "timeout").write_text("#!/bin/bash\nshift\nexec \"$@\"\n")
        for path in local.iterdir():
            path.chmod(0o755)
        self.env = os.environ.copy()
        self.env.pop("SHIPYARD_STEWARD_CLONES_DIR", None)
        self.env.update(
            HOME=str(self.home),
            PATH=f"{local}:/usr/bin:/bin",
            SHIPYARD_STEWARD_INVARIANTS="0",
            # The release canary runs double-forked and detached, so it keeps
            # appending to summary.log after the tick exits and races the temp
            # dir cleanup ("Directory not empty"). Only the canary tests opt in.
            SHIPYARD_RELEASE_CANARY="off",
        )
        self.log_dir = self.home / "Library" / "Logs" / "shipyard-steward-tick"
        self.log_dir.mkdir(parents=True)

    def tearDown(self):
        self.tmp.cleanup()

    def run_tick(self, **env):
        current = self.env.copy()
        current.update(env)
        return subprocess.run(["bash", str(SCRIPT)], env=current, text=True, capture_output=True)

    def test_fleet_report_publish_is_disabled_without_issue_variable(self):
        result = self.run_tick()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("fleet-report", (self.log_dir / "summary.log").read_text())

    def test_fleet_report_publish_runs_after_steward_and_failure_is_non_fatal(self):
        events = self.home / "fleet-report-events"
        shipyard = self.home / ".local" / "bin" / "shipyard"
        shipyard.write_text(
            "#!/bin/bash\n"
            "if [ \"$1\" = --version ]; then echo 'shipyard 1.0'; exit 0; fi\n"
            "if [ \"$1\" = fleet-report ]; then\n"
            f"  echo fleet-report >> '{events}'\n"
            "  echo 'publish failed' >&2\n"
            "  exit 7\n"
            "fi\n"
            f"echo steward >> '{events}'\n"
            "printf '%s\\n' '{\"repos\":[]}'\n"
        )
        shipyard.chmod(0o755)

        result = self.run_tick(
            SHIPYARD_FLEET_REPORT_ISSUE="acme/repo#9",
            SHIPYARD_FLEET_REPORT_TIMEOUT_S="5",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(events.read_text().splitlines()[:2], ["steward", "fleet-report"])
        self.assertIn(
            "fleet-report publish failed issue=acme/repo#9",
            (self.log_dir / "summary.log").read_text(),
        )
        self.assertIn("publish failed", (self.log_dir / "fleet-report.err").read_text())

    def add_old_tick(self, name="old.json", days=5):
        path = self.log_dir / name
        path.write_text('{"blocked_on":"test"}\n')
        old = time.time() - days * 86400
        os.utime(path, (old, old))
        return path

    def test_archives_old_files_and_keeps_today(self):
        result = self.run_tick()
        self.assertEqual(result.returncode, 0, result.stderr)
        today = next(self.log_dir.glob("*.json"))
        old = self.add_old_tick()
        result = self.run_tick()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(today.exists())
        self.assertFalse(old.exists())
        archives = list((self.log_dir / "archive").glob("ticks-*.tar.gz"))
        self.assertEqual(len(archives), 1)
        with tarfile.open(archives[0], "r:gz") as archive:
            self.assertIn("./old.json", archive.getnames())

    def test_release_canary_runs_detached_and_logs_only_real_results(self):
        shipyard = self.home / ".local" / "bin" / "shipyard"
        shipyard.write_text(
            "#!/bin/bash\n"
            "if [ \"$1\" = --version ]; then echo 'shipyard 1.0'; exit 0; fi\n"
            "if [ \"$1\" = release-canary ]; then\n"
            "  [ \"$3\" = --help ] && exit 0\n"
            "  echo \"$*\" > \"$HOME/canary-args\"\n"
            "  echo 'release-canary status=fail tag=v1.0.1 issue=opened #5 exit 1'; exit 1\n"
            "fi\n"
            "printf '%s\\n' '{\"repos\":[]}'\n"
        )
        result = self.run_tick(SHIPYARD_RELEASE_CANARY="on")
        self.assertEqual(result.returncode, 0, result.stderr)
        summary = self.log_dir / "summary.log"
        for _ in range(100):
            if "release-canary status=fail" in summary.read_text():
                break
            time.sleep(0.1)
        self.assertIn("acme/repo release-canary status=fail tag=v1.0.1", summary.read_text())
        self.assertIn("--repo acme/repo --daily --apply", (self.home / "canary-args").read_text())

    def test_loss_report_gets_the_five_repos_a_sized_cap_and_keeps_its_stderr(self):
        fake = self.home / "fake_loss_report.py"
        fake.write_text(
            "import os, sys\n"
            "open(os.path.join(os.environ['HOME'], 'lr-args'), 'w').write(' '.join(sys.argv[1:]))\n"
            "sys.stderr.write('boom from loss report\\n')\n"
        )
        result = self.run_tick(SHIPYARD_LOSS_REPORT_SCRIPT=str(fake))
        self.assertEqual(result.returncode, 0, result.stderr)
        err = self.log_dir / "loss-report.err"
        for _ in range(100):
            if err.exists() and "boom" in err.read_text():
                break
            time.sleep(0.1)
        self.assertIn("boom from loss report", err.read_text())
        args = (self.home / "lr-args").read_text()
        self.assertIn("--read-cap 1500", args)
        self.assertIn("--repos Generous-Corp/pulp,Generous-Corp/vellum,danielraffel/Shipyard,danielraffel/tartci,danielraffel/fleet-handbook", args)
        self.assertIn("--e2e-cache", args)

    def test_release_notify_runs_detached_in_tick_mode_and_keeps_its_stderr(self):
        fake = self.home / "fake_release_notify.py"
        fake.write_text(
            "import os, sys\n"
            "open(os.path.join(os.environ['HOME'], 'rn-args'), 'w').write(' '.join(sys.argv[1:]))\n"
            "sys.stderr.write('boom from release notify\\n')\n"
        )
        result = self.run_tick(SHIPYARD_RELEASE_NOTIFY_SCRIPT=str(fake))
        self.assertEqual(result.returncode, 0, result.stderr)
        err = self.log_dir / "release-notify.err"
        for _ in range(100):
            if err.exists() and "boom" in err.read_text():
                break
            time.sleep(0.1)
        self.assertIn("boom from release notify", err.read_text())
        self.assertEqual((self.home / "rn-args").read_text(), f"--tick --log-dir {self.log_dir}")

    def test_release_notify_off_switch(self):
        fake = self.home / "fake_release_notify.py"
        fake.write_text("import os\nopen(os.path.join(os.environ['HOME'], 'rn-args'), 'w').write('ran')\n")
        result = self.run_tick(SHIPYARD_RELEASE_NOTIFY_SCRIPT=str(fake), SHIPYARD_RELEASE_NOTIFY="off")
        self.assertEqual(result.returncode, 0, result.stderr)
        time.sleep(1)
        self.assertFalse((self.home / "rn-args").exists())

    def test_release_canary_off_switch(self):
        result = self.run_tick(SHIPYARD_RELEASE_CANARY="off")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((self.home / "canary-args").exists())

    def test_archive_failure_keeps_files_and_exit_status(self):
        self.run_tick()
        old = self.add_old_tick()
        archive_path = self.log_dir / "archive"
        archive_path.rmdir()
        archive_path.write_text("blocking directory creation\n")
        result = self.run_tick()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(old.exists())
        self.assertIn("evidence archive failed", (self.log_dir / "archive.log").read_text())
        self.assertNotIn("evidence archive failed", (self.log_dir / "summary.log").read_text())

    def test_day_still_inside_the_live_window_is_not_archived(self):
        self.run_tick()
        # Older than the 3-day age cut-off, but its UTC day has not fully
        # left the live window, so the day is not bundled yet.
        edge = self.add_old_tick("edge.json", days=3.2)
        result = self.run_tick()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(edge.exists())
        self.assertEqual(list((self.log_dir / "archive").glob("ticks-*.tar.gz")), [])

    def test_rerun_rebuilds_day_archive_without_losing_members(self):
        self.run_tick()
        first = self.add_old_tick("first.json")
        self.assertEqual(self.run_tick().returncode, 0)
        second = self.add_old_tick("second.json")
        self.assertEqual(self.run_tick().returncode, 0)
        self.assertFalse(first.exists())
        self.assertFalse(second.exists())
        archives = list((self.log_dir / "archive").glob("ticks-*.tar.gz"))
        self.assertEqual(len(archives), 1)
        with tarfile.open(archives[0], "r:gz") as archive:
            names = set(archive.getnames())
            self.assertIn("./first.json", names)
            self.assertIn("./second.json", names)

    def test_later_day_failure_keeps_earlier_day_files(self):
        self.run_tick()
        first = self.add_old_tick("first.json", days=6)
        second = self.add_old_tick("second.json", days=5)
        tar_state = self.home / "tar-calls"
        (self.home / ".local" / "bin" / "tar").write_text(
            "#!/bin/bash\n"
            "if [ \"$1\" = \"-czf\" ]; then\n"
            "  count=0\n"
            "  [ -f \"$TAR_FAIL_STATE\" ] && count=$(cat \"$TAR_FAIL_STATE\")\n"
            "  count=$((count + 1))\n"
            "  printf '%s' \"$count\" >\"$TAR_FAIL_STATE\"\n"
            "  [ \"$count\" -eq 2 ] && exit 1\n"
            "fi\n"
            "exec /usr/bin/tar \"$@\"\n"
        )
        (self.home / ".local" / "bin" / "tar").chmod(0o755)
        result = self.run_tick(TAR_FAIL_STATE=str(tar_state))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(first.exists())
        self.assertTrue(second.exists())
        self.assertIn("day=", (self.log_dir / "archive.log").read_text())

    def test_a_slow_deploy_does_not_hold_the_tick(self):
        libexec = self.home / ".local" / "libexec"
        libexec.mkdir(parents=True)
        marker = self.home / "deployed"
        deploy = libexec / "shipyard-fleet-deploy.sh"
        deploy.write_text(f"#!/bin/bash\nsleep 6\necho \"$FLEET_DEPLOY_LOG\" > {marker}\n")
        deploy.chmod(0o755)
        started = time.monotonic()
        result = self.run_tick()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(time.monotonic() - started, 5)
        self.assertFalse(marker.exists())
        for _ in range(60):
            if marker.exists():
                break
            time.sleep(0.25)
        self.assertTrue(marker.exists(), "the detached deploy never ran")
        self.assertEqual(marker.read_text().strip(), str(self.log_dir / "summary.log"))

    def steward_prints(self, prs, rc):
        import json
        repo = {"repo": "acme/repo", "prs": prs, "errors": []}
        if rc == 1 and any(pr.get("error") for pr in prs):
            repo["exit_reasons"] = ["pr_errors:" + ",".join(f"#{pr['number']}" for pr in prs if pr.get("error"))]
        body = json.dumps({"repos": [repo]})
        (self.home / "pass.json").write_text(body)
        stub = self.home / ".local" / "bin" / "shipyard"
        stub.write_text(
            "#!/bin/bash\n"
            "if [ \"$1\" = --version ]; then echo 'shipyard 1.0'; exit 0; fi\n"
            f"cat '{self.home / 'pass.json'}'\nexit {rc}\n"
        )
        stub.chmod(0o755)

    def summary_line(self):
        lines = [l for l in (self.log_dir / "summary.log").read_text().splitlines() if "acme/repo" in l]
        self.assertTrue(lines, "no summary line")
        return lines[-1]

    POLICY = {"number": 11, "mutation": "none", "error": "needs an exact-head approval"}
    READ = {"number": 12, "mutation": "none",
            "error": "queue-arm-guard: cannot read live PR state: gh: HTTP 503 refusing to land it unreviewed"}

    def cadence_fleet(self, hot, cold, cold_listed=True):
        """A fleet of acme/<name> repos whose steward stub logs each --repo it is run for."""
        base = self.home / ".local" / "share" / "shipyard-steward"
        for name in hot + cold:
            (base / name).mkdir(exist_ok=True)
            (base / name / ".git").mkdir(exist_ok=True)
        (base / "fleet-repos.txt").write_text("".join(f"acme/{n}\n" for n in hot + cold))
        if cold_listed:
            (base / "fleet-repos-cold.txt").write_text("# idle repos\n" + "".join(f"acme/{n}\n" for n in cold))
        self.visits = self.home / "visits"
        self.visits.write_text("")
        stub = self.home / ".local" / "bin" / "shipyard"
        stub.write_text(
            "#!/bin/bash\n"
            "if [ \"$1\" = --version ]; then echo 'shipyard 1.0'; exit 0; fi\n"
            "if [ \"$1 $2\" = 'runner steward' ]; then\n"
            f"  echo \"$4\" >> '{self.visits}'\n"
            "fi\n"
            "printf '%s\\n' '{\"repos\":[]}'\n"
        )
        stub.chmod(0o755)

    def visited(self):
        seen = self.visits.read_text().split()
        self.visits.write_text("")
        return seen

    def test_cold_repos_are_visited_two_per_tick_and_hot_repos_every_tick(self):
        self.cadence_fleet(["pulp", "vellum"], ["a", "b", "c"])
        self.assertEqual(self.run_tick().returncode, 0)
        self.assertEqual(self.visited(), ["acme/pulp", "acme/vellum", "acme/a", "acme/b"])
        self.run_tick()
        # a and b were just visited, so only the never-visited c is due.
        self.assertEqual(self.visited(), ["acme/pulp", "acme/vellum", "acme/c"])
        self.run_tick()
        self.assertEqual(self.visited(), ["acme/pulp", "acme/vellum"])
        self.assertIn("cadence hot=2 cold_visited=0 cold_deferred=3 cold_woken=0",
                      (self.log_dir / "summary.log").read_text())

    def test_a_cold_repo_comes_due_again_after_its_interval(self):
        self.cadence_fleet(["pulp"], ["a"])
        self.run_tick()
        self.visited()
        self.run_tick(SHIPYARD_STEWARD_COLD_INTERVAL_S="0")
        self.assertEqual(self.visited(), ["acme/pulp", "acme/a"])

    def test_the_most_overdue_cold_repo_goes_first(self):
        self.cadence_fleet(["pulp"], ["a", "b", "c"])
        state = self.home / ".local" / "share" / "shipyard-steward" / "cold-visits"
        state.mkdir()
        (state / "acme_a").write_text(str(int(time.time()) - 5000))
        (state / "acme_b").write_text(str(int(time.time()) - 9000))
        (state / "acme_c").write_text(str(int(time.time()) - 100))
        self.run_tick()
        self.assertEqual(self.visited(), ["acme/pulp", "acme/b", "acme/a"])

    def cold_path(self, directory, name):
        return self.home / ".local" / "share" / "shipyard-steward" / directory / f"acme_{name}"

    def record_cold_visit(self, name, epoch):
        visit = self.cold_path("cold-visits", name)
        visit.parent.mkdir(exist_ok=True)
        visit.write_text(f"{epoch}\n")
        os.utime(visit, (epoch, epoch))

    def request_wake(self, *args, **env):
        return subprocess.run([str(REQUEST_WAKE), *args], env={**self.env, **env},
                              text=True, capture_output=True)

    def test_woken_cold_repo_is_visited_inside_its_interval(self):
        self.cadence_fleet([], ["a"])
        visit_time = int(time.time()) - 100
        self.record_cold_visit("a", visit_time)
        result = self.request_wake("acme/a")
        self.assertEqual(result.returncode, 0, result.stderr)
        marker = self.cold_path("cold-wake", "a")
        marker_time = visit_time + 0.5
        os.utime(marker, (marker_time, marker_time))

        self.assertEqual(self.run_tick().returncode, 0)
        self.assertEqual(self.visited(), ["acme/a"])
        self.assertIn("cadence hot=0 cold_visited=1 cold_deferred=0 cold_woken=1",
                      (self.log_dir / "summary.log").read_text())

        self.assertEqual(self.run_tick().returncode, 0)
        self.assertEqual(self.visited(), [])
        self.assertTrue(marker.is_file())

    def test_a_wake_during_the_pass_is_still_due_on_the_next_tick(self):
        # The pass read GitHub before the approval that asked for the wake.
        self.cadence_fleet([], ["a"])
        marker = self.cold_path("cold-wake", "a")
        marker.parent.mkdir()
        stub = self.home / ".local" / "bin" / "shipyard"
        plain = stub.read_text()
        stub.write_text(plain.replace(
            "'runner steward' ]; then\n",
            f"'runner steward' ]; then\n  sleep 0.1; touch '{marker}'; sleep 0.1\n"))

        self.assertEqual(self.run_tick().returncode, 0)
        self.assertEqual(self.visited(), ["acme/a"])
        self.assertTrue(marker.is_file())

        stub.write_text(plain)
        self.assertEqual(self.run_tick().returncode, 0)
        self.assertEqual(self.visited(), ["acme/a"])
        self.assertEqual(self.run_tick().returncode, 0)
        self.assertEqual(self.visited(), [])

    def test_wake_older_than_the_last_visit_is_ignored(self):
        self.cadence_fleet([], ["a"])
        result = self.request_wake("acme/a")
        self.assertEqual(result.returncode, 0, result.stderr)
        marker = self.cold_path("cold-wake", "a")
        now = int(time.time())
        os.utime(marker, (now - 100, now - 100))
        self.record_cold_visit("a", now - 50)

        self.assertEqual(self.run_tick().returncode, 0)
        self.assertEqual(self.visited(), [])

    def test_cold_cap_prefers_wakes_then_the_oldest_visit(self):
        self.cadence_fleet([], ["a", "b", "c"])
        now = int(time.time())
        self.record_cold_visit("a", now - 50)
        self.record_cold_visit("b", now - 100)
        self.record_cold_visit("c", now - 5000)
        for name in ("a", "b"):
            result = self.request_wake(f"acme/{name}")
            self.assertEqual(result.returncode, 0, result.stderr)

        for expected in ("b", "a", "c"):
            self.assertEqual(self.run_tick(SHIPYARD_STEWARD_COLD_PER_TICK="1").returncode, 0)
            self.assertEqual(self.visited(), [f"acme/{expected}"])

    def test_request_wake_rejects_invalid_repository_names(self):
        invalid = [(), ("acme/a", "extra"), ("",), ("acme",), ("/a",), ("acme/",),
                   ("acme/a/b",), ("../a",), ("acme/..",), ("acme/a..b",),
                   ("acme/.",), ("acme/a b",), ("ac_me/a",)]
        for args in invalid:
            with self.subTest(args=args):
                self.assertEqual(self.request_wake(*args).returncode, 2)
        self.assertFalse(self.cold_path("cold-wake", "a").parent.exists())

    def test_tick_and_request_wake_use_the_same_clones_override(self):
        self.cadence_fleet([], ["a"])
        self.record_cold_visit("a", int(time.time()) - 100)
        clones = self.home / "alternate clones"
        self.cold_path("cold-visits", "a").parent.parent.rename(clones)
        env = {"SHIPYARD_STEWARD_CLONES_DIR": str(clones)}
        result = self.request_wake("acme/a", **env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((clones / "cold-wake" / "acme_a").is_file())
        self.assertEqual(self.run_tick(**env).returncode, 0)
        self.assertEqual(self.visited(), ["acme/a"])

    def github_shows(self, repos, rc=0):
        """The probe's GraphQL answer: {slug: [(number, head, state[, draft])] or None for unreadable}."""
        data = {}
        for i, (slug, prs) in enumerate(repos.items()):
            data[f"r{i}"] = None if prs is None else {"nameWithOwner": slug, "pullRequests": {"nodes": [
                {"number": pr[0], "headRefOid": pr[1], "mergeStateStatus": pr[2], "isDraft": len(pr) > 3}
                for pr in prs]}}
        (self.home / "graphql.json").write_text(json.dumps({"data": data}))
        self.probes = self.home / "probes"
        self.probes.write_text("")
        stub = self.home / ".local" / "bin" / "ghapp"
        stub.write_text(
            "#!/bin/bash\n"
            "if [ \"$1 $2\" = 'api graphql' ]; then\n"
            f"  echo \"$GH_REPO $4\" >> '{self.probes}'; cat '{self.home / 'graphql.json'}'; exit {rc}\n"
            "fi\n"
            "if [ \"$1\" = api ]; then echo 1000; fi\n")
        stub.chmod(0o755)

    def probed_visits(self, repos, rc=0, **env):
        self.github_shows(repos, rc)
        self.assertEqual(self.run_tick(**env).returncode, 0)
        return self.visited()

    def quiet_cold_fleet(self, *names):
        """Cold repos all visited a moment ago: only a wake can make them due."""
        self.cadence_fleet([], list(names))
        for name in names:
            self.record_cold_visit(name, int(time.time()) - 100)

    def test_a_check_that_turns_green_after_the_wake_was_consumed_wakes_the_repo(self):
        self.quiet_cold_fleet("a")
        self.assertEqual(self.probed_visits({"acme/a": [(945, "h1", "BLOCKED")]}), [])
        self.assertEqual(self.probed_visits({"acme/a": [(945, "h1", "CLEAN")]}), ["acme/a"])
        self.assertIn("cold_woken=1 probe_requests=1 probe_woke=1 probe_unread=0",
                      (self.log_dir / "summary.log").read_text())
        # Still open and still mergeable is not news.
        self.assertEqual(self.probed_visits({"acme/a": [(945, "h1", "CLEAN")]}), [])

    def test_a_new_head_or_a_second_ready_pr_or_a_green_rerun_wakes_again(self):
        self.quiet_cold_fleet("a")
        for prs, expected in (
            ([(1, "h1", "UNSTABLE")], ["acme/a"]),
            ([(1, "h2", "CLEAN")], ["acme/a"]),
            ([(1, "h2", "CLEAN"), (2, "h3", "HAS_HOOKS")], ["acme/a"]),
            ([(1, "h2", "CLEAN"), (2, "h3", "BLOCKED")], []),
            ([(1, "h2", "CLEAN"), (2, "h3", "CLEAN")], ["acme/a"]),
        ):
            with self.subTest(prs=prs):
                self.assertEqual(self.probed_visits({"acme/a": prs}), expected)

    def test_unknown_mergeability_neither_wakes_nor_forgets(self):
        self.quiet_cold_fleet("a")
        self.assertEqual(self.probed_visits({"acme/a": [(1, "h1", "UNKNOWN")]}), [])
        self.assertEqual(self.probed_visits({"acme/a": [(1, "h1", "CLEAN")]}), ["acme/a"])
        self.assertEqual(self.probed_visits({"acme/a": [(1, "h1", "UNKNOWN")]}), [])
        self.assertEqual(self.probed_visits({"acme/a": [(1, "h1", "CLEAN")]}), [])

    def test_a_head_that_waited_on_an_optional_check_wakes_again_when_it_is_clean(self):
        self.quiet_cold_fleet("a")
        for state, expected in (("UNSTABLE", ["acme/a"]), ("UNSTABLE", []), ("CLEAN", ["acme/a"]), ("CLEAN", [])):
            with self.subTest(state=state):
                self.assertEqual(self.probed_visits({"acme/a": [(1, "h1", state)]}), expected)

    def test_unknown_between_unstable_and_clean_does_not_hide_the_change(self):
        self.quiet_cold_fleet("a")
        for state, expected in (("UNSTABLE", ["acme/a"]), ("UNKNOWN", []), ("CLEAN", ["acme/a"])):
            with self.subTest(state=state):
                self.assertEqual(self.probed_visits({"acme/a": [(1, "h1", state)]}), expected)

    def test_an_unknown_pr_does_not_take_over_another_ones_record(self):
        self.quiet_cold_fleet("a")
        # Two pull requests can share a head, and "1 h1" is a part of "11 h1".
        for prs, expected in (
            ([(11, "h1", "CLEAN")], ["acme/a"]),
            ([(1, "h1", "UNKNOWN"), (11, "h1", "BLOCKED")], []),
            ([(1, "h1", "UNKNOWN"), (11, "h1", "CLEAN")], ["acme/a"]),
        ):
            with self.subTest(prs=prs):
                self.assertEqual(self.probed_visits({"acme/a": prs}), expected)

    def test_drafts_and_unmergeable_prs_do_not_wake(self):
        self.quiet_cold_fleet("a")
        self.assertEqual(self.probed_visits({"acme/a": [
            (1, "h1", "CLEAN", "draft"), (2, "h2", "DIRTY"), (3, "h3", "BEHIND")]}), [])

    def test_an_unreadable_repo_does_not_hide_the_others_and_keeps_its_record(self):
        self.quiet_cold_fleet("a", "b")
        ready = [(1, "h1", "CLEAN")]
        self.assertEqual(self.probed_visits({"acme/a": ready, "acme/b": []}), ["acme/a"])
        self.assertEqual(self.probed_visits({"acme/a": None, "acme/b": ready}, rc=1), ["acme/b"])
        self.assertIn("probe_woke=1 probe_unread=1", (self.log_dir / "summary.log").read_text())
        self.assertEqual(self.probed_visits({"acme/a": ready, "acme/b": ready}), [])
        # One pull request of an otherwise readable list is missing.
        self.github_shows({"acme/a": ready, "acme/b": ready})
        shown = json.loads((self.home / "graphql.json").read_text())
        shown["data"]["r0"]["pullRequests"]["nodes"].append(None)
        (self.home / "graphql.json").write_text(json.dumps(shown))
        self.run_tick()
        self.assertEqual(self.visited(), [])
        # Nothing at all came back.
        self.github_shows({}, rc=1)
        (self.home / "graphql.json").write_text("HTTP 502")
        self.assertEqual(self.run_tick().returncode, 0)
        self.assertEqual(self.visited(), [])
        self.assertIn("probe_woke=0 probe_unread=2", (self.log_dir / "summary.log").read_text())

    def test_a_ready_repo_beyond_the_cap_is_visited_on_the_next_tick(self):
        self.quiet_cold_fleet("a", "b")
        both = {"acme/a": [(1, "h1", "CLEAN")], "acme/b": [(2, "h2", "CLEAN")]}
        first = self.probed_visits(both, SHIPYARD_STEWARD_COLD_PER_TICK="1")
        second = self.probed_visits(both, SHIPYARD_STEWARD_COLD_PER_TICK="1")
        self.assertEqual(sorted(first + second), ["acme/a", "acme/b"])
        self.assertEqual(self.probed_visits(both, SHIPYARD_STEWARD_COLD_PER_TICK="1"), [])

    def test_the_probe_asks_once_per_account_and_only_about_cold_repos(self):
        self.owner_fleet(["acme/hot", "acme/a", "acme/b", "other/c"])
        base = self.home / ".local" / "share" / "shipyard-steward"
        (base / "fleet-repos-cold.txt").write_text("acme/a\nacme/b\nother/c\nacme/unlisted\n")
        self.github_shows({})
        self.assertEqual(self.run_tick().returncode, 0)
        asked = self.probes.read_text().splitlines()
        self.assertEqual([line.split()[0] for line in asked], ["acme/a", "other/c"])
        self.assertIn('name: "b"', asked[0])
        self.assertNotIn("hot", asked[0])
        self.assertNotIn("unlisted", asked[0])
        self.assertIn("probe_requests=2", (self.log_dir / "summary.log").read_text())

    def test_the_probe_switch_off_asks_nothing(self):
        for switch in ("SHIPYARD_STEWARD_COLD_PROBE", "SHIPYARD_STEWARD_COLD"):
            with self.subTest(switch=switch):
                self.quiet_cold_fleet("a")
                self.probed_visits({"acme/a": [(1, "h1", "CLEAN")]}, **{switch: "off"})
                self.assertEqual(self.probes.read_text(), "")
                self.assertFalse(self.cold_path("cold-wake", "a").exists())

    def test_without_a_cold_list_every_repo_is_visited_every_tick(self):
        self.cadence_fleet(["pulp"], ["a", "b", "c"], cold_listed=False)
        self.run_tick()
        self.assertEqual(self.visited(), ["acme/pulp", "acme/a", "acme/b", "acme/c"])
        self.assertNotIn("cadence", (self.log_dir / "summary.log").read_text())

    def test_the_cold_switch_off_visits_every_repo_every_tick(self):
        self.cadence_fleet(["pulp"], ["a", "b", "c"])
        self.run_tick(SHIPYARD_STEWARD_COLD="off")
        self.assertEqual(self.visited(), ["acme/pulp", "acme/a", "acme/b", "acme/c"])

    # The installed binary's long help, as clap prints it: the option at a
    # six-space indent on its own line, the description wrapped below it.
    SCOPED_HELP = (
        "Options:\n"
        "      --apply\n"
        "          Apply mutations\n"
        "\n"
        "      --scoped-lock\n"
        "          Hold this repository's lock and a shared ledger hold\n"
    )

    def owner_fleet(self, slugs):
        """A fleet of owner/name repos (names distinct: the clone is $clones/<name>)."""
        base = self.home / ".local" / "share" / "shipyard-steward"
        for slug in slugs:
            name = slug.split("/", 1)[1]
            (base / name).mkdir(exist_ok=True)
            (base / name / ".git").mkdir(exist_ok=True)
        (base / "fleet-repos.txt").write_text("".join(f"{s}\n" for s in slugs))

    def parallel_stub(self, help_text=None, help_rc=0, hang_help=False, barrier=1, spend=0):
        """A steward stub that logs start/end and its --scoped-lock argument.

        Each pass waits (at most 10s) until `barrier` passes have started, so an
        overlap is established by synchronization rather than by a sleep. With
        `spend`, the pass then takes that many requests off the REST counter the
        ghapp stub reports, as a real pass spends its budget while it runs.
        """
        self.events = self.home / "events"
        self.events.write_text("")
        self.rest = self.home / "rest"
        if not self.rest.exists():
            self.rest.write_text("1000\n")
        ghapp = self.home / ".local" / "bin" / "ghapp"
        ghapp.write_text(f"#!/bin/bash\nif [ \"$1\" = api ]; then cat '{self.rest}'; fi\n")
        ghapp.chmod(0o755)
        help_file = self.home / "help.txt"
        help_file.write_text(self.SCOPED_HELP if help_text is None else help_text)
        hang = "exec sleep 60\n" if hang_help else ""
        stub = self.home / ".local" / "bin" / "shipyard"
        stub.write_text(
            "#!/bin/bash\n"
            "if [ \"$1\" = --version ]; then echo 'shipyard 1.0'; exit 0; fi\n"
            f"if [ \"$*\" = 'runner steward --help' ]; then {hang}cat '{help_file}'; exit {help_rc}; fi\n"
            "if [ \"$1 $2\" = 'runner steward' ]; then\n"
            "  scoped=no; for a in \"$@\"; do [ \"$a\" = --scoped-lock ] && scoped=yes; done\n"
            f"  echo \"start $4 scoped=$scoped\" >> '{self.events}'\n"
            "  for _ in $(seq 1 100); do\n"
            f"    [ \"$(grep -c '^start' '{self.events}')\" -ge {barrier} ] && break\n"
            "    sleep 0.1\n"
            "  done\n"
            f"  if [ {spend} -gt 0 ]; then r=$(cat '{self.rest}'); echo $((r - {spend})) > '{self.rest}'; fi\n"
            f"  echo \"end $4\" >> '{self.events}'\n"
            "fi\n"
            "printf '%s\\n' '{\"repos\":[]}'\n"
        )
        stub.chmod(0o755)

    def max_concurrent(self):
        running = peak = 0
        for line in self.events.read_text().splitlines():
            running += 1 if line.startswith("start") else -1
            peak = max(peak, running)
        return peak

    def summary(self):
        return (self.log_dir / "summary.log").read_text()

    def test_the_tick_is_sequential_unless_parallel_is_on(self):
        self.owner_fleet(["acme/a", "zeta/b", "omni/c"])
        self.parallel_stub()
        self.assertEqual(self.run_tick().returncode, 0)
        self.assertEqual(self.max_concurrent(), 1)
        self.assertNotIn("scoped=yes", self.events.read_text())

    def test_parallel_runs_two_scoped_passes_at_once(self):
        self.owner_fleet(["acme/a", "zeta/b", "omni/c", "kilo/d"])
        self.parallel_stub(barrier=2)
        result = self.run_tick(SHIPYARD_STEWARD_PARALLEL="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.max_concurrent(), 2)
        events = self.events.read_text()
        self.assertEqual(events.count("scoped=yes"), 4)
        self.assertEqual(events.count("end "), 4)
        self.assertIn("parallel=on jobs=2", self.summary())
        self.assertNotIn("worker exited", self.summary())

    def test_parallel_jobs_are_capped_at_three(self):
        self.owner_fleet(["acme/a", "zeta/b", "omni/c", "kilo/d", "lima/e"])
        self.parallel_stub(barrier=3)
        self.run_tick(SHIPYARD_STEWARD_PARALLEL="1", SHIPYARD_STEWARD_PARALLEL_JOBS="9")
        self.assertEqual(self.max_concurrent(), 3)

    def test_an_out_of_range_job_count_is_capped_before_it_is_logged(self):
        self.owner_fleet(["acme/a", "zeta/b"])
        self.parallel_stub()
        self.run_tick(SHIPYARD_STEWARD_PARALLEL="1",
                      SHIPYARD_STEWARD_PARALLEL_JOBS="99999999999999999999999")
        self.assertIn("parallel=on jobs=3", self.summary())

    # 2267-r1-f1: one installation's REST budget is read before a pass and
    # spent during it. Two passes on one owner must not both read 301.
    def test_passes_on_one_installation_never_overlap(self):
        self.owner_fleet(["acme/a", "acme/b"])
        self.rest = self.home / "rest"
        self.rest.write_text("301\n")
        self.parallel_stub(barrier=2, spend=2)
        result = self.run_tick(SHIPYARD_STEWARD_PARALLEL="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.max_concurrent(), 1)
        self.assertEqual(self.events.read_text().count("start "), 1)
        self.assertIn("acme/b skipped=rest_exhausted remaining=299", self.summary())

    def test_a_blocked_owner_does_not_stall_other_installations(self):
        self.owner_fleet(["acme/a", "acme/b", "zeta/c"])
        self.parallel_stub(barrier=2)
        self.run_tick(SHIPYARD_STEWARD_PARALLEL="1")
        lines = self.events.read_text().splitlines()
        self.assertEqual(self.max_concurrent(), 2)
        # zeta/c starts beside acme/a; acme/b waits for acme/a to finish.
        self.assertLess(lines.index("start zeta/c scoped=yes"), lines.index("end acme/a"))
        self.assertLess(lines.index("end acme/a"), lines.index("start acme/b scoped=yes"))
        self.assertNotIn("worker exited", self.summary())

    def test_a_worker_that_dies_is_logged(self):
        self.owner_fleet(["acme/a", "zeta/b"])
        self.parallel_stub()
        jq = self.home / ".local" / "bin" / "jq"
        # The summary step kills acme/a's worker: the second-outermost tick
        # process above it (the outermost is the tick itself).
        jq.write_text(
            "#!/bin/bash\n"
            "case \"$*\" in *acme_a*)\n"
            "  chain=(); p=$PPID\n"
            "  while [ \"$p\" -gt 1 ]; do\n"
            f"    ps -ww -o command= -p \"$p\" | grep -q '{SCRIPT.name}' && chain+=(\"$p\")\n"
            "    p=$(ps -o ppid= -p \"$p\" | tr -d ' ')\n"
            "  done\n"
            "  n=${#chain[@]}; [ \"$n\" -ge 2 ] && kill -9 \"${chain[$((n - 2))]}\" ;;\n"
            "esac\n"
            "exec /usr/bin/jq \"$@\"\n"
        )
        jq.chmod(0o755)
        self.run_tick(SHIPYARD_STEWARD_PARALLEL="1")
        self.assertRegex(self.summary(), r"acme/a worker exited rc=137")

    # 2267-r1-f2: scoped-lock capability detection.
    def assert_sequential(self, reason):
        self.assertEqual(self.max_concurrent(), 1)
        self.assertNotIn("scoped=yes", self.events.read_text())
        self.assertIn(f"parallel=off reason={reason}", self.summary())

    def test_parallel_stays_sequential_on_a_binary_without_scoped_lock(self):
        self.owner_fleet(["acme/a", "zeta/b", "omni/c"])
        self.parallel_stub(help_text="Options:\n      --apply\n          Apply mutations\n")
        self.run_tick(SHIPYARD_STEWARD_PARALLEL="1")
        self.assert_sequential("binary_lacks_scoped_lock")

    def test_a_longer_option_name_is_not_scoped_lock(self):
        self.owner_fleet(["acme/a", "zeta/b"])
        self.parallel_stub(help_text="Options:\n      --scoped-lock-v2\n          A different flag\n")
        self.run_tick(SHIPYARD_STEWARD_PARALLEL="1")
        self.assert_sequential("binary_lacks_scoped_lock")

    def test_a_description_that_mentions_the_flag_is_not_an_offer(self):
        self.owner_fleet(["acme/a", "zeta/b"])
        self.parallel_stub(help_text=(
            "Options:\n      --apply\n"
            "          Apply mutations. A later release adds --scoped-lock\n"
            "          --scoped-lock\n"
            "  -s --scoped-lock is not offered here\n"
        ))
        self.run_tick(SHIPYARD_STEWARD_PARALLEL="1")
        self.assert_sequential("binary_lacks_scoped_lock")

    def test_a_failing_help_probe_keeps_the_tick_sequential(self):
        self.owner_fleet(["acme/a", "zeta/b"])
        self.parallel_stub(help_rc=1)
        self.run_tick(SHIPYARD_STEWARD_PARALLEL="1")
        self.assert_sequential("probe_failed")

    def test_a_hung_help_probe_is_bounded(self):
        self.owner_fleet(["acme/a", "zeta/b"])
        self.parallel_stub(hang_help=True)
        # A timeout that enforces its duration (the suite's stub ignores it).
        timeout = self.home / ".local" / "bin" / "timeout"
        timeout.write_text("#!/bin/bash\nexec /usr/bin/perl -e 'alarm shift; exec @ARGV' \"$@\"\n")
        timeout.chmod(0o755)
        t0 = time.monotonic()
        self.run_tick(SHIPYARD_STEWARD_PARALLEL="1", SHIPYARD_STEWARD_PROBE_TIMEOUT_S="2")
        self.assertLess(time.monotonic() - t0, 40)
        self.assert_sequential("probe_failed")

    def test_a_read_error_is_read_deferred_not_a_refusal(self):
        self.steward_prints([self.POLICY, self.READ], rc=1)
        self.run_tick()
        line = self.summary_line()
        self.assertIn("pr_refused=#11 read_deferred=#12", line)
        self.assertIn("rc=1", line)

    def test_only_a_read_error_is_not_a_failed_tick(self):
        self.steward_prints([self.READ], rc=1)
        self.run_tick()
        line = self.summary_line()
        self.assertIn("pr_refused=0 read_deferred=#12", line)
        self.assertIn("rc=0", line)

    def test_the_pass_may_name_the_error_kind(self):
        self.steward_prints([{"number": 5, "error": "odd text", "error_kind": "read"},
                             {"number": 6, "error": "HTTP 503 in a policy text", "error_kind": "policy"}], rc=1)
        self.run_tick()
        self.assertIn("pr_refused=#6 read_deferred=#5", self.summary_line())

    def test_no_verdict_is_waiting_approval_and_does_not_fail_the_tick(self):
        self.steward_prints([
            {"number": 13, "mutation": "waiting_head_approval", "blocked_on": "no_verdict",
             "error": "needs an exact-head approval", "error_kind": "policy"},
            {"number": 14, "mutation": "none", "blocked_on": "awaiting_review:review-verdict",
             "error": "needs an exact-head approval", "error_kind": "policy"},
        ], rc=1)
        self.run_tick()
        line = self.summary_line()
        self.assertIn("waiting_approval=2", line)
        self.assertIn("pr_refused=0", line)
        self.assertIn("rc=0", line)

    def test_a_repo_level_exit_reason_still_fails_the_tick(self):
        import json
        for reason in (None, "rate_limited", "uncertain_mutations", "cancellation_errors:42", "unclassified"):
            body = json.dumps({"repos": [{"repo": "acme/repo", "prs": [], "errors": [],
                                          **({"exit_reasons": [reason]} if reason else {})}]})
            (self.home / "pass.json").write_text(body)
            stub = self.home / ".local" / "bin" / "shipyard"
            stub.write_text(
                "#!/bin/bash\n"
                "if [ \"$1\" = --version ]; then echo 'shipyard 1.0'; exit 0; fi\n"
                f"cat '{self.home / 'pass.json'}'\nexit 1\n"
            )
            stub.chmod(0o755)
            self.run_tick()
            self.assertIn("rc=1", self.summary_line(), reason)

    def test_pr_errors_exit_reason_alone_is_not_a_failed_tick(self):
        import json
        body = json.dumps({"repos": [{"repo": "acme/repo", "errors": [], "exit_reasons": ["pr_errors:#13"],
                                      "prs": [{"number": 13, "mutation": "waiting_head_approval",
                                               "blocked_on": "no_verdict", "error": "needs an exact-head approval",
                                               "error_kind": "policy"}]}]})
        (self.home / "pass.json").write_text(body)
        stub = self.home / ".local" / "bin" / "shipyard"
        stub.write_text(
            "#!/bin/bash\n"
            "if [ \"$1\" = --version ]; then echo 'shipyard 1.0'; exit 0; fi\n"
            f"cat '{self.home / 'pass.json'}'\nexit 1\n"
        )
        stub.chmod(0o755)
        self.run_tick()
        self.assertIn("rc=0", self.summary_line())

    def test_a_real_refusal_still_fails_the_tick(self):
        self.steward_prints([
            {"number": 15, "mutation": "none", "blocked_on": "held:review-verdict",
             "error": "HOLD names this head", "error_kind": "policy"},
        ], rc=1)
        self.run_tick()
        line = self.summary_line()
        self.assertIn("pr_refused=#15", line)
        self.assertIn("rc=1", line)

    def steward_prints_invariants(self, invariants):
        import json
        body = json.dumps({"repos": [{"repo": "acme/repo", "prs": [], "errors": [], "invariants": invariants}]})
        (self.home / "pass.json").write_text(body)
        stub = self.home / ".local" / "bin" / "shipyard"
        stub.write_text(
            "#!/bin/bash\n"
            "if [ \"$1\" = --version ]; then echo 'shipyard 1.0'; exit 0; fi\n"
            f"cat '{self.home / 'pass.json'}'\n"
        )
        stub.chmod(0o755)

    def test_a_failing_invariant_with_a_fix_hint_renders_as_one_token(self):
        self.steward_prints_invariants([
            {"id": "required_context_producer", "ok": False, "detail": "d",
             "fix_hint": "fix #1382 ships in v0.433.0; host on v0.432.0",
             "fix_hint_token": "fix#1382@v0.433.0,host=v0.432.0,eta=03:40Z"},
            {"id": "required_never_ran", "ok": False, "detail": "d"},
            {"id": "approval_admission_config", "ok": True, "detail": "d"},
        ])
        self.run_tick()
        self.assertIn(
            " invariants=FAIL:required_context_producer(fix#1382@v0.433.0,host=v0.432.0,eta=03:40Z),required_never_ran red_everywhere=",
            self.summary_line(),
        )

    def test_a_full_recovery_store_is_named_in_the_summary_line(self):
        body = json.dumps({"repos": [
            {"repo": "acme/repo", "prs": [], "errors": [],
             "recovery_store": {"active": 1024, "limit": 1024, "retired_dead": 0, "retired_aged": 0}},
        ]})
        (self.home / "pass.json").write_text(body)
        stub = self.home / ".local" / "bin" / "shipyard"
        stub.write_text(
            "#!/bin/bash\n"
            "if [ \"$1\" = --version ]; then echo 'shipyard 1.0'; exit 0; fi\n"
            f"cat '{self.home / 'pass.json'}'\n"
        )
        stub.chmod(0o755)
        self.run_tick()
        self.assertIn(" recovery_store=1024/1024!FULL", self.summary_line())

    def test_a_pass_without_recovery_publication_reports_the_store_off(self):
        self.steward_prints([], rc=0)
        self.run_tick()
        self.assertIn(" recovery_store=off", self.summary_line())

    def test_a_spaced_hint_token_is_compacted(self):
        self.steward_prints_invariants([
            {"id": "required_context_producer", "ok": False, "detail": "d", "fix_hint_token": "a b;c"}])
        self.run_tick()
        self.assertIn(" invariants=FAIL:required_context_producer(a_b_c) ", self.summary_line())

    def test_advisory_checks_merged_over_are_one_token_per_pr(self):
        self.steward_prints([
            {"number": 69, "mutation": "merged_exact_head:abc,advisory_not_green:zizmor_(report_only)|lint"},
            {"number": 70, "mutation": "merged_exact_head:def"},
            {"number": 71, "mutation": "merged_exact_head:fed,advisory_not_green:a b\nc=d;e"},
        ], rc=0)
        self.run_tick()
        line = self.summary_line()
        self.assertTrue(line.endswith(
            " advisory_not_green=#69:zizmor_(report_only)|lint,#71:a_b_c_d_e"), line)
        self.assertNotIn("#70:", line)
        self.assertIn("enqueued=3 ", line)

    def test_heads_enqueued_over_an_unfinished_named_check_are_listed(self):
        self.steward_prints([
            {"number": 5, "mutation": "enqueued,unfinished_not_waited_for:web|ios"},
            {"number": 6, "mutation": "enqueued"},
        ], rc=0)
        self.run_tick()
        line = self.summary_line()
        self.assertTrue(line.endswith(" unfinished_not_waited_for=#5:web|ios"), line)
        self.assertIn("enqueued=2 ", line)
        self.steward_prints([{"number": 6, "mutation": "enqueued"}], rc=0)
        self.run_tick()
        self.assertNotIn("unfinished_not_waited_for", self.summary_line())

    def test_no_advisory_field_without_an_advisory_merge(self):
        self.steward_prints([{"number": 1, "mutation": "merged_exact_head:abc"}], rc=0)
        self.run_tick()
        self.assertNotIn("advisory_not_green", self.summary_line())

    def test_held_rows_are_one_token_each(self):
        self.steward_prints([
            {"number": 7, "mutation": None, "structured_hold": {
                "kind": "structured", "condition": "merged:o/r#5",
                "outcome": "would_lift:merged:o/r#5", "mode": "shadow"}},
            {"number": 8, "mutation": None, "structured_hold": {
                "kind": "manual", "outcome": "manual", "mode": "shadow"}},
            {"number": 9, "mutation": None, "structured_hold": {
                "kind": "structured", "condition": "merged:o/r#6",
                "outcome": "lift_failed:merged:o/r#6", "mode": "enforce"}},
            {"number": 10, "mutation": "enqueued"},
        ], rc=0)
        self.run_tick()
        line = self.summary_line()
        self.assertTrue(line.endswith(
            " holds=#7:structured:merged:o/r#5:would_lift,#8:manual:manual,"
            "#9:structured:merged:o/r#6:lift_failed"), line)
        self.assertNotIn("#10:", line)

    def test_summary_keeps_holds_and_undelivered_pages(self):
        self.steward_prints_repo({
            "prs": [{"number": 7, "structured_hold": {
                "kind": "manual", "outcome": "manual",
            }}],
            "dwell": {"overdue": [{"pr": 8, "level": 3, "page_undelivered": "relay off"}]},
        })
        self.run_tick()
        line = self.summary_line()
        self.assertIn(" holds=#7:manual:manual", line)
        self.assertIn(" page_undelivered=#8:level3:relay_off", line)

    def stalled_held_row(self):
        # The steward's serialized row shape: `since` and `blocked_on` are
        # flattened from the stall record, and a drafted row never carries
        # the `draft` key.
        return {"number": 21, "head_sha": "a" * 40, "blocked_on": "held:review-verdict",
                "since": "2020-01-01T00:00:00Z", "held_by": {"holder": "infra-review2",
                "record": "comment", "id": 5}}

    def test_stall_classifier_census_reaches_summary_without_writing_github(self):
        classifier = SCRIPT.parent.parent / "metrics" / "stall_classifier.py"
        self.steward_prints_repo({"prs": [self.stalled_held_row()]})
        self.run_tick(SHIPYARD_STALL_CLASSIFIER_SCRIPT=str(classifier))
        self.assertIn("stalls=ownerless:1", (self.log_dir / "summary.log").read_text())
        state = self.home / ".local" / "share" / "shipyard-steward" / "stall-classifier"
        self.assertFalse((state / "repair-dispatches.jsonl").exists())

    def test_stall_classifier_switch_off_skips_the_pass(self):
        classifier = SCRIPT.parent.parent / "metrics" / "stall_classifier.py"
        self.steward_prints_repo({"prs": [self.stalled_held_row()]})
        self.run_tick(SHIPYARD_STALL_CLASSIFIER_SCRIPT=str(classifier), SHIPYARD_STALL_CLASSIFIER="off")
        self.assertNotIn("stalls=", (self.log_dir / "summary.log").read_text())

    def test_no_holds_field_without_a_held_row(self):
        self.steward_prints([{"number": 1, "mutation": "enqueued"}], rc=0)
        self.run_tick()
        self.assertNotIn(" holds=", self.summary_line())

    def steward_prints_repo(self, repo_fields):
        body = json.dumps({"repos": [dict({"repo": "acme/repo", "prs": [], "errors": []}, **repo_fields)]})
        (self.home / "pass.json").write_text(body)
        stub = self.home / ".local" / "bin" / "shipyard"
        stub.write_text(
            "#!/bin/bash\n"
            "if [ \"$1\" = --version ]; then echo 'shipyard 1.0'; exit 0; fi\n"
            f"cat '{self.home / 'pass.json'}'\n"
        )
        stub.chmod(0o755)

    @staticmethod
    def ago(minutes):
        from datetime import datetime, timedelta, timezone
        return (datetime.now(timezone.utc) - timedelta(minutes=minutes)).strftime("%Y-%m-%dT%H:%M:%SZ")

    def waiting(self, number, minutes, blocked_on="waiting_base_mergeability"):
        """An approved, green head the steward would admit, not admitted."""
        return {"number": number, "mutation": blocked_on, "error": None, "blocked_on": blocked_on,
                "decision": {"action": "arm_merge_queue"}, "since": self.ago(minutes),
                "since_source": "checks_green"}

    def pass_line(self):
        lines = [l for l in (self.log_dir / "summary.log").read_text().splitlines()
                 if "acme/repo rc=" in l]
        self.assertTrue(lines, "no pass line")
        return lines[-1]

    def error_lines(self):
        return [l for l in (self.log_dir / "summary.log").read_text().splitlines()
                if "acme/repo ERROR" in l]

    # The Pulp wedge of 2026-12-15: four approved CLEAN heads held at
    # waiting_base_mergeability for about 90 minutes behind a frozen base,
    # each pass reading errors=0, and nothing looked wrong.
    def test_a_frozen_merge_queue_raises_the_stall_alarm(self):
        self.steward_prints_repo({"merge_queue": True, "prs": [
            self.waiting(13785, 72), self.waiting(13800, 41),
            {"number": 13811, "mutation": "none", "error": None, "blocked_on": "required_pending",
             "decision": {"action": "wait"}, "since": self.ago(300)},
        ]})
        self.run_tick()
        line = self.pass_line()
        self.assertIn(" errors=0 ", line)
        self.assertRegex(line, r" stalls=queue_stalled:7[23]\b")
        [alarm] = self.error_lines()
        self.assertRegex(alarm, r"acme/repo ERROR stalls=queue_stalled:7[23]m ")
        self.assertRegex(alarm, r"#13785:waiting_base_mergeability:7[23]m")
        self.assertRegex(alarm, r"#13800:waiting_base_mergeability:4[12]m")
        self.assertNotIn("#13811", alarm)

    def test_a_short_wait_raises_no_alarm(self):
        self.steward_prints_repo({"merge_queue": True, "prs": [self.waiting(13800, 10)]})
        self.run_tick()
        self.assertNotIn("stalls=", self.pass_line())
        self.assertEqual(self.error_lines(), [])

    def test_a_queue_that_is_admitting_is_not_queue_stalled(self):
        admitted = dict(self.waiting(13790, 5, "queued"), mutation="enqueued")
        self.steward_prints_repo({"merge_queue": True, "prs": [admitted, self.waiting(13800, 45)]})
        self.run_tick()
        line = self.pass_line()
        self.assertNotIn("queue_stalled", line)
        self.assertRegex(line, r" stalls=pr_stalled:#13800:4[56]m\b")
        [alarm] = self.error_lines()
        self.assertIn("#13800:waiting_base_mergeability:", alarm)

    def test_a_repo_without_a_merge_queue_reports_the_stalled_pr(self):
        self.steward_prints_repo({"merge_queue": False, "prs": [self.waiting(7, 50, "admission_pending")]})
        self.run_tick()
        self.assertRegex(self.pass_line(), r" stalls=pr_stalled:#7:5[01]m\b")
        [alarm] = self.error_lines()
        self.assertIn("#7:admission_pending:", alarm)

    def test_the_stall_threshold_is_configurable(self):
        self.steward_prints_repo({"merge_queue": True, "prs": [self.waiting(13800, 20)]})
        self.run_tick(SHIPYARD_STEWARD_STALL_MINUTES="15")
        self.assertRegex(self.pass_line(), r" stalls=queue_stalled:2[01]\b")

    def test_a_dispatch_stall_report_is_summary_fields(self):
        self.steward_prints_repo({"mq_stall": {"summary": {
            "mq_stall": ["#825:run:46104476461:job:140854026289:68m"],
            "pr_stall": ["#842:run:46111057074:job:140874457840:257m"],
            "act": ["would_cancel:#825:run:46104476461", "would_cancel:#842:run:46111057074"],
            "errors": ["unread"],
        }}})
        self.run_tick()
        line = self.summary_line()
        self.assertIn(" mq_stall=#825:run:46104476461:job:140854026289:68m", line)
        self.assertIn(" pr_stall=#842:run:46111057074:job:140874457840:257m", line)
        self.assertIn(" stall_act=would_cancel:#825:run:46104476461,would_cancel:#842:run:46111057074", line)
        self.assertIn(" stall_error=unread", line)
        self.assertNotIn("_unrecovered=", line)

    def test_no_stall_fields_from_an_older_binary_or_a_quiet_pass(self):
        self.steward_prints([], rc=0)
        self.run_tick()
        for field in (" mq_stall=", " pr_stall=", " stall_act=", " stall_error="):
            self.assertNotIn(field, self.summary_line())
        self.steward_prints_repo({"mq_stall": {"summary": {
            "mq_stall": [], "pr_stall": [], "act": [], "errors": []}}})
        self.run_tick()
        for field in (" mq_stall=", " pr_stall=", " stall_act=", " stall_error="):
            self.assertNotIn(field, self.summary_line())

    def test_clean_pass_reports_zero_for_both(self):
        self.steward_prints([{"number": 1, "mutation": "enqueued"}], rc=0)
        self.run_tick()
        self.assertIn("pr_refused=0 read_deferred=0", self.summary_line())

    def test_old_archives_are_pruned(self):
        self.run_tick()
        archive_dir = self.log_dir / "archive"
        old_archive = archive_dir / "ticks-20000101.tar.gz"
        with tarfile.open(old_archive, "w:gz"):
            pass
        old = time.time() - 3 * 86400
        os.utime(old_archive, (old, old))
        result = self.run_tick(SHIPYARD_STEWARD_ARCHIVE_RETENTION_DAYS="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(old_archive.exists())


FAKE_LAUNCHER = """#!/bin/bash
# Stand-in for ShipyardLauncher.app's executable.
# Shipyard arguments (a detached release rehearsal): exec keeps this pid, so
# the recorder reads this process's own responsibility.
if [ "$1" = release-canary ]; then
  exec /usr/bin/python3 "$HOME/canary-recorder.py" "$@"
fi
echo "$*" >> "$HOME/launcher-calls"
if [ "$1" = --launcher-active ]; then
  [ -n "${FAKE_ACTIVE_HANG:-}" ] && sleep 30
  # Answer active, then make the exec that follows fail.
  [ -n "${FAKE_EXEC_FAILS:-}" ] && { chmod a-x "$0"; echo '{"active":true,"reason":"grant_cached"}'; exit 0; }
  [ "${FAKE_VERIFY_RC:-0}" = 0 ] || { echo '{"active":false,"reason":"grant_revoked: demoted"}'; exit "$FAKE_VERIFY_RC"; }
  [ -n "${FAKE_ACTIVE_NO_VERDICT:-}" ] && { echo '{"reason":"grant_cached"}'; exit 0; }
  [ -n "${FAKE_PROBE_DEADLINE:-}" ] && { echo '{"active":false,"reason":"grant_unknown: no access report within 20s"}'; exit 1; }
  if [ -n "${FAKE_UNKNOWN_TIMES:-}" ]; then
    n=$(grep -c -- --launcher-active "$HOME/launcher-calls")
    [ "$n" -le "$FAKE_UNKNOWN_TIMES" ] && { echo '{"active":false,"reason":"grant_unknown: errno=4"}'; exit 1; }
  fi
  echo '{"active":true,"reason":"grant_cached"}'; exit 0
fi
if [ "$1" = --launcher-script ] && [ "$2" = steward-tick ]; then
  SHIPYARD_LAUNCHER_APP=/fake/ShipyardLauncher.app exec /bin/bash --noprofile --norc "$HOME/.local/libexec/shipyard-steward-tick.sh"
fi
exit 64
"""


class StewardTickLauncherTests(unittest.TestCase):
    """The tick routes itself through ShipyardLauncher.app once activated."""

    run_tick = StewardTickArchiveTests.run_tick
    tearDown = StewardTickArchiveTests.tearDown

    def setUp(self):
        StewardTickArchiveTests.setUp(self)
        libexec = self.home / ".local" / "libexec"
        libexec.mkdir(parents=True)
        self.installed = libexec / "shipyard-steward-tick.sh"
        self.installed.write_text(SCRIPT.read_text())
        self.installed.chmod(0o755)
        exe = libexec / "ShipyardLauncher.app" / "Contents" / "MacOS" / "shipyard-launcher"
        exe.parent.mkdir(parents=True)
        exe.write_text(FAKE_LAUNCHER)
        exe.chmod(0o755)
        self.record = self.home / ".local" / "share" / "shipyard" / "launcher" / "activation.json"
        self.calls = self.home / "launcher-calls"

    def activate(self):
        self.record.parent.mkdir(parents=True, exist_ok=True)
        self.record.write_text('{"schema": 1}\n')

    def run_installed(self, **env):
        current = self.env.copy()
        current.update(env)
        return subprocess.run(["/bin/bash", str(self.installed)], env=current, text=True, capture_output=True)

    def summary(self):
        return (self.log_dir / "summary.log").read_text()

    def test_not_activated_runs_directly_without_calling_the_launcher(self):
        result = self.run_installed()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("launcher=direct", self.summary())
        self.assertFalse(self.calls.exists())

    def test_activated_tick_runs_under_the_launcher(self):
        self.activate()
        result = self.run_installed()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls.read_text().splitlines(), ["--launcher-active", "--launcher-script steward-tick"])
        self.assertIn("acme/repo rc=0", self.summary())
        self.assertIn("launcher=app", self.summary())
        self.assertNotIn("launcher=direct", self.summary())

    def test_launcher_refusal_falls_back_and_says_why(self):
        self.activate()
        result = self.run_installed(FAKE_VERIFY_RC="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls.read_text().splitlines(), ["--launcher-active"])
        self.assertIn("launcher=direct reason=not_active rc=1: grant_revoked: demoted", self.summary())
        self.assertIn("acme/repo rc=0", self.summary())

    def test_exit_zero_without_an_active_verdict_runs_directly(self):
        self.activate()
        result = self.run_installed(FAKE_ACTIVE_NO_VERDICT="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls.read_text().splitlines(), ["--launcher-active"])
        self.assertIn("launcher=direct reason=not_active rc=0: grant_cached", self.summary())

    def test_a_hung_launcher_cannot_stall_the_tick(self):
        self.activate()
        started = time.monotonic()
        result = self.run_installed(FAKE_ACTIVE_HANG="1", SHIPYARD_STEWARD_LAUNCHER_TIMEOUT_S="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(time.monotonic() - started, 20)
        self.assertIn("launcher=direct reason=not_active rc=124: timed out after 1s", self.summary())
        self.assertIn("acme/repo rc=0", self.summary())

    def test_a_failed_exec_runs_the_tick_directly(self):
        self.activate()
        result = self.run_installed(FAKE_EXEC_FAILS="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("launcher=direct reason=not_active rc=exec_failed", self.summary())
        self.assertIn("acme/repo rc=0", self.summary())
        self.assertIn("launcher=direct", self.summary().splitlines()[-1])

    def test_a_launcher_fallback_never_routes_again(self):
        self.activate()
        result = self.run_installed(SHIPYARD_LAUNCHER_FALLBACK="launcher-script-mismatch")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.calls.exists())
        self.assertIn("launcher=direct reason=launcher-script-mismatch", self.summary())
        self.assertIn("launcher=direct invariants", self.summary().replace("launcher=direct reason", "x"))

    def test_only_the_installed_copy_routes(self):
        self.activate()
        result = self.run_tick()  # the repository copy, not ~/.local/libexec
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.calls.exists())
        self.assertIn("launcher=direct", self.summary())

    def findings(self):
        return [line for line in self.summary().splitlines() if " launcher-fallback " in line]

    def test_an_unknown_grant_is_asked_again_before_falling_back(self):
        self.activate()
        result = self.run_installed(FAKE_UNKNOWN_TIMES="1", SHIPYARD_STEWARD_LAUNCHER_RETRY_S="0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls.read_text().splitlines(),
                         ["--launcher-active", "--launcher-active", "--launcher-script steward-tick"])
        self.assertIn("launcher=app", self.summary())
        self.assertEqual(self.findings(), [])

    def test_an_unknown_grant_twice_falls_back_loudly(self):
        self.activate()
        result = self.run_installed(FAKE_UNKNOWN_TIMES="2", SHIPYARD_STEWARD_LAUNCHER_RETRY_S="0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls.read_text().splitlines(), ["--launcher-active", "--launcher-active"])
        self.assertIn("launcher=direct reason=not_active rc=1: grant_unknown: errno=4", self.summary())
        [finding] = self.findings()
        self.assertRegex(finding, r"^\d{8}T\d{6}Z launcher-fallback reason=grant_unknown FINDING detail=rc=1_grant_unknown:_errno=4$")
        self.assertIn("acme/repo rc=0", self.summary())

    def test_other_refusals_are_not_retried_but_are_loud(self):
        self.activate()
        self.run_installed(FAKE_VERIFY_RC="1")
        self.assertEqual(self.calls.read_text().splitlines(), ["--launcher-active"])
        [finding] = self.findings()
        self.assertIn("launcher-fallback reason=grant_revoked FINDING", finding)

    def test_every_fallback_with_an_activation_record_is_loud(self):
        cases = {
            "timed_out": dict(FAKE_ACTIVE_HANG="1", SHIPYARD_STEWARD_LAUNCHER_TIMEOUT_S="1"),
            "exec_failed": dict(FAKE_EXEC_FAILS="1"),
            "grant_cached": dict(FAKE_ACTIVE_NO_VERDICT="1"),
            "launcher-script-mismatch": dict(SHIPYARD_LAUNCHER_FALLBACK="launcher-script-mismatch"),
        }
        for reason, env in cases.items():
            with self.subTest(reason=reason):
                self.tearDown()
                self.setUp()
                self.activate()
                self.run_installed(**env)
                [finding] = self.findings()
                self.assertIn(f"launcher-fallback reason={reason} FINDING", finding)

    def test_a_missing_launcher_with_a_record_is_loud(self):
        self.activate()
        (self.home / ".local" / "libexec" / "ShipyardLauncher.app" / "Contents" / "MacOS" / "shipyard-launcher").unlink()
        result = self.run_installed()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("launcher=direct reason=launcher_missing", self.summary())
        [finding] = self.findings()
        self.assertIn("launcher-fallback reason=launcher_missing FINDING", finding)

    def test_a_probe_that_hit_its_deadline_is_not_retried(self):
        self.activate()
        self.run_installed(FAKE_PROBE_DEADLINE="1", SHIPYARD_STEWARD_LAUNCHER_RETRY_S="0")
        self.assertEqual(self.calls.read_text().splitlines(), ["--launcher-active"])
        [finding] = self.findings()
        self.assertIn("launcher-fallback reason=grant_unknown FINDING", finding)

    def test_a_demoted_record_is_loud_on_every_tick(self):
        self.record.parent.mkdir(parents=True, exist_ok=True)
        demoted = self.record.with_name("activation.json.demoted-1763190000")
        demoted.write_text('{"schema": 2}\n')
        for _ in range(2):
            result = self.run_installed()
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.calls.exists())
        self.assertEqual(self.summary().count("launcher=direct reason=grant_revoked_demoted"), 2)
        findings = self.findings()
        self.assertEqual(len(findings), 2)
        self.assertIn("launcher-fallback reason=grant_revoked_demoted FINDING", findings[0])
        self.assertIn(demoted.name, findings[0])
        # Reactivated: the old demoted file no longer pages.
        self.activate()
        self.run_installed()
        self.assertEqual(len(self.findings()), 2)

    def test_no_finding_without_an_activation_record_or_when_off(self):
        self.run_installed()
        self.activate()
        self.run_installed(SHIPYARD_STEWARD_LAUNCHER="off")
        self.run_tick()  # the repository copy never routes
        self.assertEqual(self.findings(), [])

    def test_off_switch(self):
        self.activate()
        result = self.run_installed(SHIPYARD_STEWARD_LAUNCHER="off")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.calls.exists())


if __name__ == "__main__":
    unittest.main()


CANARY_RECORDER = """
import ctypes, json, os, sys
libc = ctypes.CDLL(None)
responsible = libc.responsibility_get_pid_responsible_for_pid
responsible.restype, responsible.argtypes = ctypes.c_int, [ctypes.c_int]
with open(os.path.join(os.environ["HOME"], "canary-launcher.json"), "w") as out:
    json.dump({"own_responsible": responsible(os.getpid()) == os.getpid(),
               "cwd": os.getcwd(), "argv": sys.argv[1:]}, out)
print("release-canary status=pass tag=v1.0.1 issue=closed #5")
"""


@unittest.skipUnless(sys.platform == "darwin", "macOS responsibility")
class StewardTickReleaseCanaryLauncherTests(unittest.TestCase):
    """A detached rehearsal keeps the launcher's privacy identity after the tick."""

    run_tick = StewardTickArchiveTests.run_tick
    tearDown = StewardTickArchiveTests.tearDown
    activate = StewardTickLauncherTests.activate
    run_installed = StewardTickLauncherTests.run_installed
    summary = StewardTickLauncherTests.summary

    def setUp(self):
        StewardTickLauncherTests.setUp(self)
        self.env["SHIPYARD_RELEASE_CANARY"] = "on"
        (self.home / "canary-recorder.py").write_text(CANARY_RECORDER)
        shipyard = self.home / ".local" / "bin" / "shipyard"
        shipyard.write_text(
            "#!/bin/bash\n"
            "if [ \"$1\" = --version ]; then echo 'shipyard 1.0'; exit 0; fi\n"
            "if [ \"$1\" = release-canary ]; then\n"
            "  [ \"$3\" = --help ] && exit 0\n"
            "  echo \"$*\" > \"$HOME/canary-direct\"\n"
            "  echo 'release-canary status=pass tag=v1.0.1'; exit 0\n"
            "fi\n"
            "printf '%s\\n' '{\"repos\":[]}'\n"
        )
        self.record_file = self.home / "canary-launcher.json"

    def wait_for(self, text):
        for _ in range(150):
            if text in self.summary():
                return
            time.sleep(0.1)
        self.fail(f"{text!r} never reached summary.log:\n{self.summary()}")

    def test_an_activated_tick_runs_the_rehearsal_through_the_launcher_disclaimed(self):
        self.activate()
        result = self.run_installed()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.wait_for("acme/repo release-canary status=pass")
        record = json.loads(self.record_file.read_text())
        self.assertTrue(record["own_responsible"], record)
        self.assertEqual(record["argv"], ["release-canary", "run", "--repo", "acme/repo", "--daily", "--apply"])
        self.assertEqual(os.path.realpath(record["cwd"]),
                         os.path.realpath(self.home / ".local" / "share" / "shipyard-steward" / "repo"))
        self.assertIn("release-canary status=pass tag=v1.0.1 issue=closed #5 launcher=app", self.summary())
        self.assertFalse((self.home / "canary-direct").exists())

    def test_a_tick_not_under_the_launcher_runs_the_rehearsal_directly(self):
        result = self.run_installed()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.wait_for("acme/repo release-canary status=pass")
        self.assertIn("release-canary status=pass tag=v1.0.1 launcher=direct", self.summary())
        self.assertFalse(self.record_file.exists())

    def test_without_the_disclaim_it_runs_directly_and_says_so(self):
        # A python3 whose ctypes cannot set the disclaim: the spawner names it
        # and runs nothing, so the rehearsal runs directly, once.
        self.activate()
        installed = self.installed.read_text()
        self.assertEqual(installed.count("responsibility_spawnattrs_setdisclaim(ctypes.byref(attr), 1)"), 1)
        self.installed.write_text(installed.replace(
            "responsibility_spawnattrs_setdisclaim(ctypes.byref(attr), 1)",
            "no_such_symbol_for_test(ctypes.byref(attr), 1)"))
        result = self.run_installed()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.wait_for("acme/repo release-canary status=pass")
        self.assertIn("launcher-fallback reason=disclaim_unavailable FINDING", self.summary())
        self.assertIn("release-canary status=pass tag=v1.0.1 launcher=direct", self.summary())
        self.assertFalse(self.record_file.exists())
