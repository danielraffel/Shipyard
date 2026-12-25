#!/usr/bin/env python3
"""Tests for tools/metrics/release_notify.py (run: python3 tools/metrics/test_release_notify.py)."""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_notify as rn  # noqa: E402

LEAD = {"host": "m5s", "target": "A90D2C0A-A0E4-4045-9242-42F522E78E95",
        "socket": "/tmp/cmux-nightly.sock"}
ORCH_M3 = {"host": "local", "target": "654D7FD3-5762-47E1-9E06-3E6ED569FB76",
           "socket": "/tmp/cmux-nightly.sock"}
ORCH = {"host": "local", "target": "workspace:3", "socket": ""}


def issue(number: int = 1500, key: str | None = "v1.2.0:release_run_failed") -> dict:
    body = (f"<!-- release-blocked-key: {key} -->\n" if key else "") + (
        "_Auto-generated._\n\n**v1.2.0 is not released and installable.**\n\n"
        "- **release_run_failed**: release.yml run https://run/7 concluded failure\n"
        "  - Fix: re-run it\n")
    return {"number": number, "title": "Release blocked: the current version is not released",
            "html_url": f"https://github.com/o/r/issues/{number}", "body": body}


class TargetTests(unittest.TestCase):
    def test_parses_hosts_sockets_and_comments(self) -> None:
        targets, refused = rn.parse_targets(
            "# lead\nm5s A90D2C0A-A0E4-4045-9242-42F522E78E95 /tmp/cmux-nightly.sock\n"
            "local workspace:3  # m3\n\n")
        self.assertEqual(targets, [LEAD, ORCH])
        self.assertEqual(refused, [])

    def test_refuses_shell_syntax_and_bad_shapes(self) -> None:
        targets, refused = rn.parse_targets(
            "m5s surface:1;rm\nm5s\nm5s a b c\n-F/tmp/evil surface:1\nm5s --socket\n"
            "m5s surface:1 -oProxyCommand=x\n")
        self.assertEqual(targets, [])
        self.assertEqual(len(refused), 6)

    def test_remote_command_is_batch_ssh_and_reads_the_text_from_stdin(self) -> None:
        self.assertEqual(rn.command(LEAD), [
            "ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "--", "m5s", "cmux", "--socket",
            "/tmp/cmux-nightly.sock", "agent", "message", "A90D2C0A-A0E4-4045-9242-42F522E78E95", "--from",
            "shipyard-release-watch", "--", "-"])
        self.assertEqual(rn.command(ORCH)[:4], ["cmux", "agent", "message", "workspace:3"])

    def test_shipped_default_names_both_leads_by_stable_id(self) -> None:
        text = (Path(rn.HERE) / "release-notify-targets.txt").read_text()
        targets, refused = rn.parse_targets(text)
        self.assertEqual(targets, [ORCH_M3, LEAD])
        self.assertEqual(refused, [])
        for t in targets:  # surface:N refs change after a reboot
            self.assertNotRegex(t["target"], r"^(surface|workspace):\d+$")


class PlanTests(unittest.TestCase):
    def deliver_all(self, state: dict, issues: list[dict], targets: list[dict]) -> list[dict]:
        owed = rn.plan(issues, state, targets)
        for msg in owed:
            rn.record(state, msg, issues)
        rn.prune(state, issues, targets)
        return owed

    def test_a_new_issue_goes_to_every_target_once(self) -> None:
        state: dict = {}
        owed = self.deliver_all(state, [issue()], [LEAD, ORCH])
        self.assertEqual(len(owed), 2)
        self.assertIn("Release blocked", owed[0]["text"])
        self.assertIn("https://github.com/o/r/issues/1500", owed[0]["text"])
        self.assertIn("release_run_failed", owed[0]["text"])
        self.assertEqual(self.deliver_all(state, [issue()], [LEAD, ORCH]), [])

    def test_a_new_failing_step_is_news(self) -> None:
        state: dict = {}
        self.deliver_all(state, [issue()], [LEAD])
        owed = self.deliver_all(state, [issue(key="v1.2.0:latest_mismatch")], [LEAD])
        self.assertEqual([m["key"] for m in owed], ["#1500:v1.2.0:latest_mismatch"])

    def test_an_issue_without_a_marker_is_announced_once(self) -> None:
        state: dict = {}
        self.assertEqual(len(self.deliver_all(state, [issue(key=None)], [LEAD])), 1)
        self.assertEqual(self.deliver_all(state, [issue(key=None)], [LEAD]), [])

    def test_a_closed_issue_gets_one_resolved_message_then_is_forgotten(self) -> None:
        state: dict = {}
        self.deliver_all(state, [issue()], [LEAD])
        owed = self.deliver_all(state, [], [LEAD])
        self.assertEqual(len(owed), 1)
        self.assertIn("fixed or superseded", owed[0]["text"])
        self.assertEqual(state.get("reported"), {})
        self.assertEqual(self.deliver_all(state, [], [LEAD]), [])

    def test_a_failed_delivery_is_retried(self) -> None:
        state: dict = {}
        owed = rn.plan([issue()], state, [LEAD])
        self.assertEqual(len(owed), 1)  # not recorded: send failed
        self.assertEqual(len(rn.plan([issue()], state, [LEAD])), 1)


class RunTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.targets = self.dir / "targets"
        self.targets.write_text("m5s A90D2C0A-A0E4-4045-9242-42F522E78E95 /tmp/cmux-nightly.sock\n")

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def args(self, **over: object) -> argparse.Namespace:
        a = argparse.Namespace(state=str(self.dir / "state.json"),
                               summary=str(self.dir / "summary.log"), targets=str(self.targets),
                               repo="o/r", interval=600.0, ghapp="ghapp", cmux="cmux",
                               force=False, dry_run=False, alerts=False,
                               alerts_config=str(self.dir / "no-alerts.json"),
                               drain_state=str(self.dir / "drain-watch-state.json"))
        for k, v in over.items():
            setattr(a, k, v)
        return a

    def fake(self, issues: list[dict], send_rc: int = 0, comment_rc: int = 0):
        calls: list[list[str]] = []

        def run(cmd, **kw):
            calls.append(cmd)
            if cmd[0] == "ghapp" and "-X" in cmd:
                return subprocess.CompletedProcess(cmd, comment_rc, stdout="{}",
                                                   stderr="" if comment_rc == 0 else "HTTP 502")
            if cmd[0] == "ghapp":
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(issues), stderr="")
            return subprocess.CompletedProcess(cmd, send_rc, stdout="",
                                               stderr="" if send_rc == 0 else "no such surface")
        return calls, run

    def test_sends_once_logs_and_respects_the_interval(self) -> None:
        calls, run = self.fake([issue()])
        with mock.patch.object(rn.subprocess, "run", run):
            lines = rn.run(self.args(), now=1000.0)
            self.assertTrue(any("release-notify sent=1 failed=0 open=1" in ln for ln in lines))
            self.assertEqual(rn.run(self.args(), now=1200.0), [])  # inside the interval
            rn.run(self.args(), now=2000.0)  # nothing new to say
        sends = [c for c in calls if c[0] == "ssh"]
        self.assertEqual(len(sends), 1)
        self.assertIn("sent=1", (self.dir / "summary.log").read_text())

    def test_an_unresolvable_target_falls_back_to_one_issue_comment(self) -> None:
        calls, run = self.fake([issue()], send_rc=1)
        with mock.patch.object(rn.subprocess, "run", run):
            first = rn.run(self.args(), now=1000.0)
            rn.run(self.args(), now=2000.0)
            third = rn.run(self.args(), now=3000.0)
            rn.run(self.args(), now=4000.0)  # delivered by comment: nothing more
        self.assertFalse(any("ERROR" in ln for ln in first))  # one failure is not news
        self.assertEqual(len([c for c in calls if c[0] == "ssh"]), 3)
        comments = [c for c in calls if c[0] == "ghapp" and "-X" in c]
        self.assertEqual(len(comments), 1)
        self.assertIn("repos/o/r/issues/1500/comments", comments[0])
        self.assertIn("could not reach", " ".join(comments[0]))
        self.assertIn("Release blocked", " ".join(comments[0]))
        self.assertTrue(any("unreachable after 3 tries" in ln and "commented on #1500" in ln
                            for ln in third))
        self.assertEqual((self.dir / "summary.log").read_text().count("unreachable"), 1)

    def test_a_target_that_never_resolves_and_no_comment_gives_up_after_a_day(self) -> None:
        calls, run = self.fake([issue()], send_rc=1, comment_rc=1)
        with mock.patch.object(rn.subprocess, "run", run):
            for n in range(5):
                rn.run(self.args(), now=1000.0 + n * 3600)
            lines = rn.run(self.args(), now=1000.0 + 25 * 3600)
            rn.run(self.args(), now=1000.0 + 26 * 3600)
        self.assertTrue(any("gave up" in ln for ln in lines))
        self.assertEqual(len([c for c in calls if c[0] == "ssh"]), 6)

    def test_failures_are_counted_per_message_and_target(self) -> None:
        state: dict = {}
        a = self.args()
        msg = rn.plan([issue()], state, [LEAD])[0]
        rn.on_failure(state, msg, [issue()], "x", 1.0, "s", a)
        rn.on_failure(state, msg, [issue()], "x", 2.0, "s", a)
        self.assertEqual(state["failures"][f"{msg['key']}@{rn.dest(LEAD)}"]["count"], 2)

    def test_failures_of_a_superseded_key_are_forgotten(self) -> None:
        calls, run = self.fake([issue()], send_rc=1)
        with mock.patch.object(rn.subprocess, "run", run):
            rn.run(self.args(), now=1000.0)
            rn.run(self.args(), now=2000.0)
        calls, run = self.fake([issue(key="v1.2.0:latest_mismatch")], send_rc=1)
        with mock.patch.object(rn.subprocess, "run", run):
            rn.run(self.args(), now=3000.0)
        state = json.loads((self.dir / "state.json").read_text())
        self.assertEqual([v["count"] for v in state["failures"].values()], [1])

    def test_a_github_read_error_is_logged_not_raised(self) -> None:
        def run(cmd, **kw):
            return subprocess.CompletedProcess(cmd, 1, stdout="", stderr="HTTP 502")
        with mock.patch.object(rn.subprocess, "run", run):
            lines = rn.run(self.args(), now=1000.0)
        self.assertTrue(any("ERROR read" in ln and "HTTP 502" in ln for ln in lines))

    def test_dry_run_sends_and_saves_nothing(self) -> None:
        calls, run = self.fake([issue()])
        with mock.patch.object(rn.subprocess, "run", run):
            lines = rn.run(self.args(dry_run=True), now=1000.0)
        self.assertTrue(any("would send #1500" in ln for ln in lines))
        self.assertFalse(any(c[0] == "ssh" for c in calls))
        self.assertFalse((self.dir / "state.json").exists())

    def test_tick_mode_never_fails(self) -> None:
        with mock.patch.object(rn, "run", side_effect=RuntimeError("boom")):
            self.assertEqual(rn.main(["--tick", "--log-dir", str(self.dir)]), 0)


FIX = Path(__file__).resolve().parent / "fixtures" / "fleet_alerts"
BOT = 288178668
NOW = 1796002800.0  # 2026-11-30T01:40:00Z; fixtures are touched to this by the tests
STAMP = "20261130T014000Z"


def own(key: str, event: str, day: str = "2026-11-30", uid: int = BOT) -> dict:
    return {"user": {"id": uid}, "created_at": f"{day}T00:10:00Z",
            "body": f"<!-- fleet-alert key={key} event={event} -->\nx"}


class SourceParseTests(unittest.TestCase):
    def test_serving_truth_open_episode_only(self) -> None:
        conds = rn.episode_conditions(json.loads((FIX / "serving-truth-episodes.json").read_text()), "m3")
        self.assertEqual([c["key"] for c in conds], ["serving_truth:scan_blind_while_queued:studio"])
        self.assertEqual(conds[0]["source"], "serving_truth:m3")
        self.assertEqual(rn.episode_conditions({}, "m3"), [])

    def test_drain_watch_allowlist_runs_and_head_free_keys(self) -> None:
        conds = rn.drain_conditions(json.loads((FIX / "drain-watch-state.json").read_text()))
        self.assertEqual(sorted(c["key"] for c in conds), [
            "base_held:Generous-Corp/vellum", "base_stalled:Generous-Corp/pulp",
            "merge_group_never_started:Generous-Corp/vellum",
            "merge_group_stalled:Generous-Corp/pulp", "stuck_approved:Generous-Corp/vellum#811"])
        stuck = next(c for c in conds if c["key"].startswith("stuck_approved"))
        self.assertIn("issues/1730", " ".join(stuck["lines"]))

    def test_invariants_newest_line_per_repo_and_paren_tokens(self) -> None:
        # the fixture lines are dated 2026-11-29; judge them as of 01:41Z that day
        at = dt_epoch("20261129T014100Z")
        conds, ok, bad = rn.invariant_conditions((FIX / "summary.log").read_text(), at)
        self.assertEqual(len(bad), 2)  # the ERROR repo and the stale repo are errors, not silence
        self.assertEqual(sorted(c["key"] for c in conds), [
            "invariant:Generous-Corp/pulp:required_context_producer",
            "invariant:Generous-Corp/pulp:required_never_ran",
            "invariant:danielraffel/pulp-gpu-nam:approval_admission_config"])
        # ok repo, ERROR repo and the stale repo: only the first is read cleanly
        self.assertIn("invariants:danielraffel/Shipyard", ok)
        self.assertNotIn("invariants:Generous-Corp/vellum", ok)
        self.assertNotIn("invariants:danielraffel/tartci", ok)

    def test_gather_reads_fixture_files_and_marks_a_stale_file_unread(self) -> None:
        with tempfile.TemporaryDirectory() as d:
            drain = Path(d) / "drain.json"
            drain.write_text((FIX / "drain-watch-state.json").read_text())
            summ = Path(d) / "summary.log"
            summ.write_text((FIX / "summary.log").read_text())
            at = dt_epoch("20261129T014100Z")
            os.utime(drain, (at, at))
            os.utime(summ, (at - 7200, at - 7200))  # stale
            a = argparse.Namespace(drain_state=str(drain), summary=str(summ))
            cfg = {"serving_truth_hosts": []}
            conds, ok, errors = rn.gather(cfg, a, at)
        self.assertEqual(len(conds), 5)
        self.assertEqual(ok, {"drain_watch"})
        self.assertEqual(len(errors), 1)
        self.assertIn("stale", errors[0])

    def test_episode_file_is_read_over_batch_ssh_not_events(self) -> None:
        seen = []

        def fake(cmd, **kw):
            seen.append(cmd)
            return subprocess.CompletedProcess(cmd, 0, stdout='100\n95\n{"episodes": {}}', stderr="")
        with mock.patch.object(rn.subprocess, "run", fake):
            rn.read_episode_file("m3")
        self.assertEqual(seen[0][:6], ["ssh", "-n", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10"])
        self.assertIn("serving-truth-episodes.json", seen[0][-1])
        self.assertNotIn("events.jsonl", " ".join(seen[0]))


REFUSED = ("{at} fleet-deploy INCIDENT unit=pass-runner refused rev={rev} reason=timeout "
           "detail=pass-runner command timed out after 900s: ['bash', 'scripts/install-pass-runner.sh']\n")
INSTALLED = "{at} fleet-deploy unit=pass-runner installed rev={rev} from=605db48b10b7\n"


class DeployRefusedTests(unittest.TestCase):
    """The lines m3 wrote on 2026-12-25, when it ran old code and nobody was told."""

    def passes(self, *logs: str) -> list[str]:
        """What run_alerts posts, one pass per log, with the real gather."""
        posts: list[str] = []
        with tempfile.TemporaryDirectory() as d:
            a = argparse.Namespace(state=f"{d}/state.json", summary=f"{d}/summary.log", repo="o/r", ghapp="ghapp",
                                   alerts=True, dry_run=False, alerts_config=f"{d}/none.json", drain_state=f"{d}/none")
            state: dict = {}
            with mock.patch.object(rn, "comment", lambda g, r, n, body: (posts.append(body) or True, "")), \
                    mock.patch.object(rn, "thread_comments", lambda *x: []), \
                    mock.patch.object(rn, "read_episode_file", lambda *x: {"episodes": {}}), \
                    mock.patch.dict(os.environ, {"SHIPYARD_FLEET_ALERTS": ""}):
                for text in logs:
                    Path(a.summary).write_text(text)
                    os.utime(a.summary, (NOW, NOW))
                    rn.run_alerts(a, state, NOW, STAMP)
        return posts

    def test_one_alert_per_revision_and_one_when_it_is_installed(self) -> None:
        one = REFUSED.format(at="20261225T090344Z", rev="c9156cae41cd")
        again = one + REFUSED.format(at="20261225T093052Z", rev="c9156cae41cd") * 2
        posts = self.passes(one, again, again, again + INSTALLED.format(at="20261225T094725Z", rev="c9156cae41cd"))
        self.assertEqual([("event=open" in p, "event=close" in p) for p in posts], [(True, False), (False, True)])
        self.assertIn("deploy_refused:pass-runner:c9156cae41cd", posts[0])
        self.assertIn("cause: timeout; details are in this host's summary.log", posts[0])

    def test_nothing_of_the_log_line_but_a_fixed_cause_is_posted(self) -> None:
        # The other lines fleet-deploy writes for a refused install; the thread is public.
        log = "log=/Users/someone/.local/share/shipyard-steward/deploy/pass-runner-install-x.log"
        for tail, cause in ((f"rc=1 installed=605db48b10b7 {log}", "rc=1"),
                            (f"reason=assembled pass-runner self-test failed reason=refusing: secret-test.py failed, {log}", "other"),
                            (f"reason=timeout detail=pass-runner command timed out after 900s: ['bash', '/Users/someone/x'] {log}", "timeout"),
                            ("reason=[Errno 2] No such file: '/Users/someone/repo'", "other"),
                            ("reason=timeouts-of-/Users/someone", "other")):
            for mark in ("INCIDENT ", ""):
                with self.subTest(tail + mark):
                    post, = self.passes(f"20261225T090344Z fleet-deploy {mark}unit=pass-runner refused rev=c9156cae41cd {tail}\n")
                    self.assertIn(f"cause: {cause};", post)
                    for word in ("/Users", "someone", "log=", "detail=", "secret-test", "605db48b10b7", "bash"):
                        self.assertNotIn(word, post)

    def test_a_newer_refused_revision_is_a_new_alert(self) -> None:
        one = REFUSED.format(at="20261225T090344Z", rev="c9156cae41cd")
        posts = self.passes(one, one + REFUSED.format(at="20261225T093052Z", rev="aaaabbbbcccc"))
        self.assertEqual(sum("event=open" in p for p in posts), 2)
        self.assertEqual(sum("event=close" in p for p in posts), 1)

    def test_an_installed_revision_and_other_units_are_no_alert(self) -> None:
        self.assertEqual(self.passes(REFUSED.format(at="20261225T090344Z", rev="c9156cae41cd")
                                     + INSTALLED.format(at="20261225T094725Z", rev="c9156cae41cd")
                                     + "20261225T100000Z fleet-deploy unit=tick refused reason=fetch_failed\n"), [])

    def test_a_log_without_a_word_about_installs_clears_nothing(self) -> None:
        posts = self.passes(REFUSED.format(at="20261225T090344Z", rev="c9156cae41cd"), "20261225T100000Z other line\n")
        self.assertEqual(len(posts), 1)


def vellum_issues() -> list[dict]:
    return json.loads((FIX / "vellum-open-issues.json").read_text())


def completed(cmd: list[str], rc: int = 0, out: object = None) -> subprocess.CompletedProcess:
    return subprocess.CompletedProcess(cmd, rc, stdout=json.dumps(out if out is not None else []), stderr="")


class BaseHeldDeliveryTests(unittest.TestCase):
    def test_base_held_is_delivered_with_its_newest_reading_first(self) -> None:
        conds = rn.drain_conditions(json.loads((FIX / "drain-watch-state.json").read_text()))
        held = next(c for c in conds if c["key"] == "base_held:Generous-Corp/vellum")
        first = held["lines"][0]
        for want in ("provenance-verify", "35m", "2 PR(s) held: Generous-Corp/vellum#868, Generous-Corp/vellum#869", "observatory-verify concluded"):
            self.assertIn(want, first)
        self.assertIn("issues/1805", held["lines"][-1])
        body = rn.alert_body("open", held, "n1")
        self.assertIn("key=base_held:Generous-Corp/vellum event=open", body)

    def test_base_held_needs_two_sightings_like_every_drain_kind(self) -> None:
        data = {"findings": {"base_held:o/r": {"runs": 1, "detail": "x", "evidence": []}}}
        self.assertEqual(rn.drain_conditions(data), [])
        self.assertEqual(len(rn.drain_conditions(data, frozenset({"base_held:o/r"}))), 1)


class ObservatoryBudgetTests(unittest.TestCase):
    REPO = "Generous-Corp/vellum"

    def test_pending_at_the_warning_level_is_an_early_warning_with_a_next_action(self) -> None:
        conds = rn.observatory_condition(self.REPO, vellum_issues())
        self.assertEqual([c["key"] for c in conds], ["observatory_budget:Generous-Corp/vellum"])
        c = conds[0]
        self.assertEqual(c["source"], "observatory_budget:Generous-Corp/vellum")
        self.assertIn("72 pending events, warning level 15", c["title"])
        text = "\n".join(c["lines"])
        self.assertIn("cause: observatory_budget", text)
        self.assertIn("next_action: open classification PRs", text)
        self.assertIn("over the limit 20", text)
        self.assertIn("issues/821", text)

    def test_under_the_limit_it_still_fires_before_pushes_fail(self) -> None:
        issues = vellum_issues()
        issues[0]["body"] = issues[0]["body"].replace("72 observations", "16 observations")
        conds = rn.observatory_condition(self.REPO, issues)
        self.assertEqual(len(conds), 1)
        self.assertIn("under the limit 20", "\n".join(conds[0]["lines"]))

    def test_only_the_bot_written_issue_with_the_exact_title_counts(self) -> None:
        bot, person, overdue = vellum_issues()
        self.assertEqual(rn.observatory_condition(self.REPO, [person, overdue]), [])
        renamed = dict(bot, title="Observatory events due soon")
        self.assertEqual(rn.observatory_condition(self.REPO, [renamed]), [])

    def test_due_soon_without_count_pressure_is_clear(self) -> None:
        bot = vellum_issues()[0]
        bot["body"] = "2 pending observation event(s) reach their classification deadline within 24 hours."
        self.assertEqual(rn.observatory_condition(self.REPO, [bot]), [])

    def test_a_reworded_pressure_sentence_is_an_error_not_a_clear(self) -> None:
        bot = vellum_issues()[0]
        bot["body"] = "72 observations are pending; the warning level is 15."
        with self.assertRaises(ValueError):
            rn.observatory_condition(self.REPO, [bot])

    def test_gather_reads_through_ghread_and_marks_the_source_read(self) -> None:
        seen = []

        def fake(cmd, **kw):
            seen.append(cmd)
            return completed(cmd, out=vellum_issues())
        a = argparse.Namespace(drain_state="/nonexistent", summary="/nonexistent", ghread="ghread-x", ghapp="ghapp-x")
        cfg = {"serving_truth_hosts": [], "observatory_budget_repos": [self.REPO]}
        with mock.patch.object(rn.subprocess, "run", fake):
            conds, ok, errors = rn.gather(cfg, a, NOW)
        self.assertEqual([c["key"] for c in conds], ["observatory_budget:Generous-Corp/vellum"])
        self.assertIn("observatory_budget:Generous-Corp/vellum", ok)
        self.assertEqual(seen[0][:2], ["ghread-x", "api"])
        self.assertIn("repos/Generous-Corp/vellum/issues?state=open", seen[0][2])
        self.assertIn("labels=shipyard:needs-agent", seen[0][2])

    def test_a_failed_read_is_unread_so_an_open_alert_stays(self) -> None:
        a = argparse.Namespace(drain_state="/nonexistent", summary="/nonexistent", ghread="r", ghapp="w")
        cfg = {"serving_truth_hosts": [], "observatory_budget_repos": [self.REPO]}
        with mock.patch.object(rn.subprocess, "run", lambda cmd, **kw: completed(cmd, rc=1)):
            conds, ok, errors = rn.gather(cfg, a, NOW)
        self.assertNotIn("observatory_budget:Generous-Corp/vellum", ok)
        self.assertTrue(any(e.startswith("observatory_budget:Generous-Corp/vellum") for e in errors))

    def test_ghread_refusal_falls_back_to_ghapp_and_a_full_last_page_is_incomplete(self) -> None:
        calls = []

        def fake(cmd, **kw):
            calls.append(cmd[0])
            if cmd[0] == "r":
                return completed(cmd, rc=75)
            return completed(cmd, out=[{"number": i} for i in range(100)])
        with mock.patch.object(rn.subprocess, "run", fake):
            with self.assertRaises(RuntimeError):
                rn.read_repo_issues("r", "w", "danielraffel/x")
        self.assertEqual(calls[:2], ["r", "w"])
        self.assertEqual(len(calls), 2 * rn.OBSERVATORY_PAGES)

    def test_config_lists_repos_and_drops_unsafe_names(self) -> None:
        with tempfile.TemporaryDirectory() as d:
            p = Path(d) / "c.json"
            p.write_text(json.dumps({"enabled": True, "observatory_budget_repos": [self.REPO, "-x/y", "a b/c", 3]}))
            with mock.patch.dict(os.environ, {"SHIPYARD_FLEET_ALERTS": ""}):
                cfg = rn.load_alert_config(str(p))
                self.assertEqual(cfg["observatory_budget_repos"], [self.REPO])
                self.assertEqual(rn.load_alert_config(str(Path(d) / "none.json"))["observatory_budget_repos"], [])


def dt_epoch(stamp: str) -> float:
    import datetime
    return datetime.datetime.strptime(stamp, "%Y%m%dT%H%M%SZ").replace(tzinfo=datetime.timezone.utc).timestamp()


class AlertTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self._tmp.name)
        self.addCleanup(self._tmp.cleanup)
        self.conds: list[dict] = []
        self.ok = {"drain_watch"}
        self.errors: list[str] = []
        self.posts: list[str] = []
        self.thread: list[dict] = []
        self.post_ok = True

    def a(self, **over: object) -> argparse.Namespace:
        a = argparse.Namespace(state=str(self.dir / "state.json"), summary=str(self.dir / "summary.log"),
                               repo="o/r", ghapp="ghapp", alerts=True, dry_run=False,
                               alerts_config=str(self.dir / "none.json"),
                               drain_state=str(self.dir / "drain.json"))
        for k, v in over.items():
            setattr(a, k, v)
        return a

    def cond(self, key: str, source: str = "drain_watch") -> dict:
        return {"key": key, "source": source, "title": key, "lines": ["evidence"]}

    def go(self, state: dict, a: argparse.Namespace | None = None, now: float = NOW) -> list[str]:
        def post(ghapp, repo, number, body):
            if not self.post_ok:
                return False, "HTTP 502"
            self.posts.append(body)
            return True, ""
        with mock.patch.object(rn, "gather", lambda *x: (list(self.conds), set(self.ok), list(self.errors))), \
                mock.patch.object(rn, "comment", post), \
                mock.patch.object(rn, "thread_comments", lambda *x: list(self.thread)), \
                mock.patch.dict(os.environ, {"SHIPYARD_FLEET_ALERTS": ""}):
            return rn.run_alerts(a or self.a(), state, now, STAMP)

    def test_default_off_posts_nothing_and_reads_nothing(self) -> None:
        self.conds = [self.cond("stuck_approved:r#1")]
        self.assertEqual(self.go({}, self.a(alerts=False)), [])
        self.assertEqual(self.posts, [])

    def test_dedup_one_comment_per_key_across_passes(self) -> None:
        self.conds = [self.cond("stuck_approved:r#1")]
        state: dict = {}
        self.go(state)
        self.go(state, now=NOW + 600)
        self.go(state, now=NOW + 1200)
        self.assertEqual(len(self.posts), 1)
        self.assertIn("event=open", self.posts[0])
        self.assertIn("key=stuck_approved:r#1", self.posts[0])

    def test_key_has_no_head_so_a_new_head_is_the_same_condition(self) -> None:
        self.assertEqual(rn.normalize_drain_key("stuck_approved:o/r#5@aaaa"),
                         rn.normalize_drain_key("stuck_approved:o/r#5@bbbb"))

    def test_open_then_close_once_when_the_detector_clears(self) -> None:
        self.conds = [self.cond("base_stalled:r")]
        state: dict = {}
        self.go(state)
        self.conds = []
        self.go(state, now=NOW + 600)
        self.go(state, now=NOW + 1200)
        self.assertEqual([("event=close" in p) for p in self.posts], [False, True])
        self.assertEqual(state["alerts"]["open"], {})

    def test_an_unread_source_never_closes_an_alert(self) -> None:
        self.conds = [self.cond("base_stalled:r")]
        state: dict = {}
        self.go(state)
        self.conds, self.ok, self.errors = [], set(), ["drain_watch: stale"]
        self.go(state, now=NOW + 600)
        self.assertEqual(len(self.posts), 1)
        self.assertIn("base_stalled:r", state["alerts"]["open"])

    def test_rate_limit_ten_a_day_with_one_overflow_summary(self) -> None:
        self.conds = [self.cond(f"stuck_approved:r#{n}") for n in range(30)]
        state: dict = {}
        self.go(state)
        self.go(state, now=NOW + 600)
        self.assertEqual(len(self.posts), 10)
        self.assertEqual(sum("event=overflow" in p for p in self.posts), 1)
        self.assertEqual(sum("event=open" in p for p in self.posts), 9)
        # the next UTC day the owed ones post again, under the same cap
        self.go(state, now=NOW + 86400)
        self.assertEqual(len(self.posts), 20)

    def test_self_skip_needs_marker_and_the_bots_numeric_id(self) -> None:
        self.assertEqual(rn.own_marker(own("k", "open"), BOT), ("k", "open"))
        self.assertIsNone(rn.own_marker(own("k", "open", uid=1), BOT))  # a forged marker
        self.assertIsNone(rn.own_marker({"user": {"id": BOT}, "body": "plain"}, BOT))
        al = {"open": {}, "posts": {}, "overflow": {}}
        rn.bootstrap(al, [own("a", "open"), own("b", "open"), own("b", "close"),
                          own("c", "open", uid=1)], BOT)
        self.assertEqual(sorted(al["open"]), ["a"])  # ignores the lookalike, honours the close

    def test_restart_with_lost_state_does_not_repost(self) -> None:
        self.thread = [own("base_stalled:r", "open")]
        self.conds = [self.cond("base_stalled:r")]
        self.go({})
        self.assertEqual(self.posts, [])

    def test_restart_counts_todays_posts_toward_the_cap(self) -> None:
        self.thread = [own(f"k{n}", "open") for n in range(9)]
        self.conds = [self.cond(f"k{n}") for n in range(9)] + [self.cond("new")]
        self.go({})
        self.assertEqual([("overflow" in p) for p in self.posts], [True])

    def test_a_send_failure_is_a_log_line_not_a_condition(self) -> None:
        self.conds = [self.cond("base_stalled:r")]
        state: dict = {}
        self.post_ok = False
        lines = self.go(state)
        self.assertEqual(sum("post failed" in ln for ln in lines), 1)
        self.assertEqual(state["alerts"]["open"], {})
        self.assertEqual(self.posts, [])
        self.post_ok = True
        self.go(state, now=NOW + 600)  # retried and delivered, once
        self.assertEqual(len(self.posts), 1)

    def test_dry_run_prints_and_changes_nothing(self) -> None:
        self.conds = [self.cond("base_stalled:r")]
        state: dict = {}
        lines = self.go(state, self.a(dry_run=True))
        self.assertTrue(any("would post open base_stalled:r" in ln for ln in lines))
        self.assertEqual(self.posts, [])
        self.assertEqual(state.get("alerts", {}).get("open", {}), {})
        self.assertFalse((self.dir / "state.json").exists())

    def test_state_is_saved_after_each_post_so_a_crash_cannot_repeat_one(self) -> None:
        self.conds = [self.cond("a"), self.cond("b")]
        state: dict = {}
        calls = {"n": 0}

        def post(ghapp, repo, number, body):
            calls["n"] += 1
            if calls["n"] == 2:
                raise KeyboardInterrupt
            return True, ""
        with mock.patch.object(rn, "gather", lambda *x: (list(self.conds), {"drain_watch"}, [])), \
                mock.patch.object(rn, "comment", post), \
                mock.patch.object(rn, "thread_comments", lambda *x: []):
            with self.assertRaises(KeyboardInterrupt):
                rn.run_alerts(self.a(), state, NOW, STAMP)
        saved = json.loads((self.dir / "state.json").read_text())
        self.assertEqual(sorted(saved["alerts"]["open"]), ["a"])

    def test_config_flag_enables_and_env_off_wins(self) -> None:
        cfg = self.dir / "c.json"
        cfg.write_text(json.dumps({"enabled": True, "serving_truth_hosts": ["m3", "bad host;x"]}))
        with mock.patch.dict(os.environ, {"SHIPYARD_FLEET_ALERTS": ""}):
            c = rn.load_alert_config(str(cfg))
        self.assertTrue(c["enabled"])
        self.assertEqual(c["serving_truth_hosts"], ["m3"])
        with mock.patch.dict(os.environ, {"SHIPYARD_FLEET_ALERTS": "off"}):
            self.assertFalse(rn.load_alert_config(str(cfg))["enabled"])
        self.assertFalse(rn.load_alert_config(str(self.dir / "missing.json"))["enabled"])

    def test_run_wires_alerts_in_and_a_failure_there_does_not_break_release_notify(self) -> None:
        a = argparse.Namespace(state=str(self.dir / "s.json"), summary=str(self.dir / "sum.log"),
                               targets=None, repo="o/r", interval=0.0, ghapp="ghapp", cmux="cmux",
                               force=True, dry_run=True, alerts=True, alerts_config=str(self.dir / "n.json"),
                               drain_state=str(self.dir / "d.json"))
        with mock.patch.object(rn, "open_issues", return_value=[]), \
                mock.patch.object(rn, "run_alerts", side_effect=RuntimeError("boom")):
            lines = rn.run(a, now=NOW)
        self.assertTrue(any("fleet-alerts internal error" in ln for ln in lines))


class HoldRepairTests(AlertTests):
    """One class: an alert clears only when its source was read fresh and
    complete this pass and the condition is absent from that read."""

    def ssh(self, rc: int = 0, out: str = '100\n95\n{"episodes": {}}'):
        return mock.patch.object(rn.subprocess, "run", lambda cmd, **kw:
                                 subprocess.CompletedProcess(cmd, rc, stdout=out, stderr=""))

    # f1
    def test_f1_an_open_key_survives_the_two_sighting_filter_on_a_new_head(self) -> None:
        data = {"findings": {"stuck_approved:o/r#5@newhead": {"runs": 1, "issue": None, "evidence": []}}}
        self.assertEqual(rn.drain_conditions(data), [])  # a new alert needs two sightings
        kept = rn.drain_conditions(data, frozenset({"stuck_approved:o/r#5"}))
        self.assertEqual([c["key"] for c in kept], ["stuck_approved:o/r#5"])
        data["findings"]["stuck_approved:o/r#5@old"] = {"runs": 9, "issue": 1, "evidence": []}
        self.assertEqual(len(rn.drain_conditions(data, frozenset({"stuck_approved:o/r#5"}))), 1)

    def test_f1_through_a_pass_no_false_clear_and_no_second_open(self) -> None:
        state = {"alerts": {"bootstrapped": True, "open": {"stuck_approved:o/r#5": {"source": "drain_watch"}},
                            "posts": {}, "overflow": {}, "failures": {}}}
        self.conds = [self.cond("stuck_approved:o/r#5")]
        self.go(state)
        self.assertEqual(self.posts, [])

    # f2
    def test_f2_stale_local_and_remote_episode_files_are_unread(self) -> None:
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / "e.json"
            f.write_text('{"episodes": {}}')
            old = rn.EPISODES
            rn.EPISODES = str(f)
            try:
                self.assertEqual(rn.read_episode_file("local", os.path.getmtime(f) + 60), {"episodes": {}})
                with self.assertRaises(RuntimeError):
                    rn.read_episode_file("local", os.path.getmtime(f) + 3600)
            finally:
                rn.EPISODES = old
        with self.ssh(out='10000\n100\n{"episodes": {}}'):
            with self.assertRaises(RuntimeError):
                rn.read_episode_file("m3")
        with self.ssh():
            self.assertEqual(rn.read_episode_file("m3"), {"episodes": {}})

    # f3
    def test_f3_bootstrap_restores_the_source_and_needs_it_read_to_close(self) -> None:
        body = lambda k, src: f"<!-- fleet-alert key={k} event=open source={src} id=x -->"
        self.thread = [{"user": {"id": BOT}, "created_at": "2026-11-30T00:00:00Z", "body": body("a", "invariants:o/r")},
                       {"user": {"id": BOT}, "created_at": "2026-11-30T00:00:00Z", "body": body("b", "serving_truth:gone")},
                       {"user": {"id": BOT}, "created_at": "2026-11-30T00:00:00Z",
                        "body": "<!-- fleet-alert key=c event=open -->"}]
        state: dict = {}
        self.ok = {"drain_watch"}  # neither o/r invariants nor host "gone" was read
        self.go(state)
        self.assertEqual(self.posts, [])
        self.assertEqual(sorted(state["alerts"]["open"]), ["a", "b", "c"])
        self.assertEqual(state["alerts"]["open"]["a"]["source"], "invariants:o/r")
        self.ok = {"invariants:o/r"}  # now a's source is read fresh and the key is absent
        self.go(state, now=NOW + 600)
        self.assertEqual(len(self.posts), 1)
        self.assertIn("key=a event=close", self.posts[0])
        self.assertEqual(sorted(state["alerts"]["open"]), ["b", "c"])

    def test_f3_stale_or_error_invariant_repos_are_errors_and_clear_nothing(self) -> None:
        with tempfile.TemporaryDirectory() as d:
            summ = Path(d) / "summary.log"
            summ.write_text((FIX / "summary.log").read_text())
            at = dt_epoch("20261129T014100Z")
            os.utime(summ, (at, at))
            a = argparse.Namespace(drain_state=str(Path(d) / "none"), summary=str(summ))
            conds, ok, errors = rn.gather({"serving_truth_hosts": []}, a, at)
        self.assertTrue(any("invariants:Generous-Corp/vellum" in e for e in errors))
        self.assertTrue(any("invariants:danielraffel/tartci" in e for e in errors))
        self.assertNotIn("invariants:Generous-Corp/vellum", ok)

    # f4
    def test_f4_a_missing_or_unreadable_file_is_unread_not_empty(self) -> None:
        old = rn.EPISODES
        rn.EPISODES = str(self.dir / "missing.json")
        try:
            with self.assertRaises(OSError):
                rn.read_episode_file("local", NOW)
        finally:
            rn.EPISODES = old
        with self.ssh(rc=3, out=""):
            with self.assertRaises(RuntimeError):
                rn.read_episode_file("m3")
        with self.ssh(out='100\n95\n{}'):
            with self.assertRaises(ValueError):
                rn.read_episode_file("m3")
        with self.assertRaises(ValueError):
            rn.drain_conditions({})

    def test_f4_gather_reports_the_failed_host_and_marks_it_unread(self) -> None:
        a = argparse.Namespace(drain_state=str(self.dir / "none"), summary=str(self.dir / "none2"))
        with self.ssh(rc=3, out=""):
            conds, ok, errors = rn.gather({"serving_truth_hosts": ["m3"]}, a, NOW)
        self.assertNotIn("serving_truth:m3", ok)
        self.assertTrue(any(e.startswith("serving_truth:m3") for e in errors))

    # f5
    def test_f5_a_full_final_page_is_incomplete_history_and_posts_nothing(self) -> None:
        page = json.dumps([{"id": i} for i in range(100)])
        with mock.patch.object(rn, "MAX_PAGES", 2), mock.patch.object(
                rn.subprocess, "run", lambda cmd, **kw: subprocess.CompletedProcess(cmd, 0, stdout=page, stderr="")):
            with self.assertRaises(RuntimeError):
                rn.thread_comments("ghapp", "o/r", 1)
        self.conds = [self.cond("k")]
        with mock.patch.object(rn, "thread_comments", side_effect=RuntimeError("thread history incomplete")), \
                mock.patch.object(rn, "gather", lambda *x: (list(self.conds), set(self.ok), [])), \
                mock.patch.object(rn, "comment", lambda *x: (self.posts.append(1), (True, ""))[1]):
            lines = rn.run_alerts(self.a(), {}, NOW, STAMP)
        self.assertEqual(self.posts, [])
        self.assertIn("incomplete", lines[0])

    # f6
    def test_f6_intent_is_written_before_the_post(self) -> None:
        self.conds = [self.cond("k")]
        seen = {}

        def post(ghapp, repo, number, body):
            seen["intent"] = json.loads((self.dir / "state.json").read_text())["alerts"].get("intent")
            return True, ""
        state: dict = {}
        with mock.patch.object(rn, "gather", lambda *x: (list(self.conds), {"drain_watch"}, [])), \
                mock.patch.object(rn, "comment", post), mock.patch.object(rn, "thread_comments", lambda *x: []):
            rn.run_alerts(self.a(), state, NOW, STAMP)
        self.assertEqual(seen["intent"]["key"], "k")
        self.assertNotIn("intent", state["alerts"])

    def crash_after_landing(self):
        self.conds = [self.cond("k")]
        state: dict = {}

        def post(ghapp, repo, number, body):
            self.thread.append({"user": {"id": BOT}, "created_at": "2026-11-30T01:40:01Z", "body": body})
            raise KeyboardInterrupt  # the POST landed; the process died before recording it
        with mock.patch.object(rn, "gather", lambda *x: (list(self.conds), {"drain_watch"}, [])), \
                mock.patch.object(rn, "comment", post), mock.patch.object(rn, "thread_comments", lambda *x: []):
            with self.assertRaises(KeyboardInterrupt):
                rn.run_alerts(self.a(), state, NOW, STAMP)
        return json.loads((self.dir / "state.json").read_text())

    def test_f6_a_landed_but_unrecorded_post_is_reconciled_not_reposted(self) -> None:
        state = self.crash_after_landing()
        self.assertIn("intent", state["alerts"])
        self.go(state, now=NOW + 600)
        self.assertEqual(self.posts, [])
        self.assertIn("k", state["alerts"]["open"])
        self.assertNotIn("intent", state["alerts"])

    def test_f6_a_post_that_did_not_land_is_retried(self) -> None:
        state = self.crash_after_landing()
        self.thread = []  # the thread does not hold it
        self.go(state, now=NOW + 600)
        self.assertEqual(len(self.posts), 1)

    def ambiguous_then_ok(self, state: dict) -> list[str]:
        self.conds = [self.cond("k"), self.cond("j")]
        calls: list[str] = []

        def post(ghapp, repo, number, body):
            calls.append(body)
            return False, rn.AMBIGUOUS + "timed out"
        with mock.patch.object(rn, "gather", lambda *x: (list(self.conds), {"drain_watch"}, [])), \
                mock.patch.object(rn, "comment", post), mock.patch.object(rn, "thread_comments", lambda *x: []):
            rn.run_alerts(self.a(), state, NOW, STAMP)
        return calls

    def test_f7_an_ambiguous_failure_keeps_the_intent_and_posts_nothing_more(self) -> None:
        state: dict = {}
        calls = self.ambiguous_then_ok(state)
        self.assertEqual(len(calls), 1)
        self.assertIn("intent", state["alerts"])

    def test_f7_the_next_pass_reconciles_a_timed_out_post_that_landed(self) -> None:
        state: dict = {}
        calls = self.ambiguous_then_ok(state)
        self.thread = [{"user": {"id": BOT}, "created_at": "2026-11-30T01:40:01Z", "body": calls[0]}]
        self.conds = [self.cond("j")]  # the one that was posted (keys post in sorted order)
        self.go(state, now=NOW + 600)
        self.assertEqual(self.posts, [])  # not reposted
        self.assertIn("j", state["alerts"]["open"])

    def test_f7_a_definite_refusal_still_retries(self) -> None:
        self.conds = [self.cond("k")]
        state: dict = {}
        self.post_ok = False
        self.go(state)
        self.assertNotIn("intent", state["alerts"])

    def test_f7_comment_classifies_exit_codes(self) -> None:
        def run_with(rc: int, err: str):
            with mock.patch.object(rn.subprocess, "run", lambda *a, **k: mock.Mock(returncode=rc, stdout="", stderr=err)):
                return rn.comment("g", "o/r", "1", "b")
        self.assertEqual(run_with(0, ""), (True, ""))
        for err in ("gh: HTTP 502", "gh: HTTP 408", "gh: HTTP 429", "connection reset", ""):
            self.assertTrue(run_with(1, err)[1].startswith(rn.AMBIGUOUS), err)
        for err in ("gh: Validation Failed (HTTP 422)", "gh: Not Found (HTTP 404)"):
            self.assertFalse(run_with(1, err)[1].startswith(rn.AMBIGUOUS), err)

    def test_n3_detector_text_cannot_break_the_marker(self) -> None:
        body = rn.alert_body("open", {"key": "k", "title": "a --> b\nc", "lines": ["x\n--> y"]}, "n")
        self.assertEqual(body.count("-->"), 1)
        self.assertEqual(len(body.splitlines()), 6)

    def test_n1_remote_age_tries_gnu_stat_first(self) -> None:
        seen = {}

        def run(cmd, **kw):
            seen["script"] = cmd[-1]
            return mock.Mock(returncode=0, stdout="100\n100\n[]")
        with mock.patch.object(rn.subprocess, "run", run):
            try:
                rn.read_episode_file("h", NOW)
            except Exception:
                pass
        self.assertLess(seen["script"].index("stat -c %Y"), seen["script"].index("stat -f %m"))


if __name__ == "__main__":
    unittest.main()
