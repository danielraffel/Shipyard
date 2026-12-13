import datetime as dt
import json
import sys
import unittest
from unittest.mock import patch
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import drain_metrics as dm

UTC = dt.timezone.utc


def t(value):
    return dt.datetime.fromisoformat(value.replace("Z", "+00:00"))


class FixtureReader:
    data = {}

    def __init__(self, repo):
        self.repo = repo

    def get(self, path):
        key = path.split("?", 1)[0]
        if key not in self.data:
            raise dm.ReadError("missing fixture " + key)
        value = self.data[key]
        return value() if callable(value) else value


def comment(number, body, when, login="reviewer"):
    return {"id": number, "body": body, "created_at": when, "user": {"login": login}}


class MetricsTests(unittest.TestCase):
    def setUp(self):
        FixtureReader.data = {
            "pulls": [{"number": 1}, {"number": 2}, {"number": 3}],
            "pulls/1": {"number": 1, "state": "closed", "created_at": "2026-12-01T00:00:00Z", "merged_at": "2026-12-03T00:00:00Z", "additions": 60, "deletions": 40, "head": {"sha": "a"}},
            "pulls/2": {"number": 2, "state": "closed", "created_at": "2026-12-02T00:00:00Z", "merged_at": "2026-12-04T00:00:00Z", "additions": 300, "deletions": 100, "head": {"sha": "b"}},
            "pulls/3": {"number": 3, "state": "open", "created_at": "2026-12-05T00:00:00Z", "merged_at": None, "additions": 1, "deletions": 1, "head": {"sha": "c"}, "queued": False},
            "issues/1/comments": [comment(1, "prose HOLD\nverdict:\nHOLD", "2026-12-01T01:00:00Z"), comment(2, "repaired: fixed", "2026-12-01T02:00:00Z", "author"), comment(3, "verdict: APPROVE", "2026-12-01T03:00:00Z")],
            "issues/2/comments": [comment(4, "APPROVE", "2026-12-02T01:00:00Z")],
            "issues/3/comments": [comment(5, "ready\nverdict: APPROVE", "2026-12-05T01:00:00Z")],
            "issues/1/events": [], "issues/2/events": [], "issues/3/events": [],
            "commits/a/check-runs": {"check_runs": []}, "commits/b/check-runs": {"check_runs": []},
            "commits/c/check-runs": {"check_runs": [{"status": "completed", "conclusion": "success"}]},
        }

    def test_verdict_parser_requires_trailing_signed_line(self):
        self.assertEqual(dm.parse_verdict("prose HOLD\nverdict:\nHOLD", {"reviewer"}, "reviewer"), "HOLD")
        self.assertEqual(dm.parse_verdict("APPROVE", {"reviewer"}, "reviewer"), "APPROVE")
        self.assertIsNone(dm.parse_verdict("verdict: APPROVE\nextra", {"reviewer"}, "reviewer"))

    def test_measure_buckets_window_and_latencies(self):
        result = dm.measure(["acme/repo"], t("2026-12-01T00:00:00Z"), t("2026-12-05T00:00:00Z"), FixtureReader, {"reviewer"})
        row = result["repos"]["acme/repo"]
        self.assertEqual(row["merged_prs"], 2)
        self.assertEqual(row["first_review"], {"approve": 1, "hold": 1, "by_size": row["first_review"]["by_size"]})
        self.assertEqual(row["first_review"]["by_size"]["<=100"]["hold"], 1)
        self.assertEqual(row["first_review"]["by_size"]["101-400"]["approve"], 1)
        self.assertEqual(row["review_rounds"]["median"], 1.5)
        self.assertEqual(row["approved_green_not_queued"], 1)

    def test_reader_failure_is_an_error(self):
        class Broken(FixtureReader):
            def get(self, path):
                raise dm.ReadError("offline")
        with self.assertRaises(dm.ReadError):
            dm.measure(["acme/repo"], t("2026-12-01T00:00:00Z"), t("2026-12-05T00:00:00Z"), Broken)

    def test_command_returns_three_without_json_on_read_failure(self):
        with patch.object(dm, "measure", side_effect=dm.ReadError("offline")):
            with patch.object(sys, "stderr") as stderr:
                self.assertEqual(dm.main(["acme/repo", "--json"]), 3)
                self.assertTrue(stderr.write.called)


if __name__ == "__main__":
    unittest.main()
