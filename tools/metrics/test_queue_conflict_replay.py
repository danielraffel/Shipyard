import subprocess
import tempfile
import unittest
from pathlib import Path

from pr_metrics import daily_merge_conflicts
from queue_conflict_replay import attributed_removals, replay


class QueueConflictReplayTest(unittest.TestCase):
    def test_replay_distinguishes_the_base_and_an_ahead_entry(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)

            def git(*args):
                return subprocess.check_output(
                    ["git", "-C", tmp, "-c", "user.name=Shipyard", "-c", "user.email=test@example.invalid", *args],
                    text=True,
                ).strip()

            def commit(content):
                (repo / "value").write_text(content + "\n")
                git("add", "value")
                git("commit", "-qm", content)
                return git("rev-parse", "HEAD")

            git("init", "-q")
            base = commit("base")
            queued = commit("queued")
            git("checkout", "-q", "--detach", base)
            head = commit("candidate")
            when = "2026-12-14T17:32:00Z"
            snapshot = {"removed_at": when, "base": base, "head": head, "ahead": [[42, queued]]}
            cause = replay(tmp, snapshot)
            self.assertEqual(cause["cause"], "merge_conflict:ahead=#42")
            self.assertEqual(replay(tmp, {**snapshot, "base": queued, "ahead": []})["cause"], "merge_conflict:base")
            self.assertIsNone(replay(tmp, {**snapshot, "ahead": []}))
            self.assertEqual(git("rev-parse", "HEAD"), head)
            events = [(when, "merge_conflict"), ("2026-12-14T18:00:00Z", "merge_conflict")]
            attributed = attributed_removals(events, [cause])
            self.assertEqual(attributed, [(when, "merge_conflict:ahead=#42"), events[1]])
            self.assertEqual(
                daily_merge_conflicts([{"ejection_events": attributed}]),
                {"2026-12-14": {"total": 2, "ahead": 1, "base": 0, "untriaged": 1}},
            )
            self.assertEqual(attributed_removals([(when, "failed_checks")], [cause]), [(when, "failed_checks")])
            self.assertEqual(attributed_removals(events, [cause, {**cause, "head": base}]), events)
