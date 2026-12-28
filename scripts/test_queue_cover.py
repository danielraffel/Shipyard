import dataclasses
import datetime as dt
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import queue_cover as qc  # noqa: E402

NOW = dt.datetime(2026, 1, 5, 10, 0, tzinfo=dt.timezone.utc)
LIMIT = dt.timedelta(minutes=90)


class NoOffset(dt.tzinfo):
    """A zone that knows no offset, so that the time is still a naive one."""
    def utcoffset(self, when):
        return None


def sha(n):
    return f"{n:040x}"


def queue(*proofs, **changes):
    """#1, #2, ... from the front, each built on the one ahead and admitted ten minutes ago. `p2={...}` changes #2."""
    entries = [qc.Entry(n, sha(n), sha(n - 1), proof, NOW - dt.timedelta(minutes=10), attempt=1, red=False)
               for n, proof in enumerate(proofs, 1)]
    return [dataclasses.replace(e, **changes.get(f"p{e.pr}", {})) for e in entries]


def ask(entries, pr=1, now=NOW):
    return qc.decide(entries, sha(pr), now, LIMIT)


class Cover(unittest.TestCase):
    def released(self, entries, reason, pr=1, **kw):
        got = ask(entries, pr, **kw)
        self.assertEqual((got.hold, got.cover), (False, None), got)
        self.assertIn(reason, got.reason)

    def test_an_entry_waits_for_a_proof_that_is_on_its_way_behind_it(self):
        for proof in (qc.QUEUED, qc.RUNNING, qc.PASSED):
            self.assertEqual(ask(queue(qc.HELD, proof)), qc.Decision(True, "covered", 2))

    def test_a_cover_that_only_reports_or_has_not_decided_is_none(self):
        self.released(queue(qc.HELD, qc.REPORTS), "no proof behind")
        self.released(queue(qc.HELD, qc.UNDECIDED), "undecided")
        self.released(queue(qc.HELD, qc.REPORTS, qc.UNDECIDED), "undecided")
        self.assertEqual(ask(queue(qc.HELD, qc.REPORTS, qc.UNDECIDED, qc.QUEUED)).cover, 4)

    def test_the_cover_ends_every_hold_when_it_leaves_ends_fails_or_is_rerun(self):
        held = (qc.HELD,) * 3
        self.assertTrue(all(ask(queue(*held, qc.RUNNING), pr).hold for pr in (1, 2, 3)))
        for name, entries in {
                "ejected": queue(*held),
                "ended": queue(*held, qc.ENDED),
                "another required check failed": queue(*held, qc.RUNNING, p4={"red": True}),
                "rerun": queue(*held, qc.RUNNING, p4={"attempt": 2})}.items():
            for pr in (1, 2, 3):
                self.assertFalse(ask(entries, pr).hold, (name, pr))

    def test_a_later_proof_does_not_keep_the_hold_after_a_failure(self):
        # #3 contains what failed in #2, so its proof shows nothing sooner
        self.released(queue(qc.HELD, qc.ENDED, qc.RUNNING), "#2 behind")

    def test_a_green_cover_that_leaves_the_queue_starts_the_held_proof(self):
        entries = queue(qc.HELD, qc.PASSED)
        self.assertTrue(ask(entries).hold, "pending until GitHub lands both")
        self.released(entries[:1], "no proof behind")
        self.assertEqual({f.name for f in dataclasses.fields(qc.Decision)}, {"hold", "reason", "cover"}, "there is no pass to give")

    def test_two_entries_never_wait_for_each_other(self):
        self.released(queue(qc.HELD, qc.HELD), "no proof behind")
        self.released(queue(qc.QUEUED, qc.HELD), "no proof behind", pr=2)

    def test_a_group_from_before_a_rebuild_and_a_broken_chain_release(self):
        self.released(queue(qc.HELD, qc.RUNNING), "not in the queue", pr=9)
        self.released(queue(qc.HELD, qc.RUNNING, p2={"base": sha(8)}), "chain broken")
        self.released(queue(qc.HELD, qc.RUNNING, qc.RUNNING, p3={"base": sha(8)}), "chain broken")
        self.released(queue(qc.HELD, qc.RUNNING, qc.RUNNING, p2={"base": sha(8)}), "chain broken", pr=2)

    def test_omitted_attempt_or_required_check_state_releases(self):
        target = [qc.Entry(1, sha(1), sha(0), qc.HELD, NOW - dt.timedelta(minutes=10)),
                  qc.Entry(2, sha(2), sha(1), qc.RUNNING, NOW - dt.timedelta(minutes=10), attempt=1, red=False)]
        self.assertEqual(ask(target), qc.release("malformed queue"))
        behind = [qc.Entry(1, sha(1), sha(0), qc.HELD, NOW - dt.timedelta(minutes=10), attempt=1, red=False),
                  qc.Entry(2, sha(2), sha(1), qc.RUNNING, NOW - dt.timedelta(minutes=10))]
        self.assertEqual(ask(behind), qc.release("malformed queue"))

    def test_future_admission_releases_for_the_target_and_entries_behind(self):
        for place in ("p1", "p2", "p3"):
            entries = queue(qc.HELD, qc.RUNNING, qc.QUEUED,
                            **{place: {"admitted": NOW + dt.timedelta(seconds=1)}})
            self.assertEqual(ask(entries), qc.release("malformed queue"), place)

    def test_the_limit_counts_from_the_admission(self):
        entries = queue(qc.HELD, qc.RUNNING)
        admitted = entries[0].admitted
        self.assertTrue(ask(entries, now=admitted + LIMIT - dt.timedelta(seconds=1)).hold)
        self.released(entries, "time limit", now=admitted + LIMIT)
        rebuilt = queue(qc.HELD, qc.RUNNING, p1={"head": sha(1), "base": sha(7), "admitted": admitted})
        self.released(rebuilt, "time limit", now=admitted + LIMIT)
        self.released(queue(qc.HELD, qc.RUNNING, p1={"admitted": None}), "admission unknown")

    def test_an_entry_with_a_failed_check_does_not_wait(self):
        self.released(queue(qc.HELD, qc.RUNNING, p1={"red": True}), "own check failed")

    def test_anything_unexpected_releases(self):
        malformed = {"pr": (None, 0, "2", True), "head": (None, "main", sha(2) + "\n"), "base": (None, "main"),
                     "proof": (None, "skipped", []), "red": (None, 0, "", [], 1, "false"), "attempt": (None, 0, "1", True),
                     "admitted": (0, "", "2026-01-05", NOW.replace(tzinfo=None), NOW.replace(tzinfo=NoOffset()),
                                  NOW.astimezone(dt.timezone(dt.timedelta(hours=1))), NOW.date())}
        self.assertEqual(set(malformed), {f.name for f in dataclasses.fields(qc.Entry)})
        for name, values in malformed.items():
            for value in values:
                for place in ("p1", "p2", "p3"):  # the entry, its cover, and one behind the cover
                    entries = queue(qc.HELD, qc.RUNNING, qc.QUEUED, **{place: {name: value}})
                    got = qc.decide(entries, sha(1), NOW, LIMIT)
                    self.assertEqual(got, qc.release("malformed queue"), (name, value, place))
        for twice in ({"pr": 1}, {"head": sha(1)}):
            self.released(queue(qc.HELD, qc.RUNNING, p2=twice), "malformed queue")
        self.assertTrue(ask(queue(qc.HELD, qc.RUNNING, p2={"admitted": None})).hold, "only its own admission counts")
        self.released(queue(qc.HELD, qc.RUNNING), "unreadable: TypeError", now=None)
        self.assertFalse(qc.decide(None, sha(1), NOW, LIMIT).hold)


if __name__ == "__main__":
    unittest.main()
