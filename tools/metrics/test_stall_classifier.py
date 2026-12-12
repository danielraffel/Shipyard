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
        self.assertEqual(self.kinds(rows), list(sc.CLASSES))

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


if __name__ == "__main__":
    unittest.main()
