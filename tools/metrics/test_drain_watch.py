import argparse
import datetime as dt
import json
import os
import stat
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import drain_watch as dw  # noqa: E402

UTC = dt.timezone.utc
REPO = "acme/repo"
NOW = dt.datetime(2026, 11, 13, 12, 0, tzinfo=UTC)

STUB = r'''#!/usr/bin/env python3
import json, sys
store = sys.argv[0] + ".store"
try:
    db = json.load(open(store))
except Exception:
    db = {"issues": [], "calls": []}
a = sys.argv[2:]
db["calls"].append(a)
path = a[0]
method = a[a.index("-X") + 1] if "-X" in a else ("POST" if "-f" in a else "GET")
fields = {}
for i, x in enumerate(a):
    if x == "-f":
        k, _, v = a[i + 1].partition("=")
        fields.setdefault(k, v)
out = {}
if method == "GET":
    if path.rsplit("/", 1)[-1].isdigit():
        out = next(it for it in db["issues"] if it["number"] == int(path.rsplit("/", 1)[-1]))
    else:
        out = db["issues"]
elif path.endswith("/comments"):
    out = {}
elif method == "POST":
    n = len(db["issues"]) + 100
    db["issues"].append({"number": n, "state": "open", "body": fields["body"], "title": fields["title"], "labels": fields.get("labels[]")})
    out = {"number": n}
else:
    n = int(path.rsplit("/", 1)[1])
    for it in db["issues"]:
        if it["number"] == n:
            if "body" in fields: it["body"] = fields["body"]
            if "state" in fields: it["state"] = fields["state"]
    out = {"number": n}
json.dump(db, open(store, "w"))
print(json.dumps(out))
'''


def stamp(t):
    return t.strftime("%Y%m%dT%H%M%SZ")


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        r = Path(self.tmp.name)
        self.log, self.fleet, self.runner = r / "log", r / "fleet", r / "runner"
        for d in (self.log, self.fleet, self.runner / "repair-claims"):
            d.mkdir(parents=True)
        self.ghapp = r / "ghapp"
        self.ghapp.write_text(STUB)
        self.ghapp.chmod(0o755)
        self.args = argparse.Namespace(log_dir=str(self.log), fleet_dir=str(self.fleet), runner_dir=str(self.runner),
                                       state=str(r / "state.json"), summary=str(self.log / "summary.log"),
                                       ghapp=str(self.ghapp), dry_run=False, from_start=False)

    def tearDown(self):
        self.tmp.cleanup()

    def tick(self, t, rows, repo=REPO):
        prs = []
        for n, head, token, actor, since in rows:
            prs.append({"number": n, "head_sha": head, "blocked_on": token, "since": since.isoformat().replace("+00:00", "Z"),
                        "next_action": {"actor": actor, "action": "x", "stop": actor == "owner"}})
        (self.log / f"{repo.replace('/', '_')}-{stamp(t)}.json").write_text(json.dumps({"repos": [{"repo": repo, "prs": prs, "errors": []}]}))

    def history(self, rows_by_offset, minutes=150, step=15):
        """ticks every `step` minutes back to `minutes` ago; rows_by_offset(minutes_ago) -> rows"""
        for m in range(minutes, -1, -step):
            self.tick(NOW - dt.timedelta(minutes=m), rows_by_offset(m))

    def run_once(self, now=NOW):
        return dw.run(self.args, now)

    def summary(self):
        p = self.log / "summary.log"
        return p.read_text().splitlines() if p.exists() else []

    def state(self):
        with open(self.args.state) as fh:
            return json.load(fh)

    def store(self):
        p = Path(str(self.ghapp) + ".store")
        return json.loads(p.read_text()) if p.exists() else {"issues": [], "calls": []}


class DetectionTests(Base):
    def test_drain_stall_detected_only_when_nothing_merged(self):
        old = NOW - dt.timedelta(hours=3)
        self.history(lambda m: [(1, "a", "required_failed:macos", "author", old)])
        _, _, f = self.run_once()
        self.assertEqual([x["kind"] for x in f], ["drain_stall"])

    def test_a_merge_in_the_window_is_not_a_stall(self):
        old = NOW - dt.timedelta(hours=3)
        # PR 2 is queued, then leaves the list an hour ago: a merge
        self.history(lambda m: [(1, "a", "required_failed:macos", "author", old)] + ([(2, "b", "queued", "steward", old)] if m > 60 else []))
        _, _, f = self.run_once()
        self.assertEqual(f, [])

    def _history_with_error(self, error):
        old = NOW - dt.timedelta(hours=3)
        for m in range(150, -1, -15):
            t = NOW - dt.timedelta(minutes=m)
            pr = {"number": 1, "head_sha": "a", "blocked_on": "required_failed:macos",
                  "since": old.isoformat().replace("+00:00", "Z"),
                  "next_action": {"actor": "author", "action": "x", "stop": False}}
            if error and m <= 30:
                pr["error"] = error
            (self.log / f"acme_repo-{stamp(t)}.json").write_text(
                json.dumps({"repos": [{"repo": REPO, "prs": [pr], "errors": []}]}))

    def test_a_read_deferred_pr_is_unobserved_not_a_stall_input(self):
        # Control: the same history with no error is a stall.
        self._history_with_error(None)
        _, _, f = self.run_once()
        self.assertEqual([x["kind"] for x in f], ["drain_stall"])

    def test_a_pr_unread_in_the_latest_tick_is_not_counted_as_waiting(self):
        self._history_with_error("queue-arm-guard: cannot read live PR state: gh: HTTP 503")
        _, _, f = self.run_once()
        self.assertEqual(f, [])

    def test_a_policy_error_is_still_observed(self):
        self._history_with_error("needs an exact-head approval")
        _, _, f = self.run_once()
        self.assertEqual([x["kind"] for x in f], ["drain_stall"])

    def test_read_deferred_classifier(self):
        self.assertTrue(dw.read_deferred({"error": "gh: HTTP 503"}))
        self.assertTrue(dw.read_deferred({"error": "x", "error_kind": "read"}))
        self.assertFalse(dw.read_deferred({"error": "HTTP 503", "error_kind": "policy"}))
        self.assertFalse(dw.read_deferred({"error": "needs an exact-head approval"}))
        self.assertFalse(dw.read_deferred({"number": 1}))

    def test_normal_waits_and_short_history_do_not_stall(self):
        old = NOW - dt.timedelta(hours=3)
        self.history(lambda m: [(1, "a", "required_pending", "author", old)])
        self.assertEqual(self.run_once()[2], [])
        for f in self.log.glob("*.json"):
            f.unlink()
        self.history(lambda m: [(1, "a", "required_failed:macos", "author", old)], minutes=30)
        self.assertEqual(self.run_once()[2], [])

    def test_stale_hold(self):
        self.tick(NOW, [(7, "h", "held:review-verdict", "author", NOW - dt.timedelta(minutes=50)),
                        (8, "h", "held:review-verdict", "author", NOW - dt.timedelta(minutes=10))])
        _, _, f = self.run_once()
        self.assertEqual([(x["kind"], x["detail"].split(":")[1].strip()) for x in f], [("stale_hold", "#7")])

    def test_stale_reviewer_hold_emits_one_alert_with_the_overdue_action(self):
        old = (NOW - dt.timedelta(minutes=121)).isoformat()
        head = "a" * 40
        action = ("owner: push once, then run shipyard repair-check --repo acme/repo"
                  " --pr 7 --expect-hold-comment 42")
        tick = {"repos": [{
            "repo": REPO, "errors": [], "required_contexts": ["review-verdict"],
            "prs": [{"number": 7, "head_sha": head, "blocked_on": "held:review-verdict",
                     "since": old, "since_source": "hold_posted",
                     "next_action": {"actor": "repair", "action": "generic repair", "stop": False}}],
            "dwell": {"stale_holds": [7], "overdue": [{
                "kind": "overdue", "repo": REPO, "pr": 7, "head": head, "state": "held",
                "blocked_on": "held:review-verdict", "entered_at": old, "age_minutes": 121,
                "stale_hold": True, "next_action": {"actor": "repair", "action": action, "stop": False},
            }]},
        }]}
        (self.log / f"acme_repo-{stamp(NOW)}.json").write_text(json.dumps(tick))
        for _ in range(2):
            _, _, findings = self.run_once()
            self.assertEqual([f["key"] for f in findings], [f"stale_hold:{REPO}"])
            self.assertIn(action, findings[0]["evidence"][0])
        self.assertEqual(len(self.summary()), 1)
        issues = self.store()["issues"]
        self.assertEqual(len(issues), 1)
        self.assertIn(action, issues[0]["body"])

        later = NOW + dt.timedelta(minutes=1)
        new_head = "b" * 40
        new_action = ("owner: push once, then run shipyard repair-check --repo acme/repo"
                      " --pr 8 --expect-hold-comment 43")
        repo = tick["repos"][0]
        repo["prs"][0].update(number=8, head_sha=new_head)
        repo["dwell"]["stale_holds"] = [8]
        overdue = repo["dwell"]["overdue"][0]
        overdue.update(pr=8, head=new_head)
        overdue["next_action"]["action"] = new_action
        (self.log / f"acme_repo-{stamp(later)}.json").write_text(json.dumps(tick))

        self.run_once(later)
        self.assertEqual(len(self.summary()), 1)
        updated, = self.store()["issues"]
        self.assertEqual(updated["number"], issues[0]["number"])
        self.assertIn("PR(s) with overdue HOLDs: #8", updated["body"])
        self.assertIn(new_action, updated["body"])
        self.assertNotIn(action, updated["body"])

    def test_a_missing_stale_hold_does_not_retry_an_obsolete_issue_write(self):
        key = f"stale_hold:{REPO}"
        pending = dict(kind="stale_hold", repo=REPO, lane="-", key=key,
                       detail="old HOLD", evidence=["verify the old HOLD"])
        state = {"findings": {key: {"first_seen": NOW.isoformat(), "runs": 2,
                                   "absent": 0, "issue": None, "pending": pending}}}
        Path(self.args.state).write_text(json.dumps(state))
        self.tick(NOW, [])
        self.run_once()
        self.assertNotIn("pending", self.state()["findings"][key])
        self.assertEqual(self.store().get("issues", []), [])

    def test_an_unreadable_newest_tick_preserves_the_alarm_without_writing_the_issue(self):
        key = f"stale_hold:{REPO}"
        pending = dict(kind="stale_hold", repo=REPO, lane="-", key=key,
                       detail="old HOLD", evidence=["verify the old HOLD"])
        state = {"findings": {key: {"first_seen": NOW.isoformat(), "runs": 2,
                                   "absent": 0, "occurrences": 2, "issue": None, "pending": pending}}}
        self.tick(NOW - dt.timedelta(minutes=1), [
            (7, "a" * 40, "held:review-verdict", "repair", NOW - dt.timedelta(hours=3)),
        ])
        error = json.dumps({"repos": [{"repo": REPO, "prs": [], "errors": ["HTTP 503"]}]})
        for contents in (error, "", '{"repos": []}'):
            with self.subTest(contents=contents):
                Path(self.args.state).write_text(json.dumps(state))
                (self.log / f"acme_REPO-{stamp(NOW)}.json").write_text(contents)
                _, _, findings = self.run_once()
                self.assertEqual([finding["key"] for finding in findings], [key])
                self.assertNotIn("pending", self.state()["findings"][key])
                self.assertEqual(self.store().get("issues", []), [])

    def test_stale_hold_issue_survives_a_sustained_read_outage(self):
        self.tick(NOW, [(7, "a" * 40, "held:review-verdict", "repair", NOW - dt.timedelta(hours=3))])
        self.run_once()
        self.run_once()
        for minute in (31, 32, 33):
            later = NOW + dt.timedelta(minutes=minute)
            (self.log / f"acme_repo-{stamp(later)}.json").write_text(json.dumps({
                "repos": [{"repo": REPO, "errors": ["HTTP 503"]}],
            }))
            self.run_once(later)
        self.assertEqual(self.store()["issues"][0]["state"], "open")

    def actionable_hold_tick(self):
        old = (NOW - dt.timedelta(minutes=121)).isoformat()
        command = "push once, then run shipyard repair-check --repo acme/repo --pr 7"
        tick = {"repos": [{"repo": REPO, "errors": [], "prs": [{
            "number": 7, "head_sha": "a" * 40, "blocked_on": "held:review-verdict",
            "since": old, "since_source": "hold_posted"}], "dwell": {
            "stale_holds": [7], "overdue": [{"pr": 7, "head": "a" * 40,
                "state": "held", "blocked_on": "held:review-verdict", "entered_at": old,
                "stale_hold": True, "next_action": {"actor": "repair", "action": command}}]}}]}
        return tick, command

    def open_actionable_hold_issue(self):
        tick, command = self.actionable_hold_tick()
        (self.log / f"acme_repo-{stamp(NOW)}.json").write_text(json.dumps(tick))
        self.run_once()
        self.run_once()
        issue = self.store()["issues"][0]
        self.assertIn(command, issue["body"])
        return issue, tick, command

    def test_pending_hold_reopens_the_closed_issue_after_restart(self):
        issue, tick, command = self.open_actionable_hold_issue()
        key = f"stale_hold:{REPO}"
        for minute in range(1, dw.CLEAR_RUNS + 1):
            later = NOW + dt.timedelta(minutes=minute)
            self.tick(later, [])
            self.run_once(later)
        self.assertEqual(self.store()["issues"][0]["state"], "closed")

        later += dt.timedelta(minutes=1)
        (self.log / f"acme_repo-{stamp(later)}.json").write_text(json.dumps(tick))
        self.run_once(later)
        api = dw.Issues.api

        def exit_before_reopen(issues, *args):
            if "state=open" in args:
                raise SystemExit("interrupted before reopening")
            return api(issues, *args)

        with patch.object(dw.Issues, "api", autospec=True, side_effect=exit_before_reopen):
            with self.assertRaises(SystemExit):
                self.run_once(later)
        self.assertIn("pending", self.state()["findings"][key])
        self.assertIsNone(self.state()["findings"][key]["issue"])

        def delay_open_readback(issues, *args):
            result = api(issues, *args)
            if args == (f"repos/{issues.repo}/issues/{issue['number']}",):
                return dict(result, state="closed")
            return result

        with patch.object(dw.Issues, "api", autospec=True, side_effect=delay_open_readback):
            lines, _, _ = self.run_once(later)
        self.assertEqual(self.store()["issues"][0]["state"], "open",
                         "the pending episode must reopen its prior issue")
        self.assertTrue(any("reopened HOLD issue could not be verified" in line for line in lines))
        self.assertIn("pending", self.state()["findings"][key])
        self.assertIsNone(self.state()["findings"][key]["issue"])
        self.run_once(later)
        self.run_once(later)
        db = self.store()
        reopened, = db["issues"]
        self.assertEqual(reopened["number"], issue["number"])
        self.assertEqual(reopened["state"], "open", "the pending episode must reopen its prior issue")
        self.assertIn(command, reopened["body"])
        self.assertNotIn("pending", self.state()["findings"][key])
        reopen_calls = [i for i, call in enumerate(db["calls"]) if "state=open" in call]
        self.assertEqual(len(reopen_calls), 1)
        self.assertEqual(db["calls"][reopen_calls[0] + 1], [db["calls"][reopen_calls[0]][0]])

    def test_unknown_hold_census_retires_guidance_and_keeps_the_alert_open(self):
        issue, tick, command = self.open_actionable_hold_issue()
        key = f"stale_hold:{REPO}"
        row = tick["repos"][0]["prs"][0]
        for minute, token in enumerate((None, "", "unknown", None), 1):
            later = NOW + dt.timedelta(minutes=minute)
            row.pop("blocked_on", None)
            if token is not None or minute == 4:
                row["blocked_on"] = token
            (self.log / f"acme_repo-{stamp(later)}.json").write_text(json.dumps(tick))
            self.run_once(later)
            updated, = self.store()["issues"]
            self.assertEqual(updated["number"], issue["number"])
            self.assertEqual(updated["state"], "open")
            self.assertIn("HOLD status could not be verified", updated["body"])
            self.assertNotIn(command, updated["body"])
            self.assertEqual(self.state()["findings"][key]["absent"], 0)

        for _ in range(dw.CLEAR_RUNS):
            later += dt.timedelta(minutes=1)
            self.tick(later, [])
            self.run_once(later)
        self.assertEqual(self.store()["issues"][0]["state"], "closed")
        self.assertNotIn(key, self.state()["findings"])

    def test_unclassified_hold_census_preserves_the_alert(self):
        self.assert_unread_hold_census_preserves_the_alert("unclassified")

    def test_unread_approval_census_preserves_the_alert(self):
        self.assert_unread_hold_census_preserves_the_alert("approval_unread")

    def test_unread_approval_gate_with_context_preserves_the_alert(self):
        # The steward names the red approval context after the family.
        self.assert_unread_hold_census_preserves_the_alert("approval_unread:review-verdict")

    def test_mixed_red_approval_failure_preserves_the_alert(self):
        self.assert_unread_hold_census_preserves_the_alert(
            "required_failed:macos,review-verdict"
        )

    def assert_unread_hold_census_preserves_the_alert(self, token):
        issue, tick, command = self.open_actionable_hold_issue()
        key = f"stale_hold:{REPO}"
        tick["repos"][0]["prs"][0]["blocked_on"] = token
        for minute in range(1, dw.CLEAR_RUNS + 1):
            later = NOW + dt.timedelta(minutes=minute)
            (self.log / f"acme_repo-{stamp(later)}.json").write_text(json.dumps(tick))
            self.run_once(later)

        updated, = self.store()["issues"]
        self.assertEqual(updated["number"], issue["number"])
        self.assertEqual(updated["state"], "open")
        self.assertIn("HOLD status could not be verified", updated["body"])
        self.assertNotIn(command, updated["body"])
        self.assertEqual(self.state()["findings"][key]["absent"], 0)

    def test_retained_hold_issue_reopens_after_close_and_restart(self):
        issue, tick, command = self.open_actionable_hold_issue()
        key = f"stale_hold:{REPO}"
        for minute in range(1, dw.CLEAR_RUNS):
            later = NOW + dt.timedelta(minutes=minute)
            self.tick(later, [])
            self.run_once(later)

        api = dw.Issues.api

        def exit_after_close(issues, *args):
            result = api(issues, *args)
            if "state=closed" in args:
                raise SystemExit("interrupted after closing")
            return result

        later += dt.timedelta(minutes=1)
        self.tick(later, [])
        with patch.object(dw.Issues, "api", autospec=True, side_effect=exit_after_close):
            with self.assertRaises(SystemExit):
                self.run_once(later)
        self.assertEqual(self.store()["issues"][0]["state"], "closed")
        self.assertEqual(self.state()["findings"][key]["issue"], issue["number"])

        later += dt.timedelta(minutes=1)
        (self.log / f"acme_repo-{stamp(later)}.json").write_text(json.dumps(tick))
        self.run_once(later)
        self.run_once(later)
        db = self.store()
        updated, = db["issues"]
        self.assertEqual(updated["number"], issue["number"])
        self.assertEqual(updated["state"], "open")
        self.assertIn(command, updated["body"])
        self.assertNotIn("pending", self.state()["findings"][key])
        reopen, = [i for i, call in enumerate(db["calls"]) if "state=open" in call]
        self.assertEqual(db["calls"][reopen + 1], [db["calls"][reopen][0]])

    def test_lost_hold_issue_create_response_reconciles_on_restart(self):
        key = f"stale_hold:{REPO}"
        tick, command = self.actionable_hold_tick()
        api = dw.Issues.api
        for outcome in ("cleared", "expired"):
            with self.subTest(outcome=outcome):
                for path in self.log.glob("*.json"):
                    path.unlink()
                Path(self.args.state).unlink(missing_ok=True)
                Path(str(self.ghapp) + ".store").unlink(missing_ok=True)
                (self.log / f"acme_repo-{stamp(NOW)}.json").write_text(json.dumps(tick))
                self.run_once()

                def lose_acknowledgement(issues, *args):
                    result = api(issues, *args)
                    if args[0] == f"repos/{issues.repo}/issues" and "-f" in args:
                        raise TimeoutError("create response lost")
                    return result

                with patch.object(dw.Issues, "api", autospec=True, side_effect=lose_acknowledgement):
                    self.run_once()
                self.assertIsNone(self.state()["findings"][key]["issue"])
                self.assertIn("pending", self.state()["findings"][key])
                issue, = self.store()["issues"]
                self.assertIn(command, issue["body"])

                later = NOW + dw.TICK_FRESH + dt.timedelta(seconds=1)
                if outcome == "cleared":
                    self.tick(later, [])
                with patch.object(dw.Issues, "find", side_effect=TimeoutError):
                    self.run_once(later)
                self.assertIn("pending", self.state()["findings"][key])
                self.run_once(later)
                updated, = self.store()["issues"]
                self.assertEqual(updated["number"], issue["number"])
                self.assertNotIn(command, updated["body"])
                self.assertNotIn("pending", self.state()["findings"][key])
                expected = ("no overdue HOLDs" if outcome == "cleared"
                            else "HOLD status could not be verified")
                self.assertIn(expected, updated["body"])

    def test_hold_create_intent_survives_exit_before_acknowledgement(self):
        key = f"stale_hold:{REPO}"
        tick, command = self.actionable_hold_tick()
        (self.log / f"acme_repo-{stamp(NOW)}.json").write_text(json.dumps(tick))
        log = self.fleet / "repair.log"
        log.write_text("")
        self.run_once()
        offsets = self.state()["offsets"]
        log.write_text("Traceback\n")
        api = dw.Issues.api

        def exit_after_create(issues, *args):
            result = api(issues, *args)
            if args[0] == f"repos/{issues.repo}/issues" and "-f" in args:
                raise SystemExit(1)
            return result

        with patch.object(dw.Issues, "api", autospec=True, side_effect=exit_after_create):
            with self.assertRaises(SystemExit):
                self.run_once()
        self.assertIn("pending", self.state()["findings"][key])
        self.assertEqual(self.state()["offsets"], offsets)
        later = NOW + dt.timedelta(minutes=1)
        self.tick(later, [])
        _, _, findings = self.run_once(later)
        self.assertTrue(any(f["kind"] == "pass_fault" for f in findings))
        updated, = self.store()["issues"]
        self.assertNotIn(command, updated["body"])

    def test_legacy_hold_issue_stays_unresolved_on_deferred_tick(self):
        issue, _, command = self.open_actionable_hold_issue()
        key = f"stale_hold:{REPO}"
        state = self.state()
        del state["findings"][key]["hold_prs"]
        Path(self.args.state).write_text(json.dumps(state))
        later = NOW + dt.timedelta(minutes=1)
        self.tick(later, [(7, "a" * 40, "deferred_pass_budget", "steward", later)])
        self.run_once(later)
        updated, = self.store()["issues"]
        self.assertEqual(updated["number"], issue["number"])
        self.assertIn("HOLD status could not be verified", updated["body"])
        self.assertNotIn(command, updated["body"])
        self.assertEqual(self.state()["findings"][key]["absent"], 0)

    def test_issue_marker_lookup_reads_past_first_page(self):
        issues = dw.Issues(str(self.ghapp))
        key = f"stale_hold:{REPO}"
        prior = {"number": 105, "body": issues.marker(key)}
        with patch.object(issues, "api", side_effect=[[{}] * 100, [prior]]) as api:
            self.assertEqual(issues.find(key), prior)
        self.assertEqual(api.call_count, 2)

    def test_issue_marker_lookup_ignores_quoted_markers_and_pull_requests(self):
        issues = dw.Issues(str(self.ghapp))
        key = f"stale_hold:{REPO}"
        marker = issues.marker(key)
        with patch.object(issues, "api", return_value=[
            {"number": 103, "body": f"Quoted alert:\n{marker}"},
            {"number": 104, "body": marker, "pull_request": {}},
            {"number": 105, "body": marker},
        ]):
            self.assertEqual(issues.find(key)["number"], 105)

    def test_existing_hold_issue_loses_push_command_during_repo_read_outage(self):
        issue, tick, command = self.open_actionable_hold_issue()
        unavailable = json.dumps({"repos": [{"repo": REPO, "errors": ["HTTP 503"]}]})
        malformed_action = json.loads(json.dumps(tick))
        malformed_action["repos"][0]["dwell"]["overdue"][0]["next_action"] = "broken"
        malformed = [
            {"repos": [None]},
            {"repos": [{}]},
            {"repos": [{"repo": REPO, "prs": [None]}]},
            malformed_action,
        ]
        late = [(240 + offset, json.dumps(tick)) for offset, tick in enumerate(malformed)]
        for minute, content in [(31, unavailable), (239, "{"), *late]:
            self.run_once()
            self.assertIn(command, self.store()["issues"][0]["body"])
            later = NOW + dt.timedelta(minutes=minute)
            (self.log / f"acme_repo-{stamp(later)}.json").write_text(content)
            self.run_once(later)
            updated = self.store()["issues"][0]
            self.assertEqual(updated["number"], issue["number"])
            self.assertIn("HOLD status could not be verified", updated["body"])
            self.assertNotIn(command, updated["body"])
        for minute in (244, 245, 246):
            later = NOW + dt.timedelta(minutes=minute)
            (self.log / f"acme_repo-{stamp(later)}.json").write_text(json.dumps({
                "repos": [{"repo": REPO, "prs": [
                    {"number": 7, "error_kind": "read", "error": "HTTP 503"},
                ]}],
            }))
            self.run_once(later)
        self.assertEqual(self.store()["issues"][0]["state"], "open")

    def test_missing_or_expired_hold_tick_retires_published_push_command(self):
        issue, tick, command = self.open_actionable_hold_issue()

        def assert_verification_only():
            updated, = self.store()["issues"]
            self.assertEqual(updated["number"], issue["number"])
            self.assertEqual(updated["state"], "open")
            self.assertIn("HOLD status could not be verified", updated["body"])
            self.assertNotIn(command, updated["body"])

        expired = NOW + dw.TICK_FRESH + dt.timedelta(seconds=1)
        self.run_once(expired)
        assert_verification_only()

        fresh = expired + dt.timedelta(minutes=1)
        (self.log / f"acme_repo-{stamp(fresh)}.json").write_text(json.dumps(tick))
        self.run_once(fresh)
        self.assertIn(command, self.store()["issues"][0]["body"])
        with patch.object(dw.os, "listdir", side_effect=PermissionError):
            self.run_once(fresh)
        assert_verification_only()

        self.run_once(NOW + dt.timedelta(hours=24))
        assert_verification_only()

    def test_first_clear_tick_retires_push_and_replaces_a_stale_retry(self):
        issue, _, command = self.open_actionable_hold_issue()
        key = f"stale_hold:{REPO}"
        state = self.state()
        state["findings"][key]["pending"] = dict(
            kind="stale_hold", repo=REPO, lane="-", key=key,
            detail="old HOLD", evidence=[command],
        )
        Path(self.args.state).write_text(json.dumps(state))
        for minute in range(1, dw.CLEAR_RUNS + 1):
            later = NOW + dt.timedelta(minutes=minute)
            self.tick(later, [])
            self.run_once(later)
            updated, = self.store()["issues"]
            self.assertEqual(updated["number"], issue["number"])
            self.assertEqual(updated["state"], "closed" if minute == dw.CLEAR_RUNS else "open")
            self.assertIn("reported no overdue HOLDs", updated["body"])
            self.assertNotIn(command, updated["body"])
            self.assertNotIn("pending", self.state()["findings"].get(key, {}))

    def test_clear_write_failure_retries_the_safe_body_before_closing(self):
        _, _, command = self.open_actionable_hold_issue()
        key = f"stale_hold:{REPO}"
        with patch.object(dw.Issues, "upsert", side_effect=RuntimeError("write failed")):
            for minute in range(1, dw.CLEAR_RUNS + 1):
                later = NOW + dt.timedelta(minutes=minute)
                self.tick(later, [])
                self.run_once(later)
        self.assertEqual(self.store()["issues"][0]["state"], "open")
        pending = self.state()["findings"][key]["pending"]
        self.assertNotIn(command, " ".join(pending["evidence"]))
        self.run_once(later)
        closed, = self.store()["issues"]
        self.assertEqual(closed["state"], "closed")
        self.assertNotIn(command, closed["body"])

    def test_overdue_hold_action_requires_matching_full_heads(self):
        tick, command = self.actionable_hold_tick()
        repo = tick["repos"][0]
        pr = repo["prs"][0]
        overdue = repo["dwell"]["overdue"][0]
        for head, other, forwards in [
            (None, None, False), ("short", "short", False),
            ("z" * 40, "z" * 40, False), ("a" * 41, "a" * 41, False),
            ("a" * 40, "b" * 40, False), ("a" * 40, "a" * 40, True),
            ("a" * 64, "a" * 64, True),
        ]:
            with self.subTest(head=head, other=other):
                pr.pop("head_sha", None)
                overdue.pop("head", None)
                if head is not None:
                    pr["head_sha"] = head
                if other is not None:
                    overdue["head"] = other
                (self.log / f"acme_repo-{stamp(NOW)}.json").write_text(json.dumps(tick))
                _, _, findings = self.run_once()
                self.assertEqual(command in findings[0]["evidence"][0], forwards)

    def test_stale_hold_issue_survives_pass_budget_deferral(self):
        self.tick(NOW, [(7, "a" * 40, "held:review-verdict", "repair", NOW - dt.timedelta(hours=3))])
        self.run_once()
        self.run_once()
        for minute in (1, 2, 3):
            later = NOW + dt.timedelta(minutes=minute)
            self.tick(later, [(7, "a" * 40, "deferred_pass_budget", "steward", later)])
            self.run_once(later)
        self.assertEqual(self.store()["issues"][0]["state"], "open")
        self.assertEqual(self.state()["findings"][f"stale_hold:{REPO}"]["absent"], 0)

    def test_partial_outage_replaces_obsolete_hold_instructions(self):
        old = NOW - dt.timedelta(hours=3)
        self.tick(NOW, [(7, "a" * 40, "held:review-verdict", "repair", old)])
        self.run_once()
        self.run_once()
        for minute, active in ((1, True), (2, False)):
            later = NOW + dt.timedelta(minutes=minute)
            prs = [{"number": 7, "error_kind": "read", "error": "HTTP 503"}]
            if active:
                prs.append({"number": 8, "head_sha": "b" * 40, "blocked_on": "held:review-verdict",
                            "since": old.isoformat()})
            (self.log / f"acme_repo-{stamp(later)}.json").write_text(json.dumps({
                "repos": [{"repo": REPO, "prs": prs}],
            }))
            self.run_once(later)
            body = self.store()["issues"][0]["body"]
            self.assertIn(f"[{REPO}#7](https://github.com/{REPO}/pull/7) HOLD status could not be verified", body)
            self.assertEqual(f"{REPO}#8 held:review-verdict" in body, active)
        self.assertEqual(self.state()["findings"][f"stale_hold:{REPO}"]["hold_prs"], [7])

    def test_merge_group_stalled_rows_are_found(self):
        self.tick(NOW, [(406, "h", "merge_group_stalled:framework-trusted-verify", "steward", NOW - dt.timedelta(minutes=65)),
                        (411, "i", "queued", "steward", NOW - dt.timedelta(minutes=10))])
        _, _, f = self.run_once()
        self.assertEqual([(x["kind"], x["detail"].split(":")[1].strip()) for x in f], [("merge_group_stalled", "#406")])
        self.assertIn("merge_group_stalled:framework-trusted-verify", f[0]["evidence"][0])

    def test_merge_group_never_started_rows_are_their_own_kind(self):
        self.tick(NOW, [(406, "h", "merge_group_never_started:framework-trusted-verify", "repair", NOW - dt.timedelta(minutes=65)),
                        (407, "i", "merge_group_stalled:release-policy", "steward", NOW - dt.timedelta(minutes=65)),
                        (411, "j", "queued", "steward", NOW - dt.timedelta(minutes=10))])
        _, _, f = self.run_once()
        got = sorted((x["kind"], x["detail"].split(":")[1].strip()) for x in f)
        self.assertEqual(got, [("merge_group_never_started", "#406"), ("merge_group_stalled", "#407")])
        never = next(x for x in f if x["kind"] == "merge_group_never_started")
        self.assertIn("merge_group_never_started:framework-trusted-verify", never["evidence"][0])

    def test_stuck_claim_needs_age_and_unmoved_head(self):
        self.tick(NOW, [(5, "H1", "required_failed:macos", "repair", NOW - dt.timedelta(hours=1)),
                        (6, "H3", "required_failed:macos", "repair", NOW - dt.timedelta(hours=1))])
        (self.runner / "repair-attempts.log").write_text(
            "1 acme/repo#5 H1 code\n2 acme/repo#6 H2 code\n")
        for pr in (5, 6):
            d = self.runner / "repair-claims" / f"acme_repo_{pr}"
            d.mkdir()
            (d / "pid").write_text("1\n")
            old = (NOW - dt.timedelta(hours=1)).timestamp()
            os.utime(d / "pid", (old, old))
        # claim for PR 7 is fresh
        d = self.runner / "repair-claims" / "acme_repo_7"
        d.mkdir()
        (d / "pid").write_text("1\n")
        fresh = (NOW - dt.timedelta(minutes=5)).timestamp()
        os.utime(d / "pid", (fresh, fresh))
        _, _, f = self.run_once()
        self.assertEqual([x["key"] for x in f if x["kind"] == "stuck_claim"], ["stuck_claim:acme/repo#5"])  # 6 pushed, 7 fresh

    def test_pass_faults_per_signature_and_lane(self):
        (self.fleet / "repair.log").write_text(
            "ok\nPermissionError: [Errno 1] Operation not permitted: '/x/.cache/ghread/a'\nfine\n")
        (self.fleet / "reviewer.launchd.log").write_text("fleet-pass.sh: line 3: rg: command not found\nUnable to read current working directory\n")
        (self.fleet / "reviewer.log").write_text("Traceback (most recent call last):\n")
        self.args.from_start = True
        _, _, f = self.run_once()
        got = {(x["lane"], x["detail"]) for x in f}
        self.assertIn(("repair", "PermissionError x1"), got)
        self.assertIn(("repair", "Operation not permitted x1"), got)
        self.assertIn(("reviewer", "command not found x1"), got)
        self.assertIn(("reviewer", "Unable to read current working directory x1"), got)
        self.assertIn(("reviewer", "Traceback x1"), got)


class StuckApprovedTests(Base):
    def stuck_tick(self, t, stuck_pr, head="h69", tick_head="h69", token="merge_state:UNSTABLE", age=75):
        prs = [{"number": 69, "head_sha": tick_head, "blocked_on": token, "since": None,
                "next_action": {"actor": "author", "action": "x", "stop": False}},
               {"number": 70, "head_sha": "h70", "blocked_on": "merge_state:UNSTABLE", "since": None,
                "next_action": {"actor": "author", "action": "x", "stop": False}}]
        overdue = [{"pr": 70, "state": "held", "head": "h70", "blocked_on": "held", "age_minutes": 99}]
        if stuck_pr:
            overdue.append({"pr": 69, "state": "approved_stuck", "head": head, "blocked_on": token,
                            "age_minutes": age, "entered_at": "2026-11-13T10:45:00Z"})
        body = {"repos": [{"repo": REPO, "prs": prs, "errors": [], "dwell": {"overdue": overdue}}]}
        (self.log / f"{REPO.replace('/', '_')}-{stamp(t)}.json").write_text(json.dumps(body))

    def test_an_approved_stuck_row_is_one_finding_naming_the_reason(self):
        self.stuck_tick(NOW, True)
        _, _, f = self.run_once()
        stuck = [x for x in f if x["kind"] == "stuck_approved"]
        self.assertEqual([x["key"] for x in stuck], ["stuck_approved:acme/repo#69@h69"])
        self.assertIn("#69 approved and required-green, unmerged 75m, blocked_on=merge_state:UNSTABLE", stuck[0]["detail"])

    def test_no_row_no_finding_and_a_moved_head_is_not_paged(self):
        self.stuck_tick(NOW, False)
        _, _, f = self.run_once()
        self.assertEqual([x for x in f if x["kind"] == "stuck_approved"], [])
        self.stuck_tick(NOW + dt.timedelta(minutes=5), True, head="old", tick_head="new")
        _, _, f = self.run_once(NOW + dt.timedelta(minutes=5))
        self.assertEqual([x for x in f if x["kind"] == "stuck_approved"], [])

    def test_announced_once_then_one_issue_on_the_second_run(self):
        self.stuck_tick(NOW, True, token="excluded_label:owner decision; x")
        self.run_once()
        lines = [l for l in self.summary() if "kind=stuck_approved" in l]
        self.assertEqual(len(lines), 1)
        self.assertIn("blocked_on=excluded_label:owner_decision_x", lines[0])
        self.assertEqual(self.store()["issues"], [])
        self.stuck_tick(NOW + dt.timedelta(minutes=5), True, token="excluded_label:owner decision; x")
        self.run_once(NOW + dt.timedelta(minutes=5))
        self.assertEqual(len([l for l in self.summary() if "kind=stuck_approved" in l]), 1, "announced once")
        issues = self.store()["issues"]
        self.assertEqual(len(issues), 1)
        self.assertIn("<!-- drain-watch:stuck_approved:acme/repo#69@h69 -->", issues[0]["body"])


class StuckApprovedClearTests(StuckApprovedTests):
    def filed(self, minutes=5):
        self.stuck_tick(NOW, True)
        self.run_once()
        self.stuck_tick(NOW + dt.timedelta(minutes=minutes), True)
        self.run_once(NOW + dt.timedelta(minutes=minutes))
        self.assertEqual(len(self.store()["issues"]), 1)

    def gone_tick(self, t):
        body = {"repos": [{"repo": REPO, "prs": [{"number": 70, "head_sha": "h70", "blocked_on": "held", "since": None,
                                                    "next_action": {"actor": "author", "action": "x", "stop": False}}],
                           "errors": [], "dwell": {"overdue": []}}]}
        (self.log / f"{REPO.replace('/', '_')}-{stamp(t)}.json").write_text(json.dumps(body))

    def test_row_absence_with_the_pr_open_at_its_head_keeps_the_issue(self):
        self.filed()
        for m in range(10, 70, 5):
            self.stuck_tick(NOW + dt.timedelta(minutes=m), False)
            self.run_once(NOW + dt.timedelta(minutes=m))
        self.assertEqual(self.store()["issues"][0]["state"], "open")
        self.assertIn("stuck_approved:acme/repo#69@h69", self.state()["findings"])
        # It comes back: no second announcement.
        self.stuck_tick(NOW + dt.timedelta(minutes=70), True)
        self.run_once(NOW + dt.timedelta(minutes=70))
        self.assertEqual(len([l for l in self.summary() if "kind=stuck_approved" in l]), 1)

    def test_a_stale_tick_keeps_the_issue(self):
        self.filed()
        for m in (40, 60, 90):
            self.run_once(NOW + dt.timedelta(minutes=m))
        self.assertEqual(self.store()["issues"][0]["state"], "open")

    def test_merged_or_closed_clears_at_once(self):
        self.filed()
        self.gone_tick(NOW + dt.timedelta(minutes=10))
        self.run_once(NOW + dt.timedelta(minutes=10))
        self.assertEqual(self.store()["issues"][0]["state"], "closed")
        self.assertNotIn("stuck_approved:acme/repo#69@h69", self.state()["findings"])

    def test_a_new_head_clears_the_old_one_at_once(self):
        self.filed()
        self.stuck_tick(NOW + dt.timedelta(minutes=10), False, tick_head="h69new")
        self.run_once(NOW + dt.timedelta(minutes=10))
        self.assertEqual(self.store()["issues"][0]["state"], "closed")


class BaseStalledTests(Base):
    def base_tick(self, t, head="base-old", overdue=True, observed=True, enabled=True):
        dwell = {**({"base_observed": head, "base_eligible": 0 if not overdue else 1} if observed else {}), "overdue": ([{"pr": 69, "state": "base_stalled", "base_head": head,
                                "age_minutes": 75, "failed_job": "macos"}] if overdue else [])}
        if observed:
            dwell["base_stalled_enabled"] = enabled
        body = {"repos": [{"repo": REPO, "prs": [{"number": 69, "head_sha": "pr-head",
                    "blocked_on": "base_stalled", "since": None,
                    "next_action": {"actor": "author", "action": "x", "stop": False}}],
                    "errors": [], "dwell": dwell}]}
        (self.log / f"{REPO.replace('/', '_')}-{stamp(t)}.json").write_text(json.dumps(body))

    def file_alarm(self):
        self.base_tick(NOW)
        self.run_once(NOW)
        self.base_tick(NOW + dt.timedelta(minutes=5))
        self.run_once(NOW + dt.timedelta(minutes=5))
        self.assertEqual(len(self.store()["issues"]), 1)

    def test_stale_tick_keeps_active_base_alarm_open(self):
        self.file_alarm()
        self.run_once(NOW + dt.timedelta(minutes=45))
        self.assertEqual(self.store()["issues"][0]["state"], "open")
        self.assertIn("base_stalled:acme/repo@base-old", self.state()["findings"])

    def test_repeated_stale_ticks_never_clear_active_base_alarm(self):
        self.file_alarm()
        for m in (45, 50, 55, 60, 65, 70):  # well past CLEAR_RUNS stale/unavailable runs
            self.run_once(NOW + dt.timedelta(minutes=m))
        self.assertEqual(self.store()["issues"][0]["state"], "open")
        st = self.state()["findings"]["base_stalled:acme/repo@base-old"]
        self.assertEqual(st.get("absent", 0), 0)

    def test_fresh_tick_without_a_base_observation_keeps_the_alarm(self):
        self.file_alarm()
        for m in (10, 15, 20, 25):
            self.base_tick(NOW + dt.timedelta(minutes=m), head="base-new", overdue=False, observed=False)
            self.run_once(NOW + dt.timedelta(minutes=m))
        self.assertEqual(self.store()["issues"][0]["state"], "open")
        self.assertIn("base_stalled:acme/repo@base-old", self.state()["findings"])

    def test_fresh_same_base_with_no_eligible_pr_clears_the_alarm(self):
        self.file_alarm()
        self.base_tick(NOW + dt.timedelta(minutes=10), head="base-old", overdue=False)
        self.run_once(NOW + dt.timedelta(minutes=10))
        self.assertEqual(self.store()["issues"][0]["state"], "closed")

    def test_unavailable_newest_tick_does_not_fall_back_to_an_older_valid_one(self):
        self.file_alarm()
        self.base_tick(NOW + dt.timedelta(minutes=10), head="base-new", overdue=False)
        (self.log / f"{REPO.replace('/', '_')}-{stamp(NOW + dt.timedelta(minutes=12))}.json").write_text(
            json.dumps({"repos": [{"repo": REPO, "errors": ["boom"]}]}))
        self.run_once(NOW + dt.timedelta(minutes=12))
        self.assertEqual(self.store()["issues"][0]["state"], "open")

    def test_same_base_with_an_eligible_pr_missing_from_overdue_keeps_the_alarm(self):
        self.file_alarm()
        self.base_tick(NOW + dt.timedelta(minutes=10), head="base-old", overdue=False)
        p = self.log / f"{REPO.replace('/', '_')}-{stamp(NOW + dt.timedelta(minutes=10))}.json"
        d = json.loads(p.read_text()); d["repos"][0]["dwell"]["base_eligible"] = 2; p.write_text(json.dumps(d))
        self.run_once(NOW + dt.timedelta(minutes=10))
        self.assertEqual(self.store()["issues"][0]["state"], "open")

    def test_fresh_changed_base_clears_active_alarm(self):
        self.file_alarm()
        self.base_tick(NOW + dt.timedelta(minutes=10), head="base-new", overdue=False)
        self.run_once(NOW + dt.timedelta(minutes=10))
        self.assertEqual(self.store()["issues"][0]["state"], "closed")
        self.assertNotIn("base_stalled:acme/repo@base-old", self.state()["findings"])

    def test_fresh_disabled_detector_clears_active_alarm_with_eligible_prs(self):
        self.file_alarm()
        self.base_tick(NOW + dt.timedelta(minutes=10), overdue=False, enabled=False)
        self.run_once(NOW + dt.timedelta(minutes=10))
        self.assertEqual(self.store()["issues"][0]["state"], "closed")
        self.assertNotIn("base_stalled:acme/repo@base-old", self.state()["findings"])

VELLUM_CAUSE = "observatory-verify concluded 'failure'; provenance-verify is the required observatory gate"


class BaseHeldTests(Base):
    """The base-poison hold keeping approved, green PRs out of the queue past its bound."""

    def held_tick(self, t, held=(868, 869), token="held_base_poisoned:provenance-verify", errors=False):
        prs = [{"number": n, "head_sha": f"h{n}", "blocked_on": "admission_pending", "mutation": token,
                "since": None, "next_action": {"actor": "steward", "action": "x", "stop": False}} for n in held]
        prs.append({"number": 1, "head_sha": "h1", "blocked_on": "required_pending", "mutation": None,
                    "since": None, "next_action": {"actor": "ci", "action": "x", "stop": False}})
        repo = {"repo": REPO, "prs": prs, "errors": ["boom"] if errors else [],
                "base_poison": {"confirmed": ["provenance-verify"] if held else [],
                                "health": {"state": "poisoned", "contexts": [
                                    {"context": "provenance-verify", "first_error": VELLUM_CAUSE, "groups": []}]}}}
        (self.log / f"{REPO.replace('/', '_')}-{stamp(t)}.json").write_text(json.dumps({"repos": [repo]}))

    def held_for(self, minutes, step=5, end=NOW, **kw):
        for m in range(minutes, -1, -step):
            self.held_tick(end - dt.timedelta(minutes=m), **kw)

    def held_findings(self, now=NOW):
        _, _, findings = self.run_once(now)
        return [f for f in findings if f["kind"] == "base_held"]

    def test_a_hold_under_the_bound_is_quiet(self):
        self.held_for(25)
        self.assertEqual(self.held_findings(), [])

    def test_a_hold_past_the_bound_names_check_age_count_and_cause(self):
        self.held_for(40)
        found = self.held_findings()
        self.assertEqual([f["key"] for f in found], ["base_held:acme/repo"])
        detail = found[0]["detail"]
        for want in ("provenance-verify", "40m", "2 PR(s) held: acme/repo#868, acme/repo#869", f"`{VELLUM_CAUSE}`"):
            self.assertIn(want, detail)
        self.held_tick(NOW + dt.timedelta(minutes=5))
        self.run_once(NOW + dt.timedelta(minutes=5))
        issues = self.store()["issues"]
        self.assertEqual(len(issues), 1, "one issue per episode, on the second sighting")
        self.assertIn("<!-- drain-watch:base_held:acme/repo -->", issues[0]["body"])
        st = self.state()["findings"]["base_held:acme/repo"]
        self.assertIn("45m", st["detail"], "the state keeps the newest reading")

    def test_a_dry_run_would_hold_holds_nothing(self):
        self.held_for(60, token="would_hold_base_poisoned:provenance-verify")
        self.assertEqual(self.held_findings(), [])

    def test_a_compound_mutation_still_counts_as_held(self):
        self.held_for(40, token="label_added,held_base_poisoned:provenance-verify")
        self.assertEqual(len(self.held_findings()), 1)

    def test_an_unreadable_tick_neither_breaks_nor_extends_the_hold(self):
        for m in (40, 35):
            self.held_tick(NOW - dt.timedelta(minutes=m))
        self.held_tick(NOW - dt.timedelta(minutes=30), errors=True)
        self.held_for(25)
        found = self.held_findings()
        self.assertEqual(len(found), 1)
        self.assertIn("40m", found[0]["detail"])

    def test_a_readable_tick_that_holds_nothing_ends_the_episode(self):
        self.held_for(60, end=NOW - dt.timedelta(minutes=25))
        self.held_tick(NOW - dt.timedelta(minutes=20), held=())
        self.held_for(15)
        self.assertEqual(self.held_findings(), [])

    def test_stale_ticks_never_clear_an_open_hold(self):
        self.held_for(40)
        self.run_once(NOW)
        self.held_tick(NOW + dt.timedelta(minutes=5))
        self.run_once(NOW + dt.timedelta(minutes=5))
        for m in (45, 50, 55, 60, 65):  # well past CLEAR_RUNS runs with only stale ticks
            self.run_once(NOW + dt.timedelta(minutes=m))
        self.assertEqual(self.store()["issues"][0]["state"], "open")
        self.assertIn("base_held:acme/repo", self.state()["findings"])

    def test_an_unreadable_newest_tick_keeps_the_hold_open(self):
        self.held_for(40)
        self.run_once(NOW)
        self.held_tick(NOW + dt.timedelta(minutes=5))
        self.run_once(NOW + dt.timedelta(minutes=5))
        for m in (10, 15, 20, 25):
            self.held_tick(NOW + dt.timedelta(minutes=m), held=(), errors=True)
            self.run_once(NOW + dt.timedelta(minutes=m))
        self.assertEqual(self.store()["issues"][0]["state"], "open")

    def test_a_fresh_tick_that_holds_nothing_clears_it(self):
        self.held_for(40)
        self.run_once(NOW)
        self.held_tick(NOW + dt.timedelta(minutes=5))
        self.run_once(NOW + dt.timedelta(minutes=5))
        self.held_tick(NOW + dt.timedelta(minutes=10), held=())
        self.run_once(NOW + dt.timedelta(minutes=10))
        self.assertEqual(self.store()["issues"][0]["state"], "closed")
        self.assertNotIn("base_held:acme/repo", self.state()["findings"])

    def test_the_bound_is_configurable(self):
        self.held_for(40)
        old = dw.BASE_HELD
        dw.BASE_HELD = dt.timedelta(minutes=60)
        self.addCleanup(setattr, dw, "BASE_HELD", old)
        self.assertEqual(self.held_findings(), [])

    def test_a_bound_past_the_stall_window_still_dates_the_hold(self):
        old = dw.BASE_HELD
        dw.BASE_HELD = dt.timedelta(minutes=180)
        self.addCleanup(setattr, dw, "BASE_HELD", old)
        self.held_for(200, step=10)
        found = self.held_findings()
        self.assertEqual(len(found), 1)
        self.assertIn("200m", found[0]["detail"])


class TranscriptAndTimeTests(Base):
    def test_transcripts_are_not_scanned_but_runner_lines_are(self):
        (self.fleet / "repair.last-output.txt").write_text(
            "the agent wrote: Traceback (most recent call last)\nand a getcwd error, quoting PermissionError\n")
        (self.fleet / "repair.last-output.txt.codex-failed").write_text("Traceback\n")
        (self.fleet / "repair.launchd.log").write_text("fleet-pass.sh: line 9: rg: command not found\n")
        self.args.from_start = True
        _, _, f = self.run_once()
        self.assertEqual([(x["lane"], x["detail"]) for x in f], [("repair", "command not found x1")])

    def test_timestamps_attribute_a_line_to_its_own_or_the_preceding_time(self):
        log = self.fleet / "repair.log"
        log.write_text("2026-11-13T10:00:00Z role=repair ok\n")
        self.run_once()                                    # seed; last_run = NOW
        old = "2026-11-10T09:00:00Z"
        new = "2026-11-13T11:55:00Z"
        with open(log, "a") as fh:
            fh.write(f"{old} role=repair quoted old PermissionError\n"
                     "  continuation line with Traceback\n"           # belongs to the old line
                     f"{new} role=repair new getcwd failure\n"
                     "  second line: Operation not permitted\n"       # belongs to the new line
                     "role=repair untimestamped but after a new line: command not found\n")
        _, _, f = self.run_once()
        got = sorted(x["detail"] for x in f)
        self.assertEqual(got, ["Operation not permitted x1", "command not found x1", "getcwd x1"])

    def test_from_start_counts_old_timestamped_lines_on_the_first_run_only(self):
        log = self.fleet / "repair.log"
        log.write_text("2026-11-01T00:00:00Z role=repair old getcwd failure\n")
        self.args.from_start = True
        _, _, f = self.run_once()
        self.assertEqual([x["detail"] for x in f], ["getcwd x1"])
        with open(log, "a") as fh:                         # a later run filters old lines again
            fh.write("2026-11-01T00:01:00Z role=repair another old getcwd\n")
        self.assertEqual(self.run_once(NOW + dt.timedelta(minutes=5))[2], [])

    def test_preceding_timestamp_carries_across_runs(self):
        log = self.fleet / "repair.log"
        log.write_text("2026-11-01T00:00:00Z old entry\n")
        self.run_once()
        with open(log, "a") as fh:
            fh.write("  stack continues: Traceback\n")        # still the old entry's time
        self.assertEqual(self.run_once(NOW + dt.timedelta(minutes=5))[2], [])


class StateTests(Base):
    def stalled(self):
        old = NOW - dt.timedelta(hours=3)
        self.history(lambda m: [(1, "a", "required_failed:macos", "author", old)])

    def test_announced_once_then_counted(self):
        self.stalled()
        lines1, _, _ = self.run_once()
        lines2, _, _ = self.run_once()
        self.assertEqual(len(lines1), 1)
        self.assertIn("kind=drain_stall repo=acme/repo lane=- ", lines1[0])
        self.assertIn("count=1", lines1[0])
        self.assertEqual(lines2, [])
        state = self.state()
        self.assertEqual(state["findings"]["drain_stall:acme/repo"]["runs"], 2)
        self.assertEqual(len([l for l in self.summary() if "drain-watch" in l]), 1)

    def test_issue_on_second_run_only_and_deduped(self):
        self.stalled()
        self.run_once()
        self.assertEqual(self.store()["issues"], [])
        self.run_once()
        issues = self.store()["issues"]
        self.assertEqual(len(issues), 1)
        self.assertIn("<!-- drain-watch:drain_stall:acme/repo -->", issues[0]["body"])
        self.assertEqual(issues[0]["labels"], "drain-watch")
        # lose the state: the marker finds the existing issue instead of opening a duplicate
        os.remove(self.args.state)
        self.run_once()
        self.run_once()
        self.assertEqual(len(self.store()["issues"]), 1)

    def test_closes_after_three_clear_runs(self):
        self.stalled()
        self.run_once()
        self.run_once()
        for f in self.log.glob("*.json"):
            f.unlink()
        self.tick(NOW, [])
        self.run_once()
        self.run_once()
        self.assertEqual(self.store()["issues"][0]["state"], "open")
        self.run_once()
        self.assertEqual(self.store()["issues"][0]["state"], "closed")
        self.assertEqual(self.state()["findings"], {})

    def test_dry_run_changes_nothing(self):
        self.stalled()
        self.run_once()
        self.args.dry_run = True
        lines, actions, _ = self.run_once()
        self.assertEqual(actions, ["would file/update issue for drain_stall:acme/repo"])
        self.assertEqual(self.store()["issues"], [])
        self.assertEqual(self.state()["findings"]["drain_stall:acme/repo"]["runs"], 1)

    def test_offsets_never_recount_old_lines(self):
        log = self.fleet / "repair.log"
        log.write_text("old PermissionError line\n")
        _, _, f = self.run_once()            # first ever run seeds at the end
        self.assertEqual(f, [])
        _, _, f = self.run_once()
        self.assertEqual(f, [])
        with open(log, "a") as fh:
            fh.write("new PermissionError line\npartial no newline PermissionError")
        _, _, f = self.run_once()
        self.assertEqual([x["detail"] for x in f], ["PermissionError x1"])  # partial line waits for its newline
        _, _, f = self.run_once()
        self.assertEqual(f, [])
        with open(log, "a") as fh:
            fh.write("\n")
        _, _, f = self.run_once()
        self.assertEqual([x["detail"] for x in f], ["PermissionError x1"])
        log.write_text("rewritten smaller\nPermissionError again\n")   # truncation resets
        _, _, f = self.run_once()
        self.assertEqual([x["detail"] for x in f], ["PermissionError x1"])

    def test_failed_issue_call_is_retried_with_original_evidence(self):
        log = self.fleet / "repair.log"
        log.write_text("start\n")
        self.run_once()                                   # seeds offsets
        good = self.args.ghapp
        with open(log, "a") as fh:
            fh.write("PermissionError: first sighting evidence\n")
        self.run_once()                                   # run 1 of the finding
        with open(log, "a") as fh:
            fh.write("PermissionError: second sighting\n")
        self.args.ghapp = "/nonexistent/ghapp"
        self.run_once()                                   # run 2: issue call fails
        self.assertTrue(any("ERROR issue" in l for l in self.summary()))
        self.assertIn("pending", self.state()["findings"]["pass_fault:repair:PermissionError"])
        self.args.ghapp = good
        _, _, f = self.run_once()                         # run 3: no new log lines, offsets are past them
        self.assertEqual(f, [])
        issues = self.store()["issues"]
        self.assertEqual(len(issues), 1)
        self.assertIn("first sighting evidence", issues[0]["body"])
        self.assertNotIn("pending", self.state()["findings"]["pass_fault:repair:PermissionError"])
        self.run_once()
        self.assertEqual(len(self.store()["issues"]), 1)

    def test_issue_failure_is_logged_not_raised(self):
        self.stalled()
        self.args.ghapp = "/nonexistent/ghapp"
        self.run_once()
        self.run_once()
        self.assertTrue(any("ERROR issue" in l for l in self.summary()))


class TickSafetyTests(Base):
    def cli(self, *extra, env=None):
        e = os.environ.copy()
        e.update(env or {})
        return subprocess.run([sys.executable, "-I", str(HERE / "drain_watch.py"), "--tick", "--log-dir", str(self.log),
                               "--fleet-dir", str(self.fleet), "--runner-dir", str(self.runner), *extra],
                              capture_output=True, text=True, env=e)

    def test_failing_run_never_fails_and_is_logged(self):
        (self.log / "drain-watch-state.json").mkdir()  # state path is a directory: save fails
        old = NOW - dt.timedelta(hours=3)
        self.history(lambda m: [(1, "a", "required_failed:macos", "author", old)])
        r = self.cli()
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertFalse((self.log / ".drain-watch.lock").exists())

    def test_missing_directories_and_busy_lock(self):
        r = subprocess.run([sys.executable, "-I", str(HERE / "drain_watch.py"), "--tick", "--log-dir", str(self.log / "none"),
                            "--fleet-dir", "/nonexistent", "--runner-dir", "/nonexistent"], capture_output=True, text=True)
        self.assertEqual(r.returncode, 0)
        (self.log / ".drain-watch.lock").mkdir()
        self.assertEqual(self.cli().returncode, 0)


class PageFilterTests(Base):
    def tick_ctx(self, t, rows, required=None, loop=None):
        prs = []
        for n, head, token, actor, since in rows:
            pr = {"number": n, "head_sha": head, "blocked_on": token, "since": since.isoformat().replace("+00:00", "Z"),
                  "next_action": {"actor": actor, "action": "x", "stop": False}}
            if loop:
                pr["loop"] = {"state": loop}
            prs.append(pr)
        (self.log / f"acme_repo-{stamp(t)}.json").write_text(
            json.dumps({"repos": [{"repo": REPO, "prs": prs, "errors": [], "required_contexts": required or []}]}))

    def test_a_non_required_red_is_not_a_page(self):
        old = NOW - dt.timedelta(hours=3)
        for m in range(150, -1, -15):
            self.tick_ctx(NOW - dt.timedelta(minutes=m), [(1, "a", "required_failed:judge", "author", old)], required=["macos (app_id=15368)"])
        _, _, f = self.run_once()
        self.assertEqual(f, [])
        self.assertEqual(self.state()["suppressed"]["2026-11-13"], {"non_required": 1})

    def test_a_required_red_still_pages(self):
        old = NOW - dt.timedelta(hours=3)
        for m in range(150, -1, -15):
            self.tick_ctx(NOW - dt.timedelta(minutes=m), [(1, "a", "required_failed:macos", "author", old)], required=["macos (app_id=15368)"])
        _, _, f = self.run_once()
        self.assertEqual([x["kind"] for x in f], ["drain_stall"])
        self.assertEqual(self.state()["pages"]["2026-11-13"], {"drain_stall": 1})

    def test_a_queued_or_capacity_queued_pr_is_not_a_page(self):
        old = NOW - dt.timedelta(hours=3)
        saved = dw.QUEUED_BOUND
        dw.QUEUED_BOUND = dt.timedelta(hours=4)
        self.addCleanup(setattr, dw, "QUEUED_BOUND", saved)
        for loop in ("queued", "capacity_queued"):
            for f in self.log.glob("*.json"):
                f.unlink()
            for m in range(150, -1, -15):
                # loop state wins over a token that would otherwise be actionable
                self.tick_ctx(NOW - dt.timedelta(minutes=m), [(1, "a", "required_failed:macos", "author", old)],
                              required=["macos (app_id=15368)"], loop=loop)
            self.assertEqual(self.run_once()[2], [], loop)
        for f in self.log.glob("*.json"):
            f.unlink()
        for m in range(150, -1, -15):
            self.tick_ctx(NOW - dt.timedelta(minutes=m), [(1, "a", "capacity_queued", "author", old)])
        self.assertEqual(self.run_once()[2], [])

    def test_a_stale_hold_on_a_non_required_context_is_not_a_page(self):
        self.tick_ctx(NOW, [(7, "h", "held:judge", "author", NOW - dt.timedelta(minutes=50))], required=["macos (app_id=15368)"])
        self.assertEqual(self.run_once()[2], [])

    def test_a_heartbeat_in_the_claim_dir_never_silences_stuck_claim(self):
        self.tick(NOW, [(5, "H1", "required_failed:macos", "repair", NOW - dt.timedelta(hours=1))])
        (self.runner / "repair-attempts.log").write_text("1 acme/repo#5 H1 code\n")
        d = self.runner / "repair-claims" / "acme_repo_5"
        d.mkdir()
        (d / "pid").write_text("1\n")
        old = (NOW - dt.timedelta(hours=1)).timestamp()
        os.utime(d / "pid", (old, old))
        (d / "heartbeat.log").write_text("alive")
        recent = (NOW - dt.timedelta(minutes=1)).timestamp()
        os.utime(d / "heartbeat.log", (recent, recent))
        self.assertEqual([x["kind"] for x in self.run_once()[2]], ["stuck_claim"])

    def test_queued_past_the_bound_still_pages_and_loop_wins_over_token(self):
        old = NOW - dt.timedelta(hours=3)
        for m in range(150, -1, -15):
            self.tick_ctx(NOW - dt.timedelta(minutes=m), [(1, "a", "required_failed:macos", "author", old)],
                          required=["macos (app_id=15368)"], loop="queued")
        self.assertEqual([x["kind"] for x in self.run_once()[2]], ["drain_stall"])
        # loop present and not queued: a queued-looking token does not suppress
        for f in self.log.glob("*.json"):
            f.unlink()
        for m in range(150, -1, -15):
            self.tick_ctx(NOW - dt.timedelta(minutes=m), [(1, "a", "required_failed:macos", "author", old)],
                          required=["macos (app_id=15368)"], loop="required_red")
        self.assertEqual([x["kind"] for x in self.run_once()[2]], ["drain_stall"])

    def test_merge_group_stalled_is_never_suppressed(self):
        self.tick_ctx(NOW, [(406, "h", "merge_group_stalled:other", "steward", NOW - dt.timedelta(minutes=65))],
                      required=["macos (app_id=15368)"], loop="queued")
        self.assertEqual([x["kind"] for x in self.run_once()[2]], ["merge_group_stalled"])

    def test_suppressions_count_once_per_pr_and_reason_per_day(self):
        old = NOW - dt.timedelta(hours=3)
        for m in range(150, -1, -15):
            self.tick_ctx(NOW - dt.timedelta(minutes=m), [(1, "a", "required_failed:judge", "author", old)],
                          required=["macos (app_id=15368)"])
        self.run_once()
        self.run_once(NOW + dt.timedelta(minutes=1))
        self.assertEqual(self.state()["suppressed"]["2026-11-13"], {"non_required": 1})

    def test_an_undated_queued_row_pages(self):
        self.assertIsNone(dw.no_page_reason({"token": "queued", "loop": None, "since": None, "required": []}, NOW))

    def test_app_bound_required_label_matches_a_bare_token_context(self):
        self.assertIsNone(dw.no_page_reason(
            {"token": "required_failed:macos", "loop": None, "since": None, "required": ["macos (app_id=15368)"]}, NOW))
        self.assertEqual(dw.no_page_reason(
            {"token": "required_failed:judge", "loop": None, "since": None, "required": ["macos (app_id=15368)"]}, NOW), "non_required")


class DwellTests(Base):
    """pr_dirty, pr_red and review_wait read the steward's loop.state and nothing else."""

    def loop_tick(self, rows):
        prs = [{"number": n, "head_sha": f"{n:040x}", "blocked_on": token, "loop": {"state": state, "since": (NOW - dt.timedelta(minutes=age)).isoformat()},
                "since": (NOW - dt.timedelta(hours=9)).isoformat().replace("+00:00", "Z"),
                "next_action": {"actor": "repair", "action": "x", "stop": False}}
               for n, state, token, age in rows]
        (self.log / f"acme_repo-{stamp(NOW)}.json").write_text(
            json.dumps({"repos": [{"repo": REPO, "prs": prs, "errors": []}]}))

    def kinds(self):
        return sorted((x["kind"], x["detail"].split(": ")[1]) for x in self.run_once()[2])

    def test_each_kind_fires_past_its_bound_and_stays_quiet_before_it(self):
        self.loop_tick([(1, "dirty", "merge_state", 61), (2, "dirty", "merge_state", 59),
                        (3, "required_red", "required_failed:macos", 46), (4, "required_red", "required_failed:macos", 44),
                        (5, "awaiting_review", "no_verdict", 121), (6, "awaiting_review", "no_verdict", 119)])
        self.assertEqual(self.kinds(), [("pr_dirty", "#1"), ("pr_red", "#3"), ("review_wait", "#5")])

    def test_age_is_the_time_in_the_state_not_the_head_push_time(self):
        # The row's `since` (9 hours, the head push) is old; the loop entered `dirty` 2 minutes ago.
        self.loop_tick([(1, "dirty", "merge_state", 2)])
        self.assertEqual(self.kinds(), [])

    def test_only_the_loop_state_counts_not_the_token(self):
        # A held or queued PR that is old is not one of these kinds, whatever its token says.
        self.loop_tick([(1, "hold", "merge_state", 300), (2, "queued", "no_verdict", 300),
                        (3, "check_running", "required_failed:macos", 300)])
        self.assertEqual([k for k, _ in self.kinds() if k in DWELL_KINDS], [])

    def test_a_live_repair_claim_silences_it_and_a_stale_one_does_not(self):
        self.loop_tick([(1, "dirty", "merge_state", 200), (2, "dirty", "merge_state", 200)])
        live = self.runner / "repair-claims" / "acme_repo_1"
        live.mkdir()
        (live / "pid").write_text("1")
        os.utime(live / "pid", (NOW.timestamp() - 600, NOW.timestamp() - 600))
        old = self.runner / "repair-claims" / "acme_repo_2"
        old.mkdir()
        (old / "pid").write_text("1")
        os.utime(old / "pid", (NOW.timestamp() - 3600, NOW.timestamp() - 3600))
        self.assertEqual(self.kinds(), [("pr_dirty", "#2")])

    def test_a_stale_tick_gives_no_verdict(self):
        self.loop_tick([(1, "dirty", "merge_state", 200)])
        later = NOW + dt.timedelta(minutes=45)
        self.assertEqual([x["kind"] for x in dw.run(self.args, later)[2] if x["kind"] in DWELL_KINDS], [])

    def test_bounds_come_from_one_table(self):
        self.assertEqual(set(dw.DWELL_BOUNDS), DWELL_KINDS)


DWELL_KINDS = {"pr_dirty", "pr_red", "review_wait"}


class PageReportTests(Base):
    def test_loss_report_shows_pages_per_class(self):
        import loss_report as lr
        (self.log / "drain-watch-state.json").write_text(json.dumps(
            {"pages": {"2026-11-13": {"drain_stall": 2, "stale_hold": 1}}, "suppressed": {"2026-11-13": {"queued": 4}}}))
        c, pages, sup = lr.page_counts(str(self.log), ["2026-11-12", "2026-11-13"])
        self.assertEqual(c["status"], "available")
        self.assertEqual(pages, {"2026-11-13": {"drain_stall": 2, "stale_hold": 1}})
        self.assertEqual(sup, {"2026-11-13": {"queued": 4}})
        md = lr.markdown({"window": {"since": "2026-11-12", "until": "2026-11-13", "days": []},
                          "totals": {"episodes": 0, "prs": 0, "rows_observed": 0, "by_class": {}},
                          "coverage": {"window": {"status": "a", "reason": "r"}, "github": {"status": "unavailable"}},
                          "agent_free_resolution": {"rate_upper_pct": 0, "rate_strict_pct": 0, "denominator_resolved_actionable": 0,
                                                    "coverage": {"status": "a", "reason": "r"}},
                          "owner_stops": {"per_100_prs": 0, "prs_with_owner_stop": 0, "prs": 0},
                          "series_per_day": {}, "by_repo_token": [],
                          "pages": {"per_day_by_class": pages, "suppressed_per_day_by_reason": sup}})
        self.assertIn("2026-11-13: drain_stall 2, stale_hold 1", md)
        self.assertIn("suppressed: queued 4", md)
        self.assertEqual(lr.page_counts(str(self.log / "none"), [])[1], None)


class TickIntegrationTests(unittest.TestCase):
    TICK = HERE.parent / "steward-tick" / "shipyard-steward-tick.sh"

    def test_tick_starts_watch_detached_and_survives_its_failure(self):
        tmp = tempfile.TemporaryDirectory()
        home = Path(tmp.name)
        local = home / ".local" / "bin"
        clones = home / ".local" / "share" / "shipyard-steward" / "repo"
        local.mkdir(parents=True)
        clones.mkdir(parents=True)
        (clones / ".git").mkdir()
        (home / ".local" / "share" / "shipyard-steward" / "fleet-repos.txt").write_text("acme/repo\n")
        for name, body in (("gh", "exit 0"), ("ghapp", "if [ \"$1\" = api ]; then echo 1000; fi"),
                           ("shipyard", "if [ \"$1\" = --version ]; then echo 'shipyard 1.0'; exit 0; fi\necho '{\"repos\":[]}'"),
                           ("timeout", "shift\nexec \"$@\"")):
            (local / name).write_text("#!/bin/bash\n" + body + "\n")
            (local / name).chmod(0o755)
        log = home / "Library" / "Logs" / "shipyard-steward-tick"
        log.mkdir(parents=True)
        marker = home / "ran"
        fake = home / "fake_watch.py"
        fake.write_text(f"import sys\nopen({str(marker)!r},'w').write(' '.join(sys.argv[1:]))\nsys.exit(9)\n")
        env = os.environ.copy()
        env.update(HOME=str(home), PATH=f"{local}:/usr/bin:/bin", SHIPYARD_STEWARD_INVARIANTS="0",
                   SHIPYARD_LOSS_REPORT="off", SHIPYARD_DRAIN_WATCH_SCRIPT=str(fake))
        r = subprocess.run(["bash", str(self.TICK)], env=env, text=True, capture_output=True)
        self.assertEqual(r.returncode, 0, r.stderr)
        end = time.time() + 15
        while time.time() < end and not marker.exists():
            time.sleep(0.2)
        self.assertTrue(marker.exists())
        self.assertIn("--tick", marker.read_text())
        env["SHIPYARD_DRAIN_WATCH"] = "off"
        marker.unlink()
        self.assertEqual(subprocess.run(["bash", str(self.TICK)], env=env, capture_output=True).returncode, 0)
        time.sleep(1)
        self.assertFalse(marker.exists())
        tmp.cleanup()


class LauncherFallbackTests(Base):
    def fallback(self, t, reason="grant_unknown", detail="rc=1_grant_unknown:_errno=4"):
        with open(self.log / "summary.log", "a") as fh:
            fh.write(f"{stamp(t)} launcher=direct reason=not_active rc=1: grant_unknown: errno=4\n")
            fh.write(f"{stamp(t)} launcher-fallback reason={reason} FINDING detail={detail}\n")

    def launcher_lines(self, lines):
        return [l for l in lines if "kind=launcher_fallback" in l]

    def test_a_fallback_is_announced_once(self):
        self.fallback(NOW - dt.timedelta(minutes=1))
        lines, _, findings = self.run_once()
        [line] = self.launcher_lines(lines)
        self.assertIn("kind=launcher_fallback repo=- lane=steward-tick", line)
        self.assertIn("reason=grant_unknown", line)
        self.assertEqual([f["key"] for f in findings], ["launcher_fallback:steward-tick"])
        # The same line is not counted again, and the announcement is not re-read as a fallback.
        lines, _, findings = self.run_once(NOW + dt.timedelta(minutes=6))
        self.assertEqual(self.launcher_lines(lines), [])
        self.assertEqual(findings, [])
        self.assertEqual(self.store()["issues"], [])

    def test_a_fallback_on_consecutive_ticks_files_an_issue_then_closes(self):
        t = NOW
        for _ in range(2):
            self.fallback(t - dt.timedelta(minutes=1))
            self.run_once(t)
            t += dt.timedelta(minutes=6)
        [issue] = self.store()["issues"]
        self.assertIn("<!-- drain-watch:launcher_fallback:steward-tick -->", issue["body"])
        self.assertIn("launcher-fallback reason=grant_unknown FINDING", issue["body"])
        for _ in range(3):
            self.run_once(t)
            t += dt.timedelta(minutes=6)
        self.assertEqual(self.store()["issues"][0]["state"], "closed")

    def test_old_fallbacks_and_other_lines_are_not_findings(self):
        self.fallback(NOW - dt.timedelta(hours=1))
        with open(self.log / "summary.log", "a") as fh:
            fh.write(f"{stamp(NOW)} drain-watch kind=launcher_fallback repo=- lane=steward-tick detail=x first_seen=y count=1\n")
            fh.write(f"{stamp(NOW)} launcher=direct reason=not_active rc=1: grant_unknown: errno=4\n")
            fh.write(f"{stamp(NOW)} acme/repo rc=0 launcher=direct\n")
        _, _, findings = self.run_once()
        self.assertEqual(findings, [])

    def test_a_detail_with_a_tab_still_matches(self):
        self.fallback(NOW - dt.timedelta(minutes=1), detail="rc=1_odd\toutput")
        _, _, findings = self.run_once()
        self.assertEqual(len(findings), 1)

    def test_a_missing_summary_is_no_finding(self):
        self.assertEqual(dw.check_launcher_fallback(str(self.log / "absent.log"), {}, NOW), [])


if __name__ == "__main__":
    unittest.main()
