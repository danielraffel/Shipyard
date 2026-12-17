import os
import datetime as dt
import json
import tempfile
import unittest
from pathlib import Path

import stall_classifier as sc

UTC = dt.timezone.utc
NOW = dt.datetime(2026, 12, 7, 12, 0, tzinfo=UTC)


def row(number, token, *, hours=2, detail="", level=0, **extra):
    value = {"number": number, "head_sha": f"{number:040x}", "blocked_on": token,
             "since": (NOW - dt.timedelta(hours=hours)).isoformat(),
             "blocked_detail": detail, "loop": {"state": "hold" if token == "held" else "", "level": level}}
    value.update(extra)
    return value


class ClassifierTests(unittest.TestCase):
    def kinds(self, rows, claims=set()):
        return [item["class"] for item in sc.classify(rows, NOW, claims)]

    def test_replay_fixture_has_one_row_per_class(self):
        rows = [
            row(1995, "review_quarantined", detail="APPROVE; SAFE, no blocking findings"),
            row(13021, "review_quarantined", hours=7, detail="workspace unreadable"),
            row(13441, "held", repair_claim_expired=True),
            row(1602, "held"),
            row(1557, "required_failed:macos"),
            row(13463, "held", level=2),
            row(1558, "stack_base_merged"),
        ]
        self.assertEqual(self.kinds(rows), [kind for kind in sc.CLASSES if kind not in ("ownerless", "awaiting_land", "draft_stale", "tiebreak_unruled")])

    def test_negative_controls_do_not_fire(self):
        rows = [
            row(1, "review_quarantined", hours=1, detail="APPROVE, but blocking finding remains"),
            row(2, "review_quarantined", hours=1, detail="workspace unreadable"),
            row(3, "held", hours=0.5),
            row(4, "required_failed:macos", hours=0.5),
            row(5, "held", hours=0.5, level=1),
            row(6, "held", repair_claim=True),
            row(7, "merge_state:BEHIND"),
        ]
        self.assertEqual(self.kinds(rows), [])

    def test_live_claim_suppresses_repair_dispatch(self):
        item = row(8, "required_failed:macos")
        self.assertEqual(self.kinds([item], {(8, item["head_sha"])}), [])

    def test_owned_pr_is_not_ownerless_when_recently_active(self):
        item = row(12, "held", hours=8, body=(
            "<!-- shipyard-owner: host=m3 sid=s1 at=2026-12-07T04:00:00Z -->"),
            last_push_at="2026-12-07T11:00:00Z")
        self.assertNotIn("ownerless", self.kinds([item]))

    def test_lapsed_claim_and_stale_owner_is_ownerless(self):
        item = row(13, "held", hours=8, repair_claim_expired=True,
                   body="<!-- shipyard-owner: host=m3 sid=s1 at=2026-12-07T03:00:00Z -->",
                   last_claim_transition_at="2026-12-07T08:00:00Z")
        found = sc.classify([item], NOW)
        self.assertEqual([entry["class"] for entry in found], ["ownerless"])
        self.assertEqual(found[0]["state"], "HOLD")

    def run_ownerless(self, item, times, deliver=True):
        sent = []

        def notify(entry):
            sent.append(entry["head"])
            return deliver

        original = sc._notify_ownerless
        sc._notify_ownerless = notify
        try:
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                tick, summary, state = root / "tick.json", root / "summary.log", root / "state"
                for offset, head in times:
                    shown = dict(item, head_sha=head or item["head_sha"])
                    tick.write_text(json.dumps({"repos": [{"repo": "acme/repo", "prs": [shown]}]}))
                    sc.run(tick, summary, state, NOW + dt.timedelta(hours=offset))
        finally:
            sc._notify_ownerless = original
        return sent

    def stale_owner_row(self, number):
        return row(number, "required_failed:macos", hours=8,
                   body="<!-- shipyard-owner: host=m3 sid=s1 at=2026-12-07T03:00:00Z -->")

    def test_ownerless_notice_repeats_only_after_six_hours(self):
        sent = self.run_ownerless(self.stale_owner_row(14), [(0, None), (1, None), (6, None)])
        self.assertEqual(len(sent), 2)

    def test_a_new_head_does_not_reset_the_notice_throttle(self):
        sent = self.run_ownerless(self.stale_owner_row(18), [(0, "a" * 40), (1, "b" * 40), (2, "c" * 40)])
        self.assertEqual(len(sent), 1)

    def test_a_failed_delivery_is_retried_on_the_next_tick(self):
        sent = self.run_ownerless(self.stale_owner_row(19), [(0, None), (1, None)], deliver=False)
        self.assertEqual(len(sent), 2)

    def test_no_relay_target_is_not_a_delivery(self):
        import os
        old = sc.__dict__.get("_notify_ownerless")
        with tempfile.TemporaryDirectory() as tmp:
            empty = Path(tmp) / "targets"
            empty.write_text("")
            os.environ["SHIPYARD_STALL_CLASSIFIER_TARGETS"] = str(empty)
            try:
                self.assertIs(old({"repo": "a/b", "pr": 1, "state": "HOLD", "age_minutes": 1}), False)
            finally:
                os.environ.pop("SHIPYARD_STALL_CLASSIFIER_TARGETS", None)

    def test_unreadable_activity_timestamp_suppresses_ownerless(self):
        for key in ("last_push_at", "last_verdict_at", "last_claim_transition_at"):
            item = self.stale_owner_row(20)
            item[key] = "not-a-time"
            self.assertNotIn("ownerless", self.kinds([item]), key)
        control = self.stale_owner_row(21)
        self.assertIn("ownerless", self.kinds([control]))

    def test_nested_activity_is_read_and_a_malformed_block_fails_closed(self):
        recent = self.stale_owner_row(23)
        recent["activity"] = {"push": (NOW - dt.timedelta(minutes=5)).isoformat()}
        self.assertNotIn("ownerless", self.kinds([recent]))
        for bad in ("garbage", ["x"], {"verdict": "not-a-time"}):
            item = self.stale_owner_row(24)
            item["activity"] = bad
            self.assertNotIn("ownerless", self.kinds([item]), repr(bad))

    def test_generic_updated_at_is_not_owner_activity(self):
        item = self.stale_owner_row(22)
        item["updated_at"] = (NOW - dt.timedelta(minutes=5)).isoformat()
        self.assertIn("ownerless", self.kinds([item]))

    def test_malformed_claims_files_fail_closed_without_raising(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "claims.json"
            for text in ("null", "5", '"x"', '{"claims": null}', '{"claims": 3}', "[1, null]", "{"):
                path.write_text(text)
                self.assertEqual(sc._claims(path), set(), text)
            path.write_text('{"claims": [{"pr": 7, "head": "ABC"}]}')
            self.assertEqual(sc._claims(path), {(7, "abc")})

    def test_drafts_use_the_separate_seventy_two_hour_threshold(self):
        young = row(15, "draft", hours=71, draft=True)
        old = row(16, "draft", hours=73, draft=True)
        self.assertEqual(self.kinds([young]), [])
        self.assertEqual(self.kinds([old]), ["draft_stale"])

    def test_a_stale_draft_is_not_ownerless_and_never_pages(self):
        draft = row(18, "draft", hours=100, draft=True)
        self.assertNotIn("ownerless", self.kinds([draft]))
        found = sc.classify([draft], NOW)
        self.assertEqual((found[0]["class"], found[0]["action"], found[0]["state"]), ("draft_stale", "report", "draft"))
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tick = root / "tick.json"
            tick.write_text(json.dumps({"repos": [{"repo": "o/r", "prs": [draft]}]}))
            sent = []
            original = sc._notify_ownerless
            sc._notify_ownerless = lambda item: sent.append(item) or True
            try:
                sc.run(tick, root / "summary.log", root / "state", NOW)
            finally:
                sc._notify_ownerless = original
            self.assertEqual(sent, [])
            line = (root / "summary.log").read_text()
            self.assertIn("stalls=draft_stale:1", line)
            self.assertNotIn("oldest=ownerless", line)

    def test_a_stale_non_draft_stays_ownerless_next_to_a_draft(self):
        control = self.stale_owner_row(19)
        self.assertEqual(sorted(self.kinds([control, row(20, "draft", hours=100, draft=True)])), ["draft_stale", "ownerless"])

    def waiting_row(self, number, actor, **extra):
        item = self.stale_owner_row(number)
        item.update({"blocked_on": "queued", "next_action": {"actor": actor, "action": "wait"}})
        item.update(extra)
        return item

    def test_a_pr_waiting_on_the_system_is_awaiting_land_not_ownerless(self):
        for actor in ("ci", "steward", "nobody"):
            with self.subTest(actor=actor):
                found = sc.classify([self.waiting_row(30, actor)], NOW)
                self.assertEqual([(i["class"], i["action"], i["state"]) for i in found],
                                 [("awaiting_land", "report", "awaiting review")])
                self.assertIsNotNone(found[0]["owner_age_minutes"])

    def test_negative_controls_keep_an_actionable_pr_ownerless(self):
        # Same stale row, but a person or agent must act, or a review is still pending.
        for actor in ("author", "repair", "reviewer", ""):
            with self.subTest(actor=actor):
                self.assertEqual(self.kinds([self.waiting_row(31, actor)]), ["ownerless"])
        pending = self.waiting_row(32, "ci", blocked_detail="review-verdict")
        self.assertEqual(self.kinds([pending]), ["ownerless"])
        ctx = self.waiting_row(33, "ci", decision={"contexts": ["review-verdict (app_id=1)"]})
        self.assertEqual(self.kinds([ctx]), ["ownerless"])

    def test_awaiting_land_never_pages_and_is_counted_separately(self):
        waiting, stuck = self.waiting_row(34, "ci"), self.stale_owner_row(35)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tick = root / "tick.json"
            tick.write_text(json.dumps({"repos": [{"repo": "o/r", "prs": [waiting, stuck]}]}))
            sent = []
            original = sc._notify_ownerless
            sc._notify_ownerless = lambda item: sent.append(item) or True
            try:
                sc.run(tick, root / "summary.log", root / "state", NOW)
            finally:
                sc._notify_ownerless = original
            self.assertEqual([item["pr"] for item in sent], [35])
            line = (root / "summary.log").read_text()
            self.assertIn("ownerless:1", line)
            self.assertIn("awaiting_land:1", line)

    def test_a_live_claim_still_beats_awaiting_land(self):
        item = self.waiting_row(36, "ci", repair_claim=True)
        self.assertEqual(self.kinds([item]), [])

    def test_a_plain_parked_label_is_excluded_like_parked_slash(self):
        for name in ("parked", "Parked", "PARKED/linux"):
            with self.subTest(label=name):
                self.assertEqual(self.kinds([row(21, "draft", hours=100, draft=True, labels=[{"name": name}])]), [])
        self.assertEqual(self.kinds([row(22, "draft", hours=100, draft=True, labels=[{"name": "parked-ish"}])]), ["draft_stale"])

    def test_ownerless_excluded_labels_are_skipped(self):
        item = row(17, "held", hours=100, labels=[{"name": "PARKED/windows"}])
        self.assertEqual(self.kinds([item]), [])

    def test_run_writes_rows_and_shadow_does_not_dispatch(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tick = root / "tick.json"
            summary = root / "summary.log"
            state = root / "state"
            tick.write_text(json.dumps({"repos": [{"repo": "danielraffel/Shipyard", "prs": [row(9, "held")] }]}))
            result = sc.run(tick, summary, state, NOW)
            self.assertEqual(result[0]["mode"], "shadow")
            self.assertIn("stalls=hold_unnoticed:1", summary.read_text())
            self.assertFalse((state / "repair-dispatches.jsonl").exists())

    def test_apply_action_is_cooldown_fenced(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tick = root / "tick.json"
            summary = root / "summary.log"
            state = root / "state"
            tick.write_text(json.dumps({"repos": [{"repo": "danielraffel/Shipyard", "prs": [row(10, "review_quarantined", detail="APPROVE SAFE, no blocking findings")] }]}))
            import os
            old = os.environ.get("SHIPYARD_STALL_CLASSIFIER_QUARANTINE_PROBE_FALSE_POSITIVE")
            os.environ["SHIPYARD_STALL_CLASSIFIER_QUARANTINE_PROBE_FALSE_POSITIVE"] = "apply"
            try:
                sc.run(tick, summary, state, NOW)
                sc.run(tick, summary, state, NOW + dt.timedelta(hours=1))
            finally:
                if old is None:
                    os.environ.pop("SHIPYARD_STALL_CLASSIFIER_QUARANTINE_PROBE_FALSE_POSITIVE", None)
                else:
                    os.environ["SHIPYARD_STALL_CLASSIFIER_QUARANTINE_PROBE_FALSE_POSITIVE"] = old
            self.assertEqual(len((state / "repair-dispatches.jsonl").read_text().splitlines()), 1)

    def tiebreak(self, hours, ids=("1156-r3-f1",), **extra):
        posted = (NOW - dt.timedelta(hours=hours)).isoformat().replace("+00:00", "Z")
        return row(1156, "held", hours=hours, unruled_tiebreaks=[{"ids": list(ids), "posted_at": posted}], **extra)

    def test_a_tiebreak_unruled_past_two_hours_is_a_stall_with_its_ids_and_wait(self):
        items = [i for i in sc.classify([self.tiebreak(3, ids=("1191-r1-f1", "1191-r1-f3"))], NOW)
                 if i["class"] == "tiebreak_unruled"]
        self.assertEqual(len(items), 1)
        self.assertEqual(items[0]["tiebreak_ids"], ["1191-r1-f1", "1191-r1-f3"])
        self.assertEqual(items[0]["age_minutes"], 180)
        self.assertEqual(items[0]["action"], "route to the adversary")

    def test_a_tiebreak_does_not_hide_an_unowned_required_failure_or_hold(self):
        """2305-r1-f3: both classes report; the repair dispatch for the red check survives."""
        red = row(1200, "required_failed:macos", hours=3, unruled_tiebreaks=[
            {"ids": ["1200-r1-f1"], "posted_at": (NOW - dt.timedelta(hours=3)).isoformat().replace("+00:00", "Z")}])
        self.assertEqual(sorted(self.kinds([red])), ["red_ci_unowned", "tiebreak_unruled"])
        # Control: without the tiebreak the red check is classified as before.
        self.assertEqual(self.kinds([row(1200, "required_failed:macos", hours=3)]), ["red_ci_unowned"])

    def test_a_tiebreak_never_writes_a_repair_dispatch_even_in_apply_mode(self):
        with tempfile.TemporaryDirectory() as tmp:
            tick, summary, state = Path(tmp, "tick.json"), Path(tmp, "summary.log"), Path(tmp, "state")
            state.mkdir()
            tick.write_text(json.dumps({"repos": [{"repo": "Generous-Corp/vellum", "prs": [self.tiebreak(3)]}]}))
            sent, original = [], sc._notify_tiebreak
            sc._notify_tiebreak = lambda item: sent.append(item) or True
            old = os.environ.get("SHIPYARD_STALL_CLASSIFIER_TIEBREAK_UNRULED")
            os.environ["SHIPYARD_STALL_CLASSIFIER_TIEBREAK_UNRULED"] = "apply"
            try:
                sc.run(tick, summary, state, NOW)
            finally:
                sc._notify_tiebreak = original
                if old is None:
                    os.environ.pop("SHIPYARD_STALL_CLASSIFIER_TIEBREAK_UNRULED", None)
                else:
                    os.environ["SHIPYARD_STALL_CLASSIFIER_TIEBREAK_UNRULED"] = old
            self.assertEqual(len(sent), 1)
            dispatch = state / "repair-dispatches.jsonl"
            self.assertNotIn("tiebreak_unruled", dispatch.read_text() if dispatch.exists() else "")

    def test_a_tiebreak_under_two_hours_unreadable_or_absent_is_not_a_stall(self):
        self.assertNotIn("tiebreak_unruled", self.kinds([self.tiebreak(1.5)]))
        bad = row(7, "held", unruled_tiebreaks=[{"ids": ["7-r1-f1"], "posted_at": "not a time"}])
        self.assertNotIn("tiebreak_unruled", self.kinds([bad]))
        self.assertNotIn("tiebreak_unruled", self.kinds([row(8, "held", hours=5)]))

    def test_the_oldest_request_sets_the_wait_and_a_parked_pr_is_skipped(self):
        two = row(9, "held", unruled_tiebreaks=[
            {"ids": ["9-r1-f1"], "posted_at": (NOW - dt.timedelta(hours=3)).isoformat().replace("+00:00", "Z")},
            {"ids": ["9-r2-f1"], "posted_at": (NOW - dt.timedelta(hours=5)).isoformat().replace("+00:00", "Z")}])
        item = sc.classify([two], NOW)[0]
        self.assertEqual((item["age_minutes"], item["tiebreak_ids"]), (300, ["9-r2-f1"]))
        parked = self.tiebreak(4, labels=[{"name": "PARKED/windows"}])
        self.assertEqual(sc.classify([parked], NOW), [])

    def test_the_census_line_counts_it_and_the_lead_is_told_once_per_window(self):
        sent = []
        original = sc._notify_tiebreak
        sc._notify_tiebreak = lambda item: sent.append(item) or True
        try:
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                tick = root / "tick.json"
                tick.write_text(json.dumps({"repos": [{"repo": "Generous-Corp/vellum", "prs": [self.tiebreak(3)]}]}))
                summary = root / "summary.log"
                sc.run(tick, summary, root / "state", NOW)
                sc.run(tick, summary, root / "state", NOW + dt.timedelta(minutes=30))
                self.assertIn("tiebreak_unruled:1", summary.read_text())
        finally:
            sc._notify_tiebreak = original
        self.assertEqual(len(sent), 1)
        self.assertEqual(sent[0]["tiebreak_ids"], ["1156-r3-f1"])


if __name__ == "__main__":
    unittest.main()
