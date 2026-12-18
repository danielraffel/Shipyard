from __future__ import annotations

import contextlib
import copy
import importlib.util
import io
import json
import os
import pathlib
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import unittest
from datetime import datetime, timedelta, timezone
from typing import Any
from unittest import mock

OPT_OUT_RECORD = '{"reason": "lab host", "at": "2026-10-14T00:00:00Z", "by": "shipyard test"}'


SCRIPT = pathlib.Path(__file__).with_name("ghapp_queue_arm_guard.py")
SPEC = importlib.util.spec_from_file_location("ghapp_queue_arm_guard", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
guard = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(guard)
# The carry's git check never reaches the network in a test: a case that wants
# it names a local remote (ReviewBeforeArm.land).
guard.CARRY_MIRROR_REMOTE_DEFAULT = "off"


class ApiFieldAgreement(unittest.TestCase):
    def test_effective_api_help_controls_whether_the_arm_guard_classifies(self) -> None:
        endpoint = "repos/o/r/issues"
        for options, classifies in (
            (["--help", "--help=F"], True),
            (["--help=F", "--help"], False),
            (["-h=F", "--help=false"], False),
            (["--help=invalid", "--help=false"], False),
            (["--jq", "--help"], True),
        ):
            args = ["api", *options, endpoint]
            with self.subTest(options=options), mock.patch.object(guard, "rest_merge_request") as classify:
                guard.arm_request(args)
                if classifies:
                    classify.assert_called_once_with(args, endpoint)
                else:
                    classify.assert_not_called()

    def test_option_values_do_not_add_dispatch_fields(self) -> None:
        import getopt
        head = "a" * 40
        body = f"verdict: HOLD head:{head}"
        query = "mutation { addComment(input:{subjectId:$id,body:$body}){clientMutationId} }"
        args = ["api", "-f", "id=PR_fixture", "-f", f"head={head}",
                "-f", f"query={query}", "-f", f"body={body}",
                "--jq", "-fid=display", "--", "graphql"]
        options, endpoints = getopt.gnu_getopt(args[1:], "f:", ["jq="])
        dispatched = dict(value.split("=", 1) for flag, value in options
                          if flag == "-f" and not value.startswith("query="))
        self.assertEqual(endpoints, ["graphql"])
        for reader in (guard.graphql_variables, guard.PARSER._graphql_variables):
            with self.subTest(reader=reader.__module__):
                self.assertEqual(reader(args), dispatched)
        self.assertEqual(guard.PARSER.api_target(args), ("graphql", {}))
        spec = importlib.util.spec_from_file_location(
            "hold_hook", SCRIPT.with_name("ghapp_verdict_hold_hook.py"),
        )
        assert spec is not None and spec.loader is not None
        hook = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(hook)
        node = {"number": 7, "repository": {"nameWithOwner": "o/r"}}
        with mock.patch.object(hook.PARSER, "run_real_gh", return_value={"data": {"node": node}}) as read:
            self.assertEqual(hook.posted_hold(args), {"repo": "o/r", "pr": 7, "head": head})
        self.assertEqual(read.call_args.args[0][-1], f"id={dispatched['id']}")

        rest = ["api", "--jq", "-fbody=display", "--raw-field", f"body={body}",
                "--", "repos/o/r/issues/7/comments"]
        self.assertEqual(hook.posted_hold(rest), {"repo": "o/r", "pr": 7, "head": head})


def issue_nonce(directory: pathlib.Path, *purposes: str) -> dict[str, str]:
    """What Shipyard does for one of its own calls: a fresh nonce, a 0600
    record per purpose in a 0700 directory, and the two variables naming
    them. Returns those variables."""
    import secrets

    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    directory.chmod(0o700)
    nonce = secrets.token_hex(32)
    for purpose in purposes:
        path = directory / guard.PARSER.nonce_record_name(nonce, purpose)
        descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(descriptor, "w", encoding="utf-8") as record:
            record.write(purpose)
    return {"SHIPYARD_QUEUE_MUTATION_NONCE": nonce,
            "SHIPYARD_QUEUE_MUTATION_NONCE_DIR": str(directory)}

# A case that clears the environment drops HOME, and Path.home() then falls back
# to the account's real home: the guard appended every such case to the real
# ~/.local/state/shipyard/queue-arms.jsonl on whatever host ran the suite. Every case
# must give the guard a HOME; one that does not fails here instead of writing.
HOMELESS_READS: list[str] = []
_REAL_HOME = pathlib.Path.home


def _home_or_fail(cls: type[pathlib.Path]) -> pathlib.Path:
    home = os.environ.get("HOME")
    if not home:
        HOMELESS_READS.append(os.environ.get("PYTEST_CURRENT_TEST", "a case"))
        raise AssertionError("a test cleared HOME; the guard would write the real home")
    return cls(home)


def setUpModule() -> None:  # noqa: N802 - unittest's name
    patcher = mock.patch.object(pathlib.Path, "home", classmethod(_home_or_fail))
    patcher.start()
    unittest.addModuleCleanup(patcher.stop)


def tearDownModule() -> None:  # noqa: N802 - unittest's name
    if HOMELESS_READS:
        raise AssertionError(f"{len(HOMELESS_READS)} home reads with HOME cleared")


def scratch_home(case: unittest.TestCase) -> str:
    """A throwaway HOME for one case, removed after it."""
    home = tempfile.mkdtemp()
    case.addCleanup(shutil.rmtree, home, True)
    return home

FIXTURES = pathlib.Path(__file__).resolve().parent.parent / "tests" / "fixtures" / "github"


def recent(minutes_ago: int) -> str:
    """A verdict time this many minutes ago: a carry needs a verdict younger
    than the guard's MAX_CARRY_AGE."""
    at = datetime.now(timezone.utc) - timedelta(minutes=minutes_ago)
    return at.strftime("%Y-%m-%dT%H:%M:%SZ")


# Defined before any test class: running this file directly calls
# unittest.main() part-way down, before later module code runs.
NO_BASE_CHANGES = {"data": {"repository": {"pullRequest": {"baseRefName": "main", "timelineItems": {
    "filteredCount": 0, "pageInfo": {"hasNextPage": False}, "nodes": []}}}}}


def retargeted(at: str) -> dict[str, Any]:
    """A base-change timeline: retargeted from ``parent`` to ``main`` at ``at``."""
    return {"data": {"repository": {"pullRequest": {"baseRefName": "main", "timelineItems": {
        "filteredCount": 1, "pageInfo": {"hasNextPage": False}, "nodes": [
            {"__typename": "BaseRefChangedEvent", "createdAt": at,
             "previousRefName": "parent", "currentRefName": "main"}]}}}}}


def unlabelled(value: Any) -> Any:
    """``value`` with an empty label list on every pull request object that
    has none. The captured responses predate the guard's ``labels`` read, and
    the guard refuses a pull request whose labels it cannot read; a capture
    stands for a pull request that carries no label."""
    if isinstance(value, list):
        return [unlabelled(item) for item in value]
    if not isinstance(value, dict):
        return value
    value = {key: unlabelled(item) for key, item in value.items()}
    if "headRefOid" in value and "state" in value and "labels" not in value:
        value["labels"] = {"totalCount": 0, "nodes": []}
    return value


def review_fixture(name: str) -> Any:
    return unlabelled(
        json.loads((FIXTURES / "review_before_arm" / name).read_text(encoding="utf-8")))


def fixture(name: str) -> dict[str, Any]:
    return unlabelled(json.loads((FIXTURES / name).read_text(encoding="utf-8")))


def expectations() -> dict[str, Any]:
    return {
        name: value
        for name, value in fixture("expected_classifications.json").items()
        if not name.startswith("_")
    }


def with_fixture_activity(name: str, want: dict[str, Any]) -> dict[str, Any]:
    """Fixture ``name`` with the activity page its expectation names attached."""
    response = fixture(name)
    if isinstance(want.get("push_activity"), str):
        page = fixture(want["push_activity"])
        response[guard.PUSH_ACTIVITY_KEY] = {
            "headRef": page["head_ref"], "crossRepository": False, "rows": page["rows"],
        }
    return response


ACT_HEAD = "1" * 40
ACT_FIRST = "3" * 40
ACT_SECOND = "4" * 40
ACT_OTHER = "2" * 40


def activity_row(at: str, kind: str, after: str) -> dict[str, Any]:
    return {"activity_type": kind, "after": after, "before": "9" * 40,
            "ref": "refs/heads/feature", "timestamp": at}


def two_conflicts_then_normal_push() -> dict[str, Any]:
    """Two merge_conflict removals, then a normal push (only a PullRequestCommit)."""
    return {"data": {"repository": {"pullRequest": {
        "number": 7, "state": "OPEN", "headRefOid": ACT_HEAD, "headRefName": "feature",
        "isCrossRepository": False, "isInMergeQueue": False, "mergeQueueEntry": None,
        "autoMergeRequest": None, "repository": {"nameWithOwner": "owner/repo"},
        "timelineItems": {"pageInfo": {"hasPreviousPage": False}, "nodes": [
            {"__typename": "PullRequestCommit", "commit": {"oid": ACT_FIRST}},
            {"__typename": "RemovedFromMergeQueueEvent", "createdAt": "2026-10-04T01:00:00Z",
             "reason": "merge_conflict", "beforeCommit": None},
            {"__typename": "PullRequestCommit", "commit": {"oid": ACT_SECOND}},
            {"__typename": "RemovedFromMergeQueueEvent", "createdAt": "2026-10-04T02:00:00Z",
             "reason": "merge_conflict", "beforeCommit": None},
            {"__typename": "PullRequestCommit", "commit": {"oid": ACT_HEAD}},
        ]}}}}}


def matching_rows() -> list[dict[str, Any]]:
    return [
        activity_row("2026-10-04T03:00:00Z", "push", ACT_HEAD),
        activity_row("2026-10-04T01:30:00Z", "push", ACT_SECOND),
        activity_row("2026-10-04T00:30:00Z", "push", ACT_FIRST),
        activity_row("2026-10-04T00:10:00Z", "branch_creation", "5" * 40),
    ]


def with_rows(rows: list[dict[str, Any]]) -> dict[str, Any]:
    response = two_conflicts_then_normal_push()
    response[guard.PUSH_ACTIVITY_KEY] = {
        "headRef": "feature", "crossRepository": False, "rows": rows,
    }
    return response


def with_base(response: dict[str, Any], base: str = "main") -> dict[str, Any]:
    response = copy.deepcopy(response)
    response["data"]["repository"]["pullRequest"]["baseRefName"] = base
    return response


def as_node(response: dict[str, Any]) -> dict[str, Any]:
    return {"data": {"node": response["data"]["repository"]["pullRequest"]}}


class ClassifierAgreesWithSharedCorpus(unittest.TestCase):
    """The Python twin must agree with src/pr_queue_state.rs on real responses."""

    def test_every_fixture_matches_the_shared_expectations(self) -> None:
        checked = 0
        for name, want in expectations().items():
            with self.subTest(fixture=name):
                got = guard.classify_pr_queue_state(with_fixture_activity(name, want))
                self.assertEqual(got["class"], want["class"])
                self.assertEqual(got["pr"], want["pr"])
                self.assertEqual(got["requeues_without_new_head"], want["requeues_without_new_head"])
                ejection = got["last_ejection"]
                self.assertEqual(ejection and ejection["reason"], want["last_ejection_reason"])
                if "last_ejection_new_head_since" in want:
                    self.assertEqual(ejection["new_head_since"], want["last_ejection_new_head_since"])
                if "ejections_of_current_head" in want:
                    self.assertEqual(
                        got["ejections_of_current_head"], want["ejections_of_current_head"]
                    )
                if "merge_group_commit" in want:
                    self.assertEqual(ejection["merge_group_commit"], want["merge_group_commit"])
                for key in ("entry_state", "position", "enabled_at", "reason", "new_head_since_removal"):
                    if key in want:
                        self.assertEqual(got[key], want[key])
                allowed, _ = guard.decide(got)
                self.assertEqual("allow" if allowed else "refuse", want["guard"])
                checked += 1
        # Control: the whole corpus, real and labelled-synthetic, was visited.
        self.assertEqual(checked, 16)

    def test_real_9653_and_8722_without_activity_still_refuse(self) -> None:
        for name in ("pr_real_9653_merge_conflict_backdated_push.json", "pr_ejected_new_head.json"):
            with self.subTest(fixture=name):
                got = guard.classify_pr_queue_state(fixture(name))
                self.assertIs(got["new_head_since_removal"], False)
                self.assertEqual(got["last_ejection"]["new_head_basis"], "no_evidence")
                allowed, _ = guard.decide(got)
                self.assertFalse(allowed)

    def test_real_truncated_same_head_ejection_is_ejected_and_refused(self) -> None:
        response = fixture("pr_real_truncated_same_head_ejected.json")
        provenance = response["_provenance"]
        self.assertEqual(provenance["source_pr"], "Generous-Corp/pulp#8638")
        self.assertEqual(provenance["cut_event_created_at"], "2026-09-22T10:26:42Z")
        got = guard.classify_pr_queue_state(response)
        self.assertEqual(got["class"], "ejected")
        self.assertEqual(got["reason"], "failed_checks")
        self.assertIs(got["new_head_since_removal"], False)
        self.assertEqual(got["requeues_without_new_head"], 4)
        allowed, _ = guard.decide(got)
        self.assertFalse(allowed)

    def test_synthetic_fixtures_are_labelled(self) -> None:
        for name, want in expectations().items():
            with self.subTest(fixture=name):
                self.assertEqual(bool(want.get("synthetic")), "_synthetic" in fixture(name))
                self.assertEqual(bool(want.get("synthetic")), "synthetic" in name)
                self.assertEqual(bool(want.get("real_truncated")), "_provenance" in fixture(name))

    def test_merged_removal_is_not_an_ejection(self) -> None:
        response = fixture("pr_merged.json")
        response["data"]["repository"]["pullRequest"]["state"] = "OPEN"
        self.assertEqual(guard.classify_pr_queue_state(response)["class"], "never_armed")

    def test_ejected_without_and_with_new_head(self) -> None:
        response = fixture("pr_ejected_requeued.json")
        pr = response["data"]["repository"]["pullRequest"]
        pr["isInMergeQueue"] = False
        pr["mergeQueueEntry"] = None
        pr["timelineItems"]["nodes"].pop()
        got = guard.classify_pr_queue_state(response)
        self.assertEqual(got["class"], "ejected")
        self.assertFalse(got["new_head_since_removal"])
        # A force-push that names no commit is not evidence of a new head.
        pr["timelineItems"]["nodes"].append({"__typename": "HeadRefForcePushedEvent"})
        self.assertFalse(guard.classify_pr_queue_state(response)["new_head_since_removal"])
        # One that put the current head on the branch is, once the window is
        # known to be complete (this fixture carries no pageInfo).
        pr["headRefOid"] = PUSHED_HEAD
        pr["timelineItems"]["nodes"].append(
            {"__typename": "HeadRefForcePushedEvent", "afterCommit": {"oid": PUSHED_HEAD}}
        )
        self.assertFalse(guard.classify_pr_queue_state(response)["new_head_since_removal"])
        pr["timelineItems"]["pageInfo"] = {"hasPreviousPage": False}
        self.assertTrue(guard.classify_pr_queue_state(response)["new_head_since_removal"])

    def test_unreadable_is_unknown(self) -> None:
        for value in ({}, {"errors": [{"message": "x"}]}, {"data": {"node": {"state": "OPEN"}}}):
            with self.subTest(value=value):
                self.assertEqual(guard.classify_pr_queue_state(value)["class"], "unknown")


PUSHED_HEAD = "1" * 40
BACKDATED_FIXTURE = "pr_real_8912_backdated_fix_after_ejection.json"
# The head the queue removed from 8912: beforeCommit's second parent.
REMOVED_8912 = "f4b97cb8e4458072e2ff10429c2361ec3b446b5e"
# The back-dated fix pushed after the ejection.
FIX_8912 = "c246e05b54069e800a8d1e5f8f4c9d5e841818d7"


def _removal_index(nodes: list[dict[str, Any]]) -> int:
    return max(i for i, n in enumerate(nodes) if n["__typename"] == "RemovedFromMergeQueueEvent")


MERGE_CONFLICT_FIXTURE = "pr_real_9653_merge_conflict_backdated_push.json"
# 9653's head after the ejection: committed before it, pushed after it.
PUSHED_9653 = "99403d83614a0e535a3d2a5bac391e5ab326b639"


class MergeConflictHeadNeedsAuthoritativePush(unittest.TestCase):
    """Twin of the Rust merge_conflict push-time tests."""

    def setUp(self) -> None:
        self.response = fixture(MERGE_CONFLICT_FIXTURE)
        self.nodes = self.response["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"]

    def set_head_suites(self, suites: Any) -> None:
        for node in self.nodes:
            if node.get("commit", {}).get("oid") == PUSHED_9653:
                node["commit"]["checkSuites"] = suites

    def test_a_head_with_a_late_suite_is_not_new_without_push_event(self) -> None:
        self.assertEqual(self.response["_provenance"]["source_pr"], "Generous-Corp/pulp#9653")
        # Control: the removal names no head and GitHub sorts the pushed
        # commit BEFORE it, so neither the SHA nor the timeline can answer.
        pushed = next(i for i, n in enumerate(self.nodes) if n.get("commit", {}).get("oid") == PUSHED_9653)
        self.assertLess(pushed, _removal_index(self.nodes))
        self.assertIsNone(self.nodes[_removal_index(self.nodes)].get("beforeCommit"))
        got = guard.classify_pr_queue_state(self.response)
        self.assertIs(got["new_head_since_removal"], False)
        self.assertEqual(got["last_ejection"]["new_head_basis"], "no_evidence")
        allowed, message = guard.decide(got)
        self.assertFalse(allowed, message)

    def test_a_head_whose_first_suite_predates_the_ejection_is_not_new(self) -> None:
        self.set_head_suites({"nodes": [{"createdAt": "2026-10-05T23:58:00Z"}]})
        got = guard.classify_pr_queue_state(self.response)
        self.assertIs(got["new_head_since_removal"], False)
        self.assertEqual(got["last_ejection"]["new_head_basis"], "no_evidence")
        self.assertFalse(guard.decide(got)[0])

    def test_a_head_with_no_check_suite_keeps_the_timeline_rule(self) -> None:
        for suites in ({"nodes": []}, None):
            with self.subTest(suites=suites):
                self.setUp()
                self.set_head_suites(suites)
                got = guard.classify_pr_queue_state(self.response)
                self.assertIs(got["new_head_since_removal"], False)
                self.assertFalse(guard.decide(got)[0])


class UnattributedRemovalNeedsCompleteWindow(unittest.TestCase):
    """Twin of the Rust truncated-window ejection-cap tests."""

    HEAD = "1" * 40
    OTHER = "2" * 40

    def response(self, page_info: Any) -> dict[str, Any]:
        return {"data": {"repository": {"pullRequest": {
            "number": 1, "state": "OPEN", "headRefOid": self.HEAD,
            "isInMergeQueue": False, "mergeQueueEntry": None, "autoMergeRequest": None,
            "timelineItems": {"pageInfo": page_info, "nodes": [
                {"__typename": "RemovedFromMergeQueueEvent", "createdAt": "2026-10-04T01:00:00Z",
                 "reason": "merge_conflict", "beforeCommit": None},
                {"__typename": "HeadRefForcePushedEvent", "createdAt": "2026-10-04T02:00:00Z",
                 "afterCommit": {"oid": self.OTHER}},
                {"__typename": "HeadRefForcePushedEvent", "createdAt": "2026-10-04T03:00:00Z",
                 "afterCommit": {"oid": self.HEAD}},
            ]},
        }}}}

    def test_a_later_push_clears_the_removal_only_in_a_complete_window(self) -> None:
        got = guard.classify_pr_queue_state(self.response({"hasPreviousPage": False}))
        self.assertEqual(got["ejections_of_current_head"], 0)
        for page_info in ({"hasPreviousPage": True}, {}, None):
            with self.subTest(page_info=page_info):
                got = guard.classify_pr_queue_state(self.response(page_info))
                self.assertEqual(got["ejections_of_current_head"], 1)


class PushAfterRemovalNeedsCompleteWindow(unittest.TestCase):
    """Twin of the Rust ``a_later_push_is_a_new_head_only_in_a_complete_window``."""

    HEAD = "1" * 40
    OTHER = "2" * 40

    def response(self, page_info: Any, earlier_push: bool = False) -> dict[str, Any]:
        def push(at: str, oid: str) -> dict[str, Any]:
            return {"__typename": "HeadRefForcePushedEvent", "createdAt": at,
                    "afterCommit": {"oid": oid}}

        nodes: list[Any] = [push("2026-10-04T00:30:00Z", self.HEAD)] if earlier_push else []
        nodes += [
            {"__typename": "RemovedFromMergeQueueEvent", "createdAt": "2026-10-04T01:00:00Z",
             "reason": "merge_conflict", "beforeCommit": None},
            push("2026-10-04T02:00:00Z", self.OTHER),
            push("2026-10-04T03:00:00Z", self.HEAD),
        ]
        return {"data": {"repository": {"pullRequest": {
            "number": 1, "state": "OPEN", "headRefOid": self.HEAD,
            "isInMergeQueue": False, "mergeQueueEntry": None, "autoMergeRequest": None,
            "timelineItems": {"pageInfo": page_info, "nodes": nodes},
        }}}}

    def test_a_later_push_is_a_new_head_only_in_a_complete_window(self) -> None:
        got = guard.classify_pr_queue_state(self.response({"hasPreviousPage": False}))
        self.assertIs(got["new_head_since_removal"], True)
        self.assertEqual(got["last_ejection"]["new_head_basis"], "push_after_removal")
        for page_info in ({"hasPreviousPage": True}, {}, None):
            with self.subTest(page_info=page_info):
                got = guard.classify_pr_queue_state(self.response(page_info))
                self.assertIs(got["new_head_since_removal"], False)
                self.assertEqual(got["last_ejection"]["new_head_basis"], "no_evidence")
                self.assertFalse(guard.decide(got)[0])

    def test_a_push_back_to_an_earlier_head_is_not_new(self) -> None:
        got = guard.classify_pr_queue_state(
            self.response({"hasPreviousPage": False}, earlier_push=True)
        )
        self.assertIs(got["new_head_since_removal"], False)
        self.assertFalse(guard.decide(got)[0])

    def test_a_force_push_back_to_a_normally_pushed_head_is_not_new(self) -> None:
        # H arrives by a normal push (PullRequestCommit), is removed for
        # merge_conflict, then is force-pushed away and back: still H, so the
        # removal stays charged and the re-arm is refused.
        response = self.response({"hasPreviousPage": False})
        nodes = response["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"]
        nodes.insert(0, {"__typename": "PullRequestCommit", "commit": {"oid": self.HEAD}})
        got = guard.classify_pr_queue_state(response)
        self.assertIs(got["new_head_since_removal"], False)
        self.assertEqual(got["last_ejection"]["new_head_basis"], "no_evidence")
        self.assertEqual(got["ejections_of_current_head"], 1)
        self.assertFalse(guard.decide(got)[0])


class NewHeadIsDecidedBySha(unittest.TestCase):
    """Twin of the Rust ``pr_queue_state`` new-head tests."""

    def setUp(self) -> None:
        self.response = fixture(BACKDATED_FIXTURE)
        self.pr = self.response["data"]["repository"]["pullRequest"]
        self.nodes = self.pr["timelineItems"]["nodes"]

    def classify(self) -> dict[str, Any]:
        return guard.classify_pr_queue_state(self.response)

    def test_backdated_fix_pushed_after_the_ejection_is_a_new_head(self) -> None:
        self.assertEqual(self.response["_provenance"]["source_pr"], "Generous-Corp/pulp#8912")
        # Control: GitHub sorts the back-dated fix BEFORE the removal, so
        # timeline position alone would say "no new head".
        fix = next(i for i, n in enumerate(self.nodes) if n.get("commit", {}).get("oid") == FIX_8912)
        self.assertLess(fix, _removal_index(self.nodes))
        got = self.classify()
        self.assertEqual(got["class"], "ejected")
        self.assertIs(got["new_head_since_removal"], True)
        self.assertEqual(got["last_ejection"]["removed_head"], REMOVED_8912)
        self.assertEqual(got["last_ejection"]["new_head_basis"], "removed_head_sha")
        allowed, message = guard.decide(got)
        self.assertTrue(allowed, message)
        self.assertIn("new head since", message)

    def test_the_head_the_queue_removed_is_still_the_same_head(self) -> None:
        self.pr["headRefOid"] = REMOVED_8912
        got = self.classify()
        self.assertIs(got["new_head_since_removal"], False)
        self.assertFalse(guard.decide(got)[0])
        # Equal SHAs are the same head whatever the timeline says.
        self.nodes.append(
            {"__typename": "HeadRefForcePushedEvent", "afterCommit": {"oid": REMOVED_8912}}
        )
        self.assertIs(self.classify()["new_head_since_removal"], False)

    def test_force_push_to_an_older_sha_is_a_new_head(self) -> None:
        older = "0a" * 20
        self.pr["headRefOid"] = older
        self.nodes.append({"__typename": "HeadRefForcePushedEvent", "afterCommit": {"oid": older}})
        got = self.classify()
        self.assertEqual(got["last_ejection"]["removed_head"], REMOVED_8912)
        self.assertIs(got["new_head_since_removal"], True)

    def test_missing_before_commit_falls_back_to_pushes_and_fails_closed(self) -> None:
        del self.nodes[_removal_index(self.nodes)]["beforeCommit"]
        got = self.classify()
        self.assertIsNone(got["last_ejection"]["removed_head"])
        self.assertEqual(got["last_ejection"]["new_head_basis"], "no_evidence")
        self.assertIs(got["new_head_since_removal"], False)
        self.assertFalse(guard.decide(got)[0])
        # A later push of some other commit is still not the current head.
        self.nodes.append({"__typename": "PullRequestCommit", "commit": {"oid": PUSHED_HEAD}})
        self.assertIs(self.classify()["new_head_since_removal"], False)
        # A later commit timeline item is not authoritative push evidence,
        # even after the current head changes to that commit.
        self.pr["headRefOid"] = PUSHED_HEAD
        got = self.classify()
        self.assertEqual(got["last_ejection"]["new_head_basis"], "no_evidence")
        self.assertIs(got["new_head_since_removal"], False)
        # A later server-timestamped force-push of the current head is.
        self.nodes.append(
            {
                "__typename": "HeadRefForcePushedEvent",
                "createdAt": "2026-09-27T06:00:00Z",
                "afterCommit": {"oid": PUSHED_HEAD},
            }
        )
        got = self.classify()
        self.assertEqual(got["last_ejection"]["new_head_basis"], "push_after_removal")
        self.assertIs(got["new_head_since_removal"], True)

    def test_a_merge_group_parent_this_pr_never_had_is_not_trusted(self) -> None:
        index = _removal_index(self.nodes)
        self.nodes[index]["beforeCommit"]["parents"]["nodes"][1]["oid"] = PUSHED_HEAD
        got = self.classify()
        self.assertIsNone(got["last_ejection"]["removed_head"])
        self.assertIs(got["new_head_since_removal"], False)

    def test_requeue_count_compares_removed_heads_not_timeline_position(self) -> None:
        a, b = REMOVED_8912, FIX_8912

        def removal(head: str) -> dict[str, Any]:
            return {
                "__typename": "RemovedFromMergeQueueEvent",
                "reason": "failed_checks",
                "createdAt": "2026-09-27T05:52:04Z",
                "beforeCommit": {
                    "oid": "ffff",
                    "parents": {"nodes": [{"oid": "base"}, {"oid": head}]},
                },
            }

        def build(second: str) -> dict[str, Any]:
            return {"data": {"repository": {"pullRequest": {
                "number": 1, "state": "OPEN", "headRefOid": b,
                "isInMergeQueue": False, "mergeQueueEntry": None, "autoMergeRequest": None,
                "timelineItems": {"pageInfo": {"hasPreviousPage": False}, "nodes": [
                    {"__typename": "PullRequestCommit", "commit": {"oid": a}},
                    {"__typename": "AddedToMergeQueueEvent", "createdAt": "t0"},
                    {"__typename": "PullRequestCommit", "commit": {"oid": b}},
                    removal(a),
                    {"__typename": "AddedToMergeQueueEvent", "createdAt": "t1"},
                    removal(second),
                ]},
            }}}}

        self.assertEqual(guard.classify_pr_queue_state(build(b))["requeues_without_new_head"], 0)
        # Control: the second removal naming A again is a same-head re-enqueue.
        self.assertEqual(guard.classify_pr_queue_state(build(a))["requeues_without_new_head"], 1)

    def test_query_selects_the_removed_head_and_force_push_target(self) -> None:
        self.assertIn("beforeCommit{oid parents(first:3){nodes{oid}}}", guard.PR_BY_NUMBER_QUERY)
        self.assertIn("HeadRefForcePushedEvent{createdAt afterCommit{oid}}", guard.PR_BY_NUMBER_QUERY)


def stub_review(case: unittest.TestCase) -> None:
    """Allow every review: these cases decide queue state; ReviewBeforeArm decides review."""
    patcher = mock.patch.object(
        guard, "review_gate", return_value=(True, "reviewed (stubbed for queue-state cases)", None)
    )
    patcher.start()
    case.addCleanup(patcher.stop)


def stub_tier(case: unittest.TestCase) -> None:
    """No tiered check: these cases decide queue state; TieredRequiredChecks decides tiers."""
    patcher = mock.patch.object(guard, "deferred_tier_refusal", return_value=False)
    patcher.start()
    case.addCleanup(patcher.stop)


class QueueArmGuardTests(unittest.TestCase):
    def setUp(self) -> None:
        # Run from a directory with no `.shipyard/config.toml` above it, so these
        # cases never pick up a batch attributor from the checkout they run in
        # and their exact gh-call lists stay meaningful.
        directory = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, directory, True)
        previous = pathlib.Path.cwd()
        os.chdir(directory)
        self.addCleanup(os.chdir, previous)
        stub_review(self)
        stub_tier(self)

    def run_guard(
        self, args: list[str], responses: list[Any] | None = None, **env: str
    ) -> tuple[int, str, list[list[str]]]:
        calls: list[list[str]] = []
        queue = list(responses or [])

        def fake_gh(arguments: list[str]) -> Any:
            calls.append(arguments)
            if not queue:
                raise AssertionError(f"unexpected gh call {arguments}")
            value = queue.pop(0)
            if isinstance(value, Exception):
                raise value
            return value

        stderr = io.StringIO()
        base_env = {"GH_REPO": "Generous-Corp/pulp", "HOME": scratch_home(self)}
        base_env.update(env)
        with (
            mock.patch.dict(os.environ, base_env, clear=True),
            mock.patch.object(guard, "run_real_gh", side_effect=fake_gh),
            contextlib.redirect_stderr(stderr),
        ):
            code = guard.main(args)
        return code, stderr.getvalue(), calls

    def test_harmless_commands_make_no_live_reads(self) -> None:
        for args in (
            ["pr", "view", "7"],
            ["pr", "merge", "7", "--disable-auto"],
            ["api", "graphql", "-f", "query=query { viewer { login } }"],
            ["api", "repos/o/r/pulls/7"],
            ["pr", "merge", "--help"],
        ):
            with self.subTest(args=args):
                code, _, calls = self.run_guard(args)
                self.assertEqual(code, 0)
                self.assertEqual(calls, [])

    def test_queued_pr_is_refused_with_position_and_rest_note(self) -> None:
        code, message, calls = self.run_guard(
            ["pr", "merge", "8669", "--auto", "--merge"], [fixture("pr_queued.json")]
        )
        self.assertEqual(code, 1)
        self.assertIn("already in the merge queue at position 1", message)
        self.assertIn("REST auto_merge=null is expected", message)
        self.assertIn("`shipyard landing --pr <n>`", message)
        self.assertIn("number=8669", calls[0])

    def test_re_enqueued_queued_pr_is_refused(self) -> None:
        code, message, _ = self.run_guard(
            ["pr", "merge", "8702", "--auto"], [fixture("pr_ejected_requeued.json")]
        )
        self.assertEqual(code, 1)
        self.assertIn("position 3", message)

    def test_armed_pr_is_refused(self) -> None:
        code, message, _ = self.run_guard(
            ["pr", "merge", "8678", "--auto"], [fixture("pr_armed_not_queued.json")]
        )
        self.assertEqual(code, 1)
        self.assertIn("already armed since 2026-09-21T23:10:04Z", message)
        self.assertIn("queue will pick it up", message)

    def test_same_head_ejection_is_refused_with_the_correct_path(self) -> None:
        code, message, _ = self.run_guard(
            ["pr", "merge", "8638", "--auto"], [fixture("pr_real_truncated_same_head_ejected.json")]
        )
        self.assertEqual(code, 1)
        self.assertIn("ejected for failed_checks at 2026-09-22T10:26:42Z", message)
        self.assertIn("Push a fix first, then `shipyard ship --pr 8638`", message)
        self.assertIn("see docs/ghapp-guards.md", message)

    def test_manual_same_head_removal_is_refused_with_reason_wording(self) -> None:
        response = fixture("pr_ejected_new_head.json")
        pr = response["data"]["repository"]["pullRequest"]
        nodes = pr["timelineItems"]["nodes"]
        while nodes[-1]["__typename"] == "PullRequestCommit":
            nodes.pop()
        code, message, _ = self.run_guard(["pr", "merge", "8722", "--auto"], [response])
        self.assertEqual(code, 1)
        self.assertIn(
            "removed from the queue (manual) at 2026-09-22T21:30:26Z", message
        )
        self.assertIn("confirm with whoever dequeued it", message)
        self.assertNotIn("ALLGREEN", message)

    def test_invalid_merge_commit_same_head_is_allowed(self) -> None:
        response = fixture("pr_real_truncated_same_head_ejected.json")
        pr = response["data"]["repository"]["pullRequest"]
        for node in pr["timelineItems"]["nodes"]:
            if node["__typename"] == "RemovedFromMergeQueueEvent":
                node["reason"] = "invalid_merge_commit"
        code, _, _ = self.run_guard(["pr", "merge", "8638", "--auto"], [response])
        self.assertEqual(code, 0)

    def test_refusal_text_never_names_bypass_or_override_variables(self) -> None:
        refusals = [
            (["pr", "merge", "8669", "--auto"], [fixture("pr_queued.json")]),
            (["pr", "merge", "8678", "--auto"], [fixture("pr_armed_not_queued.json")]),
            (["pr", "merge", "8638", "--auto"], [fixture("pr_real_truncated_same_head_ejected.json")]),
            (["pr", "merge", "8721", "--auto"], [fixture("pr_merged.json")]),
            (["pr", "merge", "1", "--auto"], [fixture("pr_synthetic_truncated_window.json")]),
            (["pr", "merge", "1", "--auto"], [guard.GuardError("HTTP 502")]),
            (["api", "graphql", "--input", "-"], []),
        ]
        for args, responses in refusals:
            with self.subTest(args=args):
                code, message, _ = self.run_guard(args, responses)
                self.assertEqual(code, 1)
                self.assertIn("docs/ghapp-guards.md", message)
                for name in ("GHAPP_ALLOW_QUEUE_REARM", "SHIPYARD_INTERNAL_QUEUE_MUTATION"):
                    self.assertNotIn(name, message)

    def test_truncated_window_is_refused_as_unknown(self) -> None:
        code, message, _ = self.run_guard(
            ["pr", "merge", "900001", "--auto"], [fixture("pr_synthetic_truncated_window.json")]
        )
        self.assertEqual(code, 1)
        self.assertIn("truncated", message)

    def test_ejection_with_new_head_is_allowed(self) -> None:
        response = fixture("pr_ejected_requeued.json")
        pr = response["data"]["repository"]["pullRequest"]
        pr["isInMergeQueue"] = False
        pr["mergeQueueEntry"] = None
        pr["headRefOid"] = "f" * 40
        pr["timelineItems"]["pageInfo"] = {"hasPreviousPage": False}
        pr["timelineItems"]["nodes"][-1] = {
            "__typename": "HeadRefForcePushedEvent",
            "createdAt": "2026-09-22T21:00:00Z",
            "afterCommit": {"oid": "f" * 40},
        }
        code, _, _ = self.run_guard(["pr", "merge", "8702", "--auto"], [response])
        self.assertEqual(code, 0)

    def test_never_armed_is_allowed(self) -> None:
        code, _, _ = self.run_guard(
            ["pr", "merge", "8672", "--auto", "--merge"], [fixture("pr_never_armed.json")]
        )
        self.assertEqual(code, 0)

    def test_merged_and_unknown_are_refused(self) -> None:
        code, message, _ = self.run_guard(
            ["pr", "merge", "8721", "--auto"], [fixture("pr_merged.json")]
        )
        self.assertEqual(code, 1)
        self.assertIn("is merged", message)
        code, message, _ = self.run_guard(
            ["pr", "merge", "1", "--auto"], [guard.GuardError("HTTP 502")]
        )
        self.assertEqual(code, 1)
        self.assertIn("HTTP 502", message)
        code, message, _ = self.run_guard(["pr", "merge", "1", "--auto"], [{"data": None}])
        self.assertEqual(code, 1)
        self.assertIn("could not be determined", message)

    def test_internal_marker_bypasses_without_reading(self) -> None:
        nonce = issue_nonce(pathlib.Path(scratch_home(self)) / "nonces", "internal-arm")
        code, _, calls = self.run_guard(
            ["pr", "merge", "8669", "--auto"], SHIPYARD_INTERNAL_QUEUE_MUTATION="1", **nonce
        )
        self.assertEqual(code, 0)
        self.assertEqual(calls, [])

    def test_override_allows_with_warning(self) -> None:
        code, message, _ = self.run_guard(
            ["pr", "merge", "8669", "--auto"],
            [fixture("pr_queued.json")],
            GHAPP_ALLOW_QUEUE_REARM="1",
        )
        self.assertEqual(code, 0)
        self.assertIn("WARNING", message)

    def test_plain_merge_on_queue_branch_is_classified(self) -> None:
        code, message, calls = self.run_guard(
            ["pr", "merge", "8669", "--merge"],
            [with_base(fixture("pr_queued.json")), {"data": {"repository": {"mergeQueue": {"id": "MQ"}}}}],
        )
        self.assertEqual(code, 1)
        self.assertIn("already in the merge queue", message)
        self.assertIn("base=main", calls[1])

    def test_plain_merge_without_a_queue_is_not_an_enqueue(self) -> None:
        code, _, _ = self.run_guard(
            ["pr", "merge", "8678", "--merge"],
            [with_base(fixture("pr_armed_not_queued.json")), {"data": {"repository": {"mergeQueue": None}}}],
        )
        self.assertEqual(code, 0)

    def test_url_selector_names_repo_and_number(self) -> None:
        code, _, calls = self.run_guard(
            ["pr", "merge", "https://github.com/Generous-Corp/pulp/pull/8669", "--auto"],
            [fixture("pr_queued.json")],
        )
        self.assertEqual(code, 1)
        self.assertIn("owner=Generous-Corp", calls[0])
        self.assertIn("number=8669", calls[0])

    def test_branch_selector_is_resolved_through_pr_view(self) -> None:
        code, _, calls = self.run_guard(
            ["pr", "merge", "feature/x", "--auto"],
            [{"number": 8672}, fixture("pr_never_armed.json")],
        )
        self.assertEqual(code, 0)
        self.assertEqual(calls[0][:3], ["pr", "view", "feature/x"])

    def test_graphql_enable_auto_merge_recipe_is_classified(self) -> None:
        mutation = (
            "query=mutation($id:ID!){enablePullRequestAutoMerge(input:{pullRequestId:$id,"
            "mergeMethod:MERGE}){pullRequest{number}}}"
        )
        code, message, calls = self.run_guard(
            ["api", "graphql", "-F", "id=PR_kwQueued", "-f", mutation],
            [as_node(fixture("pr_queued.json"))],
        )
        self.assertEqual(code, 1)
        self.assertIn("already in the merge queue", message)
        self.assertIn("id=PR_kwQueued", calls[0])

    def test_graphql_enqueue_with_inline_id_is_classified(self) -> None:
        mutation = 'query=mutation{enqueuePullRequest(input:{pullRequestId:"PR_inline"}){mergeQueueEntry{id}}}'
        code, _, calls = self.run_guard(
            ["api", "graphql", "-f", mutation], [as_node(fixture("pr_never_armed.json"))]
        )
        self.assertEqual(code, 0)
        self.assertIn("id=PR_inline", calls[0])

    def test_graphql_query_file_and_input_file_are_inspected(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            query = pathlib.Path(directory) / "q.graphql"
            query.write_text(
                "mutation($pr:ID!){enqueuePullRequest(input:{pullRequestId:$pr}){mergeQueueEntry{id}}}",
                encoding="utf-8",
            )
            code, _, _ = self.run_guard(
                ["api", "graphql", "-F", f"query=@{query}", "-f", "pr=PR_x"],
                [as_node(fixture("pr_armed_not_queued.json"))],
            )
            self.assertEqual(code, 1)
            body = pathlib.Path(directory) / "body.json"
            body.write_text(
                json.dumps(
                    {
                        "query": "mutation($pr:ID!){enablePullRequestAutoMerge(input:{pullRequestId:$pr}){clientMutationId}}",
                        "variables": {"pr": "PR_y"},
                    }
                ),
                encoding="utf-8",
            )
            code, _, calls = self.run_guard(
                ["api", "graphql", "--input", str(body)], [as_node(fixture("pr_queued.json"))]
            )
            self.assertEqual(code, 1)
            self.assertIn("id=PR_y", calls[0])

    def test_graphql_stdin_bodies_are_refused_as_ambiguous(self) -> None:
        for args in (
            ["api", "graphql", "--input", "-"],
            ["api", "graphql", "--input=-"],
            ["api", "graphql", "-Fquery=@-"],
        ):
            with self.subTest(args=args):
                code, message, calls = self.run_guard(args)
                self.assertEqual(code, 1)
                self.assertIn("ambiguous", message)
                self.assertIn("stdin", message)
                self.assertEqual(calls, [])

    def test_unresolvable_mutation_variable_is_refused(self) -> None:
        mutation = "query=mutation($id:ID!){enqueuePullRequest(input:{pullRequestId:$id}){mergeQueueEntry{id}}}"
        code, message, _ = self.run_guard(["api", "graphql", "-f", mutation])
        self.assertEqual(code, 1)
        self.assertIn("$id", message)


TIERED_CONFIG = ('[queue]\ntiered_required_checks = ["macos"]\n'
                 'tier_record_app = "pulp-tier-records"\n')


# refs/pull/8672/merge at the current head: parents BASE_TIP then HEAD, as GitHub
# orders a merge ref.
TESTED_MERGE = "c" * 40
BASE_TIP = "b" * 40


def tier_record(tier: str, run_id: int = 700, run_attempt: int = 1,
                summary: dict[str, Any] | None = None, **change: Any) -> dict[str, Any]:
    """A ``shipyard-test-tier/macos`` check run, as the base's record App creates it.
    ``summary`` replaces summary fields; a ``None`` value drops one."""
    fields = {
        "schema": "shipyard-test-tier/v1", "check": "macos", "tier": tier,
        "run_id": run_id, "run_attempt": run_attempt, "selector": "pr-fast+pr-guard",
        "trigger": "pull_request", "actor": "author", "full_lane_workflow": "build.yml",
        "tested_ref": "refs/pull/8672/merge", "tested_sha": TESTED_MERGE,
        "merged_base": BASE_TIP,
        "full_suite_runs_in": "merge_group"}
    for key, value in (summary or {}).items():
        if value is None:
            fields.pop(key, None)
        else:
            fields[key] = value
    record = {
        "id": 50 + run_id, "name": "shipyard-test-tier/macos", "status": "completed",
        "conclusion": "neutral", "app": {"slug": "pulp-tier-records"},
        "output": {"title": tier, "summary": json.dumps(fields)},
    }
    record.update(change)
    return record


def job_log(checks: str) -> str:
    """The "Set up job" lines a runner prints, with the job's ``Checks`` scope."""
    stamp = "2026-10-24T10:00:00.1000000Z"
    return "".join(f"{stamp} {line}\n" for line in (
        "Current runner version: '2.329.0'", "##[group]GITHUB_TOKEN Permissions",
        "Actions: read", f"Checks: {checks}", "Contents: read", "Metadata: read",
        "##[endgroup]", "Secret source: Actions", "##[notice]Checks: write"))


class TieredRequiredChecks(unittest.TestCase):
    """A check the base lists in ``[queue] tiered_required_checks`` must prove,
    through a tier record the workflow's own token wrote, that its latest run on
    the head ran its full lane. Annotations are never read: code under test can
    print them. The same cases as src/deferred_tier/tests.rs."""

    HEAD = "788ba84d032575e04b0c13e1b2fc4a1b105c6148"
    REPO = "Generous-Corp/pulp"

    def setUp(self) -> None:
        directory = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, directory, True)
        previous = pathlib.Path.cwd()
        os.chdir(directory)
        self.addCleanup(os.chdir, previous)
        stub_review(self)

    def listing(self) -> str:
        return f"repos/{self.REPO}/commits/{self.HEAD}/check-runs?per_page=100"

    def answers(self, extra: list[dict[str, Any]], status: str = "completed",
                macos: bool = True) -> dict[str, Any]:
        runs = [
            # An older failed run of the same check, superseded by run 9.
            {"id": 5, "name": "macos", "status": "completed", "conclusion": "failure",
             "app": {"slug": "github-actions"}},
            {"id": 9, "name": "macos", "status": status, "conclusion": "success",
             "app": {"slug": "github-actions"}, "output": {"annotations_count": 3}},
        ] if macos else []
        runs += extra
        return {
            self.listing(): [{"total_count": len(runs), "check_runs": runs}],
            f"repos/{self.REPO}/actions/jobs/9": {"id": 9, "run_id": 700, "run_attempt": 1},
            self.log_path(): job_log("read"),
            f"repos/{self.REPO}/commits/{TESTED_MERGE}": {
                "sha": TESTED_MERGE, "parents": [{"sha": BASE_TIP}, {"sha": self.HEAD}]},
            f"repos/{self.REPO}/compare/{BASE_TIP}...main": {"status": "identical"},
        }

    def log_path(self) -> str:
        return f"repos/{self.REPO}/actions/jobs/9/logs"

    def run_guard(self, answers: dict[str, Any], config: str | None = TIERED_CONFIG,
                  **env: str) -> tuple[int, str, list[str]]:
        calls: list[str] = []
        response = copy.deepcopy(fixture("pr_never_armed.json"))
        response["data"]["repository"]["pullRequest"]["baseRefName"] = "main"

        def fake_gh(arguments: list[str]) -> Any:
            if arguments[:2] == ["api", "graphql"]:
                return response
            path = arguments[-1]
            calls.append(path)
            if "/annotations" in path:
                raise AssertionError(f"annotations must never be read: {arguments}")
            if path not in answers:
                raise AssertionError(f"unexpected gh call {arguments}")
            value = answers[path]
            if isinstance(value, Exception):
                raise value
            return value

        stderr = io.StringIO()
        configs: list[tuple[str, str]] = []

        def fake_config(repo: str, base: str) -> str | None:
            configs.append((repo, base))
            if isinstance(config, Exception):
                raise config
            return config

        with (
            mock.patch.dict(os.environ, {"GH_REPO": self.REPO, "HOME": scratch_home(self), **env},
                            clear=True),
            mock.patch.object(guard, "run_real_gh", side_effect=fake_gh),
            mock.patch.object(guard, "run_real_gh_text", side_effect=fake_gh),
            mock.patch.object(guard, "base_config_text", side_effect=fake_config),
            contextlib.redirect_stderr(stderr),
        ):
            code = guard.main(["pr", "merge", "8672", "--auto", "--merge"])
        self.assertEqual(configs, [(self.REPO, "main")])
        return code, stderr.getvalue(), calls

    def fix(self, message: str) -> dict[str, Any]:
        return json.loads(next(line for line in message.splitlines()
                               if line.startswith("queue-arm-guard: fix: "))
                          .removeprefix("queue-arm-guard: fix: "))

    def test_a_deferred_record_is_refused_with_the_fix(self) -> None:
        code, message, _ = self.run_guard(self.answers([tier_record("deferred")]))
        self.assertEqual(code, 1, message)
        self.assertIn("required check `macos` on 788ba84d0325 ran only the deferred tier "
                      "(selector pr-fast+pr-guard; full suite runs in merge_group)", message)
        fix = self.fix(message)
        self.assertEqual(fix["command"], "dispatch `build.yml` with `pr_number=8672` as the "
                         "fleet App and wait for the full lane")
        self.assertEqual(fix["cause"], "tier_deferred")

    def test_the_fix_dispatches_the_full_lane_and_never_names_a_label(self) -> None:
        # Pulp's build.yml no longer runs on `labeled`; the full lane is a
        # fleet-App dispatch of the workflow on the head. A record naming no
        # workflow still says to dispatch, and a stray `label` is never used.
        record = tier_record("deferred")
        summary = json.loads(record["output"]["summary"])
        del summary["full_lane_workflow"]
        summary["label"] = "macos-ci"
        record["output"]["summary"] = json.dumps(summary)
        code, message, _ = self.run_guard(self.answers([record]))
        self.assertEqual(code, 1, message)
        self.assertEqual(self.fix(message)["command"],
                         "dispatch the workflow of `macos` with `pr_number=8672` as the fleet "
                         "App and wait for the full lane")
        self.assertNotIn("macos-ci", message)

    def test_a_full_record_that_tested_the_bare_branch_is_refused(self) -> None:
        for summary in ({"tested_ref": "refs/heads/feature", "tested_sha": self.HEAD},
                        {"tested_ref": "refs/pull/8672/merge", "tested_sha": self.HEAD}):
            with self.subTest(summary=summary):
                code, message, _ = self.run_guard(
                    self.answers([tier_record("full", summary=summary)]))
                self.assertEqual(code, 1, message)
                self.assertIn("tested the bare branch at 788ba84d0325", message)
                self.assertEqual(self.fix(message)["cause"], "tier_untested_merge")
                self.assertIn("with `pr_number=8672`", self.fix(message)["command"])

    def test_a_full_record_that_tested_a_stale_merge_is_refused(self) -> None:
        # A merge built for an older head says nothing about the current one,
        # even when it names this pull request's merge ref.
        stale, old_head = "e" * 40, "d" * 40
        answers = self.answers([tier_record("full", summary={"tested_sha": stale})])
        answers[f"repos/{self.REPO}/commits/{stale}"] = {
            "sha": stale, "parents": [{"sha": BASE_TIP}, {"sha": old_head}]}
        code, message, _ = self.run_guard(answers)
        self.assertEqual(code, 1, message)
        self.assertIn("is not a merge of the current head 788ba84d0325 (its parents are "
                      "bbbbbbbbbbbb and dddddddddddd): a stale merge", message)

    def test_a_full_record_must_name_this_pull_requests_merge_ref(self) -> None:
        for tested_ref, why in (
            (None, "names no `tested_ref` (refs/pull/8672/merge)"),
            ("refs/heads/feature", "tested `refs/heads/feature`, not this pull request's"),
            ("refs/pull/8671/merge", "tested `refs/pull/8671/merge`, not this pull request's"),
        ):
            with self.subTest(tested_ref=tested_ref):
                code, message, _ = self.run_guard(self.answers(
                    [tier_record("full", summary={"tested_ref": tested_ref})]))
                self.assertEqual(code, 1, message)
                self.assertIn(why, message)

    def test_a_merge_with_the_head_first_is_refused(self) -> None:
        # Only GitHub's order counts: base first, head second.
        answers = self.answers([tier_record("full")])
        answers[f"repos/{self.REPO}/commits/{TESTED_MERGE}"] = {
            "sha": TESTED_MERGE, "parents": [{"sha": self.HEAD}, {"sha": BASE_TIP}]}
        code, message, _ = self.run_guard(answers)
        self.assertEqual(code, 1, message)
        self.assertIn("has the head as its first parent, the reverse of GitHub's merge ref",
                      message)

    def test_the_merged_base_must_be_the_first_parent_and_on_the_base(self) -> None:
        for summary in ({"merged_base": "f" * 40}, {"merged_base": None}):
            with self.subTest(summary=summary):
                code, message, _ = self.run_guard(self.answers(
                    [tier_record("full", summary=summary)]))
                self.assertEqual(code, 1, message)
                self.assertIn("merged_base", message)
        answers = self.answers([tier_record("full")])
        answers[f"repos/{self.REPO}/compare/{BASE_TIP}...main"] = {"status": "diverged"}
        code, message, _ = self.run_guard(answers)
        self.assertEqual(code, 1, message)
        self.assertIn("which is not on `main`", message)
        answers[f"repos/{self.REPO}/compare/{BASE_TIP}...main"] = {"status": "ahead"}
        code, message, _ = self.run_guard(answers)
        self.assertEqual(code, 0, message)

    def test_a_full_record_without_a_tested_merge_is_refused(self) -> None:
        for summary in ({"tested_sha": None}, {"tested_sha": "not-a-sha"}):
            with self.subTest(summary=summary):
                code, message, _ = self.run_guard(
                    self.answers([tier_record("full", summary=summary)]))
                self.assertEqual(code, 1, message)
                self.assertIn("names no `tested_sha`", message)
        answers = self.answers([tier_record("full")])
        answers[f"repos/{self.REPO}/commits/{TESTED_MERGE}"] = {
            "sha": TESTED_MERGE, "parents": [{"sha": self.HEAD}]}
        code, message, _ = self.run_guard(answers)
        self.assertEqual(code, 1, message)
        self.assertIn("1 parent(s)", message)

    def test_no_override_lands_a_deferred_head(self) -> None:
        code, message, _ = self.run_guard(self.answers([tier_record("deferred")]),
                                          GHAPP_ALLOW_QUEUE_REARM="1")
        self.assertEqual(code, 1, message)

    def test_a_fast_record_bound_to_the_run_is_allowed(self) -> None:
        code, message, _ = self.run_guard(self.answers([tier_record("fast")]))
        self.assertEqual(code, 0, message)

    def test_a_missing_or_unbound_record_is_refused(self) -> None:
        for extra in (
            [],
            [tier_record("fast", run_attempt=2)],
            [tier_record("fast", run_id=699)],
            [tier_record("fast", app={"slug": "some-app"})],
            [tier_record("fast", output={"summary": "tier: fast"})],
        ):
            with self.subTest(extra=extra):
                code, message, _ = self.run_guard(self.answers(extra))
                self.assertEqual(code, 1, message)
                self.assertIn("has no `shipyard-test-tier/macos` record for run 700 attempt 1",
                              message)

    def test_a_record_a_pull_request_job_could_rewrite_never_counts(self) -> None:
        # A pull request job acts as github-actions and may hold checks: write,
        # so it can PATCH a record that app created from deferred to full with
        # nothing on the check run to show it. Such a record never counts.
        patched = tier_record("full", app={"slug": "github-actions"})
        code, message, _ = self.run_guard(self.answers([patched]))
        self.assertEqual(code, 1, message)
        self.assertIn("has no `shipyard-test-tier/macos` record for run 700 attempt 1", message)
        code, message, _ = self.run_guard(self.answers([tier_record("deferred"), patched]))
        self.assertEqual(code, 1, message)
        self.assertIn("ran only the deferred tier", message)

    def test_a_config_whose_record_app_is_writable_by_pr_code_or_agents_refuses(self) -> None:
        for app in (None, "github-actions", "shipyard-local"):
            with self.subTest(app=app):
                config = '[queue]\ntiered_required_checks = ["macos"]\n' + (
                    f'tier_record_app = "{app}"\n' if app else "")
                code, message, _ = self.run_guard(self.answers([tier_record("fast")]),
                                                  config=config)
                self.assertEqual(code, 1, message)
                self.assertIn("tier_record_app", message)

    def test_a_full_record_from_a_job_that_could_rewrite_it_is_refused(self) -> None:
        # The tiered job acts as github-actions, the app that created its
        # record; with checks: write it could PATCH deferred to full, leaving
        # nothing on the record to show it.
        answers = self.answers([tier_record("full")])
        answers[self.log_path()] = job_log("write")
        code, message, _ = self.run_guard(answers)
        self.assertEqual(code, 1, message)
        self.assertIn("ran with `checks: write`, so it could have rewritten its own tier record",
                      message)
        self.assertEqual(self.fix(message)["cause"], "tier_checks_writable")
        # Control on the same fixture: a read-only job's full record allows.
        answers[self.log_path()] = job_log("read")
        code, message, _ = self.run_guard(answers)
        self.assertEqual(code, 0, message)

    def test_the_job_log_is_read_only_when_the_records_would_allow(self) -> None:
        answers = self.answers([tier_record("deferred")])
        answers[self.log_path()] = guard.GuardError("never read")
        code, message, calls = self.run_guard(answers)
        self.assertEqual(code, 1, message)
        self.assertNotIn(self.log_path(), calls)

    def test_an_unreadable_or_unparseable_token_header_is_refused(self) -> None:
        stamp = "2026-10-24T10:00:00Z"
        for log in (
            guard.GuardError("cannot read: HTTP 410 logs expired"),
            f"{stamp} Secret source: Actions\n",
            job_log("read").replace("##[endgroup]", "Secret source: Actions"),
            job_log("read").replace("Contents: read", "Contents read"),
            job_log("read").replace("Contents: read", f"Checks: read\n{stamp} Checks: write"),
        ):
            with self.subTest(log=log):
                answers = self.answers([tier_record("full")])
                answers[self.log_path()] = log
                code, message, _ = self.run_guard(answers)
                self.assertEqual(code, 1, message)
                self.assertIn("cannot be read", message)

    def test_a_missing_or_unclosed_token_permissions_group_refuses(self) -> None:
        stamp = "2026-10-24T10:00:00.1000000Z"
        headless = f"{stamp} Checks: read\n{stamp} Secret source: Actions\n"
        truncated = (f"{stamp} ##[group]GITHUB_TOKEN Permissions\n{stamp} Actions: read\n"
                     f"{stamp} Checks: read\n")
        for log, why in ((headless, "has no `GITHUB_TOKEN Permissions` group"),
                         (truncated, "group never closes")):
            with self.subTest(why=why):
                with self.assertRaises(guard.GuardError) as raised:
                    guard.checks_scope(log)
                self.assertIn(why, str(raised.exception))
                answers = self.answers([tier_record("full")])
                answers[self.log_path()] = log
                code, message, _ = self.run_guard(answers)
                self.assertEqual(code, 1, message)
                self.assertIn(why, message)

    def test_the_checks_scope_is_read_from_the_header_group_only(self) -> None:
        self.assertEqual(guard.checks_scope(job_log("none")), "none")
        self.assertEqual(guard.checks_scope(job_log("write")), "write")
        unlisted = job_log("read").replace("2026-10-24T10:00:00.1000000Z Checks: read\n", "")
        self.assertNotIn("Checks: read", unlisted)
        self.assertEqual(guard.checks_scope(unlisted), "none")

    def test_any_deferred_record_for_the_run_refuses(self) -> None:
        # A later record cannot widen a deferred one, so a forged record only refuses.
        for records in ([tier_record("deferred"), tier_record("full")],
                        [tier_record("full"), tier_record("deferred")]):
            with self.subTest(records=records):
                code, message, _ = self.run_guard(self.answers(records))
                self.assertEqual(code, 1, message)
                self.assertIn("ran only the deferred tier", message)

    def test_a_check_that_has_not_completed_or_not_run_is_refused(self) -> None:
        code, message, _ = self.run_guard(self.answers([], status="queued"))
        self.assertEqual(code, 1, message)
        self.assertIn("tiered required check `macos` on 788ba84d0325 is queued, not completed",
                      message)
        self.assertEqual(self.fix(message)["cause"], "tier_pending")
        code, message, _ = self.run_guard(self.answers([], macos=False))
        self.assertEqual(code, 1, message)
        self.assertIn("tiered required check `macos` has not run on 788ba84d0325", message)

    def test_a_repository_that_lists_no_tiered_check_reads_only_its_config(self) -> None:
        for config in (None, "[queue.environment_requeue]\nenabled = true\n"):
            with self.subTest(config=config):
                code, message, calls = self.run_guard(
                    self.answers([tier_record("deferred")]), config=config)
                self.assertEqual(code, 0, message)
                self.assertEqual(calls, [])

    def test_unreadable_config_listing_or_job_is_refused(self) -> None:
        for config in (guard.GuardError("cannot read the base config: HTTP 502"),
                       '[queue]\ntiered_required_checks = "macos"\n'):
            with self.subTest(config=config):
                code, message, _ = self.run_guard(self.answers([]), config=config)
                self.assertEqual(code, 1, message)
                self.assertIn("cannot read the test tier", message)
        for listing in (guard.GuardError("gh: HTTP 502"), [{"total_count": 3, "check_runs": []}]):
            with self.subTest(listing=listing):
                answers = self.answers([tier_record("fast")])
                answers[self.listing()] = listing
                code, message, _ = self.run_guard(answers)
                self.assertEqual(code, 1, message)
        answers = self.answers([tier_record("fast")])
        answers[f"repos/{self.REPO}/actions/jobs/9"] = guard.GuardError("HTTP 404")
        code, message, _ = self.run_guard(answers)
        self.assertEqual(code, 1, message)
        self.assertIn("job 9 unreadable", message)

    def test_a_tiered_check_that_is_not_an_actions_job_is_refused(self) -> None:
        answers = self.answers([tier_record("fast")])
        answers[self.listing()][0]["check_runs"][1]["app"] = {"slug": "buildkite"}
        code, message, _ = self.run_guard(answers)
        self.assertEqual(code, 1, message)
        self.assertIn("not a GitHub Actions job", message)

    def test_every_page_of_check_runs_is_read(self) -> None:
        answers = self.answers([tier_record("deferred")])
        [page] = answers[self.listing()]
        runs = page["check_runs"]
        answers[self.listing()] = [{"total_count": 3, "check_runs": runs[:1]},
                                   {"total_count": 3, "check_runs": runs[1:]}]
        code, message, _ = self.run_guard(answers)
        self.assertEqual(code, 1, message)
        self.assertIn("ran only the deferred tier", message)


class InstalledLayoutEndToEnd(unittest.TestCase):
    """Run the guard as ghapp does: installed names, real subprocess, fake native gh."""

    def test_installed_guard_loads_parser_and_refuses_queued_pr(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            guards = pathlib.Path(directory)
            shutil.copy(SCRIPT, guards / "queue-arm-guard")
            shutil.copy(SCRIPT.with_name("ghapp_queue_removal_guard.py"), guards / "queue-removal-guard")
            fake_gh = guards / "gh"
            answer = guards / "pr_queued.json"
            answer.write_text(json.dumps(fixture("pr_queued.json")), encoding="utf-8")
            fake_gh.write_text(
                "#!/bin/sh\n"
                f"printf '%s\\n' \"$*\" >> '{guards / 'calls'}'\n"
                f"cat '{answer}'\n",
                encoding="utf-8",
            )
            for executable in (fake_gh, guards / "queue-arm-guard"):
                executable.chmod(executable.stat().st_mode | stat.S_IXUSR)
            env = {"PATH": "/usr/bin:/bin", "GHAPP_REAL_GH": str(fake_gh), "GH_REPO": "Generous-Corp/pulp",
                   "HOME": str(guards)}
            result = subprocess.run(
                [sys.executable, str(guards / "queue-arm-guard"), "pr", "merge", "8669", "--auto"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn("already in the merge queue at position 1", result.stderr)
            self.assertIn("number=8669", (guards / "calls").read_text(encoding="utf-8"))

            (guards / "queue-removal-guard").unlink()
            result = subprocess.run(
                [sys.executable, str(guards / "queue-arm-guard"), "pr", "merge", "8669", "--auto"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            # Without its parser the guard fails closed on an arm-capable command...
            self.assertEqual(result.returncode, 1)
            self.assertIn("request parser", result.stderr)
            result = subprocess.run(
                [sys.executable, str(guards / "queue-arm-guard"), "pr", "view", "8669"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            # ...and never blocks an unrelated one.
            self.assertEqual(result.returncode, 0, result.stderr)


class BatchAttributionTests(unittest.TestCase):
    """A same-head re-enqueue after `failed_checks` needs a positive certification.

    Grounded in Generous-Corp/pulp#8811, ejected 2026-09-25T04:12:51Z by
    merge_group run 36093055057. Fixtures for the pull request, the run
    listing, the ejecting run and a test-failing run are live captures.
    """

    INCIDENT = "pr_real_8811_same_head_ejected.json"
    RUN_ID = 36093055057

    def setUp(self) -> None:
        self.root = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.root, True)
        cwd = pathlib.Path.cwd()
        os.chdir(self.root)
        self.addCleanup(os.chdir, cwd)
        stub_review(self)
        stub_tier(self)

    def declare(
        self, verdict: Any, *, exit_code: int = 0, command: Any = None, stderr: str = ""
    ) -> None:
        """Write a `.shipyard/config.toml` declaring a stub attributor."""
        (self.root / ".shipyard").mkdir(parents=True, exist_ok=True)
        script = self.root / "attribute.py"
        body = verdict if isinstance(verdict, str) else json.dumps(verdict)
        script.write_text(
            "import sys, pathlib\n"
            f"pathlib.Path({str(self.root / 'argv')!r}).write_text(' '.join(sys.argv[1:]))\n"
            f"sys.stdout.write({body!r})\n"
            f"sys.stderr.write({stderr!r})\n"
            f"raise SystemExit({exit_code})\n",
            encoding="utf-8",
        )
        declared = command if command is not None else [sys.executable, str(script)]
        rendered = declared if isinstance(declared, str) else json.dumps(declared)
        (self.root / ".shipyard" / "config.toml").write_text(
            f"[queue.attribution]\ncommand = {rendered}\n", encoding="utf-8"
        )

    def certifies(self, **overrides: Any) -> dict[str, Any]:
        verdict = {
            "run_id": self.RUN_ID,
            "implicates_head": False,
            "verdict": "infrastructure",
            "evidence": "macos failed at Install ccache (macOS) before any content built",
        }
        verdict.update(overrides)
        return verdict

    def run_guard(
        self,
        responses: list[Any],
        pr: int = 8811,
        repo: str = "Generous-Corp/pulp",
        **env: str,
    ) -> tuple[int, str, list[list[str]]]:
        calls: list[list[str]] = []
        queue = list(responses)

        def fake_gh(arguments: list[str]) -> Any:
            calls.append(arguments)
            if not queue:
                raise AssertionError(f"unexpected gh call {arguments}")
            value = queue.pop(0)
            if isinstance(value, Exception):
                raise value
            return value

        stderr = io.StringIO()
        base_env = {"GH_REPO": repo, "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                    "HOME": scratch_home(self)}
        base_env.update(env)
        with (
            mock.patch.dict(os.environ, base_env, clear=True),
            mock.patch.object(guard, "run_real_gh", side_effect=fake_gh),
            mock.patch.object(guard.PARSER, "current_repo_identity", return_value=tuple(repo.split("/"))),
            contextlib.redirect_stderr(stderr),
        ):
            code = guard.main(["pr", "merge", str(pr), "--auto"])
        return code, stderr.getvalue(), calls

    def batch_reads(self, run: str = "merge_group_run_real_infra_and_build.json") -> list[Any]:
        """The two live reads the resolver makes: the run listing, then jobs."""
        return [fixture("merge_group_failed_runs_listing.json"), fixture(run)["jobs"]]

    # -- the incident ------------------------------------------------------

    def test_incident_fixture_is_the_state_the_guard_saw(self) -> None:
        response = fixture(self.INCIDENT)
        provenance = response["_provenance"]
        self.assertEqual(provenance["source_pr"], "Generous-Corp/pulp#8811")
        self.assertEqual(provenance["cut_event_created_at"], "2026-09-25T04:12:51Z")
        self.assertEqual(provenance["ejecting_merge_group_run"], self.RUN_ID)
        got = guard.classify_pr_queue_state(response)
        self.assertEqual(got["class"], "ejected")
        self.assertEqual(got["reason"], "failed_checks")
        self.assertIs(got["new_head_since_removal"], False)
        self.assertEqual(got["head"], "e147f2d09972babcc9977e82a46470e17f9de538")
        # Control: with no attribution at all this is the refusal that shipped.
        allowed, message = guard.decide(got)
        self.assertFalse(allowed)
        self.assertIn("Push a fix first", message)

    def test_certified_infrastructure_allows_the_same_head_re_enqueue(self) -> None:
        self.declare(self.certifies())
        code, message, calls = self.run_guard([fixture(self.INCIDENT), *self.batch_reads()])
        self.assertEqual(code, 0, message)
        # A certified allow lifts a protective refusal, so it is audited.
        self.assertIn("queue-arm-guard: note:", message)
        self.assertIn("batch attributor certified", message)
        self.assertIn("Install ccache (macOS)", message)
        # The resolver picked the ejecting run, not the newer failed batch.
        self.assertIn(f"repos/Generous-Corp/pulp/actions/runs/{self.RUN_ID}/jobs", calls[2][1])
        argv = (self.root / "argv").read_text(encoding="utf-8")
        self.assertIn("--pr 8811", argv)
        self.assertIn(f"--run-id {self.RUN_ID}", argv)
        self.assertIn("--repo Generous-Corp/pulp", argv)

    def test_resolver_skips_runs_created_after_the_ejection(self) -> None:
        """36103973610 is newer but ran at 06:41, after the 04:12:51 removal."""
        listing = fixture("merge_group_failed_runs_listing.json")
        ids = [run["id"] for run in listing["workflow_runs"]]
        self.assertIn(36103973610, ids)  # control: the later run is in the listing
        self.assertIn(self.RUN_ID, ids)
        self.declare(self.certifies())
        _, _, calls = self.run_guard([fixture(self.INCIDENT), *self.batch_reads()])
        self.assertNotIn("36103973610", "".join(calls[2]))

    # -- what must still refuse -------------------------------------------

    def test_absence_of_a_test_failure_does_not_certify(self) -> None:
        """The exact signal Pulp's attributor emitted for this batch.

        `no ctest failure block (failure is not a test failure)` is true of a
        compile error too, which is the most common way a head breaks a batch.
        """
        self.declare({"run_id": self.RUN_ID, "verdict": "no_test_failure", "implicates_head": None})
        code, message, _ = self.run_guard([fixture(self.INCIDENT), *self.batch_reads()])
        self.assertEqual(code, 1)
        self.assertIn("did not certify this head", message)
        self.assertIn("Push a fix first", message)
        # The refusal now carries the batch evidence instead of nothing.
        self.assertIn("Install ccache (macOS)", message)
        self.assertIn(str(self.RUN_ID), message)

    def test_a_batch_that_failed_a_test_still_refuses(self) -> None:
        """Live capture of run 36103973610: a real ctest failure in the batch."""
        run = fixture("merge_group_run_real_test_failure.json")
        steps = [
            step["name"]
            for job in run["jobs"]["jobs"]
            if job["conclusion"] == "failure"
            for step in job["steps"]
            if step["conclusion"] == "failure"
        ]
        self.assertIn("Test (non-Windows)", steps)  # control: it really is a test failure
        self.declare({"run_id": self.RUN_ID, "implicates_head": True, "verdict": "this_pull_request"})
        code, message, _ = self.run_guard(
            [fixture(self.INCIDENT), *self.batch_reads("merge_group_run_real_test_failure.json")]
        )
        self.assertEqual(code, 1)
        self.assertIn("Test (non-Windows)", message)
        self.assertIn("Push a fix first", message)

    def test_merge_conflict_never_consults_an_attributor(self) -> None:
        self.declare(self.certifies())
        response = copy.deepcopy(fixture(self.INCIDENT))
        for node in response["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"]:
            if node["__typename"] == "RemovedFromMergeQueueEvent":
                node["reason"] = "merge_conflict"
        code, message, calls = self.run_guard([response])
        self.assertEqual(code, 1)
        self.assertIn("ejected for merge_conflict", message)
        self.assertEqual(len(calls), 1)  # only the PR read; no batch reads at all
        self.assertFalse((self.root / "argv").exists())

    def test_no_declared_attributor_reads_nothing_extra(self) -> None:
        code, message, calls = self.run_guard([fixture(self.INCIDENT)])
        self.assertEqual(code, 1)
        self.assertIn("Push a fix first", message)
        self.assertEqual(len(calls), 1)

    def test_a_verdict_about_another_run_does_not_apply(self) -> None:
        self.declare(self.certifies(run_id=1))
        code, message, _ = self.run_guard([fixture(self.INCIDENT), *self.batch_reads()])
        self.assertEqual(code, 1)
        self.assertIn("ruled on run 1", message)

    def test_blaming_another_pull_request_allows_but_blaming_this_one_refuses(self) -> None:
        self.declare(self.certifies(verdict="other_pull_request", implicated_pr=8807))
        code, message, _ = self.run_guard([fixture(self.INCIDENT), *self.batch_reads()])
        self.assertEqual(code, 0, message)
        self.declare(self.certifies(verdict="other_pull_request", implicated_pr=8811))
        code, message, _ = self.run_guard([fixture(self.INCIDENT), *self.batch_reads()])
        self.assertEqual(code, 1)
        self.assertIn("named 8811", message)
        self.declare(self.certifies(verdict="other_pull_request"))
        code, message, _ = self.run_guard([fixture(self.INCIDENT), *self.batch_reads()])
        self.assertEqual(code, 1)
        self.assertIn("named None", message)

    def test_a_broken_attributor_refuses(self) -> None:
        for label, verdict, kwargs in (
            ("non-zero exit", self.certifies(), {"exit_code": 3}),
            ("not JSON", "not json at all", {}),
            ("not an object", "[1, 2]", {}),
        ):
            with self.subTest(label=label):
                self.declare(verdict, **kwargs)
                code, message, _ = self.run_guard([fixture(self.INCIDENT), *self.batch_reads()])
                self.assertEqual(code, 1)
                self.assertIn("Push a fix first", message)

    def test_a_crashed_attributor_s_stderr_tail_reaches_the_refusal(self) -> None:
        """A bare "exited 1" hid a FileNotFoundError for `ghapp` off the guard's PATH."""
        traceback = (
            "Traceback (most recent call last):\n"
            + "".join(f'  File "attribute.py", line {n}, in frame\n' for n in range(20))
            + "\x1b[31mFileNotFoundError: [Errno 2] No such file or directory: 'ghapp'\x1b[0m\n"
        )
        self.declare("", exit_code=1, stderr=traceback)
        code, message, _ = self.run_guard([fixture(self.INCIDENT), *self.batch_reads()])
        self.assertEqual(code, 1)
        self.assertIn("The attributor exited 1", message)
        self.assertIn("No such file or directory: 'ghapp'", message)
        # A tail, not the whole traceback, and no terminal escapes.
        self.assertNotIn("line 0,", message)
        self.assertNotIn("\x1b", message)

    def test_a_silent_failure_adds_no_stderr_clause(self) -> None:
        self.declare("", exit_code=1)
        _, message, _ = self.run_guard([fixture(self.INCIDENT), *self.batch_reads()])
        self.assertIn("The attributor exited 1", message)
        self.assertNotIn("Attributor stderr", message)

    def test_an_unresolvable_ejecting_batch_refuses(self) -> None:
        self.declare(self.certifies())
        empty = {"total_count": 0, "workflow_runs": []}
        code, message, _ = self.run_guard([fixture(self.INCIDENT), empty])
        self.assertEqual(code, 1)
        self.assertIn("cannot be identified", message)
        self.declare(self.certifies())
        code, message, _ = self.run_guard(
            [fixture(self.INCIDENT), guard.GuardError("HTTP 502 listing runs")]
        )
        self.assertEqual(code, 1)
        self.assertIn("HTTP 502", message)

    def test_a_run_with_no_failing_job_is_not_evidence(self) -> None:
        self.declare(self.certifies())
        jobs = copy.deepcopy(fixture("merge_group_run_real_infra_and_build.json")["jobs"])
        for job in jobs["jobs"]:
            job["conclusion"] = "success"
        code, message, _ = self.run_guard(
            [fixture(self.INCIDENT), fixture("merge_group_failed_runs_listing.json"), jobs]
        )
        self.assertEqual(code, 1)
        self.assertIn("no failing job", message)

    def test_an_attributor_from_another_repository_cannot_rule(self) -> None:
        self.declare(self.certifies())
        code, message, calls = self.run_guard([fixture(self.INCIDENT)], repo="someone/else")
        self.assertEqual(code, 1)
        self.assertIn("belongs to someone/else", message)
        self.assertEqual(len(calls), 1)

    def test_a_shell_string_command_is_rejected(self) -> None:
        self.declare(self.certifies(), command='"python3 attribute.py"')
        code, message, _ = self.run_guard([fixture(self.INCIDENT)])
        self.assertEqual(code, 1)
        self.assertIn("must be a non-empty list of strings", message)

    def test_an_ancestry_probe_finds_a_batch_this_pr_did_not_name(self) -> None:
        """A batch is named after one entry, so a mid-batch member needs ancestry.

        `compare/base...head` reports relative to the BASE, so a batch head built
        on this PR's head is `ahead` of it. Verified live on the incident:
        compare/e147f2d0...9b4c3892 is `ahead`, and the reverse is `behind`.
        """
        listing = copy.deepcopy(fixture("merge_group_failed_runs_listing.json"))
        for run in listing["workflow_runs"]:
            run["head_branch"] = run["head_branch"].replace("pr-8811-", "pr-9999-")
        self.declare(self.certifies())
        code, message, calls = self.run_guard(
            [
                fixture(self.INCIDENT),
                listing,
                {"status": "ahead"},
                fixture("merge_group_run_real_infra_and_build.json")["jobs"],
            ]
        )
        self.assertEqual(code, 0, message)
        self.assertIn("compare/e147f2d09972babcc9977e82a46470e17f9de538...", calls[2][1])
        self.assertIn("...9b4c3892f326382317340e020e7947c0890d5539", calls[2][1])

    def test_a_batch_that_does_not_contain_this_head_is_not_the_ejecting_batch(self) -> None:
        """`behind` and `diverged` both mean the batch never contained this head."""
        listing = copy.deepcopy(fixture("merge_group_failed_runs_listing.json"))
        for run in listing["workflow_runs"]:
            run["head_branch"] = run["head_branch"].replace("pr-8811-", "pr-9999-")
        for status in ("behind", "diverged"):
            with self.subTest(status=status):
                self.declare(self.certifies())
                code, message, _ = self.run_guard(
                    [fixture(self.INCIDENT), listing, *[{"status": status}] * 3]
                )
                self.assertEqual(code, 1)
                self.assertIn("cannot be identified", message)

    def test_the_named_batch_wins_before_any_ancestry_probe_is_spent(self) -> None:
        """A probe budget must not be able to hide a named match further down."""
        listing = copy.deepcopy(fixture("merge_group_failed_runs_listing.json"))
        runs = listing["workflow_runs"]
        named = next(run for run in runs if "pr-8811-" in run["head_branch"])
        others = [run for run in runs if run is not named]
        # Push the named run behind more decoys than the probe budget allows.
        for index, run in enumerate(others):
            run["created_at"] = "2026-09-25T04:1%d:00Z" % min(index, 2)
        listing["workflow_runs"] = others + [named]
        self.assertGreater(len(others), guard.MERGE_GROUP_ANCESTRY_PROBES)  # control
        self.declare(self.certifies())
        code, message, calls = self.run_guard(
            [
                fixture(self.INCIDENT),
                listing,
                fixture("merge_group_run_real_infra_and_build.json")["jobs"],
            ]
        )
        self.assertEqual(code, 0, message)
        # No compare call was needed at all.
        self.assertTrue(all("compare" not in "".join(call) for call in calls), calls)

    # -- the ejecting run is found by time, not by recency ------------------

    REMOVED_AT = "2026-09-25T04:12:51Z"

    def ejecting_run(self) -> dict[str, Any]:
        listing = fixture("merge_group_failed_runs_listing.json")
        return next(run for run in listing["workflow_runs"] if run["id"] == self.RUN_ID)

    @staticmethod
    def decoy(index: int, created_at: str) -> dict[str, Any]:
        return {
            "id": 40000000000 + index,
            "name": "Build and Test",
            "event": "merge_group",
            "conclusion": "failure",
            "head_branch": f"gh-readonly-queue/main/pr-{9100 + index}-{index:040x}",
            "head_sha": f"{index + 1:040x}",
            "created_at": created_at,
            "html_url": f"https://github.com/Generous-Corp/pulp/actions/runs/{40000000000 + index}",
        }

    def run_guard_against(self, pool: list[dict[str, Any]]) -> tuple[int, str, list[list[str]]]:
        """Run the guard against a fake that honours the listing's query string.

        The run listing is served like GitHub serves it: newest first, filtered
        by `created=A..B` (inclusive) when given, sliced by `per_page`/`page`.
        A fake that ignored `per_page` would hide exactly the recency bug.
        """
        calls: list[list[str]] = []
        jobs = fixture("merge_group_run_real_infra_and_build.json")["jobs"]

        def fake_gh(arguments: list[str]) -> Any:
            calls.append(arguments)
            joined = " ".join(arguments)
            if "graphql" in joined:
                return fixture(self.INCIDENT)
            if f"/actions/runs/{self.RUN_ID}/jobs" in joined:
                return jobs
            if "/compare/" in joined:
                return {"status": "behind"}
            if "/actions/runs?" in joined:
                query = dict(
                    part.split("=", 1) for part in arguments[1].split("?", 1)[1].split("&")
                )
                runs = sorted(pool, key=lambda run: run["created_at"], reverse=True)
                if "created" in query:
                    low, high = query["created"].split("..")
                    runs = [run for run in runs if low <= run["created_at"] <= high]
                size = int(query.get("per_page", 30))
                page = int(query.get("page", 1))
                return {
                    "total_count": len(runs),
                    "workflow_runs": runs[(page - 1) * size : page * size],
                }
            raise AssertionError(f"unexpected gh call {arguments}")

        stderr = io.StringIO()
        env = {"GH_REPO": "Generous-Corp/pulp", "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
               "HOME": scratch_home(self)}
        with (
            mock.patch.dict(os.environ, env, clear=True),
            mock.patch.object(guard, "run_real_gh", side_effect=fake_gh),
            mock.patch.object(
                guard.PARSER, "current_repo_identity", return_value=("Generous-Corp", "pulp")
            ),
            contextlib.redirect_stderr(stderr),
        ):
            code = guard.main(["pr", "merge", "8811", "--auto"])
        return code, stderr.getvalue(), calls

    @staticmethod
    def listing_calls(calls: list[list[str]]) -> list[str]:
        return [call[1] for call in calls if len(call) > 1 and "/actions/runs?" in call[1]]

    def test_an_ejecting_run_behind_many_later_failures_is_still_found(self) -> None:
        """Guard run hours after the removal: the queue kept failing meanwhile.

        On a busy queue each workflow of each failed group is its own run, so
        more than a page of newer failures lands between the ejection and the
        re-enqueue. Pulp#9048 was refused this way about an hour after its
        ejection.
        """
        later = [self.decoy(i, "2026-09-25T09:%02d:00Z" % i) for i in range(40)]
        self.declare(self.certifies())
        code, message, calls = self.run_guard_against([*later, self.ejecting_run()])
        self.assertEqual(code, 0, message)
        self.assertIn("batch attributor certified", message)
        listings = self.listing_calls(calls)
        self.assertEqual(len(listings), 1)
        self.assertIn("created=2026-09-24T22:12:51Z..2026-09-25T04:17:51Z", listings[0])
        self.assertIn("event=merge_group&status=failure", listings[0])
        # The jobs read is unchanged: the resolved run, one large page.
        self.assertTrue(
            any(f"runs/{self.RUN_ID}/jobs?per_page=100" in call[1] for call in calls), calls
        )

    def test_a_run_named_for_this_pr_is_found_on_a_later_page(self) -> None:
        """More in-window failures than one page: the named run is on page 2."""
        busier = [
            self.decoy(i, "2026-09-25T04:%02d:%02dZ" % (7 + i // 60, i % 60)) for i in range(150)
        ]
        self.assertTrue(all(run["created_at"] <= self.REMOVED_AT for run in busier))  # control
        self.declare(self.certifies())
        code, message, calls = self.run_guard_against([*busier, self.ejecting_run()])
        self.assertEqual(code, 0, message)
        listings = self.listing_calls(calls)
        self.assertEqual(len(listings), 2)
        self.assertIn("&page=2", listings[1])
        # Found by its queue branch name, so no ancestry probe was spent.
        self.assertTrue(all("compare" not in "".join(call) for call in calls), calls)

    def test_nothing_in_the_window_refuses(self) -> None:
        """A run from before the window cannot be the ejector, named or not."""
        stale = copy.deepcopy(self.ejecting_run())
        stale["created_at"] = "2026-09-24T20:00:00Z"
        later = [self.decoy(i, "2026-09-25T09:%02d:00Z" % i) for i in range(5)]
        self.declare(self.certifies())
        code, message, calls = self.run_guard_against([stale, *later])
        self.assertEqual(code, 1)
        self.assertIn("cannot be identified", message)
        self.assertIn("created 2026-09-24T22:12:51Z..2026-09-25T04:17:51Z", message)
        self.assertIn("Push a fix first", message)
        self.assertFalse((self.root / "argv").exists())

    def test_the_listing_read_cap_is_respected(self) -> None:
        """A window busier than the cap refuses rather than reading forever."""
        cap = guard.MERGE_GROUP_RUN_MAX_PAGES * guard.MERGE_GROUP_RUN_PAGE
        # Every decoy is inside the window and newer than the ejecting run.
        crowd = [
            self.decoy(i, "2026-09-25T04:%02d:%02dZ" % (7 + i % 5, i % 60))
            for i in range(cap + 50)
        ]
        self.declare(self.certifies())
        code, message, calls = self.run_guard_against([*crowd, self.ejecting_run()])
        self.assertEqual(code, 1)
        self.assertIn("read cap reached", message)
        self.assertEqual(len(self.listing_calls(calls)), guard.MERGE_GROUP_RUN_MAX_PAGES)
        probes = [call for call in calls if "compare" in "".join(call)]
        self.assertEqual(len(probes), guard.MERGE_GROUP_ANCESTRY_PROBES)
        self.assertFalse((self.root / "argv").exists())

    def test_jobs_are_read_without_gh_paginate(self) -> None:
        """`gh api --paginate` concatenates one object per page, which is not JSON."""
        self.declare(self.certifies())
        _, _, calls = self.run_guard([fixture(self.INCIDENT), *self.batch_reads()])
        jobs_call = calls[2]
        self.assertNotIn("--paginate", jobs_call)
        self.assertIn("per_page=100", jobs_call[1])

    def test_a_repo_relative_program_runs_from_the_repo_root(self) -> None:
        """A repo-relative `command` is supported, run with cwd at the repo root.

        Characterization, not a guard: POSIX resolves this natively because
        CPython chdirs to `cwd` before `execv`, so no code in the guard
        implements it and breaking the guard cannot make this test fail. It is
        here to pin the supported shape of `command`.
        """
        runner = self.root / "bin" / "attribute.sh"
        runner.parent.mkdir(parents=True, exist_ok=True)
        runner.write_text(
            "#!/bin/sh\nprintf '%s' '" + json.dumps(self.certifies()) + "'\n", encoding="utf-8"
        )
        runner.chmod(runner.stat().st_mode | stat.S_IXUSR)
        (self.root / ".shipyard").mkdir(parents=True, exist_ok=True)
        (self.root / ".shipyard" / "config.toml").write_text(
            '[queue.attribution]\ncommand = ["bin/attribute.sh"]\n', encoding="utf-8"
        )
        # Run from a subdirectory so the parent cwd is not the repo root.
        nested = self.root / "deep" / "deeper"
        nested.mkdir(parents=True, exist_ok=True)
        os.chdir(nested)
        code, message, _ = self.run_guard([fixture(self.INCIDENT), *self.batch_reads()])
        self.assertEqual(code, 0, message)

    def test_no_fixture_reaches_an_attributor_when_none_is_declared(self) -> None:
        """The compatibility contract: opting out costs nothing and changes nothing.

        Installing this guard must not alter behaviour for a repository with no
        `[queue.attribution]`, because the guards directory is shared by every
        Shipyard binary on the host.
        """
        asked = []
        with mock.patch.object(
            guard, "resolve_ejecting_batch", side_effect=AssertionError("resolved a batch")
        ), mock.patch.object(guard, "attributor_command", wraps=guard.attributor_command) as spy:
            for path in sorted(FIXTURES.glob("pr_*.json")):
                body = json.loads(path.read_text(encoding="utf-8"))
                classified = guard.classify_pr_queue_state(body)
                verdict = guard.attribute_ejecting_batch(classified, "Generous-Corp/pulp")
                self.assertIsNone(verdict, path.name)
                # An uncertified/None verdict must leave the decision untouched.
                self.assertEqual(
                    guard.decide(classified), guard.decide(classified, verdict), path.name
                )
                asked.append(path.name)
            # Control: the corpus really was walked, and same-head failed_checks
            # cases (the only ones that could consult an attributor) were in it.
            self.assertGreaterEqual(len(asked), 10)
            self.assertIn(self.INCIDENT, asked)
            self.assertGreaterEqual(spy.call_count, 1)

    def test_certification_never_names_the_override(self) -> None:
        for verdict in (self.certifies(), {"run_id": self.RUN_ID, "implicates_head": None}):
            with self.subTest(verdict=verdict):
                self.declare(verdict)
                _, message, _ = self.run_guard([fixture(self.INCIDENT), *self.batch_reads()])
                for name in ("GHAPP_ALLOW_QUEUE_REARM", "SHIPYARD_INTERNAL_QUEUE_MUTATION"):
                    self.assertNotIn(name, message)


    def test_installed_guard_certifies_through_a_real_subprocess(self) -> None:
        """The whole chain as ghapp runs it: installed names, real gh, real attributor."""
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            guards = root / "guards"
            guards.mkdir()
            shutil.copy(SCRIPT, guards / "queue-arm-guard")
            shutil.copy(
                SCRIPT.with_name("ghapp_queue_removal_guard.py"), guards / "queue-removal-guard"
            )
            # A repo checkout that declares an attributor.
            repo = root / "repo"
            (repo / ".shipyard").mkdir(parents=True)
            attributor = repo / "attribute.py"
            attributor.write_text(
                "import json, sys\n"
                "args = dict(zip(sys.argv[1::2], sys.argv[2::2]))\n"
                "print(json.dumps({'run_id': int(args['--run-id']),\n"
                "                  'implicates_head': False,\n"
                "                  'verdict': 'infrastructure',\n"
                "                  'evidence': 'macos failed before any content built',\n"
                "                  'saw': args['--repo'] + '#' + args['--pr']}))\n",
                encoding="utf-8",
            )
            (repo / ".shipyard" / "config.toml").write_text(
                f'[queue.attribution]\ncommand = ["{sys.executable}", "attribute.py"]\n',
                encoding="utf-8",
            )
            # A gh that answers the three reads in order: PR, run listing, jobs.
            answers = guards / "answers"
            answers.mkdir()
            for index, name in enumerate(
                (
                    self.INCIDENT,
                    "merge_group_failed_runs_listing.json",
                    "merge_group_run_real_infra_and_build.json",
                )
            ):
                body = fixture(name)
                if name.startswith("merge_group_run_"):
                    body = body["jobs"]
                (answers / f"{index}.json").write_text(json.dumps(body), encoding="utf-8")
            # Then the review reads: the pull request, its comments (one
            # approval of the head, shaped like Shipyard#784's), its reviews.
            head = "e147f2d09972babcc9977e82a46470e17f9de538"
            approval = copy.deepcopy(next(
                c for c in review_fixture("shipyard-784-comments.json")[0] if c["id"] == 6127196414
            ))
            approval["body"] = f"Delta review.\n\nverdict: APPROVE head:{head}"
            for index, body in enumerate(
                (
                    {"number": 8811, "base": {"ref": "main", "repo": {"default_branch": "main"}}, "head": {"sha": head},
                     "user": {"login": "shipyard-local[bot]"}},
                    [[approval]],
                    [[]],
                ),
                start=3,
            ):
                (answers / f"{index}.json").write_text(json.dumps(body), encoding="utf-8")
            fake_gh = guards / "gh"
            fake_gh.write_text(
                "#!/bin/sh\n"
                f"printf '%s\\n' \"$*\" >> '{guards / 'calls'}'\n"
                "case \"$*\" in *contents/.shipyard/config.toml*)\n"
                "  echo 'gh: Not Found (HTTP 404)' >&2; exit 1;; esac\n"
                # The base-change timeline: never retargeted.
                "case \"$*\" in *BASE_REF_CHANGED_EVENT*)\n"
                "  echo '" + json.dumps(NO_BASE_CHANGES) + "'; exit 0;; esac\n"
                # The deciding approval comment's edit history: never edited.
                "case \"$*\" in *lastEditedAt*)\n"
                "  echo '{\"data\": {\"node\": {\"lastEditedAt\": null}}}'; exit 0;; esac\n"
                f"n=$(cat '{guards / 'n'}' 2>/dev/null || echo 0)\n"
                f"echo $((n+1)) > '{guards / 'n'}'\n"
                f"cat '{answers}'/$n.json\n",
                encoding="utf-8",
            )
            for executable in (fake_gh, guards / "queue-arm-guard"):
                executable.chmod(executable.stat().st_mode | stat.S_IXUSR)
            result = subprocess.run(
                [sys.executable, str(guards / "queue-arm-guard"), "pr", "merge", "8811", "--auto",
                 "--match-head-commit", head],
                env={
                    "PATH": "/usr/bin:/bin",
                    "GHAPP_REAL_GH": str(fake_gh),
                    "GH_REPO": "Generous-Corp/pulp",
                    "SHIPYARD_REVIEW_BEFORE_ARM": "1",
                    "HOME": str(guards),
                },
                cwd=str(repo),
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("batch attributor certified", result.stderr)
            self.assertIn("Install ccache (macOS)", result.stderr)
            calls = (guards / "calls").read_text(encoding="utf-8")
            self.assertIn("number=8811", calls)
            self.assertIn("event=merge_group&status=failure", calls)
            self.assertIn(f"runs/{self.RUN_ID}/jobs", calls)
            self.assertIn("repos/Generous-Corp/pulp/issues/8811/comments", calls)



# ---------------------------------------------------------------------------
# Environment re-enqueue: the Python twin of src/environment_requeue.rs.
# ---------------------------------------------------------------------------

REPO = "Generous-Corp/pulp"


def job_fixture(name: str) -> dict[str, Any]:
    return fixture(f"job_logs/{name}")


def failing_steps(job: dict[str, Any]) -> list[tuple[str, str]]:
    return [
        (step["name"], step["started_at"])
        for step in job["job"]["steps"]
        if step["conclusion"] == "failure"
    ]


class FakeApi:
    """Answers the environment reader's reads from real captures."""

    def __init__(self) -> None:
        checks = fixture("merge_group_required_checks_real.json")
        self.json: dict[str, Any] = {
            f"repos/{REPO}/rules/branches/main": checks["rules_branches_main"],
            f"repos/{REPO}/branches/main/protection/required_status_checks": checks[
                "required_status_checks"
            ],
        }
        for sha, commit in checks["commits"].items():
            self.json[f"repos/{REPO}/commits/{sha}/check-runs?per_page=100"] = commit["check_runs"]
            self.json[f"repos/{REPO}/commits/{sha}/status"] = commit["status"]
        for pr in (8678, 8911, 8933):
            self.json[f"repos/{REPO}/pulls/{pr}"] = {"base": {"ref": "main", "repo": {"default_branch": "main"}}}
        self.text: dict[str, Any] = {}
        for name in (
            "job_real_pip_relay_403.json",
            "job_real_cargo_dns_in_build.json",
            "job_real_8933_test_failure.json",
        ):
            job = job_fixture(name)
            job_id = job["job"]["id"]
            self.json[f"repos/{REPO}/actions/jobs/{job_id}"] = job["job"]
            self.text[f"repos/{REPO}/actions/jobs/{job_id}/logs"] = job["log"]

    def api_json(self, arguments: list[str]) -> Any:
        value = self.json.get(arguments[1])
        if value is None:
            raise guard.GuardError(f"unexpected call {arguments[1]}")
        if isinstance(value, Exception):
            raise value
        return value

    def api_text(self, arguments: list[str]) -> str:
        value = self.text.get(arguments[1])
        if value is None:
            raise guard.GuardError(f"unexpected call {arguments[1]}")
        if isinstance(value, Exception):
            raise value
        return value


def assess(api: FakeApi, name: str, opted_in: bool = True) -> dict[str, Any] | None:
    classification = guard.classify_pr_queue_state(fixture(name))
    return guard.assess_environment_requeue(
        classification, REPO, opted_in, api_json=api.api_json, api_text=api.api_text
    )


class EnvironmentSignaturesAgreeWithSharedCorpus(unittest.TestCase):
    def test_every_job_log_matches_the_shared_expectations(self) -> None:
        expected = job_fixture("expected_environment_signatures.json")
        checked = 0
        for name, steps in expected.items():
            if name.startswith("_"):
                continue
            job = job_fixture(name)
            failing = failing_steps(job)
            self.assertEqual(len(failing), len(steps), name)
            for step, started in failing:
                with self.subTest(fixture=name, step=step):
                    reading = guard.read_failing_step(job["log"], started)
                    self.assertEqual(reading["reading"], steps[step]["reading"])
                    self.assertEqual(reading.get("signature"), steps[step]["signature"])
                    checked += 1
        self.assertEqual(checked, 6)

    def test_signature_sets_match_the_rust_module(self) -> None:
        rust = (FIXTURES.parent.parent.parent / "src" / "environment_requeue.rs").read_text()
        for signature in guard.ENVIRONMENT_SIGNATURES:
            self.assertIn(f'"{signature}"', rust)
        self.assertIn(
            f"FAILURE_PROXIMITY_LINES: usize = {guard.FAILURE_PROXIMITY_LINES};", rust
        )
        for signature in guard.INTERRUPTION_SIGNATURES:
            self.assertIn(f'"{signature}"', rust)
        self.assertIn(
            f"STARVATION_MIN_WAIT_MINUTES: i64 = {guard.STARVATION_MIN_WAIT_MINUTES};", rust
        )
        self.assertIn(f"INTERRUPTION_REARM_LIMIT: u32 = {guard.INTERRUPTION_REARM_LIMIT};", rust)
        for text in guard.SUPERSEDED_ANNOTATIONS:
            self.assertIn(f'"{text}"', rust)

    def test_a_signature_in_the_script_echo_is_not_output(self) -> None:
        log = job_fixture("job_real_8933_test_failure.json")["log"].splitlines()
        segment = [log[0]]
        for line in log[1:]:
            if "##[group]Run " in line:
                break
            segment.append(line)
        self.assertIn("##[group]Run set -euo pipefail", segment[0])
        # Control: the signature IS in the text handed over, inside the echo.
        self.assertTrue(any("Tunnel connection failed" in line for line in segment))
        synthetic = "\n".join(segment) + (
            "\n2026-09-29T06:33:30.0000000Z ##[error]Process completed with exit code 1.\n"
        )
        self.assertEqual(
            guard.read_failing_step(synthetic, segment[0][:20])["reading"], "no_signature"
        )
        # The property itself, independent of the proximity window: no echoed
        # script line is read as output.
        output = guard.failing_step_output(synthetic, segment[0][:20])
        assert output is not None
        self.assertFalse(any("Tunnel connection failed" in line for line in output))
        self.assertFalse(any(line.startswith("set -euo pipefail") for line in output))

    def test_a_step_is_read_from_its_own_start_not_an_earlier_error(self) -> None:
        # Real log: Chrome fails with curl (56) and a later continue-on-error
        # step errors with exit 2. Read at the later step's start, the earlier
        # step's signature must not be the answer.
        job = job_fixture("job_real_chrome_proxy_connect.json")
        later = next(
            step for step in job["job"]["steps"] if step["name"].startswith("Observe ctest non-runs")
        )
        reading = guard.read_failing_step(job["log"], later["started_at"])
        self.assertEqual(reading["reading"], "no_signature")

    def test_a_signature_far_from_the_failure_explains_nothing(self) -> None:
        def build(gap: int) -> str:
            lines = [
                "2026-09-29T00:00:00.0000000Z ##[group]Run make",
                "2026-09-29T00:00:00.1000000Z make",
                "2026-09-29T00:00:00.2000000Z ##[endgroup]",
                "2026-09-29T00:00:01.0000000Z warning: Could not resolve host: index.crates.io",
            ]
            lines += ["2026-09-29T00:00:01.0000000Z [12/40] Compiling foo.cpp"] * gap
            lines += [
                "2026-09-29T00:00:01.0000000Z foo.cpp:1:1: error: expected ';'",
                "2026-09-29T00:00:01.0000000Z ##[error]Process completed with exit code 1.",
            ]
            return "\n".join(lines) + "\n"

        edge = guard.FAILURE_PROXIMITY_LINES - 3
        self.assertEqual(guard.read_failing_step(build(edge), "2026-09-29T00:00:00Z")["reading"],
                         "environment")
        self.assertEqual(
            guard.read_failing_step(build(edge + 1), "2026-09-29T00:00:00Z")["reading"],
            "no_signature",
        )


GROUP = "c0ffee0000000000000000000000000000000001"

UPLOAD_STALL_LOG = (
    "2026-10-09T23:10:00.0000000Z ##[group]Run cargo test\n"
    "2026-10-09T23:10:00.0000000Z cargo test\n"
    "2026-10-09T23:10:00.0000000Z ##[endgroup]\n"
    "2026-10-09T23:30:00.0000000Z test result: ok. 22592 passed; 0 failed\n"
    "2026-10-09T23:30:01.0000000Z ##[group]Run actions/upload-artifact@v4\n"
    "2026-10-09T23:30:01.0000000Z with:\n"
    "2026-10-09T23:30:01.0000000Z ##[endgroup]\n"
    "2026-10-09T23:30:02.0000000Z Uploading 812 files\n"
    "2026-10-09T23:37:00.0000000Z ##[error]Upload progress stalled.\n"
)


def assess_interrupted(conclusion: str, job: dict[str, Any], log: str, ejections: int,
                       annotations: list[dict[str, Any]] | None = None) -> dict[str, Any]:
    """The twin of the Rust ``interrupted_group``: one required macos check on job 7."""
    annotations = annotations or []
    api = FakeApi()
    api.json[f"repos/{REPO}/branches/main/protection/required_status_checks"] = {"contexts": ["macos"]}
    api.json[f"repos/{REPO}/commits/{GROUP}/check-runs?per_page=100"] = {
        "total_count": 1,
        "check_runs": [{"id": 7, "name": "macos", "status": "completed",
                        "conclusion": conclusion, "app": {"slug": "github-actions"}}],
    }
    api.json[f"repos/{REPO}/commits/{GROUP}/status"] = {"statuses": []}
    api.json[f"repos/{REPO}/actions/jobs/7"] = job
    api.json[f"repos/{REPO}/check-runs/7/annotations"] = annotations
    api.text[f"repos/{REPO}/actions/jobs/7/logs"] = log
    classification = guard.classify_pr_queue_state(
        fixture("pr_real_8678_first_environment_ejection.json")
    )
    classification["ejections_of_current_head"] = ejections
    classification["last_ejection"] = {**classification["last_ejection"], "merge_group_commit": GROUP}
    verdict = guard.assess_environment_requeue(
        classification, REPO, True, api_json=api.api_json, api_text=api.api_text
    )
    assert verdict is not None
    return verdict


def queued_job(runner: str, completed: str | None) -> dict[str, Any]:
    return {"id": 7, "status": "completed", "conclusion": "cancelled",
            "created_at": "2026-10-08T10:00:00Z", "completed_at": completed,
            "runner_name": runner, "steps": []}


def upload_job(test_conclusion: str) -> dict[str, Any]:
    return {"id": 7, "status": "completed", "conclusion": "failure",
            "runner_name": "studio-pulp-gate-01",
            "steps": [
                {"name": "Test", "conclusion": test_conclusion, "started_at": "2026-10-09T23:10:00Z"},
                {"name": "Upload test artifacts", "conclusion": "failure",
                 "started_at": "2026-10-09T23:30:01Z"},
            ]}


class InterruptionRequeue(unittest.TestCase):
    """Same cases as the Rust module's interruption tests; the two must agree."""

    def test_a_starved_required_job_is_an_interruption_bounded_at_two(self) -> None:
        job = queued_job("", "2026-10-08T10:16:00Z")
        verdict = assess_interrupted("cancelled", job, "", 1)
        self.assertTrue(verdict["allowed"], verdict["reason"])
        self.assertEqual(verdict["class"], "interruption")
        self.assertEqual(verdict["evidence"][0]["signature"], "starved")
        self.assertTrue(assess_interrupted("cancelled", job, "", 2)["allowed"])
        third = assess_interrupted("cancelled", job, "", 3)
        self.assertFalse(third["allowed"])
        self.assertIn("3 times", third["reason"])

    def test_a_cancel_that_had_a_runner_or_never_waited_is_not_starvation(self) -> None:
        for runner, completed, why in (
            ("studio-pulp-gate-01", "2026-10-08T10:16:00Z", "a runner took it"),
            ("", "2026-10-08T10:02:00Z", "superseded after 2 minutes"),
            ("", None, "no completion time"),
        ):
            with self.subTest(why=why):
                verdict = assess_interrupted("cancelled", queued_job(runner, completed), "", 1)
                self.assertFalse(verdict["allowed"], verdict["reason"])
                self.assertEqual(verdict["evidence"][0]["reading"], "no_signature")

    def test_a_concurrency_supersede_is_not_starvation(self) -> None:
        # Run 37891885987's macos job: no runner, 16.5 min queued, superseded.
        job = queued_job("", "2026-10-08T10:16:30Z")
        annotations = [{"annotation_level": "failure", "message":
                        "Canceling since a higher priority waiting request for "
                        "build-refs/pull/9957/merge exists"}]
        verdict = assess_interrupted("cancelled", job, "", 1, annotations)
        self.assertFalse(verdict["allowed"], verdict["reason"])
        self.assertEqual(verdict["evidence"][0]["reading"], "no_signature")
        # Control: the same job without the annotation is starved.
        self.assertTrue(assess_interrupted("cancelled", job, "", 1, [])["allowed"])
        # Positive control: annotations present, none of them a supersede.
        not_acquired = [{"annotation_level": "failure", "message":
                         "The job was not acquired by Runner of type self-hosted even after "
                         "multiple attempts"}]
        verdict = assess_interrupted("cancelled", job, "", 1, not_acquired)
        self.assertTrue(verdict["allowed"], verdict["reason"])
        self.assertEqual(verdict["evidence"][0]["signature"], "starved")

    def test_an_upload_stall_after_a_green_test_step_is_an_interruption(self) -> None:
        verdict = assess_interrupted("failure", upload_job("success"), UPLOAD_STALL_LOG, 1)
        self.assertTrue(verdict["allowed"], verdict["reason"])
        self.assertEqual(verdict["class"], "interruption")
        self.assertEqual([step["step"] for step in verdict["evidence"]], ["Upload test artifacts"])

    def test_a_recovered_stall_earlier_in_the_step_does_not_explain_its_failure(self) -> None:
        log = UPLOAD_STALL_LOG.replace(
            "2026-10-09T23:37:00.0000000Z ##[error]Upload progress stalled.\n",
            "2026-10-09T23:31:00.0000000Z Upload progress stalled.\n"
            "2026-10-09T23:32:00.0000000Z Retrying upload\n"
            "2026-10-09T23:36:00.0000000Z Finalizing artifact\n"
            "2026-10-09T23:37:00.0000000Z ##[error]Artifact storage quota has been hit.\n",
        )
        verdict = assess_interrupted("failure", upload_job("success"), log, 1)
        self.assertFalse(verdict["allowed"], verdict["reason"])
        self.assertEqual(verdict["evidence"][0]["reading"], "no_signature")

    def test_a_real_red_before_a_stalled_upload_stays_refused(self) -> None:
        log = UPLOAD_STALL_LOG.replace(
            "test result: ok. 22592 passed; 0 failed",
            "test result: FAILED. 22591 passed; 1 failed\n"
            "2026-10-09T23:30:00.5000000Z ##[error]Process completed with exit code 101.",
        )
        verdict = assess_interrupted("failure", upload_job("failure"), log, 1)
        self.assertFalse(verdict["allowed"], verdict["reason"])
        self.assertIn("Test", verdict["reason"])


class EnvironmentRequeueWorkedExamples(unittest.TestCase):
    def test_pip_relay_ejection_of_8678_allows_one_re_enqueue(self) -> None:
        verdict = assess(FakeApi(), "pr_real_8678_first_environment_ejection.json")
        assert verdict is not None
        self.assertTrue(verdict["allowed"], verdict["reason"])
        self.assertEqual(
            [(step["check"], step["step"]) for step in verdict["evidence"]],
            [("macos", "Install visual-analysis Python dependencies")],
        )
        classification = guard.classify_pr_queue_state(
            fixture("pr_real_8678_first_environment_ejection.json")
        )
        allowed, message = guard.decide(classification, None, verdict)
        self.assertTrue(allowed)
        self.assertIn("this re-enqueue is allowed", message)
        self.assertIn("Tunnel connection failed", message)
        # Control: the same classification without the verdict is refused.
        self.assertFalse(guard.decide(classification)[0])

    def test_cargo_dns_ejection_of_8911_allows_one_re_enqueue(self) -> None:
        verdict = assess(FakeApi(), "pr_real_8911_environment_ejection.json")
        assert verdict is not None
        self.assertTrue(verdict["allowed"], verdict["reason"])
        self.assertEqual(verdict["evidence"][0]["signature"], "Could not resolve host")

    def test_test_failure_ejection_of_8933_stays_refused(self) -> None:
        verdict = assess(FakeApi(), "pr_real_8933_test_failure_ejection.json")
        assert verdict is not None
        self.assertFalse(verdict["allowed"])
        self.assertIn("macos / Test (non-Windows)", verdict["reason"])
        classification = guard.classify_pr_queue_state(
            fixture("pr_real_8933_test_failure_ejection.json")
        )
        allowed, message = guard.decide(classification, None, verdict)
        self.assertFalse(allowed)
        self.assertIn("Environment re-enqueue refused", message)

    def test_a_second_ejection_of_the_same_head_is_refused(self) -> None:
        verdict = assess(FakeApi(), "pr_real_8678_second_ejection_same_head.json")
        assert verdict is not None
        self.assertFalse(verdict["allowed"], verdict["reason"])

    def test_a_network_failure_allows_only_the_first_ejection(self) -> None:
        classification = guard.classify_pr_queue_state(
            fixture("pr_real_8678_first_environment_ejection.json")
        )
        classification["ejections_of_current_head"] = 2
        api = FakeApi()
        verdict = guard.assess_environment_requeue(
            classification, REPO, True, api_json=api.api_json, api_text=api.api_text
        )
        assert verdict is not None
        self.assertFalse(verdict["allowed"])
        self.assertIn("2 times", verdict["reason"])
        self.assertEqual(verdict["evidence"][0]["reading"], "environment")

    def test_not_opted_in_is_refused_without_reading(self) -> None:
        verdict = assess(FakeApi(), "pr_real_8678_first_environment_ejection.json", False)
        assert verdict is not None
        self.assertFalse(verdict["allowed"])
        self.assertIn("environment_requeue", verdict["reason"])

    def test_an_unreadable_log_refuses(self) -> None:
        api = FakeApi()
        api.text[f"repos/{REPO}/actions/jobs/107036733221/logs"] = guard.GuardError("HTTP 404")
        verdict = assess(api, "pr_real_8678_first_environment_ejection.json")
        assert verdict is not None
        self.assertFalse(verdict["allowed"])
        self.assertIn("could not be read", verdict["reason"])

    def test_a_failed_job_with_no_failing_step_refuses(self) -> None:
        api = FakeApi()
        job = dict(api.json[f"repos/{REPO}/actions/jobs/107036733221"])
        job["steps"] = [dict(step, conclusion="success") for step in job["steps"]]
        api.json[f"repos/{REPO}/actions/jobs/107036733221"] = job
        verdict = assess(api, "pr_real_8678_first_environment_ejection.json")
        assert verdict is not None
        self.assertFalse(verdict["allowed"])
        self.assertIn("no failing step recorded", verdict["reason"])

    def test_only_same_head_failed_checks_ejections_are_assessed(self) -> None:
        for name in ("pr_queued.json", "pr_never_armed.json", "pr_ejected_new_head.json"):
            self.assertIsNone(assess(FakeApi(), name), name)

    def test_opt_in_is_read_from_the_repository_config(self) -> None:
        with tempfile.TemporaryDirectory() as root:
            config = pathlib.Path(root) / ".shipyard" / "config.toml"
            config.parent.mkdir()
            config.write_text("[queue.environment_requeue]\nenabled = true\n", encoding="utf-8")
            nested = pathlib.Path(root) / "a" / "b"
            nested.mkdir(parents=True)
            self.assertTrue(guard.environment_requeue_enabled(nested))
            config.write_text("[queue.environment_requeue]\nenabled = \"yes\"\n", encoding="utf-8")
            self.assertFalse(guard.environment_requeue_enabled(nested))
            config.write_text("[queue]\n", encoding="utf-8")
            self.assertFalse(guard.environment_requeue_enabled(nested))


class NormalPushActivityEvidence(unittest.TestCase):
    """Twin of the activity tests in src/pr_queue_state.rs."""

    def charged(self, response: dict[str, Any]) -> tuple[int, bool, str]:
        got = guard.classify_pr_queue_state(response)
        return (got["ejections_of_current_head"], got["last_ejection"]["new_head_since"],
                got["last_ejection"]["new_head_basis"])

    NONE = (2, False, "no_evidence")

    def test_matching_activity_clears_both_conflict_removals(self) -> None:
        self.assertEqual(self.charged(with_rows(matching_rows())),
                         (0, True, "activity_push_after_removal"))
        rows = matching_rows()
        rows[0]["activity_type"] = "force_push"
        self.assertEqual(self.charged(with_rows(rows))[0], 0)
        allowed, _ = guard.decide(guard.classify_pr_queue_state(with_rows(matching_rows())))
        self.assertTrue(allowed)

    def test_without_usable_activity_both_stay_charged(self) -> None:
        self.assertEqual(self.charged(two_conflicts_then_normal_push()), self.NONE)
        error = two_conflicts_then_normal_push()
        error[guard.PUSH_ACTIVITY_KEY] = {"error": "HTTP 502"}
        self.assertEqual(self.charged(error), self.NONE)
        self.assertEqual(self.charged(with_rows([])), self.NONE)
        mismatch = matching_rows()
        mismatch[0]["after"] = ACT_OTHER
        self.assertEqual(self.charged(with_rows(mismatch)), self.NONE)
        early = matching_rows()[1:] + [activity_row("2026-10-04T00:05:00Z", "push", ACT_HEAD)]
        self.assertEqual(self.charged(with_rows(early)), self.NONE)
        same_second = matching_rows()
        same_second[0]["timestamp"] = "2026-10-04T02:00:00Z"
        self.assertEqual(self.charged(with_rows(same_second)), (1, False, "no_evidence"))
        allowed, _ = guard.decide(guard.classify_pr_queue_state(two_conflicts_then_normal_push()))
        self.assertFalse(allowed)

    def test_a_fork_head_or_another_ref_gives_no_credit(self) -> None:
        fork = with_rows(matching_rows())
        fork["data"]["repository"]["pullRequest"]["isCrossRepository"] = True
        self.assertEqual(self.charged(fork), self.NONE)
        unproven = with_rows(matching_rows())
        unproven[guard.PUSH_ACTIVITY_KEY]["crossRepository"] = None
        self.assertEqual(self.charged(unproven), self.NONE)
        renamed = with_rows(matching_rows())
        renamed["data"]["repository"]["pullRequest"]["headRefName"] = "other"
        self.assertEqual(self.charged(renamed), self.NONE)
        rows = matching_rows()
        rows[0]["ref"] = "refs/heads/other"
        self.assertEqual(self.charged(with_rows(rows)), self.NONE)

    def test_a_malformed_or_short_page_gives_no_credit(self) -> None:
        missing = matching_rows()
        del missing[2]["timestamp"]
        self.assertEqual(self.charged(with_rows(missing)), self.NONE)
        unordered = matching_rows()
        unordered[0], unordered[1] = unordered[1], unordered[0]
        self.assertEqual(self.charged(with_rows(unordered)), self.NONE)
        not_rows = with_rows(matching_rows())
        not_rows[guard.PUSH_ACTIVITY_KEY]["rows"] = {"0": {}}
        self.assertEqual(self.charged(not_rows), self.NONE)
        too_many = matching_rows() + [
            activity_row("2026-10-04T00:00:00Z", "push", ACT_OTHER)
        ] * guard.PUSH_ACTIVITY_PAGE
        self.assertEqual(self.charged(with_rows(too_many)), self.NONE)
        self.assertEqual(self.charged(with_rows(matching_rows()[:2])),
                         (1, True, "activity_push_after_removal"))
        self.assertEqual(self.charged(with_rows(matching_rows()[:1])), self.NONE)

    def test_the_earlier_visibility_veto_still_applies(self) -> None:
        rows = matching_rows()
        rows.insert(1, activity_row("2026-10-04T02:30:00Z", "force_push", ACT_OTHER))
        rows.insert(2, activity_row("2026-10-04T01:45:00Z", "push", ACT_HEAD))
        count, new_head, _ = self.charged(with_rows(rows))
        self.assertEqual((count, new_head), (1, False))
        forced = with_rows(matching_rows())
        forced["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"].insert(0, {
            "__typename": "HeadRefForcePushedEvent", "createdAt": "2026-10-04T00:20:00Z",
            "afterCommit": {"oid": ACT_HEAD}})
        self.assertEqual(self.charged(forced), self.NONE)

    def test_a_full_page_cannot_prove_a_head_is_new(self) -> None:
        x = "6" * 40

        def page(later_pushes: int, oldest_creation: bool) -> dict[str, Any]:
            response: dict[str, Any] = {"data": {"repository": {"pullRequest": {
                "number": 8, "state": "OPEN", "headRefOid": ACT_HEAD, "headRefName": "feature",
                "isCrossRepository": False, "isInMergeQueue": False, "mergeQueueEntry": None,
                "autoMergeRequest": None,
                "timelineItems": {"pageInfo": {"hasPreviousPage": True}, "nodes": [
                    {"__typename": "PullRequestCommit", "commit": {"oid": x}},
                    {"__typename": "RemovedFromMergeQueueEvent",
                     "createdAt": "2026-10-04T01:00:00Z", "reason": "merge_conflict",
                     "beforeCommit": None},
                    {"__typename": "HeadRefForcePushedEvent", "createdAt": "2026-10-05T00:00:00Z",
                     "afterCommit": {"oid": ACT_HEAD}},
                ]}}}}}
            pushes = [
                activity_row(f"2026-10-04T{2 + n // 60:02d}:{n % 60:02d}:00Z", "push", f"{n:040x}")
                for n in range(later_pushes)
            ]
            rows = [activity_row("2026-10-05T00:00:00Z", "force_push", ACT_HEAD),
                    *reversed(pushes),
                    activity_row("2026-10-04T00:30:00Z",
                                 "branch_creation" if oldest_creation else "push", x)]
            response[guard.PUSH_ACTIVITY_KEY] = {
                "headRef": "feature", "crossRepository": False, "rows": rows,
            }
            return response

        full = page(guard.PUSH_ACTIVITY_PAGE - 2, False)
        self.assertEqual(len(full[guard.PUSH_ACTIVITY_KEY]["rows"]), guard.PUSH_ACTIVITY_PAGE)
        self.assertEqual(self.charged(full), (1, False, "no_evidence"))
        self.assertEqual(self.charged(page(guard.PUSH_ACTIVITY_PAGE - 2, True)),
                         (0, True, "activity_push_after_removal"))
        self.assertEqual(self.charged(page(guard.PUSH_ACTIVITY_PAGE - 3, False)),
                         (0, True, "activity_push_after_removal"))

    def test_a_first_push_off_the_head_gives_no_credit(self) -> None:
        second = matching_rows()
        second[0]["before"] = ACT_HEAD
        self.assertEqual(self.charged(with_rows(second)), (1, False, "no_evidence"))
        first = matching_rows()
        first[1]["before"] = ACT_HEAD
        self.assertEqual(self.charged(with_rows(first)), (1, True, "activity_push_after_removal"))
        missing = matching_rows()
        del missing[0]["before"]
        self.assertEqual(self.charged(with_rows(missing)), self.NONE)

    def test_a_closed_or_merged_pull_request_never_reads_activity(self) -> None:
        for state in ("MERGED", "CLOSED", "", None):
            with self.subTest(state=state):
                response = two_conflicts_then_normal_push()
                response["data"]["repository"]["pullRequest"]["state"] = state
                self.assertFalse(guard.push_activity_wanted(response))

    def test_activity_is_read_only_when_it_can_matter(self) -> None:
        self.assertTrue(guard.push_activity_wanted(two_conflicts_then_normal_push()))
        settled = two_conflicts_then_normal_push()
        nodes = settled["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"]
        nodes[-1] = {"__typename": "HeadRefForcePushedEvent", "createdAt": "2026-10-04T03:00:00Z",
                     "afterCommit": {"oid": ACT_HEAD}}
        self.assertFalse(guard.push_activity_wanted(settled))
        calls: list[str] = []
        self.assertNotIn(guard.PUSH_ACTIVITY_KEY,
                         guard.attach_push_activity(settled, "owner/repo", calls.append))
        self.assertEqual(calls, [])

    def test_attach_reads_one_page_and_fails_closed(self) -> None:
        def numbered(number: int) -> dict[str, Any]:
            response = two_conflicts_then_normal_push()
            response["data"]["repository"]["pullRequest"]["number"] = number
            return response

        paths: list[str] = []

        def fetch(path: str) -> Any:
            paths.append(path)
            return matching_rows()

        with mock.patch.dict(guard._ACTIVITY_CACHE, clear=True):
            got = guard.attach_push_activity(numbered(1), "owner/repo", fetch)
            self.assertEqual(paths,
                             ["repos/owner/repo/activity?ref=refs/heads/feature&per_page=100"])
            self.assertEqual(self.charged(got)[0], 0)
            again = guard.attach_push_activity(numbered(1), "owner/repo", fetch)
            self.assertEqual(len(paths), 1)
            self.assertEqual(self.charged(again)[0], 0)

            def failing(path: str) -> Any:
                raise guard.GuardError("HTTP 404")

            failed = guard.attach_push_activity(numbered(2), "owner/repo", failing)
            self.assertIn("error", failed[guard.PUSH_ACTIVITY_KEY])
            self.assertEqual(self.charged(failed)[0], 2)
            odd = guard.attach_push_activity(numbered(3), "owner/repo", lambda _: {"message": "x"})
            self.assertIn("error", odd[guard.PUSH_ACTIVITY_KEY])
            self.assertEqual(self.charged(odd)[0], 2)
            for cross in (True, None):
                fork = numbered(4)
                fork["data"]["repository"]["pullRequest"]["isCrossRepository"] = cross
                got = guard.attach_push_activity(fork, "owner/repo", fetch)
                self.assertIn("error", got[guard.PUSH_ACTIVITY_KEY])
                self.assertEqual(self.charged(got)[0], 2)
            self.assertEqual(len(paths), 1)
        self.assertIsNone(guard.push_activity_path("owner/repo", "a&b"))
        self.assertIsNone(guard.push_activity_path("owner/repo", "a b"))

    def test_the_landing_target_reads_activity_through_the_app_token(self) -> None:
        calls: list[list[str]] = []

        def real_gh(arguments: list[str]) -> Any:
            calls.append(arguments)
            return matching_rows()

        with mock.patch.dict(guard._ACTIVITY_CACHE, clear=True), \
                mock.patch.object(guard, "run_real_gh", real_gh):
            target = guard._target(two_conflicts_then_normal_push(), "arm", None)
        self.assertEqual(calls, [["api",
                                  "repos/owner/repo/activity?ref=refs/heads/feature&per_page=100"]])
        self.assertEqual(target["ejections_of_current_head"], 0)
        self.assertIs(target["new_head_since_removal"], True)



class ApprovalVoidOnBaseChange(unittest.TestCase):
    """An approval counts only for the base it was given against. The cases
    are shared with src/head_approval/base_change_tests.rs."""

    CASES = SCRIPT.parent.parent / "src" / "head_approval" / "base_change_cases.json"
    HEAD = "a" * 40

    @staticmethod
    def record(case: dict[str, Any]) -> tuple[bool, dict[str, Any]]:
        approve = case["verdict"] == "APPROVE"
        if case["kind"] == "review":
            return True, {"id": case["id"], "submitted_at": case["at"],
                          "commit_id": ApprovalVoidOnBaseChange.HEAD,
                          "state": "APPROVED" if approve else "CHANGES_REQUESTED"}
        return False, {"id": case["id"], "created_at": case["at"],
                       "body": f"verdict: {'APPROVE' if approve else 'HOLD'} "
                               f"head:{ApprovalVoidOnBaseChange.HEAD}"}

    def test_the_shared_cases_judge_as_written(self) -> None:
        cases = json.loads(self.CASES.read_text(encoding="utf-8"))["cases"]
        self.assertGreaterEqual(len(cases), 10)
        for case in cases:
            with self.subTest(case["name"]):
                if case.get("error"):
                    with self.assertRaises(guard.GuardError):
                        guard.base_changes(case["answer"])
                    continue
                changes = guard.base_changes(case["answer"])
                records = [self.record(entry) for entry in case["records"]]
                kept = [record for _, record in records]
                if changes:
                    floor = guard._aware(changes[-1]["at"])
                    kept = []
                    for review, record in records:
                        kept += guard._approvals_through([record], review, floor)[0]
                self.assertEqual([record["id"] for record in kept], case["kept"])

    def test_the_query_matches_the_rust_gate(self) -> None:
        source = (SCRIPT.parent.parent / "src" / "head_approval" / "base_change.rs").read_text(
            encoding="utf-8")
        rust = source.split('pub const BASE_CHANGE_QUERY: &str = "', 1)[1].split('";', 1)[0]
        self.assertEqual(rust, guard.BASE_CHANGE_QUERY)

    def void_of(self, comments: list[dict[str, Any]], answer: Any) -> Any:
        policy = guard.review_policy(None, "danielraffel/Shipyard", True)
        with mock.patch.object(guard, "graphql", return_value=answer) as read:
            result = guard.without_voided_approvals(
                "danielraffel/Shipyard", 7, "a" * 40, "someone", comments, [], policy)
        return result, read.call_count

    def test_no_approve_reads_no_timeline(self) -> None:
        (_, _, void), reads = self.void_of([], guard.GuardError("must not be read"))
        self.assertIsNone(void)
        self.assertEqual(reads, 0)


if __name__ == "__main__":
    unittest.main()


REMOVAL = SCRIPT.with_name("ghapp_queue_removal_guard.py")


def opened(graphql_response: dict[str, Any]) -> dict[str, Any]:
    """A merged pull request's captured response, as it read while open."""
    response = copy.deepcopy(graphql_response)
    pr = response["data"]["repository"]["pullRequest"]
    pr["state"] = "OPEN"
    pr["timelineItems"]["nodes"] = [
        node for node in pr["timelineItems"]["nodes"] if node.get("__typename") != "MergedEvent"
    ]
    return response


def labelled(graphql_response: dict[str, Any], *names: str,
             total: int | None = None) -> dict[str, Any]:
    """``graphql_response`` with ``names`` as its pull request's labels."""
    response = copy.deepcopy(graphql_response)
    pr = response["data"]["repository"]["pullRequest"]
    pr["labels"] = {"totalCount": len(names) if total is None else total,
                    "nodes": [{"name": name} for name in names]}
    return response


HEAD_784 = "fd0e94e25f447578256f3aae97cc0ab6103d5f0c"
HOLD_784 = "cb5c1f796dac6851062af69def634aade161fb1f"
APPROVE_784_COMMENT = 6127196414


def comment_like(template: dict[str, Any], **change: Any) -> dict[str, Any]:
    """A copy of a captured comment with some fields changed. A new
    ``created_at`` moves ``updated_at`` with it unless the change names one:
    the copy is an unedited comment posted then, not an edited one."""
    value = copy.deepcopy(template)
    if "created_at" in change and "updated_at" not in change:
        value["updated_at"] = change["created_at"]
    value.update(change)
    return value


# GitHub's `compare/<x>...<y>` answered from a real git repository, for the
# fake gh: the merge base, ahead/behind status, the commits with parents, and
# each changed file's status, blob sha and whether it has a text patch.
GIT_COMPARE = r"""
import subprocess as _sp
def _git(repo, *args):
    return _sp.run(["git", *args], cwd=repo, capture_output=True, text=True, check=True).stdout.strip()
def git_compare(repo, argv):
    spec = next(part for part in argv.split() if "/compare/" in part).split("/compare/", 1)[1]
    x, y = spec.split("...", 1)
    base = _git(repo, "merge-base", x, y)
    ahead = int(_git(repo, "rev-list", "--count", f"{base}..{y}"))
    behind = int(_git(repo, "rev-list", "--count", f"{base}..{x}"))
    status = ("identical" if not ahead and not behind else "ahead" if not behind
              else "behind" if not ahead else "diverged")
    commits = []
    for line in _git(repo, "rev-list", "--reverse", "--parents", f"{base}..{y}").splitlines():
        sha, *parents = line.split()
        commits.append({"sha": sha, "parents": [{"sha": p} for p in parents]})
    binary = {line.split("\t")[2] for line in _git(repo, "diff", "--numstat", base, y).splitlines()
              if line.startswith("-\t-\t")}
    files = []
    for line in _git(repo, "diff", "--raw", "--no-abbrev", "--no-renames", base, y).splitlines():
        meta, name = line.split("\t", 1)
        _, _, old, new, letter = meta.split()
        entry = {"filename": name, "status": {"A": "added", "D": "removed"}.get(letter, "modified"),
                 "sha": new if letter != "D" else old}
        # GitHub sends no patch for a binary file, nor for a text file too
        # large to show.
        size = int(_git(repo, "cat-file", "-s", entry["sha"])) if letter != "D" else 0
        if name not in binary and size <= LARGE_TEXT:
            entry["patch"] = "@@"
        files.append(entry)
    return {"status": status, "ahead_by": ahead, "behind_by": behind, "total_commits": ahead,
            "merge_base_commit": {"sha": base}, "commits": commits, "files": files}
def git_diff(repo, argv):
    spec = next(part for part in argv.split() if "/compare/" in part).split("/compare/", 1)[1]
    x, y = spec.split("...", 1)
    base = _git(repo, "merge-base", x, y)
    return _sp.run(["git", "diff", "--no-renames", "--full-index", base, y], cwd=repo,
                   capture_output=True, text=True, check=True).stdout
LARGE_TEXT = 100_000
def git_blob(repo, argv):
    import base64 as _b64
    sha = next(part for part in argv.split() if "/git/blobs/" in part).rsplit("/", 1)[1]
    data = _sp.run(["git", "cat-file", "blob", sha], cwd=repo, capture_output=True, check=True).stdout
    return {"sha": sha, "encoding": "base64", "content": _b64.b64encode(data).decode(),
            "size": len(data)}
def git_raw(repo, argv, short=0):
    # raw.githubusercontent.com/<owner>/<repo>/<commit>/<path>, honouring Range
    # as that host does (the API ignores it).
    from urllib.parse import unquote
    url = next(part for part in argv.split() if "raw.githubusercontent.com/" in part)
    commit, path = url.split("/", 6)[5:7]
    data = _sp.run(["git", "show", f"{commit}:{unquote(path)}"], cwd=repo, capture_output=True,
                   check=True).stdout
    end = int(argv.split("Range: bytes=0-", 1)[1].split()[0])
    body = data[:end + 1]
    body = body[:len(body) - short] if short else body
    head = (f"HTTP/2.0 206 Partial Content\r\nContent-Range: bytes 0-{min(end, len(data) - 1)}"
            f"/{len(data)}\r\nContent-Length: {len(body)}\r\n\r\n")
    return head.encode() + body
def git_ref(repo, argv):
    name = next(part for part in argv.split() if "/git/ref/heads/" in part).split(
        "/git/ref/heads/", 1)[1]
    sha = _git(repo, "rev-parse", f"refs/heads/{name}")
    return {"ref": f"refs/heads/{name}", "object": {"sha": sha, "type": "commit"}}
def git_trees(repo, argv):
    import re as _re
    found = {}
    for alias, expression in _re.findall(r'(d\d+):object\(expression:("(?:[^"\\]|\\.)*")\)', argv):
        commit, _, directory = json.loads(expression).partition(":")
        listing = _sp.run(["git", "ls-tree", f"{commit}:{directory}" if directory else commit],
                          cwd=repo, capture_output=True, text=True)
        if listing.returncode != 0:
            found[alias] = None
            continue
        entries = []
        for line in listing.stdout.splitlines():
            meta, name = line.split("\t", 1)
            entries.append({"name": name, "mode": int(meta.split()[0], 8)})
        found[alias] = {"entries": entries}
    return {"data": {"repository": found}}
"""


class ReviewBeforeArm(unittest.TestCase):
    """A landing needs a verdict naming the exact head, through the installed guard.

    Each case runs the guard as ghapp does: installed names, a real
    subprocess, and a fake native gh answering from live captures. Its
    answers are matched in order by a substring of the argv; a paginated
    answer serves every page only when the request carries ``--paginate``.
    """

    def setUp(self) -> None:
        self.root = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.root, True)
        self.guards = self.root / "guards"
        self.guards.mkdir()
        shutil.copy(SCRIPT, self.guards / "queue-arm-guard")
        shutil.copy(REMOVAL, self.guards / "queue-removal-guard")

    def install(self, answers: list[tuple[str, dict[str, Any]]]) -> pathlib.Path:
        table = self.root / "answers.json"
        table.write_text(json.dumps(answers), encoding="utf-8")
        fake = self.root / "gh"
        fake.write_text(
            f"#!{sys.executable}\n"
            "import json, sys\n"
            + GIT_COMPARE +
            f"answers = json.load(open({str(table)!r}))\n"
            "argv = ' '.join(sys.argv[1:])\n"
            f"open({str(self.root / 'calls')!r}, 'a').write(argv + '\\n')\n"
            "for needle, answer in answers:\n"
            "    if needle not in argv:\n"
            "        continue\n"
            "    if 'git_ref' in answer:\n"
            "        sys.stdout.write(json.dumps(git_ref(answer['git_ref'], argv))); sys.exit(0)\n"
            "    if 'git_tree' in answer:\n"
            "        sys.stdout.write(json.dumps(git_trees(answer['git_tree'], argv))); sys.exit(0)\n"
            "    if 'git_raw' in answer:\n"
            "        sys.stdout.buffer.write(git_raw(answer['git_raw'], argv, answer.get('short', 0))); sys.exit(0)\n"
            "    if 'git_blob' in answer:\n"
            "        sys.stdout.write(json.dumps(git_blob(answer['git_blob'], argv))); sys.exit(0)\n"
            "    if 'git' in answer and 'vnd.github.diff' in argv:\n"
            "        sys.stdout.write(git_diff(answer['git'], argv)); sys.exit(0)\n"
            "    if 'git' in answer:\n"
            "        sys.stdout.write(json.dumps(git_compare(answer['git'], argv))); sys.exit(0)\n"
            "    if 'error' in answer:\n"
            "        sys.stderr.write(answer['error'] + '\\n'); sys.exit(1)\n"
            "    if 'pages' in answer:\n"
            "        pages = answer['pages'] if '--paginate' in sys.argv else answer['pages'][:1]\n"
            "        sys.stdout.write(json.dumps(pages if '--slurp' in sys.argv else pages[0])); sys.exit(0)\n"
            "    if 'text' in answer:\n"
            "        sys.stdout.write(answer['text']); sys.exit(0)\n"
            "    sys.stdout.write(json.dumps(answer['json'])); sys.exit(0)\n"
            "sys.stderr.write('unexpected gh call: ' + argv + '\\n'); sys.exit(3)\n",
            encoding="utf-8",
        )
        fake.chmod(fake.stat().st_mode | stat.S_IXUSR)
        return fake

    def case(self, prefix: str, *, graphql: Any = None, comments: Any = None,
             reviews: Any = None, config: str | None = None, queue: bool = True,
             extra: list[tuple[str, dict[str, Any]]] | None = None) -> list[tuple[str, dict[str, Any]]]:
        config_answer = {"error": "gh: Not Found (HTTP 404)"} if config is None else {"text": config}
        return [
            # The deciding APPROVE comment's GraphQL edit history: never edited.
            ("lastEditedAt", {"json": {"data": {"node": {"lastEditedAt": None}}}}),
            ("contents/.shipyard/config.toml", config_answer),
            ("mergeQueue(branch", {"json": {"data": {"repository": {
                "mergeQueue": {"id": "MQ_1"} if queue else None}}}}),
            *(extra or []),
            # The base-change timeline: never retargeted.
            ("BASE_REF_CHANGED_EVENT", {"json": NO_BASE_CHANGES}),
            ("graphql", {"json": graphql if graphql is not None
                         else review_fixture(f"{prefix}-graphql.json")}),
            ("/reviews", {"pages": reviews if reviews is not None
                          else review_fixture(f"{prefix}-reviews.json")}),
            ("/comments", {"pages": comments if comments is not None
                           else review_fixture(f"{prefix}-comments.json")}),
            ("/pulls/", {"json": review_fixture(f"{prefix}-pull.json")}),
        ]

    def run_guard(self, argv: list[str], answers: list[tuple[str, dict[str, Any]]],
                  repo: str, host: str | None = "1", timeout: float | None = None,
                  **env: str) -> subprocess.CompletedProcess:
        fake = self.install(answers)
        environment = {"PATH": "/usr/bin:/bin", "GHAPP_REAL_GH": str(fake), "GH_REPO": repo,
                       "SHIPYARD_GHAPP_GUARDS_DIR": str(self.guards), "HOME": str(self.root),
                       # The carry's git check never reaches the network.
                       "SHIPYARD_CARRY_MIRROR_REMOTE": "off"}
        if host is not None:
            environment["SHIPYARD_REVIEW_BEFORE_ARM"] = host
        environment.update(env)
        return subprocess.run(
            [sys.executable, str(self.guards / "queue-arm-guard"), *argv],
            env=environment, capture_output=True, text=True, check=False,
            stdin=subprocess.DEVNULL, timeout=timeout,
        )

    def nonce(self, *purposes: str) -> dict[str, str]:
        return issue_nonce(self.root / "nonces", *purposes)

    def arm(self, number: int, repo: str, answers: list[tuple[str, dict[str, Any]]],
            bind: str | None = None, **kwargs: Any) -> subprocess.CompletedProcess:
        head = bind or review_fixture(
            {513: "tartci-513", 511: "tartci-511", 490: "tartci-490", 784: "shipyard-784"}[number]
            + "-pull.json")["head"]["sha"]
        return self.run_guard(["pr", "merge", str(number), "--auto", "--match-head-commit", head],
                              answers, repo, **kwargs)

    def calls(self) -> str:
        return (self.root / "calls").read_text(encoding="utf-8")

    def ledger(self) -> list[dict[str, Any]]:
        path = self.root / ".local" / "state" / "shipyard" / "queue-arms.jsonl"
        if not path.is_file():
            return []
        return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]

    def approved_784(self, **kwargs: Any) -> list[tuple[str, dict[str, Any]]]:
        return self.case("shipyard-784", graphql=opened(review_fixture("shipyard-784-graphql.json")),
                         **kwargs)

    def test_no_verdict_is_refused(self) -> None:
        result = self.arm(513, "danielraffel/tartci", self.case("tartci-513"))
        self.assertEqual(result.returncode, 1, result.stderr)
        head = review_fixture("tartci-513-pull.json")["head"]["sha"]
        self.assertIn(f"no reviewer verdict names head {head[:12]}", result.stderr)
        self.assertIn(f"`verdict: APPROVE head:{head}` or `reviewed: {head}`", result.stderr)
        self.assertIn("from the fleet App (a `ghapp` verdict comment), or a human the base "
                      "lists in `[auto_merge] human_reviewers`", result.stderr)

    def test_a_verdict_on_an_older_head_is_refused(self) -> None:
        result = self.arm(511, "danielraffel/tartci", self.case("tartci-511", extra=[
            ("compare/", {"error": "gh: Not Found (HTTP 404)"})]))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("no reviewer verdict names head 52eda5490844", result.stderr)
        self.assertIn("The latest verdict names another head: `APPROVE head:0d7179d1", result.stderr)
        self.assertIn("The approval of 0d7179d1", result.stderr)

    def test_a_hold_naming_the_head_is_refused(self) -> None:
        result = self.arm(490, "danielraffel/tartci", self.case("tartci-490"))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("a HOLD naming head 82eeaab8a6bd makes it un-approvable", result.stderr)

    def held_784(self, *names: str, total: int | None = None
                 ) -> list[tuple[str, dict[str, Any]]]:
        return self.case("shipyard-784", graphql=labelled(
            opened(review_fixture("shipyard-784-graphql.json")), *names, total=total))

    def test_a_hold_label_refuses_an_approved_head_with_no_override(self) -> None:
        # vellum#883: `shipyard:hold` was added and the head was still landed.
        for label in ("shipyard:hold", "Shipyard:Hold", "shipyard:no-auto-merge",
                      "owner-decision", "superseded", "PARKED/linux"):
            with self.subTest(label=label):
                result = self.arm(784, "danielraffel/Shipyard", self.held_784("bug", label),
                                  GHAPP_ALLOW_QUEUE_REARM="1")
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("queue-arm-guard: refusing to arm or merge a held pull request: "
                              f"PR #784: it carries the hold label `{label}`", result.stderr)
        # Control: the same approved head with an ordinary label lands.
        result = self.arm(784, "danielraffel/Shipyard", self.held_784("bug"))
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_labels_that_cannot_all_be_read_refuse(self) -> None:
        result = self.arm(784, "danielraffel/Shipyard", self.held_784("bug", total=101))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("not all of its labels could be read", result.stderr)

    def test_missing_or_null_labels_refuse(self) -> None:
        # The query always asks for labels, so an answer without them is
        # unreadable, never "no labels": the jump reads it the same way.
        for drop in (True, False):
            with self.subTest(missing=drop):
                graphql = opened(review_fixture("shipyard-784-graphql.json"))
                pr = graphql["data"]["repository"]["pullRequest"]
                if drop:
                    del pr["labels"]
                else:
                    pr["labels"] = None
                result = self.arm(784, "danielraffel/Shipyard",
                                  self.case("shipyard-784", graphql=graphql))
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("PR #784: its labels could not be read", result.stderr)

    def test_a_verdict_naming_the_head_is_allowed(self) -> None:
        # The App's APPROVE on the App's own PR counts: the author is the
        # shared fleet identity, so the two are not distinguishable.
        result = self.arm(784, "danielraffel/Shipyard", self.approved_784())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("repos/danielraffel/Shipyard/issues/784/comments", self.calls())
        self.assertIn("contents/.shipyard/config.toml?ref=main", self.calls())

    def test_a_hold_after_the_approve_is_refused(self) -> None:
        pages = review_fixture("shipyard-784-comments.json")
        approve = next(c for c in pages[0] if c["id"] == APPROVE_784_COMMENT)
        pages[0].append(comment_like(
            approve, id=approve["id"] + 1, created_at="2026-10-12T16:00:00Z",
            body=f"Delta review.\n\nverdict: HOLD head:{HEAD_784}"))
        result = self.arm(784, "danielraffel/Shipyard", self.approved_784(comments=pages))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("a HOLD naming head fd0e94e25f44 makes it un-approvable", result.stderr)
        self.assertIn("2026-10-12T16:00:00Z", result.stderr)

    def test_a_hold_on_a_later_page_refuses(self) -> None:
        # Comments arrive 100 per page; the HOLD that decides may be on the last.
        pages = review_fixture("shipyard-784-comments.json")
        approve = next(c for c in pages[0] if c["id"] == APPROVE_784_COMMENT)
        hold = comment_like(approve, id=approve["id"] + 1, created_at="2026-10-12T16:00:00Z",
                            body=f"verdict: HOLD head:{HEAD_784}")
        filler = [comment_like(approve, id=approve["id"] + 10 + n, body="noted")
                  for n in range(100 - len(pages[0]))]
        result = self.arm(784, "danielraffel/Shipyard",
                          self.approved_784(comments=[pages[0] + filler, [hold]]))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("makes it un-approvable", result.stderr)
        self.assertIn("--paginate", self.calls())

    def test_a_drive_by_account_cannot_approve(self) -> None:
        pages = review_fixture("tartci-513-comments.json")
        head = review_fixture("tartci-513-pull.json")["head"]["sha"]
        template = pages[0][0]
        drive_by = comment_like(
            template, id=1, created_at="2026-10-12T23:00:00Z",
            user={"login": "some-random-github-user", "type": "User"},
            author_association="NONE", body=f"verdict: APPROVE head:{head}")
        result = self.arm(513, "danielraffel/tartci",
                          self.case("tartci-513", comments=[pages[0] + [drive_by]]))
        self.assertEqual(result.returncode, 1, result.stderr)
        # Control: the same comment from a collaborator the base lists in
        # human_reviewers approves; unlisted, it does not.
        trusted = comment_like(drive_by, user={"login": "fable-graph", "type": "User"},
                               author_association="COLLABORATOR")
        result = self.arm(513, "danielraffel/tartci",
                          self.case("tartci-513", comments=[pages[0] + [trusted]],
                                    config='[auto_merge]\nhuman_reviewers = ["fable-graph"]\n'))
        self.assertEqual(result.returncode, 0, result.stderr)
        result = self.arm(513, "danielraffel/tartci",
                          self.case("tartci-513", comments=[pages[0] + [trusted]]))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("ignored the approval of fable-graph", result.stderr)

    def test_the_request_must_bind_the_approved_head(self) -> None:
        unbound = self.run_guard(["pr", "merge", "784", "--auto"], self.approved_784(),
                                 "danielraffel/Shipyard")
        self.assertEqual(unbound.returncode, 1, unbound.stderr)
        self.assertIn("does not bind the head it lands", unbound.stderr)
        stale = self.arm(784, "danielraffel/Shipyard", self.approved_784(), bind=HOLD_784)
        self.assertEqual(stale.returncode, 1, stale.stderr)
        self.assertIn("binds cb5c1f796dac, but the head is fd0e94e25f44", stale.stderr)

    def fixes(self, stderr: str) -> list[dict[str, Any]]:
        prefix = "queue-arm-guard: fix: "
        return [json.loads(line[len(prefix):]) for line in stderr.splitlines()
                if line.startswith(prefix)]

    def test_every_review_refusal_says_what_to_do_next(self) -> None:
        head = review_fixture("tartci-513-pull.json")["head"]["sha"]
        unreviewed = self.arm(513, "danielraffel/tartci", self.case("tartci-513"))
        self.assertEqual(unreviewed.returncode, 1, unreviewed.stderr)
        [fix] = self.fixes(unreviewed.stderr)
        self.assertEqual(set(fix), {"what", "evidence", "cause", "command",
                                    "safe_to_auto_apply", "verify"})
        self.assertEqual(fix["cause"], "unreviewed")
        self.assertEqual(fix["evidence"], "https://github.com/danielraffel/tartci/pull/513")
        self.assertIn(f"`verdict: APPROVE head:{head}`", fix["command"])
        self.assertIs(fix["safe_to_auto_apply"], False, "approving is the reviewer's act")
        self.assertIn(head, fix["verify"])
        unbound = self.run_guard(["pr", "merge", "784", "--auto"], self.approved_784(),
                                 "danielraffel/Shipyard")
        [fix] = self.fixes(unbound.stderr)
        self.assertEqual(fix["cause"], "unbound")
        live = review_fixture("shipyard-784-pull.json")["head"]["sha"]
        self.assertIn(f"--match-head-commit {live}", fix["command"])
        self.assertIs(fix["safe_to_auto_apply"], False)
        self.assertIn("on the REST merge.", unbound.stderr)
        self.assertNotIn("Post the verdict", unbound.stderr)
        # An allowed landing prints no fix.
        pages = review_fixture("tartci-513-comments.json")
        verdict = comment_like(pages[0][0], id=2, created_at="2026-10-12T23:00:00Z",
                               body=f"verdict: APPROVE head:{head}")
        allowed = self.arm(513, "danielraffel/tartci",
                           self.case("tartci-513", comments=[pages[0] + [verdict]]))
        self.assertEqual(allowed.returncode, 0, allowed.stderr)
        self.assertEqual(self.fixes(allowed.stderr), [])

    def test_review_is_on_by_default_and_off_only_by_the_opt_out_file(self) -> None:
        # On by default, and nothing in the environment turns it off.
        for host in ("0", None):
            result = self.arm(513, "danielraffel/tartci", self.case("tartci-513"), host=host)
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn("/comments", self.calls())
            (self.root / "calls").unlink()
        # Anything but a written opt-out record keeps review on.
        opt_out = self.guards / "review-before-arm.opt-out"
        for junk in ("", "lab host", '{"reason": "lab host"}', '["lab host"]'):
            opt_out.write_text(junk, encoding="utf-8")
            result = self.arm(513, "danielraffel/tartci", self.case("tartci-513"), host=None)
            self.assertEqual(result.returncode, 1, (junk, result.stderr))
            (self.root / "calls").unlink()
        opt_out.unlink()
        opt_out.mkdir()
        result = self.arm(513, "danielraffel/tartci", self.case("tartci-513"), host=None)
        self.assertEqual(result.returncode, 1, result.stderr)
        (self.root / "calls").unlink()
        opt_out.rmdir()
        opt_out.write_text(OPT_OUT_RECORD, encoding="utf-8")
        result = self.arm(513, "danielraffel/tartci", self.case("tartci-513"), host=None)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("/comments", self.calls())
        self.assertIn("review before arm is OFF on this host", result.stderr)
        self.assertIn("lab host", result.stderr)
        self.assertEqual([entry["review"] for entry in self.ledger()],
                         ["on"] * 7 + ["off: lab host"])

    def test_off_reads_nothing_even_with_a_config_this_python_cannot_parse(self) -> None:
        # Off must be inert on any Python, including one without tomllib, and
        # whatever the base config says: the review reads nothing at all.
        on = "[auto_merge]\narm_requires_head_approval = true\n[validation\n"
        (self.guards / "review-before-arm.opt-out").write_text(OPT_OUT_RECORD, encoding="utf-8")
        for host in ("0", None):
            result = self.arm(513, "danielraffel/tartci", self.case("tartci-513", config=on),
                              host=host)
            self.assertEqual(result.returncode, 0, result.stderr)
            calls = self.calls()
            # Only the tier rule, which review cannot switch off, reads the
            # base config, once, and parses it only when it names tiered checks.
            self.assertEqual(calls.count("contents/.shipyard/config.toml"), 1, calls)
            self.assertNotIn("/comments", calls)
            self.assertNotIn("/pulls/513", calls)
            (self.root / "calls").unlink()

    def test_a_repository_outside_the_list_with_no_setting_is_not_checked(self) -> None:
        graphql = copy.deepcopy(review_fixture("tartci-513-graphql.json"))
        graphql["data"]["repository"]["pullRequest"]["repository"]["nameWithOwner"] = "someone/else"
        result = self.arm(513, "someone/else", self.case("tartci-513", graphql=graphql))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("/comments", self.calls())

    @unittest.skipUnless(sys.version_info >= (3, 11), "reading the base config needs tomllib")
    def test_the_base_config_decides_over_the_default(self) -> None:
        off = "[auto_merge]\narm_requires_head_approval = false\n"
        result = self.arm(513, "danielraffel/tartci", self.case("tartci-513", config=off))
        self.assertEqual(result.returncode, 0, result.stderr)
        graphql = copy.deepcopy(review_fixture("tartci-513-graphql.json"))
        graphql["data"]["repository"]["pullRequest"]["repository"]["nameWithOwner"] = "someone/else"
        on = "[auto_merge]\narm_requires_head_approval = true\nreviewer_identities = [\"fable-graph\"]\n"
        result = self.arm(513, "someone/else", self.case("tartci-513", graphql=graphql, config=on),
                          host="1")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("from one of fable-graph", result.stderr)

    def test_a_config_that_does_not_parse_refuses(self) -> None:
        broken = "[auto_merge\narm_requires_head_approval = false\n"
        result = self.arm(513, "danielraffel/tartci", self.case("tartci-513", config=broken))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("cannot read what its review requires", result.stderr)

    def overrides(self) -> list[dict[str, Any]]:
        path = self.guards / "overrides.jsonl"
        if not path.is_file():
            return []
        return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]

    def test_the_review_rule_has_no_override(self) -> None:
        for env in ({}, {"CLAUDECODE": "1"}, {"GHAPP_ALLOW_UNREVIEWED_ARM_REASON": "read it"}):
            with self.subTest(env=env):
                result = self.arm(513, "danielraffel/tartci", self.case("tartci-513"),
                                  GHAPP_ALLOW_UNREVIEWED_ARM="1", SHIPYARD_AGENT_ID="agent-o",
                                  **env)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("GHAPP_ALLOW_UNREVIEWED_ARM=1 is not honoured", result.stderr)
                self.assertIn("refusing to arm or merge an unreviewed head", result.stderr)
                self.assertNotIn("--arm", result.stderr)
                audit = self.overrides()[-1]
                self.assertEqual(audit["override"], "GHAPP_ALLOW_UNREVIEWED_ARM")
                self.assertEqual(audit["honoured"], False)
                # The row says which process wrote it (the sandbox audit relies on it).
                self.assertEqual(audit["agent"], "agent-o")
                self.assertIn("no reviewer verdict names head", audit["refusal"])
                self.assertEqual(self.ledger()[-1]["verdict"], "refused")

    def test_the_queue_override_never_stands_in_for_a_review(self) -> None:
        # A queue refusal (armed, not yet queued) the operator overrides,
        # on a head nobody reviewed: still refused.
        graphql = copy.deepcopy(review_fixture("tartci-513-graphql.json"))
        graphql["data"]["repository"]["pullRequest"]["autoMergeRequest"] = {
            "enabledAt": "2026-10-12T22:00:00Z"}
        answers = self.case("tartci-513", graphql=graphql)
        refused = self.arm(513, "danielraffel/tartci", answers, host="0")
        self.assertEqual(refused.returncode, 1, refused.stderr)
        self.assertIn("is already armed since", refused.stderr)
        result = self.arm(513, "danielraffel/tartci", answers, GHAPP_ALLOW_QUEUE_REARM="1")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("refusing to arm or merge an unreviewed head", result.stderr)
        # Control: with a verdict on the head the queue override lands it.
        head = review_fixture("tartci-513-pull.json")["head"]["sha"]
        pages = review_fixture("tartci-513-comments.json")
        verdict = comment_like(pages[0][0], id=2, created_at="2026-10-12T23:00:00Z",
                               body=f"verdict: APPROVE head:{head}")
        answers = self.case("tartci-513", graphql=graphql, comments=[pages[0] + [verdict]])
        result = self.arm(513, "danielraffel/tartci", answers, GHAPP_ALLOW_QUEUE_REARM="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("GHAPP_ALLOW_QUEUE_REARM=1 overrides a refusal", result.stderr)

    def test_an_ambiguous_request_is_refused_whatever_is_overridden(self) -> None:
        argv = ["api", "graphql", "--input", "-"]
        for env in ({"GHAPP_ALLOW_QUEUE_REARM": "1"},
                    {"GHAPP_ALLOW_QUEUE_REARM": "1", "GHAPP_ALLOW_UNREVIEWED_ARM": "1"}):
            with self.subTest(env=env):
                result = self.run_guard(argv, [], "danielraffel/tartci", **env)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("it names no head, so its review cannot be checked",
                              result.stderr)

    def test_an_unreadable_review_trail_refuses(self) -> None:
        answers = self.case("tartci-513", extra=[("/comments", {"error": "HTTP 502"})])
        result = self.arm(513, "danielraffel/tartci", answers)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("cannot read what its review requires", result.stderr)

    # Direct merges: on a queue-less base a merge is the landing path.

    def merge_paths(self, head: str) -> dict[str, list[str]]:
        body = self.root / "merge.json"
        body.write_text(json.dumps({"sha": head, "merge_method": "merge"}), encoding="utf-8")
        mutation = ("query=mutation{mergePullRequest(input:{pullRequestId:\"PR_784\","
                    f"expectedHeadOid:\"{head}\"}}){{pullRequest{{number}}}}}}")
        return {
            "pr merge": ["pr", "merge", "784", "--merge", "--match-head-commit", head],
            "pr merge --admin": ["pr", "merge", "784", "--admin", "--match-head-commit", head],
            "REST -f sha": ["api", "-X", "PUT", "repos/danielraffel/Shipyard/pulls/784/merge",
                            "-f", f"sha={head}"],
            "REST --input": ["api", "-X", "PUT", "repos/danielraffel/Shipyard/pulls/784/merge",
                             "--input", str(body)],
            "mergePullRequest": ["api", "graphql", "-f", mutation],
        }

    def test_direct_merges_need_the_verdict_too(self) -> None:
        pages = review_fixture("shipyard-784-comments.json")
        approve = next(c for c in pages[0] if c["id"] == APPROVE_784_COMMENT)
        held = [pages[0] + [comment_like(approve, id=approve["id"] + 1,
                                         created_at="2026-10-12T16:00:00Z",
                                         body=f"verdict: HOLD head:{HEAD_784}")]]
        for path, argv in self.merge_paths(HEAD_784).items():
            with self.subTest(path=path):
                allowed = self.run_guard(argv, self.approved_784(queue=False), "danielraffel/Shipyard")
                self.assertEqual(allowed.returncode, 0, allowed.stderr)
                refused = self.run_guard(argv, self.approved_784(queue=False, comments=held),
                                         "danielraffel/Shipyard")
                self.assertEqual(refused.returncode, 1, refused.stderr)
                self.assertIn("makes it un-approvable", refused.stderr)

    def test_direct_merges_must_bind_the_approved_head(self) -> None:
        for path, argv in self.merge_paths(HOLD_784).items():
            with self.subTest(path=path):
                stale = self.run_guard(argv, self.approved_784(queue=False), "danielraffel/Shipyard")
                self.assertEqual(stale.returncode, 1, stale.stderr)
                self.assertIn("binds cb5c1f796dac, but the head is fd0e94e25f44", stale.stderr)
        unbound = {
            "pr merge": ["pr", "merge", "784", "--merge"],
            "REST": ["api", "-X", "PUT", "repos/danielraffel/Shipyard/pulls/784/merge"],
            "mergePullRequest": ["api", "graphql", "-f",
                                 "query=mutation{mergePullRequest(input:{pullRequestId:\"PR_784\"})"
                                 "{pullRequest{number}}}"],
        }
        for path, argv in unbound.items():
            with self.subTest(path=path):
                result = self.run_guard(argv, self.approved_784(queue=False), "danielraffel/Shipyard")
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("does not bind the head it lands", result.stderr)

    def test_a_read_of_the_merge_endpoint_is_not_a_merge(self) -> None:
        result = self.run_guard(["api", "repos/danielraffel/Shipyard/pulls/784/merge"], [],
                                "danielraffel/Shipyard")
        self.assertEqual(result.returncode, 0, result.stderr)

    # A merge-only update of an approved head, over real crafted git histories
    # (the cases of the reviewer's carry_probe.sh).

    def carry_answers(self, history: "CarryHistory", head: str, comments: list | None = None,
                      config: str | None = None, queue: bool = False
                      ) -> list[tuple[str, dict[str, Any]]]:
        graphql = opened(review_fixture("shipyard-784-graphql.json"))
        graphql["data"]["repository"]["pullRequest"]["headRefOid"] = head
        pull = copy.deepcopy(review_fixture("shipyard-784-pull.json"))
        pull["head"]["sha"] = head
        approve = next(c for c in review_fixture("shipyard-784-comments.json")[0]
                       if c["id"] == APPROVE_784_COMMENT)
        trail = comments if comments is not None else [comment_like(
            approve, created_at=recent(2), body=self.approval_body(history))]
        answers = self.case("shipyard-784", graphql=graphql, queue=False, comments=[trail],
                            config=config)
        answers.insert(0, ("compare/", {"git": str(history.path)}))
        answers.insert(0, ("/git/ref/heads/", {"git_ref": str(history.path)}))
        # Whether the base has a merge queue (base_has_merge_queue).
        answers.insert(0, ("mergeQueue(branch", {"json": {"data": {"repository": {
            "mergeQueue": {"id": "MQ_1"} if queue else None}}}}))
        answers.insert(0, ("/git/blobs/", {"git_blob": str(history.path)}))
        answers.insert(0, ("raw.githubusercontent.com", {"git_raw": str(history.path)}))
        answers.insert(0, ("object(expression:", {"git_tree": str(history.path)}))
        return [(needle, {"json": pull}) if needle == "/pulls/" else (needle, answer)
                for needle, answer in answers]

    @staticmethod
    def approval_body(history: "CarryHistory", review_base: str | None = None) -> str:
        """An approval of the history's approved head, recording the base its
        review was shown (``review_base``, else the history's own)."""
        return ("reviewer: infra-review2\n"
                "session: infra-review2 (team-lead team, agent infra-review2, host m3)\n"
                f"review-base: {review_base or history.review_base}\n"
                f"verdict: APPROVE head:{history.approved}")

    def mirror_env(self, history: "CarryHistory") -> dict[str, str]:
        """The carry's git mirror, fetching from the history's repository."""
        return {"SHIPYARD_CARRY_MIRROR_REMOTE": str(history.path),
                "SHIPYARD_CARRY_MIRROR_DIR": str(self.root / "mirrors")}

    def land(self, history: "CarryHistory", head: str, comments: list | None = None,
             config: str | None = None, queue: bool = False,
             **env: str) -> subprocess.CompletedProcess:
        """Land ``head`` with the carry's git mirror fetching from the
        history's own repository (``env`` overrides)."""
        mirror = self.mirror_env(history)
        mirror.update(env)
        return self.run_guard(["pr", "merge", "784", "--merge", "--match-head-commit", head],
                              self.carry_answers(history, head, comments, config, queue),
                              "danielraffel/Shipyard", **mirror)

    # The carry's merge base must be on the base's first-parent history.

    def test_a_revert_of_a_sibling_that_lands_by_a_merge_commit_does_not_carry(self) -> None:
        # The pull request is built on an unlanded sibling that adds the guard
        # line, and reverts it: against the base at review time it shows only
        # feature.txt. The sibling then lands by a merge commit, the merge
        # base moves to the sibling, and every listing drops the revert, so
        # merging the base would land the guard's removal unreviewed.
        history = AbsorbedHistory(self.root / "repo", revert=True, base_edits_guard=False)
        self.assertEqual(history.review_files, ["feature.txt"])
        head = history.merge()
        self.assertNotIn("authorized", history.git("show", f"{head}:guard.c"))
        self.assertIn("authorized", history.git("show", "main:guard.c"))
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("is not on", result.stderr)
        self.assertIn("first-parent history", result.stderr)
        self.assertEqual(self.logged_carries(), [])

    def test_a_stacked_pull_request_whose_parent_lands_by_a_merge_commit_does_not_carry(
            self) -> None:
        # The honest stacked case pays for the rule: its merge base is the
        # landed parent's own commit, off the base's first-parent history.
        history = AbsorbedHistory(self.root / "repo", revert=False, base_edits_guard=False)
        result = self.land(history, history.merge())
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("first-parent history", result.stderr)

    def test_a_head_built_on_a_queued_siblings_merge_commit_does_not_carry(self) -> None:
        # A sibling S is in the merge queue as Q (the base plus S). The pull
        # request is built on Q, reverts S and adds feature.txt; its review
        # against the base shows feature.txt alone. The queue then
        # fast-forwards the base to Q, so Q and every merge base are on the
        # base's first-parent history, and a merge of the base would land the
        # revert of S unreviewed.
        history = AbsorbedHistory(self.root / "repo", revert=False, base_edits_guard=False,
                                  queued=True)
        self.assertEqual(history.review_files, ["feature.txt"])
        queued = history.git("rev-parse", "queue")
        self.assertEqual(history.git("merge-base", history.approved, "main"), queued)
        head = history.merge()
        self.assertNotIn("authorized", history.git("show", f"{head}:guard.c"))
        self.assertIn("authorized", history.git("show", "main:guard.c"))
        result = self.land(history, head, queue=True)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"the merge base {queued[:12]} of {history.approved[:12]}", result.stderr)
        self.assertIn(f"is newer than the review base {history.review_base[:12]}", result.stderr)
        self.assertEqual(self.logged_carries(), [])
        # Control: reviewed after the queue landed, against Q, it carries.
        approve = self.approve_with(history, "")
        approve[0]["body"] = self.approval_body(history, review_base=queued)
        carried = self.land(history, head, approve, queue=True)
        self.assertEqual(carried.returncode, 0, carried.stderr)

    def test_a_base_without_a_merge_queue_needs_a_review_base_too(self) -> None:
        # A queue turned off (or reading as off) after a queued commit landed
        # leaves that commit on the first-parent history, so an approval
        # without a review base refuses on every base.
        history = CarryHistory(self.root / "repo")
        head = history.merge()
        approve = self.approve_with(history, "")
        approve[0]["body"] = f"verdict: APPROVE head:{history.approved}"
        for queue in (False, True):
            with self.subTest(queue=queue):
                refused = self.land(history, head, approve, queue=queue)
                self.assertEqual(refused.returncode, 1, refused.stderr)
                self.assertIn("the approval records no review base", refused.stderr)
        self.assertEqual(self.logged_carries(), [])
        # Control: the same approval recording its review base carries.
        carried = self.land(history, head, queue=False)
        self.assertEqual(carried.returncode, 0, carried.stderr)

    def test_a_queued_siblings_revert_without_a_review_base_does_not_carry_once_the_queue_is_off(
            self) -> None:
        # The sibling landed through the queue (Q is now on main's first-parent
        # history), the queue then reads as off, and the approval of the head
        # built on Q that reverts the sibling recorded no review base.
        history = AbsorbedHistory(self.root / "repo", revert=False, base_edits_guard=False,
                                  queued=True)
        head = history.merge()
        approve = self.approve_with(history, "")
        approve[0]["body"] = f"verdict: APPROVE head:{history.approved}"
        result = self.land(history, head, approve, queue=False)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("the approval records no review base", result.stderr)
        self.assertEqual(self.logged_carries(), [])

    def test_text_quoted_above_the_signature_neither_forges_nor_cancels_the_review_base(
            self) -> None:
        history = AbsorbedHistory(self.root / "repo", revert=False, base_edits_guard=False,
                                  queued=True)
        queued = history.git("rev-parse", "queue")
        head = history.merge()
        sign = ("reviewer: infra-review2\n"
                "session: infra-review2 (team-lead team, agent infra-review2, host m3)\n")
        verdict = f"verdict: APPROVE head:{history.approved}"
        approve = self.approve_with(history, "")
        # Forged: the reviewer recorded no line; quoted text ending in a stamp
        # and Q sits flush above the signature, with the queue on and off.
        for quoted in (f"review-base: {queued}\n",
                       f"<!-- review-model-v1: provider=claude -->\nreview-base: {queued}\n",
                       f"reviewer: infra-review2\nreview-base: {queued}\n{verdict}\n"):
            for queue in (True, False):
                with self.subTest(quoted=quoted, queue=queue):
                    approve[0]["body"] = f"The PR description ends:\n{quoted}{sign}{verdict}"
                    forged = self.land(history, head, approve, queue=queue)
                    self.assertEqual(forged.returncode, 1, forged.stderr)
                    self.assertIn("the approval records no review base", forged.stderr)
        # Cancelled: the reviewer recorded the pre-Q base; quoted text naming Q
        # sits flush above the signature, and the queue now reads as off.
        approve[0]["body"] = (f"The PR description ends:\nreview-base: {queued}\n{sign}"
                              f"review-base: {history.review_base}\n{verdict}")
        cancelled = self.land(history, head, approve, queue=False)
        self.assertEqual(cancelled.returncode, 1, cancelled.stderr)
        self.assertIn(f"is newer than the review base {history.review_base[:12]}",
                      cancelled.stderr)
        self.assertEqual(self.logged_carries(), [])
        # Control: the reviewer's own line naming Q carries, with the queue on
        # and off, below the same quoted text.
        for queue in (True, False):
            with self.subTest(control=queue):
                approve[0]["body"] = (f"The PR description ends:\nreview-base: "
                                      f"{history.review_base}\n{sign}"
                                      f"review-base: {queued}\n{verdict}")
                carried = self.land(history, head, approve, queue=queue)
                self.assertEqual(carried.returncode, 0, carried.stderr)

    def test_a_review_base_off_the_first_parent_history_does_not_carry(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.merge()
        history.git("checkout", "-q", "-b", "aside", history.review_base)
        history.git("commit", "-q", "--allow-empty", "-m", "never on main")
        aside = history.git("rev-parse", "HEAD")
        approve = self.approve_with(history, "")
        approve[0]["body"] = self.approval_body(history, review_base=aside)
        result = self.land(history, head, approve, queue=True)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"the review base {aside[:12]} the approval recorded is not on main's "
                      "first-parent history", result.stderr)

    def test_a_review_base_that_is_not_an_ancestor_of_the_approved_head_does_not_carry(
            self) -> None:
        # A line naming the base tip after the queue landed (Q and a later
        # commit) puts Q below it, but no comparison of the head has that
        # merge base: the head does not contain the later commit.
        history = AbsorbedHistory(self.root / "repo", revert=False, base_edits_guard=False,
                                  queued=True)
        tip = history.git("rev-parse", "main")
        head = history.merge()
        approve = self.approve_with(history, "")
        approve[0]["body"] = self.approval_body(history, review_base=tip)
        result = self.land(history, head, approve, queue=True)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"the review base {tip[:12]} the approval recorded is not an ancestor "
                      f"of the approved head {history.approved[:12]}", result.stderr)
        self.assertEqual(self.logged_carries(), [])
        # Control: the merge base the reviewer's comparison had, Q, carries.
        approve[0]["body"] = self.approval_body(
            history, review_base=history.git("rev-parse", "queue"))
        carried = self.land(history, head, approve, queue=True)
        self.assertEqual(carried.returncode, 0, carried.stderr)

    def test_a_recorded_review_base_holds_when_the_queue_reads_as_off(self) -> None:
        # The sibling landed through the queue, then the queue was turned off
        # (or reads as off): the recorded review base still refuses the revert.
        history = AbsorbedHistory(self.root / "repo", revert=False, base_edits_guard=False,
                                  queued=True)
        queued = history.git("rev-parse", "queue")
        head = history.merge()
        result = self.land(history, head, queue=False)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"is newer than the review base {history.review_base[:12]}", result.stderr)
        self.assertEqual(self.logged_carries(), [])
        # Control: reviewed against Q, it carries with the queue off.
        approve = self.approve_with(history, "")
        approve[0]["body"] = self.approval_body(history, review_base=queued)
        carried = self.land(history, head, approve, queue=False)
        self.assertEqual(carried.returncode, 0, carried.stderr)

    def test_an_approval_without_a_review_base_does_not_carry(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.merge()
        approve = self.approve_with(history, "")
        approve[0]["body"] = f"verdict: APPROVE head:{history.approved}"
        result = self.land(history, head, approve, queue=True)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("the approval records no review base", result.stderr)
        # Control: the same approval recording its review base carries.
        carried = self.land(history, head, queue=True)
        self.assertEqual(carried.returncode, 0, carried.stderr)

    def test_a_mirror_remote_that_serves_another_tip_is_refused(self) -> None:
        # The tip is read from the mirror's remote; it must be the one GitHub
        # reports, or the environment could choose the history the check reads.
        history = CarryHistory(self.root / "repo")
        head = history.merge()
        other = self.root / "other.git"
        subprocess.run(["git", "clone", "-q", "--bare", str(history.path), str(other)],
                       check=True)
        for key in ("uploadpack.allowAnySHA1InWant", "uploadpack.allowFilter"):
            subprocess.run(["git", "-C", str(other), "config", key, "true"], check=True)
        tree = history.git("rev-parse", "main^{tree}")
        later = history.git("commit-tree", tree, "-p", "main", "-m", "a tip GitHub never saw")
        history.git("push", "-q", str(other), f"{later}:refs/heads/main", f"{head}:refs/heads/h")
        result = self.land(history, head, SHIPYARD_CARRY_MIRROR_REMOTE=str(other))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"the fetched tip of main, {later[:12]}, is not the", result.stderr)
        self.assertIn("GitHub reports", result.stderr)
        # Control: the same remote serving GitHub's tip carries.
        history.git("push", "-q", "-f", str(other), "main:refs/heads/main")
        shutil.rmtree(self.root / "mirrors")
        carried = self.land(history, head, SHIPYARD_CARRY_MIRROR_REMOTE=str(other))
        self.assertEqual(carried.returncode, 0, carried.stderr)

    def test_a_fifo_at_the_lock_path_is_refused_without_hanging(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.merge()
        owner = self.root / "mirrors" / "danielraffel"
        owner.mkdir(parents=True, mode=0o700)
        os.mkfifo(owner / "shipyard.lock")
        result = self.run_guard(
            ["pr", "merge", "784", "--merge", "--match-head-commit", head],
            self.carry_answers(history, head), "danielraffel/Shipyard", timeout=120,
            **self.mirror_env(history))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("cannot lock the mirror", result.stderr)

    def test_a_merge_of_a_landed_siblings_tip_does_not_carry(self) -> None:
        # The head merges the sibling's own tip, not the base. The sibling is
        # on the base, and on its own first-parent history so is the merge
        # base: only the base tip's first-parent history refuses it.
        history = AbsorbedHistory(self.root / "repo", revert=True, base_edits_guard=False)
        sibling = history.git("rev-parse", "sibling")
        tree = history.git("rev-parse", f"{history.approved}^{{tree}}")
        head = history.git("commit-tree", tree, "-p", history.approved, "-p", sibling,
                           "-m", "Merge branch 'main' into pr")
        self.assertNotIn("authorized", history.git("show", f"{head}:guard.c"))
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"merged parent {sibling[:12]} is not on main's first-parent history",
                      result.stderr)
        self.assertEqual(self.logged_carries(), [])

    def test_a_merge_of_a_landed_siblings_later_commit_does_not_carry(self) -> None:
        # The sibling adds the guard (S1) and then changes other.txt (S2); the
        # pull request is built on S1, reverts it and adds feature.txt. After
        # the sibling lands by a merge commit the head merges S2: the merge
        # base S1 is on S2's own first-parent history, but neither is on the
        # base's.
        history = AbsorbedHistory(self.root / "repo", revert=True, base_edits_guard=False,
                                  sibling_moves_on=True)
        s2 = history.git("rev-parse", "sibling")
        s1 = history.git("rev-parse", "sibling~1")
        self.assertEqual(history.git("merge-base", history.approved, s2), s1)
        history.git("checkout", "-q", "-B", "head", history.approved)
        history.git("merge", "-q", "--no-edit", "-m", "Merge branch 'main' into pr", s2)
        head = history.git("rev-parse", "HEAD")
        self.assertNotIn("authorized", history.git("show", f"{head}:guard.c"))
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"merged parent {s2[:12]} is not on main's first-parent history",
                      result.stderr)

    def test_a_criss_cross_with_one_merge_base_off_the_first_parent_history_does_not_carry(
            self) -> None:
        # The approved head and the base tip share two merge bases: base1, on
        # the base's first-parent history, and an older side commit off it. A
        # check of a lone merge base (base1) would carry.
        history = CarryHistory(self.root / "repo")
        base0 = history.git("rev-parse", "main~1")
        base1 = history.git("rev-parse", "main")
        history.git("checkout", "-q", "-b", "side", base0)
        subprocess.run(["git", "commit", "-q", "--allow-empty", "-m", "side"], cwd=history.path,
                       check=True, capture_output=True,
                       env={**os.environ, "GIT_AUTHOR_DATE": "2001-01-01T00:00:00Z",
                            "GIT_COMMITTER_DATE": "2001-01-01T00:00:00Z"})
        side = history.git("rev-parse", "HEAD")
        history.git("checkout", "-q", "main")
        history.git("merge", "-q", "--no-ff", "-m", "Merge side", "side")
        history.git("checkout", "-q", "-B", "pr", history.approved)
        history.git("merge", "-q", "--no-edit", "-m", "Merge base1", base1)
        history.git("merge", "-q", "--no-edit", "-m", "Merge side", side)
        history.approved = history.git("rev-parse", "HEAD")
        history.review_base = history.git("merge-base", history.approved, "main")
        self.assertEqual(sorted(history.git("merge-base", "--all", history.approved,
                                            "main").split()), sorted([base1, side]))
        self.assertEqual(history.git("merge-base", history.approved, "main"), base1)
        head = history.merge()
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"the merge base {side[:12]} of {history.approved[:12]}", result.stderr)
        self.assertIn("is not on main's first-parent history", result.stderr)

    def test_a_mirror_steered_by_a_commit_graph_commondir_hook_or_odd_key_is_refused(
            self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.merge()
        mirror = self.root / "mirrors" / "danielraffel" / "shipyard.git"

        def fresh() -> None:
            shutil.rmtree(self.root / "mirrors", ignore_errors=True)
            (self.guards / "carries.jsonl").unlink(missing_ok=True)
            carried = self.land(history, head)
            self.assertEqual(carried.returncode, 0, carried.stderr)

        tampers = {
            "the mirror holds objects/info/commit-graph": lambda: (
                mirror / "objects" / "info" / "commit-graph").write_bytes(b"CGPH"),
            "the mirror holds objects/info/commit-graphs": lambda: (
                mirror / "objects" / "info" / "commit-graphs").mkdir(parents=True),
            "the mirror holds commondir": lambda: (mirror / "commondir").write_text(".\n"),
            '"core.bare gc.auto", which the carry check never writes': lambda: subprocess.run(
                ["git", "-C", str(mirror), "config", "core.bare gc.auto", "0"], check=True,
                capture_output=True),
        }
        for expected, tamper in tampers.items():
            with self.subTest(tamper=expected):
                fresh()
                tamper()
                refused = self.land(history, head)
                self.assertEqual(refused.returncode, 1, refused.stderr)
                self.assertIn(expected, refused.stderr)
        # A hook the mirror holds never runs. The base moves on first, so the
        # fetch must update refs/carry/tip, which would run
        # reference-transaction.
        fresh()
        history.git("checkout", "-q", "main")
        history.write("other.txt", b"unrelated again\n")
        history.git("commit", "-qam", "base again")
        marker = self.root / "hook-ran"
        hook = mirror / "hooks" / "reference-transaction"
        hook.parent.mkdir(exist_ok=True)
        hook.write_text(f"#!/bin/sh\ntouch '{marker}'\n")
        hook.chmod(0o755)
        (self.guards / "carries.jsonl").unlink(missing_ok=True)
        carried = self.land(history, head)
        self.assertEqual(carried.returncode, 0, carried.stderr)
        self.assertFalse(marker.exists(), "the mirror's hook ran")

    def test_a_symlinked_mirror_lock_is_refused_and_its_target_left_alone(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.merge()
        owner = self.root / "mirrors" / "danielraffel"
        owner.mkdir(parents=True, mode=0o700)
        target = self.root / "mirrors" / "elsewhere"
        (owner / "shipyard.lock").symlink_to(target)
        refused = self.land(history, head)
        self.assertEqual(refused.returncode, 1, refused.stderr)
        self.assertIn("its merge base cannot be checked", refused.stderr)
        self.assertIn("cannot lock the mirror", refused.stderr)
        self.assertFalse(os.path.lexists(target), "the target was created")

    def test_a_group_writable_mirror_root_is_refused_before_any_write(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.merge()
        root = self.root / "mirrors"
        root.mkdir()
        root.chmod(0o770)
        refused = self.land(history, head)
        root.chmod(0o700)
        self.assertEqual(refused.returncode, 1, refused.stderr)
        self.assertIn("its merge base cannot be checked", refused.stderr)
        self.assertIn("is writable by another user", refused.stderr)
        self.assertEqual(list(root.iterdir()), [], "something was written under the root")
        carried = self.land(history, head)  # control: the same root, owner-only, carries
        self.assertEqual(carried.returncode, 0, carried.stderr)

    def test_a_carry_whose_merge_base_cannot_be_checked_is_refused(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.merge()
        carried = self.land(history, head)  # control: the same merge carries
        self.assertEqual(carried.returncode, 0, carried.stderr)
        (self.guards / "carries.jsonl").unlink()
        shutil.rmtree(self.root / "mirrors")
        for env, expected in (
                ({"SHIPYARD_CARRY_MIRROR_REMOTE": str(self.root / "nowhere")},
                 "cannot fetch the commits"),
                ({"SHIPYARD_CARRY_MIRROR_REMOTE": "off"}, "is off")):
            with self.subTest(env=env):
                result = self.land(history, head, **env)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("its merge base cannot be checked", result.stderr)
                self.assertIn(expected, result.stderr)
                self.assertEqual(self.logged_carries(), [])

    def test_a_tampered_mirror_is_refused(self) -> None:
        # The check trusts the mirror's history, so state the guard never
        # writes (grafts, replace refs, a foreign config key) stops it.
        history = CarryHistory(self.root / "repo")
        head = history.merge()
        mirror = self.root / "mirrors" / "danielraffel" / "shipyard.git"

        def git(*args: str) -> None:
            subprocess.run(["git", "-C", str(mirror), *args], check=True, capture_output=True)
        tampers = {
            "the mirror holds info/grafts": lambda: (
                (mirror / "info").mkdir(exist_ok=True),
                (mirror / "info" / "grafts").write_text(f"{history.approved}\n")),
            "the mirror holds replace refs": lambda: git(
                "update-ref", f"refs/replace/{history.approved}", head),
            "which the carry check never writes": lambda: git("config", "core.hooksPath", "/tmp"),
        }
        for expected, tamper in tampers.items():
            with self.subTest(tamper=expected):
                shutil.rmtree(self.root / "mirrors", ignore_errors=True)
                (self.guards / "carries.jsonl").unlink(missing_ok=True)
                carried = self.land(history, head)
                self.assertEqual(carried.returncode, 0, carried.stderr)
                tamper()
                refused = self.land(history, head)
                self.assertEqual(refused.returncode, 1, refused.stderr)
                self.assertIn(expected, refused.stderr)

    def approve_with(self, history: "CarryHistory", body: str, minutes_ago: int = 2
                     ) -> list[dict[str, Any]]:
        approve = next(c for c in review_fixture("shipyard-784-comments.json")[0]
                       if c["id"] == APPROVE_784_COMMENT)
        return [comment_like(approve, created_at=recent(minutes_ago),
                             body=f"{body}{self.approval_body(history)}")]

    def logged_carries(self) -> list[dict[str, Any]]:
        log = self.guards / "carries.jsonl"
        if not log.is_file():
            return []
        return [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines()]

    def test_a_merge_carry_is_logged_with_its_verdict_and_both_merge_bases(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.merge()
        result = self.land(history, head)
        self.assertEqual(result.returncode, 0, result.stderr)
        [record] = self.logged_carries()
        self.assertEqual((record["kind"], record["approved"], record["head"], record["pr"],
                          record["merges"]), ("merge", history.approved, head, 784, 1))
        self.assertEqual(record["verdict_comment_id"], APPROVE_784_COMMENT)
        self.assertEqual(record["old_base"], history.git("merge-base", "main", history.approved))
        self.assertEqual(record["new_base"], history.git("merge-base", "main", head))
        self.assertNotEqual(record["old_base"], record["new_base"])

    def test_a_read_only_review_judges_a_carry_without_logging_it(self) -> None:
        # Only a landing logs a carry: the review-verdict status (dry_run) judges
        # the same honest merge as carried and leaves carries.jsonl untouched.
        history = CarryHistory(self.root / "repo")
        head = history.merge()
        fake = self.install(self.carry_answers(history, head))
        log = self.guards / "carries.jsonl"
        log.write_text('{"kind": "rebase", "earlier": true}\n', encoding="utf-8")
        before = log.read_bytes()
        target = {"repo": "danielraffel/Shipyard", "pr": 784, "head": head, "bound_head": head}
        env = {"PATH": "/usr/bin:/bin", "GHAPP_REAL_GH": str(fake),
               "GH_REPO": "danielraffel/Shipyard", "SHIPYARD_GHAPP_GUARDS_DIR": str(self.guards),
               "HOME": str(self.root), "SHIPYARD_REVIEW_BEFORE_ARM": "1",
               **self.mirror_env(history)}
        with mock.patch.dict(os.environ, env, clear=True), \
                contextlib.redirect_stderr(io.StringIO()):
            allowed, message, _ = guard.review_gate(dict(target), "danielraffel/Shipyard",
                                                    dry_run=True)
            self.assertTrue(allowed, message)
            self.assertIn("carries to", message)
            self.assertEqual(log.read_bytes(), before)
            # Control: the same judgement as a landing logs it.
            allowed, message, _ = guard.review_gate(dict(target), "danielraffel/Shipyard")
        self.assertTrue(allowed, message)
        self.assertEqual(len(log.read_text(encoding="utf-8").splitlines()), 2)

    def test_a_read_only_review_judges_a_rebase_carry_without_logging_it(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.rebase()
        fake = self.install(self.rebase_answers(history, head))
        log = self.guards / "carries.jsonl"
        target = {"repo": "danielraffel/Shipyard", "pr": 784, "head": head, "bound_head": head}
        env = {"PATH": "/usr/bin:/bin", "GHAPP_REAL_GH": str(fake),
               "GH_REPO": "danielraffel/Shipyard", "SHIPYARD_GHAPP_GUARDS_DIR": str(self.guards),
               "HOME": str(self.root), "SHIPYARD_REVIEW_BEFORE_ARM": "1",
               "SHIPYARD_REBASE_CARRY": "1", **self.mirror_env(history)}
        with mock.patch.dict(os.environ, env, clear=True), \
                contextlib.redirect_stderr(io.StringIO()):
            allowed, message, _ = guard.review_gate(dict(target), "danielraffel/Shipyard",
                                                    dry_run=True)
            self.assertTrue(allowed, message)
            self.assertIn("carries across the rebase", message)
            self.assertFalse(log.exists())
            allowed, message, _ = guard.review_gate(dict(target), "danielraffel/Shipyard")
        self.assertTrue(allowed, message)
        self.assertEqual(len(log.read_text(encoding="utf-8").splitlines()), 1)

    def test_a_pull_request_touching_an_excluded_path_never_carries(self) -> None:
        for path in (".github/workflows/ci.yml", ".agents/contract.toml", "tools/ci/run.sh",
                     "scripts/ghapp_queue_arm_guard.py", ".shipyard/config.toml"):
            with self.subTest(path=path):
                history = CarryHistory(self.root / f"repo-{abs(hash(path))}", extra={path: b"x\n"})
                result = self.land(history, history.merge())
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn(f"it changes {path}", result.stderr)
                self.assertEqual(self.logged_carries(), [])
        # The base's own list replaces the defaults; an empty one excludes nothing.
        history = CarryHistory(self.root / "repo-config", extra={"tools/ci/run.sh": b"x\n"})
        result = self.land(history, history.merge(),
                           config="[auto_merge]\ncarry_excluded_paths = []\n")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_carry_allow_reincludes_a_default_path_and_a_refused_one_stops_every_carry(
            self) -> None:
        allow = "[auto_merge]\ncarry_excluded_paths_allow = [\".shipyard/notes/**\"]\n"
        history = CarryHistory(self.root / "repo-allow", extra={".shipyard/notes/a.toml": b"x\n"})
        result = self.land(history, history.merge(), config=allow)
        self.assertEqual(result.returncode, 0, result.stderr)
        # Control: without the allow the same pull request never carries.
        history = CarryHistory(self.root / "repo-default",
                               extra={".shipyard/notes/a.toml": b"x\n"})
        result = self.land(history, history.merge())
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("it changes .shipyard/notes/a.toml", result.stderr)
        self.assertEqual(len(self.logged_carries()), 1)
        # A refused allow turns every carry off, even for a path nothing excludes.
        history = CarryHistory(self.root / "repo-refused")
        result = self.land(history, history.merge(), config=(
            "[auto_merge]\ncarry_excluded_paths_allow = [\".github/workflows/ci.yml\"]\n"))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("carry configuration is refused", result.stderr)
        self.assertIn("overlaps .github/workflows/**", result.stderr)
        self.assertEqual(len(self.logged_carries()), 1)

    def test_carry_no_keeps_an_approval_to_its_exact_head(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.merge()
        result = self.land(history, head, self.approve_with(history, "Reviewed.\ncarry: no\n"))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("its verdict says `carry: no`", result.stderr)
        # Control: the same verdict without the line carries.
        result = self.land(history, head, self.approve_with(history, "Reviewed.\n"))
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_an_approval_older_than_48h_never_carries(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.merge()
        result = self.land(history, head, self.approve_with(history, "", 49 * 60))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("its verdict is older than 48h", result.stderr)
        result = self.land(history, head, self.approve_with(history, "", 47 * 60))
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_an_approval_carries_across_at_most_three_base_merges(self) -> None:
        history = CarryHistory(self.root / "repo")
        heads = [history.merge()]
        for n in range(3):
            history.on_base(lambda n=n: history.append("other.txt", f"more {n}\n"))
            heads.append(history.merge_again())
        result = self.land(history, heads[2])
        self.assertEqual(result.returncode, 0, result.stderr)
        result = self.land(history, heads[3])
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("more than 3 base merges", result.stderr)

    def test_an_honest_merge_of_the_base_carries_the_approval(self) -> None:
        history = CarryHistory(self.root / "repo")
        result = self.land(history, history.merge())
        self.assertEqual(result.returncode, 0, result.stderr)
        # The listing is pinned to the base commit the update merged, not "main".
        self.assertIn(f"compare/{history.git('rev-parse', 'main')}...{history.approved}", self.calls())

    def test_a_carry_holds_after_the_base_lands_a_commit_the_pr_shares(self) -> None:
        # pulp 13540: the pull request carried a sibling's commit; after the
        # approval carried across a merge of the base, the base landed that
        # sibling, so the live branch had two merge bases with the head and the
        # three-dot listing against it saw a different file set. The head had
        # not moved, so the carry must still hold.
        history = CarryHistory(self.root / "repo")
        base0 = history.git("rev-parse", "main~1")
        history.git("checkout", "-q", "-b", "sibling", base0)
        history.write("sib.txt", b"sibling\n")
        history.git("add", "sib.txt")
        history.git("commit", "-qm", "sibling change")
        history.git("checkout", "-q", "-B", "pr", "sibling")
        history.git("cherry-pick", history.approved)
        history.approved = history.git("rev-parse", "HEAD")
        head = history.merge()
        result = self.land(history, head)
        self.assertEqual(result.returncode, 0, result.stderr)  # control: carries before
        history.git("checkout", "-q", "main")
        history.git("merge", "-q", "--no-ff", "-m", "Merge the sibling", "sibling")
        bases = history.git("merge-base", "--all", "main", head).split()
        self.assertEqual(len(bases), 2, "the scenario needs two merge bases")
        result = self.land(history, head)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_newest_merge_of_an_older_base_commit_needs_a_new_verdict(self) -> None:
        # The newest merge merges the base commit the pull request forked from,
        # older than what an earlier merge brought in, and keeps the approved
        # tree: the head drops other.txt, which the base added. Listed against
        # that old commit, the approved head and this one change the same file.
        history = CarryHistory(self.root / "repo")
        fork = history.git("rev-parse", "main~1")
        honest = history.merge()
        tree = history.git("rev-parse", f"{history.approved}^{{tree}}")
        head = history.git("commit-tree", tree, "-p", honest, "-p", fork, "-m", "Merge main")
        self.assertNotIn("other.txt", history.git("ls-tree", "--name-only", head))
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"merged parent {history.git('rev-parse', 'main')[:12]} is not an "
                      f"ancestor of {fork[:12]}", result.stderr)

    def test_sequential_merges_of_newer_base_commits_carry(self) -> None:
        history = CarryHistory(self.root / "repo")
        history.merge()
        history.on_base(lambda: history.append("other.txt", "newer\n"))
        head = history.merge_again()
        self.assertEqual(len(history.git("rev-list", "--first-parent",
                                         f"{history.approved}..{head}").split()), 2)
        result = self.land(history, head)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_merge_that_moves_the_prs_guard_line_needs_a_new_verdict(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.merge(edit=lambda: history.move_guard_line(49))
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("guard.c at", result.stderr)
        self.assertIn("is not the blob approved", result.stderr)

    def test_a_merge_that_swaps_a_binary_the_pr_touches_needs_a_new_verdict(self) -> None:
        history = CarryHistory(self.root / "repo", binary=True)
        head = history.merge(edit=lambda: history.write("x.bin", b"\x00\x01EVIL-binary"))
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("changes a binary file (x.bin)", result.stderr)

    def test_a_large_one_line_text_file_is_not_binary(self) -> None:
        # GitHub omits the patch of a text file too large to show (tartci's
        # 406 KB one-line JSON fixtures); its blob has no NUL, so it is text.
        history = CarryHistory(self.root / "repo", large_text=True)
        result = self.land(history, history.merge())
        self.assertEqual(result.returncode, 0, result.stderr)
        # The first 8000 bytes decided, by a ranged read, not the whole blob.
        self.assertIn("raw.githubusercontent.com", self.calls())
        self.assertIn("Range: bytes=0-7999", self.calls())
        self.assertNotIn("/git/blobs/", self.calls())
        # Control: a real binary in the same pull request still refuses.
        history = CarryHistory(self.root / "repo2", binary=True, large_text=True)
        refused = self.land(history, history.merge())
        self.assertEqual(refused.returncode, 1, refused.stderr)
        self.assertIn("changes a binary file (x.bin)", refused.stderr)

    def test_an_unreadable_blob_refuses_without_calling_it_binary(self) -> None:
        history = CarryHistory(self.root / "repo", large_text=True)
        head = history.merge()
        answers = self.carry_answers(history, head)
        answers.insert(0, ("/git/blobs/", {"error": "HTTP 502"}))
        answers.insert(0, ("raw.githubusercontent.com", {"error": "HTTP 404"}))
        result = self.run_guard(["pr", "merge", "784", "--merge", "--match-head-commit", head],
                                answers, "danielraffel/Shipyard")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("cannot tell whether blob", result.stderr)
        self.assertNotIn("changes a binary file", result.stderr)

    def test_a_short_ranged_read_refuses_as_unknown(self) -> None:
        history = CarryHistory(self.root / "repo", large_text=True)
        head = history.merge()
        answers = self.carry_answers(history, head)
        answers.insert(0, ("raw.githubusercontent.com", {"git_raw": str(history.path), "short": 1}))
        result = self.run_guard(["pr", "merge", "784", "--merge", "--match-head-commit", head],
                                answers, "danielraffel/Shipyard")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("the read returned 7999 of 8000 bytes", result.stderr)
        self.assertNotIn("changes a binary file", result.stderr)

    def test_without_the_ranged_read_the_whole_blob_decides(self) -> None:
        history = CarryHistory(self.root / "repo", large_text=True)
        head = history.merge()
        answers = self.carry_answers(history, head)
        answers.insert(0, ("raw.githubusercontent.com", {"error": "HTTP 404"}))
        result = self.run_guard(["pr", "merge", "784", "--merge", "--match-head-commit", head],
                                answers, "danielraffel/Shipyard", **self.mirror_env(history))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("/git/blobs/", self.calls())

    def test_a_rebase_carries_a_large_one_line_text_file(self) -> None:
        history = CarryHistory(self.root / "repo", large_text=True)
        head = history.rebase()
        result = self.land_rebased(history, head)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("raw.githubusercontent.com", self.calls())

    def test_a_merge_that_only_flips_a_prs_file_mode_needs_a_new_verdict(self) -> None:
        # The compare API lists no mode, so the blob alone looks unchanged.
        history = CarryHistory(self.root / "repo")
        head = history.merge(edit=lambda: (history.path / "guard.c").chmod(0o755))
        self.assertEqual(history.git("rev-parse", f"{head}:guard.c"),
                         history.git("rev-parse", f"{history.approved}:guard.c"))
        self.assertEqual(history.git("ls-tree", head, "guard.c").split()[0], "100755")
        self.assertEqual(history.git("ls-tree", history.approved, "guard.c").split()[0], "100644")
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("guard.c at", result.stderr)
        self.assertIn("does not keep the mode approved", result.stderr)
        # Control: the honest merge reads the same trees and carries.
        self.assertEqual(self.land(history, history.merge()).returncode, 0)

    def test_a_merge_that_adds_a_line_needs_a_new_verdict(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.merge(edit=lambda: history.append("guard.c", "  backdoor();\n"))
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("is not the blob approved", result.stderr)

    def test_a_file_both_the_pr_and_the_base_changed_needs_a_new_verdict(self) -> None:
        # The base also edits guard.c; the merge keeps the PR's blob, which
        # quietly drops the base's change.
        history = CarryHistory(self.root / "repo")
        history.on_base(lambda: history.append("guard.c", "base head\n", at_start=True))
        head = history.merge(edit=lambda: history.restore("guard.c", history.approved))
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("guard.c was changed by both the pull request and the base", result.stderr)
        self.assertIn("is not git's merge", result.stderr)

    # The merge-tree rule: a base edit to a file the pull request changes
    # carries when the head is exactly git's clean merge, and only under the
    # same first-parent, base-tip and review-base conditions as the blob rule.

    def base_edit_history(self, name: str = "repo", **kwargs: Any) -> "CarryHistory":
        """The pull request adds the guard line at 10; the base then edits
        line 50 of the same file."""
        history = CarryHistory(self.root / name, **kwargs)
        history.on_base(lambda: history.replace_line(50, "line 50 from the base\n"))
        return history

    def test_a_clean_merge_of_a_base_edit_to_a_pr_file_carries_by_the_merge_tree_rule(
            self) -> None:
        history = self.base_edit_history()
        head = history.merge()
        merged = history.git("show", f"{head}:guard.c")
        self.assertIn("authorized", merged)
        self.assertIn("line 50 from the base", merged)
        result = self.land(history, head)
        self.assertEqual(result.returncode, 0, result.stderr)
        [record] = self.logged_carries()
        self.assertEqual((record["kind"], record["rule"], record["tree"]),
                         ("merge", "merge-tree", history.git("rev-parse", f"{head}^{{tree}}")))
        # Control: without the proof the blob rule alone refuses the same head.
        (self.guards / "carries.jsonl").unlink()
        refused = self.land(history, head, SHIPYARD_CARRY_MIRROR_REMOTE="off")
        self.assertEqual(refused.returncode, 1, refused.stderr)
        self.assertIn("is not the blob approved", refused.stderr)
        self.assertIn("the merge-tree rule: its merge base cannot be checked", refused.stderr)
        self.assertEqual(self.logged_carries(), [])

    def test_a_blob_carry_is_logged_as_the_blob_rule(self) -> None:
        history = CarryHistory(self.root / "repo")
        result = self.land(history, history.merge())
        self.assertEqual(result.returncode, 0, result.stderr)
        [record] = self.logged_carries()
        self.assertEqual(record["rule"], "blob")
        self.assertNotIn("tree", record)

    def test_a_hand_edit_in_a_merge_of_a_base_edit_does_not_carry(self) -> None:
        history = self.base_edit_history()
        head = history.merge(edit=lambda: history.append("guard.c", "  backdoor();\n"))
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("the merge-tree rule:", result.stderr)
        self.assertIn("is not git's merge", result.stderr)
        self.assertEqual(self.logged_carries(), [])
        # Control: the honest merge of the same base carries.
        self.assertEqual(self.land(history, history.merge()).returncode, 0)

    def test_a_resolved_conflict_does_not_carry(self) -> None:
        history = CarryHistory(self.root / "repo")
        history.on_base(lambda: history.replace_line(10, "line ten (base)\n"))
        history.git("checkout", "-q", "-B", "head", history.approved)
        done = subprocess.run(["git", "merge", "-q", "main"], cwd=history.path,
                              capture_output=True, text=True)
        self.assertNotEqual(done.returncode, 0, "the scenario needs a conflict")
        text = (history.path / "guard.c").read_text()
        history.write("guard.c", "".join(
            line + "\n" for line in text.splitlines()
            if not line.startswith(("<<<<<<<", "=======", ">>>>>>>"))).encode())
        history.git("commit", "-qam", "Merge branch 'main' into pr")
        head = history.git("rev-parse", "HEAD")
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("conflicts, so the head resolved a conflict", result.stderr)
        self.assertEqual(self.logged_carries(), [])

    def test_a_union_merge_attribute_does_not_resolve_a_conflict(self) -> None:
        # The base's own .gitattributes asks for a union merge of guard.c, so
        # the author's git merges a conflict silently; the proof reads no
        # attributes (pinned to the empty tree, in a bare mirror), sees the
        # conflict, and refuses.
        history = CarryHistory(self.root / "repo")

        def base_edit() -> None:
            history.write(".gitattributes", b"guard.c merge=union\n")
            history.git("add", ".gitattributes")
            history.replace_line(10, "line ten (base)\n")
        history.on_base(base_edit)
        # The author's checkout reads attributes from its work tree, which
        # is the approved side: give its git the same rule.
        (history.path / ".git" / "info").mkdir(exist_ok=True)
        (history.path / ".git" / "info" / "attributes").write_text("guard.c merge=union\n")
        history.git("checkout", "-q", "-B", "head", history.approved)
        history.git("merge", "-q", "--no-edit", "-m", "Merge branch 'main' into pr", "main")
        head = history.git("rev-parse", "HEAD")
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("conflicts", result.stderr)

    def test_a_merge_tree_carry_needs_the_review_base(self) -> None:
        history = self.base_edit_history()
        head = history.merge()
        approve = next(c for c in review_fixture("shipyard-784-comments.json")[0]
                       if c["id"] == APPROVE_784_COMMENT)
        unrecorded = [comment_like(approve, created_at=recent(2), body=(
            "reviewer: infra-review2\n"
            "session: infra-review2 (team-lead team, agent infra-review2, host m3)\n"
            f"verdict: APPROVE head:{history.approved}"))]
        result = self.land(history, head, comments=unrecorded)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("the merge-tree rule:", result.stderr)
        self.assertIn("records no review base", result.stderr)
        # A review base that is not an ancestor of the approved head.
        later = history.git("rev-parse", "main")
        result = self.land(history, head, comments=[comment_like(
            approve, created_at=recent(2), body=self.approval_body(history, later))])
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("is not an ancestor of the approved head", result.stderr)
        # Control: the history's own review base carries.
        self.assertEqual(self.land(history, head).returncode, 0)

    def test_a_merge_tree_carry_off_the_first_parent_history_does_not_carry(self) -> None:
        # The sibling's revert case, with the base also editing guard.c so the
        # blob rule refuses and the merge-tree rule is what is asked: git
        # merges cleanly, and the first-parent condition still refuses.
        history = AbsorbedHistory(self.root / "repo", revert=True, base_edits_guard=True)
        head = history.merge()
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("first-parent history", result.stderr)
        self.assertEqual(self.logged_carries(), [])

    def test_a_merge_tree_carry_past_the_review_base_does_not_carry(self) -> None:
        history = AbsorbedHistory(self.root / "repo", revert=False, base_edits_guard=True,
                                  queued=True)
        head = history.merge()
        result = self.land(history, head, queue=True)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("newer than the review base", result.stderr)
        self.assertEqual(self.logged_carries(), [])

    def test_a_base_rename_of_a_pr_file_does_not_carry(self) -> None:
        # git's merge follows the rename and lands the reviewed line in a file
        # the review never showed, so the merge-tree rule keeps the files.
        history = CarryHistory(self.root / "repo")
        history.git("checkout", "-q", "main")
        (history.path / "deploy").mkdir()
        history.git("mv", "guard.c", "deploy/prod.c")
        history.git("commit", "-qm", "base: move guard.c")
        head = history.merge()
        self.assertIn("authorized", history.git("show", f"{head}:deploy/prod.c"))
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("the head changes other files than the approved head did", result.stderr)
        self.assertEqual(self.logged_carries(), [])

    def test_a_base_directory_rename_conflicts_and_does_not_carry(self) -> None:
        # The pull request adds src/new.c; the base renames src/ to lib/.
        # Wherever the author's merge puts new.c, the carry refuses: in lib/
        # the head changes another file than the approved head did, and in
        # src/ the proof (merge.directoryRenames=conflict) reports a conflict.
        history = CarryHistory(self.root / "repo")
        history.git("checkout", "-q", "main")
        (history.path / "src").mkdir()
        history.write("src/old.c", b"old\n")
        history.git("add", "src/old.c")
        history.git("commit", "-qm", "base: src")
        history.git("checkout", "-q", "-b", "pr2", "main")
        history.replace_line(10, "line 10\n  if (!authorized) return;\n")
        history.write("src/new.c", b"new\n")
        history.git("add", "-A")
        history.git("commit", "-qm", "pr: guard and src/new.c")
        history.approved = history.git("rev-parse", "HEAD")
        history.review_base = history.git("merge-base", history.approved, "main")
        history.git("checkout", "-q", "main")
        history.git("mv", "src", "lib")
        history.replace_line(50, "line 50 from the base\n")
        history.git("commit", "-qam", "base: src is lib")
        for keep in ("lib", "src"):
            with self.subTest(author_keeps=keep):
                # The author's git reports the same conflict; the author
                # settles it by putting new.c in ``keep``.
                history.git("checkout", "-q", "-f", "-B", "head", history.approved)
                subprocess.run(["git", "merge", "-q", "--no-commit", "main"], cwd=history.path,
                               capture_output=True, check=False)
                for name in ("lib/new.c", "src/new.c"):
                    subprocess.run(["git", "rm", "-q", "--cached", "--ignore-unmatch", name],
                                   cwd=history.path, capture_output=True, check=True)
                    (history.path / name).unlink(missing_ok=True)
                (history.path / keep).mkdir(exist_ok=True)
                history.write(f"{keep}/new.c", b"new\n")
                history.git("add", "-A")
                history.git("commit", "-qm", "Merge branch 'main' into pr")
                head = history.git("rev-parse", "HEAD")
                result = self.land(history, head)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual(self.logged_carries(), [])

    def test_a_merge_tree_carry_across_two_merges_carries(self) -> None:
        history = self.base_edit_history()
        history.merge()
        history.on_base(lambda: history.replace_line(55, "line 55 from the base\n"))
        head = history.merge_again()
        result = self.land(history, head)
        self.assertEqual(result.returncode, 0, result.stderr)
        [record] = self.logged_carries()
        self.assertEqual((record["rule"], record["merges"]), ("merge-tree", 2))
        self.assertIn("is not the blob approved", record["blob_refusal"])

    def test_a_base_rename_of_a_pr_file_into_a_protected_path_does_not_carry(self) -> None:
        history = CarryHistory(self.root / "repo")
        history.git("checkout", "-q", "main")
        (history.path / ".github" / "workflows").mkdir(parents=True)
        history.git("mv", "guard.c", ".github/workflows/guard.c")
        history.git("commit", "-qm", "base: move guard.c")
        head = history.merge()
        self.assertIn("authorized", history.git("show", f"{head}:.github/workflows/guard.c"))
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(".github/workflows/guard.c", result.stderr)
        self.assertEqual(self.logged_carries(), [])

    def test_a_merge_that_makes_a_pr_file_binary_does_not_carry(self) -> None:
        history = self.base_edit_history()
        head = history.merge(edit=lambda: history.append("guard.c", "\x00nul\n"))
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("changes a binary file (guard.c)", result.stderr)

    def test_a_merge_tree_carry_whose_proof_cannot_run_is_refused(self) -> None:
        history = self.base_edit_history()
        head = history.merge()
        result = self.land(history, head,
                           SHIPYARD_CARRY_MIRROR_REMOTE=str(self.root / "nowhere"))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("the merge-tree rule: its merge base cannot be checked", result.stderr)
        self.assertEqual(self.logged_carries(), [])

    def test_a_hold_on_the_new_head_is_not_overridden_by_a_carry(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.merge()
        approve = next(c for c in review_fixture("shipyard-784-comments.json")[0]
                       if c["id"] == APPROVE_784_COMMENT)
        trail = [
            comment_like(approve, created_at=recent(2), body=self.approval_body(history)),
            comment_like(approve, id=approve["id"] + 1, created_at=recent(1),
                         body=f"verdict: HOLD head:{head}"),
        ]
        result = self.land(history, head, trail)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("makes it un-approvable", result.stderr)
        # Control: the same honest merge without the HOLD carries.
        self.assertEqual(self.land(history, head).returncode, 0)

    def test_a_head_that_does_not_descend_from_the_approved_one_needs_a_new_verdict(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.rewrite()
        result = self.land(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"does not descend from {history.approved[:12]}", result.stderr)

    # A rebase of an approved head carries only behind its own host switch,
    # and only when all four conditions hold.

    def rebase_answers(self, history: "CarryHistory", head: str, conclusion: str = "success",
                       receipt: str | None = None, comments: list | None = None,
                       queue: bool = False) -> list[tuple[str, dict[str, Any]]]:
        answers = self.carry_answers(history, head, comments, queue=queue)
        answers.insert(0, ("rules/branches/", {"json": [
            {"type": "required_status_checks",
             "parameters": {"required_status_checks": [{"context": "macos"}]}}]}))
        answers.insert(0, ("/protection/required_status_checks",
                           {"error": "gh: Branch not protected (HTTP 404)"}))
        answers.insert(0, ("/check-runs", {"json": {"total_count": 1, "check_runs": [
            {"id": 7, "name": "macos", "status": "completed", "conclusion": conclusion,
             "output": {"annotations_count": 0 if receipt is None else 1}}]}}))
        # Matched before /check-runs, which its URL also contains.
        if receipt is not None:
            answers.insert(0, ("/annotations", {"json": [{
                "title": "shipyard-receipt-decision",
                "message": json.dumps({"schema": "shipyard-receipt-decision/v1", "target": "macos",
                                       "verdict": receipt, "reason": "inputs unchanged"})}]}))
        return answers

    def land_rebased(self, history: "CarryHistory", head: str, switch: str | None = "1",
                     conclusion: str = "success", receipt: str | None = None,
                     comments: list | None = None, queue: bool = False
                     ) -> subprocess.CompletedProcess:
        env = self.mirror_env(history)
        if switch is not None:
            env["SHIPYARD_REBASE_CARRY"] = switch
        return self.run_guard(["pr", "merge", "784", "--merge", "--match-head-commit", head],
                              self.rebase_answers(history, head, conclusion, receipt, comments,
                                                  queue),
                              "danielraffel/Shipyard", **env)

    def test_a_rebase_onto_a_queued_siblings_landing_does_not_carry(self) -> None:
        # The queued-sibling attack through the rebase carry: the head is the
        # approved change rebased onto the base after the queue landed Q.
        history = AbsorbedHistory(self.root / "repo", revert=False, base_edits_guard=False,
                                  queued=True)
        queued = history.git("rev-parse", "queue")
        head = history.rebase()
        self.assertNotIn("authorized", history.git("show", f"{head}:guard.c"))
        result = self.land_rebased(history, head, queue=True)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"is newer than the review base {history.review_base[:12]}", result.stderr)
        self.assertEqual(self.carries(), [])
        # Control: reviewed against Q, after it landed, the rebase carries.
        approve = self.approve_with(history, "")
        approve[0]["body"] = self.approval_body(history, review_base=queued)
        carried = self.land_rebased(history, head, comments=approve, queue=True)
        self.assertEqual(carried.returncode, 0, carried.stderr)

    def test_a_rebase_onto_a_landed_siblings_merge_does_not_carry(self) -> None:
        # The approved head is built on a sibling and reverts it; the sibling
        # lands by a merge commit and the head is rebased onto the base. Its
        # old merge base is the sibling's own commit, off the first-parent
        # history, on any base.
        history = AbsorbedHistory(self.root / "repo", revert=True, base_edits_guard=False)
        sibling = history.git("rev-parse", "sibling")
        self.assertEqual(history.git("merge-base", history.approved, "main"), sibling)
        head = history.rebase()
        self.assertNotIn("authorized", history.git("show", f"{head}:guard.c"))
        result = self.land_rebased(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"the merge base {sibling[:12]} of {history.approved[:12]}", result.stderr)
        self.assertIn("is not on main's first-parent history", result.stderr)

    def test_a_refused_merge_does_not_carry_through_the_rebase_fall_through(self) -> None:
        # A merge-shaped head the merge carry refuses falls through to the
        # rebase carry when its switch is on; the same merge-base checks
        # refuse it there.
        history = AbsorbedHistory(self.root / "repo", revert=False, base_edits_guard=False,
                                  queued=True)
        queued = history.git("rev-parse", "queue")
        head = history.merge()
        result = self.land_rebased(history, head, queue=True)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("across a rebase:", result.stderr)
        self.assertIn(f"is newer than the review base {history.review_base[:12]}", result.stderr)
        self.assertEqual(self.carries(), [])
        # Control: reviewed against Q, the merge carry itself carries.
        approve = self.approve_with(history, "")
        approve[0]["body"] = self.approval_body(history, review_base=queued)
        carried = self.land_rebased(history, head, comments=approve, queue=True)
        self.assertEqual(carried.returncode, 0, carried.stderr)
        # A sibling that landed by a merge commit, reverted by the head: the
        # merge-shaped head is refused on both paths.
        history = AbsorbedHistory(self.root / "repo2", revert=True, base_edits_guard=False)
        head = history.merge()
        self.assertNotIn("authorized", history.git("show", f"{head}:guard.c"))
        result = self.land_rebased(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("across a rebase:", result.stderr)
        self.assertIn("is not on main's first-parent history", result.stderr)

    def carries(self) -> list[dict[str, Any]]:
        log = self.guards / "carries.jsonl"
        if not log.is_file():
            return []
        return [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines()]

    def test_a_clean_rebase_carries_only_with_the_switch_on_and_is_logged(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.rebase()
        # A rebase makes a different tree, so a receipt bound to the approved
        # head's exact tree can never be reused for the carried head.
        self.assertNotEqual(history.git("rev-parse", f"{head}^{{tree}}"),
                            history.git("rev-parse", f"{history.approved}^{{tree}}"))
        off = self.land_rebased(history, head, switch=None)
        self.assertEqual(off.returncode, 1, off.stderr)
        self.assertIn(f"does not descend from {history.approved[:12]}", off.stderr)
        self.assertEqual(self.carries(), [])
        forced_off = self.land_rebased(history, head, switch="0")
        self.assertEqual(forced_off.returncode, 1, forced_off.stderr)
        on = self.land_rebased(history, head)
        self.assertEqual(on.returncode, 0, on.stderr)
        self.assertIn("carried across a rebase", on.stderr)
        [record] = self.carries()
        self.assertEqual((record["approved"], record["head"], record["pr"], record["kind"]),
                         (history.approved, head, 784, "rebase"))
        self.assertTrue(record["patch_id"])
        self.assertNotEqual(record["old_base"], record["new_base"])
        # The file switch turns it on too.
        (self.guards / "rebase-carry").write_text("", encoding="utf-8")
        self.assertEqual(self.land_rebased(history, head, switch=None).returncode, 0)

    def test_a_rebase_over_a_base_edit_to_a_pr_file_does_not_carry(self) -> None:
        # Even a clean rebase: the base edited a file the PR changes, so the
        # head's blob is no longer the approved one.
        history = CarryHistory(self.root / "repo")
        history.on_base(lambda: history.replace_line(50, "line fifty (base)\n"))
        head = history.rebase()
        result = self.land_rebased(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("guard.c was changed, renamed or deleted by the base", result.stderr)
        self.assertEqual(self.carries(), [])

    def test_a_hand_resolved_conflict_does_not_carry(self) -> None:
        history = CarryHistory(self.root / "repo")
        history.on_base(lambda: history.replace_line(10, "line ten (base)\n"))
        head = history.rebase(resolve=lambda: history.write(
            "guard.c", (history.path / "guard.c").read_text().split("<<<<<<<")[0].encode()
            + b"  if (!authorized) return;\nline ten (base)\n"
            + "".join(f"line {n}\n" for n in range(11, 61)).encode()))
        result = self.land_rebased(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("guard.c was changed, renamed or deleted by the base", result.stderr)
        self.assertIn("the diff's patch-id changed", result.stderr)

    def test_a_rebase_that_changes_the_patch_does_not_carry(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.rebase(after=lambda: history.append("guard.c", "  backdoor();\n"))
        result = self.land_rebased(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("the diff's patch-id changed", result.stderr)
        self.assertIn("guard.c at", result.stderr)
        self.assertIn("is not the blob approved", result.stderr)

    def test_a_rebase_that_adds_a_file_does_not_carry(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.rebase(after=lambda: history.write("notes.txt", b"new\n"))
        result = self.land_rebased(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("the set of files the pull request changes moved (notes.txt)", result.stderr)

    def test_a_rebase_that_flips_a_mode_does_not_carry(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.rebase(after=lambda: (history.path / "guard.c").chmod(0o755))
        result = self.land_rebased(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("does not keep the mode approved", result.stderr)

    def test_a_skipped_required_check_does_not_carry(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.rebase()
        for conclusion in ("skipped", "neutral"):
            with self.subTest(conclusion=conclusion):
                result = self.land_rebased(history, head, conclusion=conclusion)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn(f"required check `macos` on {head[:12]} concluded `{conclusion}`",
                              result.stderr)
        self.assertEqual(self.carries(), [])

    def test_a_reused_receipt_on_a_required_check_does_not_carry(self) -> None:
        history = CarryHistory(self.root / "repo")
        head = history.rebase()
        reused = self.land_rebased(history, head, receipt="reuse")
        self.assertEqual(reused.returncode, 1, reused.stderr)
        self.assertIn(f"required check `macos` on {head[:12]} reused a receipt (inputs unchanged)",
                      reused.stderr)
        # Control: a receipt the job refused leaves the check run in full.
        refused = self.land_rebased(history, head, receipt="refuse")
        self.assertEqual(refused.returncode, 0, refused.stderr)

    def test_a_rebase_carry_refuses_a_pull_request_touching_an_excluded_path(self) -> None:
        history = CarryHistory(self.root / "repo", extra={".github/workflows/ci.yml": b"x\n"})
        head = history.rebase()
        result = self.land_rebased(history, head)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("it changes .github/workflows/ci.yml (.github/workflows/**)", result.stderr)
        self.assertEqual(self.carries(), [])

    def test_a_commit_that_is_not_a_merge_needs_a_new_verdict(self) -> None:
        history = CarryHistory(self.root / "repo")
        history.git("checkout", "-q", "-B", "single", history.approved)
        history.append("notes.txt", "note\n")
        history.git("add", "-A")
        history.git("commit", "-qm", "single parent")
        result = self.land(history, history.git("rev-parse", "HEAD"))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("is not a merge", result.stderr)

    # An approval counts only for the base it was given against: a stacked
    # child approved on its parent's branch, then retargeted to main.
    def retarget(self, at: str) -> list[tuple[str, dict[str, Any]]]:
        return self.approved_784(extra=[("BASE_REF_CHANGED_EVENT", {"json": retargeted(at)})])

    def test_a_retarget_after_the_approval_voids_it(self) -> None:
        # The APPROVE comment was posted at 2026-10-12T15:19:14Z.
        result = self.arm(784, "danielraffel/Shipyard", self.retarget("2026-10-12T16:00:00Z"))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("approval_void:base_changed", result.stderr)
        self.assertIn("re-review against the new base", result.stderr)
        self.assertIn('"cause": "approval_void"', result.stderr)

    def test_a_retarget_before_the_approval_leaves_it_counting(self) -> None:
        result = self.arm(784, "danielraffel/Shipyard", self.retarget("2026-10-12T15:00:00Z"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("BASE_REF_CHANGED_EVENT", self.calls())

    def test_no_retarget_leaves_it_counting(self) -> None:
        result = self.arm(784, "danielraffel/Shipyard", self.approved_784())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("BASE_REF_CHANGED_EVENT", self.calls())

    def test_a_retarget_while_the_guard_reads_is_refused(self) -> None:
        # The guard read the pull request into main, then the author retargeted
        # it to `release` before the timeline read; an APPROVE posted after
        # that retarget would otherwise count for a base the guard never checked.
        moved = retargeted("2026-10-12T15:00:00Z")
        pull = moved["data"]["repository"]["pullRequest"]
        pull["baseRefName"] = "release"
        pull["timelineItems"]["nodes"][0].update(previousRefName="main", currentRefName="release")
        result = self.arm(784, "danielraffel/Shipyard", self.approved_784(
            extra=[("BASE_REF_CHANGED_EVENT", {"json": moved})]))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("its base moved while the guard read it (main -> release)", result.stderr)

    def test_an_automatic_retarget_after_the_approval_voids_it(self) -> None:
        # GitHub retargeted the child at 16:00 once its parent merged. The
        # parent's branch may have moved backwards after the approval, so the
        # old APPROVE does not count.
        timeline = retargeted("2026-10-12T16:00:00Z")
        timeline["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"] = [
            {"__typename": "AutomaticBaseChangeSucceededEvent", "createdAt": "2026-10-12T16:00:00Z",
             "oldBase": "parent", "newBase": "main"}]
        result = self.arm(784, "danielraffel/Shipyard", self.approved_784(
            extra=[("BASE_REF_CHANGED_EVENT", {"json": timeline})]))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("approval_void:base_changed", result.stderr)

    def test_a_voided_approval_of_another_head_is_not_reported_void(self) -> None:
        pages = review_fixture("shipyard-784-comments.json")
        approve = next(c for c in pages[0] if c["id"] == APPROVE_784_COMMENT)
        approve["body"] = approve["body"].replace(HEAD_784, HOLD_784)
        result = self.arm(784, "danielraffel/Shipyard", self.approved_784(
            comments=pages,
            extra=[("BASE_REF_CHANGED_EVENT", {"json": retargeted("2026-10-12T16:00:00Z")})]))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertNotIn("approval_void", result.stderr)

    def test_an_incomplete_timeline_fails_closed(self) -> None:
        further = retargeted("2026-10-12T15:00:00Z")
        further["data"]["repository"]["pullRequest"]["timelineItems"]["pageInfo"][
            "hasNextPage"] = True
        for answer in ({"json": further}, {"error": "gh: HTTP 502"},
                       {"json": {**NO_BASE_CHANGES, "errors": [{"message": "rate limited"}]}}):
            with self.subTest(answer=str(answer)[:60]):
                result = self.arm(784, "danielraffel/Shipyard", self.approved_784(
                    extra=[("BASE_REF_CHANGED_EVENT", answer)]))
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("cannot read its base changes", result.stderr)


class ArmsLedgerAndSelfApproval(unittest.TestCase):
    """Every judged landing is recorded with its host, session and agent, and
    an agent cannot approve its own landing. A shared session only warns."""

    install = ReviewBeforeArm.install
    case = ReviewBeforeArm.case
    run_guard = ReviewBeforeArm.run_guard
    nonce = ReviewBeforeArm.nonce
    calls = ReviewBeforeArm.calls
    ledger = ReviewBeforeArm.ledger
    setUp = ReviewBeforeArm.setUp
    approved_784 = ReviewBeforeArm.approved_784

    def approval(self, session: str | None,
                 agent: str | None = None) -> list[list[dict[str, Any]]]:
        pages = review_fixture("shipyard-784-comments.json")
        approve = next(c for c in pages[0] if c["id"] == APPROVE_784_COMMENT)
        tail = f" agent: {agent}" if agent else ""
        stamp = f"<!-- session: m5s/{session}{tail} -->\n" if session else ""
        return [[comment_like(approve, created_at="2026-10-12T15:00:00Z",
                              body=f"Reviewed.\n{stamp}verdict: APPROVE head:{HEAD_784}")]]

    def merge(self, session: str | None, approver: str | None, agent: str | None = None,
              approver_agent: str | None = None) -> subprocess.CompletedProcess:
        env = {"CLAUDE_CODE_SESSION_ID": session} if session else {}
        if agent:
            env["SHIPYARD_AGENT_ID"] = agent
        return self.run_guard(["pr", "merge", "784", "--merge", "--match-head-commit", HEAD_784],
                              self.approved_784(queue=False,
                                                comments=self.approval(approver, approver_agent)),
                              "danielraffel/Shipyard", **env)

    def test_the_approving_agent_cannot_land_its_own_approval(self) -> None:
        result = self.merge("team-1", "team-1", agent="impl", approver_agent="impl")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("was posted by this same agent", result.stderr)
        self.assertIn('"cause": "self_approval"', result.stderr)

    def test_a_shared_session_lands_with_a_warning_never_a_refusal(self) -> None:
        # One Claude Code team: reviewer and lead share the session.
        for agent, approver_agent in (("lead", "reviewer"), (None, None),
                                      ("lead", None), (None, "reviewer")):
            with self.subTest(agent=agent, approver_agent=approver_agent):
                result = self.merge("team-1", "team-1", agent=agent,
                                    approver_agent=approver_agent)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("carries this process's session (team-1); allowed", result.stderr)
        self.assertEqual([entry.get("same_session_approval") for entry in self.ledger()],
                         [True] * 4)

    def test_another_session_lands_it_without_a_warning(self) -> None:
        result = self.merge("team-2", "team-1", agent="impl", approver_agent="impl-other")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("warning", result.stderr)
        self.assertNotIn("same_session_approval", self.ledger()[0])

    def test_an_unstamped_verdict_and_an_unattributed_arm_behave_as_before(self) -> None:
        self.assertEqual(self.merge("sess-A", None, agent="impl").returncode, 0)
        self.assertEqual(self.merge(None, "sess-A", approver_agent="impl").returncode, 0)

    def test_an_approve_stamped_unattributed_never_counts(self) -> None:
        # pulp#10315: a bare APPROVE posted through ghapp from a session with
        # no identity, stamped Daniels-M5-Studio/unattributed, armed the PR.
        result = self.merge("sess-B", "unattributed")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("its session stamp is unattributed", result.stderr)

    def test_every_judged_landing_is_in_the_ledger_with_its_session_and_agent(self) -> None:
        self.merge("sess-B", "sess-A", agent="lead", approver_agent="reviewer")
        self.merge("sess-A", "sess-A", agent="impl", approver_agent="impl")
        self.merge(None, None)
        entries = self.ledger()
        self.assertEqual([(e["session"], e.get("agent"), e["verdict"]) for e in entries],
                         [("sess-B", "lead", "allowed"), ("sess-A", "impl", "refused"),
                          ("unattributed", None, "allowed")])
        for entry in entries:
            self.assertEqual((entry["repo"], entry["pr"], entry["head"], entry["verb"]),
                             ("danielraffel/Shipyard", 784, HEAD_784, "merge"))
            self.assertTrue(entry["host"])
            self.assertRegex(entry["at"], r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$")
            self.assertEqual(entry["review"], "on")

    def test_codex_session_is_read_when_claude_is_absent(self) -> None:
        self.run_guard(["pr", "merge", "784", "--merge", "--match-head-commit", HEAD_784],
                       self.approved_784(queue=False, comments=self.approval(None)),
                       "danielraffel/Shipyard", CODEX_COMPANION_SESSION_ID="codex-1")
        self.assertEqual(self.ledger()[0]["session"], "codex-1")


class HumanApprovalsAndInternalArms(unittest.TestCase):
    """Through the installed guard: a human approval needs the base's
    human_reviewers, every exclusion is recorded, and Shipyard's own landings
    reach the arms ledger without a GitHub call."""

    install = ReviewBeforeArm.install
    case = ReviewBeforeArm.case
    run_guard = ReviewBeforeArm.run_guard
    nonce = ReviewBeforeArm.nonce
    calls = ReviewBeforeArm.calls
    ledger = ReviewBeforeArm.ledger
    setUp = ReviewBeforeArm.setUp
    approved_784 = ReviewBeforeArm.approved_784

    def owner_review(self) -> list[list[dict[str, Any]]]:
        return [[{"id": 9, "user": {"login": "danielraffel", "type": "User"},
                  "author_association": "OWNER", "state": "APPROVED", "commit_id": HEAD_784,
                  "submitted_at": "2026-10-14T17:50:05Z", "body": ""}]]

    def merge(self, config: str | None = None, comments: Any = None) -> subprocess.CompletedProcess:
        return self.run_guard(
            ["pr", "merge", "784", "--merge", "--match-head-commit", HEAD_784],
            self.approved_784(queue=False, reviews=self.owner_review(), config=config,
                              comments=comments if comments is not None else [[]]),
            "danielraffel/Shipyard")

    def test_an_unlisted_human_review_is_refused_and_recorded(self) -> None:
        result = self.merge()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("ignored the approval of danielraffel", result.stderr)
        entry = self.ledger()[-1]
        self.assertEqual((entry["verdict"], entry["excluded_approvals"]), ("refused", ["danielraffel"]))

    def test_an_unlisted_humans_verdict_comment_is_refused_and_recorded(self) -> None:
        # pulp#10302: a comment ending `verdict: APPROVE head:<sha>` from the
        # owner's personal login, not the App.
        pages = review_fixture("shipyard-784-comments.json")
        approve = next(c for c in pages[0] if c["id"] == APPROVE_784_COMMENT)
        owner = comment_like(approve, created_at="2026-10-14T21:30:00Z",
                             user={"login": "danielraffel", "type": "User"},
                             author_association="OWNER",
                             body=f"Reviewed.\nverdict: APPROVE head:{HEAD_784}")
        result = self.run_guard(
            ["pr", "merge", "784", "--merge", "--match-head-commit", HEAD_784],
            self.approved_784(queue=False, reviews=[[]], comments=[[owner]]),
            "danielraffel/Shipyard")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("ignored the approval of danielraffel", result.stderr)
        self.assertEqual(self.ledger()[-1]["excluded_approvals"], ["danielraffel"])
        listed = self.run_guard(
            ["pr", "merge", "784", "--merge", "--match-head-commit", HEAD_784],
            self.approved_784(queue=False, reviews=[[]], comments=[[owner]],
                              config='[auto_merge]\nhuman_reviewers = ["danielraffel"]\n'),
            "danielraffel/Shipyard")
        self.assertEqual(listed.returncode, 0, listed.stderr)

    def test_a_listed_human_review_is_allowed(self) -> None:
        result = self.merge(config='[auto_merge]\nhuman_reviewers = ["danielraffel"]\n')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("ignored the approval", result.stderr)
        self.assertNotIn("excluded_approvals", self.ledger()[-1])

    def test_the_fleet_apps_verdict_is_allowed_beside_an_unlisted_review(self) -> None:
        pages = review_fixture("shipyard-784-comments.json")
        approve = next(c for c in pages[0] if c["id"] == APPROVE_784_COMMENT)
        app = [[comment_like(approve, created_at="2026-10-14T17:00:00Z",
                             body=f"Reviewed.\nverdict: APPROVE head:{HEAD_784}")]]
        result = self.merge(comments=app)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.ledger()[-1]["excluded_approvals"], ["danielraffel"],
                         "the ignored human approval is still recorded")

    def test_shipyards_own_landings_are_recorded_without_a_github_call(self) -> None:
        head = "e" * 40
        for argv in (
            ["pr", "merge", "784", "--auto", "--match-head-commit", head, "--repo",
             "danielraffel/Shipyard"],
            ["api", "graphql", "-f",
             "query=mutation($prId:ID!,$head:GitObjectID!){enablePullRequestAutoMerge(input:"
             "{pullRequestId:$prId,mergeMethod:MERGE,expectedHeadOid:$head}){pullRequest{id}}}",
             "-f", "prId=PR_kwDO", "-f", f"head={head}"],
        ):
            result = self.run_guard(argv, [], "danielraffel/Shipyard",
                                    SHIPYARD_INTERNAL_QUEUE_MUTATION="1",
                                    **self.nonce("internal-arm"))
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((self.root / "calls").exists(), "no GitHub call was made")
        first, second = self.ledger()
        self.assertEqual((first["pr"], first["head"], first["verb"], first["verdict"],
                          first["review"]),
                         (784, head, "arm", "allowed", "shipyard internal"))
        self.assertEqual((second["pr"], second["node"], second["head"], second["repo"]),
                         (None, "PR_kwDO", head, "danielraffel/Shipyard"))

    def test_an_unparseable_internal_request_still_passes(self) -> None:
        result = self.run_guard(["api", "graphql", "--input", "-"], [], "danielraffel/Shipyard",
                                SHIPYARD_INTERNAL_QUEUE_MUTATION="1", **self.nonce("internal-arm"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.ledger(), [])

    def test_the_internal_marker_without_a_valid_nonce_is_judged_in_full(self) -> None:
        argv = ["pr", "merge", "784", "--auto", "--match-head-commit", HEAD_784]
        issued = self.nonce("internal-arm")
        wrong = {**issued, "SHIPYARD_QUEUE_MUTATION_NONCE": "0" * 64}
        other_purpose = self.nonce("review-only")
        loose = self.nonce("internal-arm")
        record = (self.root / "nonces" / guard.PARSER.nonce_record_name(
            loose["SHIPYARD_QUEUE_MUTATION_NONCE"], "internal-arm"))
        record.chmod(0o644)
        for label, env in (("no nonce", {}), ("wrong nonce", wrong),
                           ("another purpose's nonce", other_purpose),
                           ("a record others can read", loose)):
            with self.subTest(label):
                result = self.run_guard(argv, self.approved_784(comments=[[]], reviews=[[]]),
                                        "danielraffel/Shipyard",
                                        SHIPYARD_INTERNAL_QUEUE_MUTATION="1", **env)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("ignoring SHIPYARD_INTERNAL_QUEUE_MUTATION=1", result.stderr)
                self.assertIn("no reviewer verdict names head", result.stderr)
                self.assertEqual(self.ledger()[-1]["verdict"], "refused")
        # The issued nonce is honoured once; replayed, it is judged in full.
        first = self.run_guard(argv, [], "danielraffel/Shipyard",
                               SHIPYARD_INTERNAL_QUEUE_MUTATION="1", **issued)
        self.assertEqual(first.returncode, 0, first.stderr)
        replay = self.run_guard(argv, self.approved_784(comments=[[]], reviews=[[]]),
                                "danielraffel/Shipyard", SHIPYARD_INTERNAL_QUEUE_MUTATION="1",
                                **issued)
        self.assertEqual(replay.returncode, 1, replay.stderr)
        self.assertIn("ignoring SHIPYARD_INTERNAL_QUEUE_MUTATION=1", replay.stderr)


class ShipyardReviewOnly(unittest.TestCase):
    """Shipyard's own landing paths run the guard with
    SHIPYARD_QUEUE_ARM_REVIEW_ONLY=1: the review rule, and a ledger row naming
    the deciding verdict, its signer and the caller, for every attempt."""

    install = ReviewBeforeArm.install
    case = ReviewBeforeArm.case
    run_guard = ReviewBeforeArm.run_guard
    nonce = ReviewBeforeArm.nonce
    calls = ReviewBeforeArm.calls
    ledger = ReviewBeforeArm.ledger
    setUp = ReviewBeforeArm.setUp
    approved_784 = ReviewBeforeArm.approved_784

    def land(self, answers: list[tuple[str, dict[str, Any]]], **env: str
             ) -> subprocess.CompletedProcess:
        return self.run_guard(
            ["pr", "merge", "784", "--auto", "--match-head-commit", HEAD_784], answers,
            "danielraffel/Shipyard", SHIPYARD_QUEUE_ARM_REVIEW_ONLY="1",
            SHIPYARD_QUEUE_ARM_CALLER="shipyard merge-steward",
            **{**self.nonce("review-only"), **env})

    def signed(self, signer: str) -> list[list[dict[str, Any]]]:
        pages = review_fixture("shipyard-784-comments.json")
        approve = next(c for c in pages[0] if c["id"] == APPROVE_784_COMMENT)
        return [[comment_like(approve, created_at="2026-10-12T15:00:00Z",
                              body=f"Reviewed.\nreviewer: {signer}\n"
                                   f"verdict: APPROVE head:{HEAD_784}")]]

    def ruled(self, ruling: str, signer: str = "infra-review2") -> list[list[dict[str, Any]]]:
        """The fleet App's stamped adversarial ruling on the head, as the
        handbook's adversary pass posts it through the stamper."""
        pages = review_fixture("shipyard-784-comments.json")
        approve = next(c for c in pages[0] if c["id"] == APPROVE_784_COMMENT)
        return [[comment_like(
            approve, created_at="2026-10-12T15:00:00Z",
            body=f"Adversarial review: {ruling} head {HEAD_784}\n\nNo open finding is a defect "
                 f"at this head.\n\nreviewer: {signer}\n"
                 f"<!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-adversarial-1 "
                 f"agent: {signer} -->\nadversarial-ruling: {ruling} head:{HEAD_784}\n")]]

    def test_an_adversarial_ruling_never_approves_a_head(self) -> None:
        # The ruling is stamped and signed exactly like a counting APPROVE from
        # the same signer, and names the exact head: the only difference is the
        # marker line, and that difference alone must keep the head unapproved.
        signers = self.guards / "reviewer-signers.json"
        signers.write_text(json.dumps({"default": ["infra-review2"]}), encoding="utf-8")
        for ruling in ("OK", "FIX-FIRST", "BLOCK"):
            with self.subTest(ruling=ruling):
                result = self.land(self.approved_784(comments=self.ruled(ruling), reviews=[[]]))
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("no reviewer verdict names head fd0e94e25f44", result.stderr)
                self.assertNotIn("makes it un-approvable", result.stderr,
                                 "a BLOCK or FIX-FIRST ruling is not a HOLD either")
                entry = self.ledger()[-1]
                self.assertEqual((entry["verdict"], entry["pr"], entry["head"]),
                                 ("refused", 784, HEAD_784))
        # Control: the same signer's verdict line, same stamp shape, is counted.
        control = self.land(self.approved_784(comments=self.signed("infra-review2")))
        self.assertEqual(control.returncode, 0, control.stderr)
        self.assertEqual(self.ledger()[-1]["verdict"], "allowed")

    def test_a_hold_label_refuses_shipyards_own_landing(self) -> None:
        held = self.case("shipyard-784", graphql=labelled(
            opened(review_fixture("shipyard-784-graphql.json")), "shipyard:hold"))
        result = self.land(held)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("it carries the hold label `shipyard:hold`", result.stderr)
        entry = self.ledger()[-1]
        self.assertEqual((entry["verdict"], entry["pr"]), ("refused", 784))

    def test_an_unverdicted_head_is_refused_and_recorded(self) -> None:
        result = self.land(self.approved_784(comments=[[]], reviews=[[]]))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("no reviewer verdict names head fd0e94e25f44", result.stderr)
        entry = self.ledger()[-1]
        self.assertEqual((entry["verdict"], entry["caller"], entry["pr"], entry["head"]),
                         ("refused", "shipyard merge-steward", 784, HEAD_784))

    def test_the_internal_marker_does_not_skip_the_review(self) -> None:
        # Even a marker whose own nonce would be honoured: the review-only
        # switch is judged first, so the review still decides.
        both = self.nonce("review-only", "internal-arm")
        result = self.land(self.approved_784(comments=[[]], reviews=[[]]),
                           SHIPYARD_INTERNAL_QUEUE_MUTATION="1", **both)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("no reviewer verdict names head", result.stderr)

    def test_an_exact_head_approval_is_allowed_with_its_comment_and_signer(self) -> None:
        signers = self.guards / "reviewer-signers.json"
        signers.write_text(json.dumps({"default": ["pulp-review"]}), encoding="utf-8")
        result = self.land(self.approved_784(comments=self.signed("pulp-review")))
        self.assertEqual(result.returncode, 0, result.stderr)
        entry = self.ledger()[-1]
        self.assertEqual((entry["verdict"], entry["verdict_comment_id"], entry["signer"],
                          entry["caller"]),
                         ("allowed", APPROVE_784_COMMENT, "pulp-review",
                          "shipyard merge-steward"))

    def flaky(self, token: str, times: int) -> pathlib.Path:
        """A gh that answers the first ``times`` calls carrying the exact argv
        ``token`` with HTTP 503, then defers to the table-driven fake."""
        counter = self.root / "flaky-count"
        counter.unlink(missing_ok=True)
        wrapper = self.root / "gh-flaky"
        wrapper.write_text(
            f"#!{sys.executable}\n"
            "import os, subprocess, sys\n"
            f"counter = {str(counter)!r}\n"
            f"if {token!r} in sys.argv[1:]:\n"
            "    n = int(open(counter).read()) if os.path.exists(counter) else 0\n"
            "    open(counter, 'w').write(str(n + 1))\n"
            f"    if n < {times}:\n"
            "        sys.stderr.write('gh: Service Unavailable (HTTP 503)\\n'); sys.exit(1)\n"
            f"sys.exit(subprocess.call([{str(self.root / 'gh')!r}, *sys.argv[1:]]))\n",
            encoding="utf-8")
        wrapper.chmod(wrapper.stat().st_mode | stat.S_IXUSR)
        return wrapper

    def flaky_calls(self) -> int:
        counter = self.root / "flaky-count"
        return int(counter.read_text()) if counter.is_file() else 0

    def test_a_read_blip_is_retried_once_and_a_second_failure_still_refuses(self) -> None:
        # Shipyard#1309: one HTTP 503 on the pull-request read refused approved
        # heads as if unreviewed. The guard now reads once more, two seconds
        # later; a second failure is final and the landing stays refused.
        signers = self.guards / "reviewer-signers.json"
        signers.write_text(json.dumps({"default": ["pulp-review"]}), encoding="utf-8")
        answers = self.approved_784(comments=self.signed("pulp-review"))
        pull = "repos/danielraffel/Shipyard/pulls/784"
        blip = self.land(answers, GHAPP_REAL_GH=str(self.flaky(pull, times=1)))
        self.assertEqual(blip.returncode, 0, blip.stderr)
        self.assertIn("queue-arm-guard: note: cannot read live PR state: gh: Service Unavailable "
                      "(HTTP 503); a transient GitHub read, retrying once in 2s", blip.stderr)
        self.assertEqual(self.flaky_calls(), 2, "the failed read and its one retry")
        self.assertEqual(self.ledger()[-1]["verdict"], "allowed")
        # Negative control: the retry fails too, so the guard fails closed,
        # says so, and never reads a third time.
        outage = self.land(answers, GHAPP_REAL_GH=str(self.flaky(pull, times=5)))
        self.assertEqual(outage.returncode, 1, outage.stderr)
        self.assertIn("cannot read live PR state: gh: Service Unavailable (HTTP 503) "
                      "(after one retry)", outage.stderr)
        self.assertEqual(self.flaky_calls(), 2, "exactly one retry, never a third read")
        self.assertEqual(self.ledger()[-1]["verdict"], "refused")

    def test_a_signer_not_on_the_list_is_refused(self) -> None:
        signers = self.guards / "reviewer-signers.json"
        signers.write_text(json.dumps({"default": ["pulp-review"]}), encoding="utf-8")
        result = self.land(self.approved_784(comments=self.signed("someone-else")))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("its signer someone-else is not one of pulp-review", result.stderr)
        self.assertEqual(self.ledger()[-1]["verdict"], "refused")

    def test_a_request_it_cannot_judge_is_refused_and_recorded(self) -> None:
        result = self.run_guard(["api", "graphql", "--input", "-"], [], "danielraffel/Shipyard",
                                SHIPYARD_QUEUE_ARM_REVIEW_ONLY="1", **self.nonce("review-only"))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(self.ledger()[-1]["verdict"], "refused")

    def test_review_only_without_a_valid_nonce_runs_every_rule(self) -> None:
        # A queued head with an exact-head approval: the review rule alone
        # allows it, the queue-state rules refuse it.
        signers = self.guards / "reviewer-signers.json"
        signers.write_text(json.dumps({"default": ["pulp-review"]}), encoding="utf-8")
        graphql = opened(review_fixture("shipyard-784-graphql.json"))
        graphql["data"]["repository"]["pullRequest"]["autoMergeRequest"] = {
            "enabledAt": "2026-10-12T22:00:00Z"}
        answers = self.case("shipyard-784", graphql=graphql, comments=self.signed("pulp-review"))
        allowed = self.land(answers)
        self.assertEqual(allowed.returncode, 0, allowed.stderr)
        replayed = self.nonce("review-only")
        self.assertEqual(self.land(answers, **replayed).returncode, 0)
        for label, env in (("no nonce", {"SHIPYARD_QUEUE_MUTATION_NONCE": ""}),
                           ("wrong nonce", {"SHIPYARD_QUEUE_MUTATION_NONCE": "f" * 64}),
                           ("replayed nonce", replayed)):
            with self.subTest(label):
                result = self.land(answers, **env)
                self.assertIn("ignoring SHIPYARD_QUEUE_ARM_REVIEW_ONLY=1", result.stderr)
                self.assertIn("is already armed since", result.stderr)
                self.assertEqual(result.returncode, 1, result.stderr)


class WriterIdentity(unittest.TestCase):
    """Every guard-log row this guard writes names its session and agent."""

    def test_a_carry_row_and_an_override_row_say_which_process_wrote_them(self) -> None:
        with tempfile.TemporaryDirectory() as scratch, mock.patch.dict(
                os.environ, {"SHIPYARD_GHAPP_GUARDS_DIR": scratch,
                             "CLAUDE_CODE_SESSION_ID": "sess-c", "SHIPYARD_AGENT_ID": "agent-c"}):
            guard.log_carry({"repo": "o/r", "approved": "a", "head": "b"})
            guard.audit_override("refused")
            for name in (guard.REBASE_CARRY_LOG, guard.OVERRIDES_LOG):
                rows = [json.loads(line) for line in
                        (pathlib.Path(scratch) / name).read_text(encoding="utf-8").splitlines()]
                self.assertEqual([(row["session"], row["agent"]) for row in rows],
                                 [("sess-c", "agent-c")], name)
        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertEqual(guard.writer_identity(), {"session": "unattributed"})


class FleetReviewRequiredConfig(unittest.TestCase):
    """The twin of src/head_approval/tests.rs's fleet_review_required tests."""

    def test_the_base_switch_requires_review_on_a_repository_off_the_compiled_list(self) -> None:
        for host_default in (False, True):
            with self.subTest(host_default=host_default):
                policy = guard.review_policy("[auto_merge]\nfleet_review_required = true\n",
                                             "danielraffel/not-listed", host_default)
                self.assertIs(policy["required"], True)
                self.assertIs(policy["any_but_author"], True)
        strict_off = guard.review_policy(
            "[auto_merge]\narm_requires_head_approval = false\nfleet_review_required = true\n",
            "danielraffel/not-listed", False)
        self.assertIs(strict_off["required"], True)
        strict_on = guard.review_policy(
            "[auto_merge]\narm_requires_head_approval = true\n"
            "reviewer_identities = [\"reviewer\"]\n"
            "fleet_review_required = true\n",
            "danielraffel/not-listed", False)
        self.assertIs(strict_on["required"], True)
        self.assertIs(strict_on["any_but_author"], False)
        self.assertEqual(strict_on["reviewers"], ["reviewer"])

    def test_false_or_absent_changes_nothing(self) -> None:
        for config in ("[auto_merge]\nfleet_review_required = false\n", "[auto_merge]\n", None):
            with self.subTest(config=config):
                policy = guard.review_policy(config, "danielraffel/not-listed", False)
                self.assertIs(policy["required"], False)
                self.assertIs(policy["any_but_author"], False)

    def test_a_non_boolean_switch_is_refused(self) -> None:
        for value in ('"yes"', "1", "[]"):
            with self.subTest(value=value), self.assertRaises(guard.GuardError):
                guard.review_policy(f"[auto_merge]\nfleet_review_required = {value}\n",
                                    "danielraffel/not-listed", False)


class CarryExclusionConfig(unittest.TestCase):
    """The twin of src/head_approval/tests.rs's carry_paths tests."""

    @staticmethod
    def paths(config: str) -> list[str]:
        policy = guard.review_policy(f"[auto_merge]\n{config}\n", "danielraffel/Shipyard", False)
        return policy["carry_excluded"]

    @staticmethod
    def carries(path: str, excluded: list[str]) -> bool:
        return guard.carry_excluded([path], excluded) is None

    def test_extra_globs_add_to_the_defaults_and_to_a_replaced_list(self) -> None:
        extra = self.paths('carry_excluded_paths_extra = ["docs/**"]')
        self.assertFalse(self.carries("docs/x.md", extra))
        self.assertFalse(self.carries(".github/workflows/ci.yml", extra))
        # Control: without the extra glob the same path carries.
        self.assertTrue(self.carries("docs/x.md", self.paths("carry_excluded_paths_extra = []")))
        replaced = self.paths('carry_excluded_paths = ["a/**"]\n'
                              'carry_excluded_paths_extra = ["b/**"]')
        self.assertEqual(replaced, ["a/**", "b/**"])
        # The replace list still replaces: a default path now carries.
        self.assertTrue(self.carries(".github/workflows/ci.yml", replaced))

    def test_an_allow_reincludes_a_default_path_and_nothing_else(self) -> None:
        allowed = self.paths('carry_excluded_paths_allow = '
                             '[".shipyard/notes/**", "release-please-config.json"]')
        self.assertTrue(self.carries(".shipyard/notes/a.toml", allowed))
        self.assertTrue(self.carries("release-please-config.json", allowed))
        for path in (".shipyard/config.toml", ".shipyard/other.toml",
                     ".release-please-manifest.json", ".shipyard/notes/signing.toml"):
            with self.subTest(path=path):
                self.assertFalse(self.carries(path, allowed))
        # Control: without the allow the same paths never carry.
        defaults = list(guard.DEFAULT_CARRY_EXCLUDED_PATHS)
        self.assertFalse(self.carries(".shipyard/notes/a.toml", defaults))
        self.assertFalse(self.carries("release-please-config.json", defaults))

    def test_a_refused_allow_turns_every_carry_off(self) -> None:
        for entry, why in (
                (".github/workflows/ci.yml", "overlaps .github/workflows/**"),
                (".github/workflows/**", "overlaps .github/workflows/**"),
                ("tools/ci/run.sh", "overlaps tools/ci/**"),
                ("tools/ci/sub/**", "overlaps tools/ci/**"),
                ("scripts/ghapp_queue_arm_guard.py", "overlaps scripts/ghapp*"),
                ("src/auto_arm/**", "overlaps src/auto_arm"),
                ("tools/release/codesign.sh", "overlaps **/*codesign*"),
                ("x/notarize.sh", "overlaps **/*notariz*"),
                (".shipyard/**", "overlaps .shipyard/config.toml"),
                (".shipyard/config.toml", "overlaps .shipyard/config.toml"),
                (".agents/contract.toml", "overlaps .agents/contract.toml"),
                ("docs/x.md", "is not under a default"),
                ("src/lib.rs", "is not under a default"),
                (".shipyard/*.toml", "is not a repository path"),
                (".shipyard/../tools/ci/run.sh", "is not a repository path"),
                ("/.shipyard/a", "is not a repository path")):
            with self.subTest(entry=entry):
                self.assertIn(why, guard.carry_allow_error(entry) or "")
                with self.assertRaisesRegex(guard.GuardError, re.escape(entry)):
                    guard.carry_paths({"carry_excluded_paths_allow": [entry]})
                policy = guard.review_policy(
                    f"[auto_merge]\ncarry_excluded_paths_allow = [{json.dumps(entry)}]\n",
                    "danielraffel/Shipyard", False)
                self.assertEqual(policy["carry_excluded"], ["**"])
                self.assertIn(entry, policy["carry_error"])
        # Control: an allowed default path is accepted.
        self.assertIsNone(guard.carry_allow_error(".shipyard/notes/a.toml"))
        self.assertIsNone(guard.carry_allow_error(".release-please-manifest.json"))

    def test_a_bang_outside_the_allow_list_or_a_non_list_turns_every_carry_off(self) -> None:
        for config in ('carry_excluded_paths = ["!tools/ci/**"]',
                       'carry_excluded_paths_extra = ["!tools/ci/**"]',
                       'carry_excluded_paths_extra = "docs/**"',
                       'carry_excluded_paths_allow = ".shipyard/notes/**"'):
            with self.subTest(config=config):
                self.assertEqual(self.paths(config), ["**"])
        # Control: the same globs, well formed, are read.
        self.assertTrue(self.carries(
            ".shipyard/notes/a", self.paths('carry_excluded_paths_allow = [".shipyard/notes/**"]')))

    def test_a_protected_path_never_carries_even_when_a_replaced_list_allows_it(self) -> None:
        self.assertFalse(self.carries("tools/ci/run.sh", ["tools/**", "!tools/ci/run.sh"]))
        # Control: an unprotected path the `!` names carries.
        self.assertTrue(self.carries("tools/x.sh", ["tools/**", "!tools/x.sh"]))

    def test_the_protected_globs_match_src_head_approval_rs(self) -> None:
        source = (pathlib.Path(__file__).resolve().parent.parent / "src" / "head_approval.rs"
                  ).read_text(encoding="utf-8")
        block = source.split("pub const PROTECTED_CARRY_PATHS: &[&str] = &[", 1)[1].split("];", 1)[0]
        self.assertEqual(tuple(re.findall(r'"([^"]+)"', block)), guard.PROTECTED_CARRY_PATHS)


class CarryHistory:
    """A scratch git repository: a base, a pull request that adds a guard line
    (and optionally changes a binary), its approved head, and a base commit
    since; with the updates the carry rule judges."""

    def __init__(self, path: pathlib.Path, binary: bool = False, large_text: bool = False,
                 extra: dict[str, bytes] | None = None) -> None:
        self.path = path
        path.mkdir(parents=True)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.email", "r@r")
        self.git("config", "user.name", "r")
        self.serve_commits()
        self.write("guard.c", "".join(f"line {n}\n" for n in range(1, 61)).encode())
        if binary:
            self.write("x.bin", b"\x00\x01base-binary")
        self.git("add", "-A")
        self.git("commit", "-qm", "base0")
        self.git("checkout", "-qb", "pr")
        lines = (self.path / "guard.c").read_text().splitlines(keepends=True)
        lines.insert(9, "  if (!authorized) return;\n")
        self.write("guard.c", "".join(lines).encode())
        if binary:
            self.write("x.bin", b"\x00\x01pr-binary-v1")
        if large_text:
            self.write("fixture.json", ('{"rows": [' + ",".join(['{"k": "v"}'] * 40_000)
                                        + "]}").encode())
            self.git("add", "fixture.json")
        for name, data in (extra or {}).items():
            (self.path / name).parent.mkdir(parents=True, exist_ok=True)
            self.write(name, data)
            self.git("add", name)
        self.git("commit", "-qam", "pr: add guard")
        self.approved = self.git("rev-parse", "HEAD")
        # What the review was shown: the comparison against the base as it
        # stood then.
        self.review_base = self.git("merge-base", self.approved, "main")
        self.git("checkout", "-q", "main")
        self.write("other.txt", b"unrelated\n")
        self.git("add", "other.txt")
        self.git("commit", "-qm", "base1")

    def git(self, *args: str) -> str:
        return subprocess.run(["git", *args], cwd=self.path, capture_output=True, text=True,
                              check=True).stdout.strip()

    def write(self, name: str, data: bytes) -> None:
        (self.path / name).write_bytes(data)

    def replace(self, name: str, old: str, new: str) -> None:
        text = (self.path / name).read_text()
        assert old in text, (name, old)
        (self.path / name).write_text(text.replace(old, new, 1))

    def serve_commits(self) -> None:
        """Let the carry's mirror fetch unadvertised commits from here."""
        self.git("config", "uploadpack.allowAnySHA1InWant", "true")
        self.git("config", "uploadpack.allowFilter", "true")

    def append(self, name: str, text: str, at_start: bool = False) -> None:
        old = (self.path / name).read_text() if (self.path / name).exists() else ""
        (self.path / name).write_text(text + old if at_start else old + text)

    def restore(self, name: str, commit: str) -> None:
        self.git("checkout", commit, "--", name)

    def move_guard_line(self, to: int) -> None:
        lines = [line for line in (self.path / "guard.c").read_text().splitlines(keepends=True)
                 if "authorized" not in line]
        lines.insert(to - 1, "  if (!authorized) return;\n")
        self.write("guard.c", "".join(lines).encode())

    def on_base(self, edit: Any) -> None:
        self.git("checkout", "-q", "main")
        edit()
        self.git("commit", "-qam", "base edit")

    def merge(self, edit: Any = None) -> str:
        """Merge the base into the approved head, optionally editing the merge."""
        self.git("checkout", "-q", "-B", "head", self.approved)
        self.git("merge", "-q", "--no-commit", "main")
        if edit is not None:
            edit()
        self.git("add", "-A")
        self.git("commit", "-qm", "Merge branch 'main' into pr")
        return self.git("rev-parse", "HEAD")

    def merge_again(self) -> str:
        """Merge the base into the current merged head, one more clean update."""
        self.git("checkout", "-q", "head")
        self.git("merge", "-q", "--no-edit", "-m", "Merge branch 'main' into pr", "main")
        return self.git("rev-parse", "HEAD")

    def replace_line(self, number: int, text: str) -> None:
        lines = (self.path / "guard.c").read_text().splitlines(keepends=True)
        index = next(i for i, line in enumerate(lines) if line == f"line {number}\n")
        lines[index] = text
        self.write("guard.c", "".join(lines).encode())

    def rebase(self, after: Any = None, resolve: Any = None) -> str:
        """Rebase the approved head onto the base; ``resolve`` settles a
        conflict by hand, ``after`` amends the rebased head."""
        self.git("checkout", "-q", "-B", "rebased", self.approved)
        done = subprocess.run(["git", "rebase", "-q", "main"], cwd=self.path,
                              capture_output=True, text=True)
        if done.returncode != 0:
            if resolve is None:
                raise AssertionError(f"unexpected conflict: {done.stdout}{done.stderr}")
            resolve()
            self.git("add", "-A")
            subprocess.run(["git", "-c", "core.editor=true", "rebase", "--continue"],
                           cwd=self.path, capture_output=True, text=True, check=True)
        elif resolve is not None:
            raise AssertionError("the rebase was expected to conflict")
        if after is not None:
            after()
            self.git("add", "-A")
            self.git("commit", "-q", "--amend", "--no-edit")
        return self.git("rev-parse", "HEAD")

    def rewrite(self) -> str:
        """The pull request's change re-made on the base: same content, a
        head that does not descend from the approved one."""
        self.git("checkout", "-q", "-B", "rewritten", "main")
        self.restore("guard.c", self.approved)
        self.git("commit", "-qam", "pr: add guard (rebased)")
        return self.git("rev-parse", "HEAD")


class RebaseCarryRenames(unittest.TestCase):
    """A pull request's rename source is its file too (in-process, over
    crafted comparison answers, since the git-backed fake lists no renames)."""

    APPROVED, HEAD, OLD, NEW = "a" * 40, "b" * 40, "c" * 40, "d" * 40

    def carry(self, approved_source: str, head_source: str, base_files: list[str]
              ) -> str | None:
        def rename(source: str) -> list[dict[str, Any]]:
            return [{"filename": "b.py", "status": "renamed", "previous_filename": source,
                     "sha": "1" * 40, "patch": "@@"}]

        def fake(arguments: list[str]) -> Any:
            path = arguments[-1]
            if path.endswith(f"compare/main...{self.APPROVED}"):
                return {"merge_base_commit": {"sha": self.OLD}, "files": rename(approved_source)}
            if path.endswith(f"compare/main...{self.HEAD}"):
                return {"merge_base_commit": {"sha": self.NEW}, "files": rename(head_source)}
            if path.endswith(f"compare/{self.OLD}...{self.NEW}"):
                return {"status": "ahead", "files": [
                    {"filename": name, "status": "modified", "sha": "2" * 40, "patch": "@@"}
                    for name in base_files]}
            raise AssertionError(f"unexpected read {arguments}")

        with mock.patch.object(guard, "run_real_gh", side_effect=fake), \
                mock.patch.object(guard, "run_real_gh_text", return_value="diff"), \
                mock.patch.object(guard, "patch_id", return_value="5" * 40), \
                mock.patch.object(guard, "tree_modes", return_value={"b.py": 0o100644}), \
                mock.patch.object(guard, "required_not_run_in_full", return_value=None), \
                mock.patch.object(guard, "carry_merge_base_refusal", return_value=None):
            refusal, _ = guard.rebase_carry("o/r", "main", self.APPROVED, self.HEAD)
        return refusal

    def test_a_base_edit_to_the_prs_rename_source_does_not_carry(self) -> None:
        # The base re-indents a.py; a rebase that keeps the approved b.py drops
        # it, and patch-id (whitespace-blind) cannot see that.
        refusal = self.carry("a.py", "a.py", ["a.py"])
        self.assertIsNotNone(refusal)
        self.assertIn("a.py was changed, renamed or deleted by the base", refusal)
        # Control: a base edit elsewhere carries.
        self.assertIsNone(self.carry("a.py", "a.py", ["elsewhere.py"]))

    def test_a_different_rename_source_does_not_carry(self) -> None:
        refusal = self.carry("a.py", "c.py", [])
        self.assertIsNotNone(refusal)
        self.assertIn("b.py is renamed from c.py", refusal)
        self.assertNotIn("changed, renamed or deleted by the base", refusal)


class BaseTouched(unittest.TestCase):
    """A file the base renamed or deleted is touched under both of its names."""

    def test_renames_and_deletions_are_touched(self) -> None:
        touched = guard._base_touched({"files": [
            {"filename": "new/guard.c", "previous_filename": "guard.c", "status": "renamed"},
            {"filename": "gone.c", "status": "removed"},
            {"filename": "edited.c", "status": "modified"},
        ]})
        self.assertEqual(touched, {"new/guard.c", "guard.c", "gone.c", "edited.c"})
        before = {"guard.c": ("modified", "a" * 40, True)}
        refusal = guard._reapplies_exactly("o/r", "b" * 40, "c" * 40, before, before, touched)
        self.assertEqual(refusal, "guard.c was changed, renamed or deleted by the base between "
                                  "the merge bases")

    def test_a_listing_at_the_cap_refuses(self) -> None:
        with self.assertRaises(guard.GuardError):
            guard._base_touched({"files": [{"filename": f"f{n}"} for n in range(300)]})


class AbsorbedHistory(CarryHistory):
    """A sibling branch adds the guard line; the pull request is built on the
    sibling (reverting it when ``revert``) and adds feature.txt; the sibling
    then lands on the base by a merge commit (and the base edits guard.c
    elsewhere when ``base_edits_guard``)."""

    def __init__(self, path: pathlib.Path, revert: bool, base_edits_guard: bool,
                 sibling_moves_on: bool = False, queued: bool = False) -> None:
        self.path = path
        path.mkdir(parents=True)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.email", "r@r")
        self.git("config", "user.name", "r")
        self.serve_commits()
        self.write("guard.c", "".join(f"line {n}\n" for n in range(1, 61)).encode())
        self.git("add", "-A")
        self.git("commit", "-qm", "base0")
        self.git("checkout", "-qb", "sibling")
        self.replace("guard.c", "line 9\n", "line 9\n  if (!authorized) return;\n")
        self.git("commit", "-qam", "sibling: add guard")
        if queued:
            # The merge queue's commit for the sibling: the base plus it.
            self.git("checkout", "-q", "-b", "queue", "main")
            self.git("merge", "-q", "--no-ff", "-m", "Merge the sibling (queued)", "sibling")
            self.git("checkout", "-qb", "pr")
            self.git("revert", "--no-edit", "-m", "1", "HEAD")
        else:
            self.git("checkout", "-qb", "pr")
        if revert:
            self.git("revert", "--no-edit", "HEAD")
        self.write("feature.txt", b"harmless\n")
        self.git("add", "feature.txt")
        self.git("commit", "-qm", "feature")
        self.approved = self.git("rev-parse", "HEAD")
        self.review_base = self.git("merge-base", self.approved, "main")
        self.review_files = self.git("diff", "--name-only", "main...pr").split()
        if sibling_moves_on:
            self.git("checkout", "-q", "sibling")
            self.write("other.txt", b"sibling moves on\n")
            self.git("add", "other.txt")
            self.git("commit", "-qm", "sibling: other")
        self.git("checkout", "-q", "main")
        if queued:
            # The queue lands Q by a fast-forward, and the base moves on.
            self.git("merge", "-q", "--ff-only", "queue")
            self.write("other.txt", b"after the queue\n")
            self.git("add", "other.txt")
            self.git("commit", "-qm", "base after the queue")
        else:
            self.git("merge", "-q", "--no-ff", "-m", "Merge the sibling", "sibling")
        if base_edits_guard:
            self.replace("guard.c", "line 50\n", "line 50 from the base\n")
            self.git("commit", "-qam", "base edit")


@unittest.skipUnless(os.name == "posix", "process groups are POSIX")
class CarryMirrorGit(unittest.TestCase):
    """The carry mirror's git runs bounded."""

    def test_the_credential_helper_names_only_a_shell_inert_gh(self) -> None:
        with tempfile.TemporaryDirectory() as scratch:
            for gh, refused in (("/bin/gh;touch pwned", True), ("gh", True),
                                ("/opt/x/gh $(id)", True), ("/opt/homebrew/bin/gh", False)):
                env = {"GHAPP_REAL_GH": gh, "HOME": scratch, "PATH": "/usr/bin:/bin",
                       "SHIPYARD_CARRY_MIRROR_DIR": scratch,
                       "SHIPYARD_CARRY_MIRROR_REMOTE": "https://example.invalid/{repo}.git"}
                with self.subTest(gh=gh), mock.patch.dict(os.environ, env, clear=True):
                    if refused:
                        refusal = guard.carry_merge_base_refusal(
                            "o/r", "main", "a" * 40, ["b" * 40], "b" * 40, "c" * 40)
                        self.assertIn("is not an absolute path of letters", refusal or "")
                        # Refused before anything is written.
                        self.assertEqual(list(pathlib.Path(scratch).iterdir()), [])
                    else:
                        self.assertEqual(guard._mirror_gh(), gh)

    def test_the_mirror_fetches_only_with_an_app_token(self) -> None:
        with tempfile.TemporaryDirectory() as scratch:
            gh = pathlib.Path(scratch) / "bin" / "gh"
            gh.parent.mkdir()
            for token, expected in (("gho_personal", "personal account, not the GitHub App"),
                                    ("", "holds no token for github.com"),
                                    ("ghs_installation", "cannot fetch the commits")):
                gh.write_text(
                    "#!/bin/sh\n"
                    f'if [ "$1 $2" = "auth token" ]; then [ -n "{token}" ] || exit 1; '
                    f'echo "{token}"; exit 0; fi\n'
                    'case "$*" in *mergeQueue*) '
                    'echo \'{"data": {"repository": {"mergeQueue": null}}}\'; exit 0;; esac\n'
                    f'echo \'{{"object": {{"sha": "{"d" * 40}"}}}}\'\n')
                gh.chmod(0o755)
                env = {"GHAPP_REAL_GH": str(gh), "HOME": scratch, "PATH": "/usr/bin:/bin",
                       "SHIPYARD_CARRY_MIRROR_DIR": str(pathlib.Path(scratch) / "m"),
                       "SHIPYARD_CARRY_MIRROR_REMOTE": "https://example.invalid/{repo}.git"}
                with self.subTest(token=token), mock.patch.dict(os.environ, env, clear=True):
                    refusal = guard.carry_merge_base_refusal(
                        "o/r", "main", "a" * 40, ["b" * 40], "b" * 40, "c" * 40) or ""
                    self.assertIn(expected, refusal)
                    self.assertNotIn(token or "\0", refusal)

    def test_without_home_the_mirror_directory_is_unknown_not_off(self) -> None:
        sha = "0" * 40
        # This module switches the default remote off; the real default is on.
        for env in ({}, {"HOME": ""}):
            with self.subTest(env=env), mock.patch.dict(os.environ, env, clear=True), \
                    mock.patch.object(guard, "CARRY_MIRROR_REMOTE_DEFAULT",
                                      "https://github.com/{repo}.git"):
                refusal = guard.carry_merge_base_refusal("a/b", "main", sha, [sha], sha, sha) or ""
                self.assertIn("the mirror directory is unknown", refusal)
                self.assertIn("SHIPYARD_CARRY_MIRROR_DIR", refusal)
                self.assertNotIn("is off", refusal)
        # Control: off still reads as off.
        with mock.patch.dict(os.environ, {"SHIPYARD_CARRY_MIRROR_REMOTE": "off"}, clear=True):
            refusal = guard.carry_merge_base_refusal("a/b", "main", sha, [sha], sha, sha) or ""
            self.assertIn("is off", refusal)

    def test_only_the_signature_block_records_a_review_base(self) -> None:
        a, b, c = "a" * 40, "b" * 40, "c" * 40
        sign = ("reviewer: infra-review2\nsession: infra-review2 (team-lead team, agent "
                "infra-review2, host m3)\n<!-- session: m3/x agent: infra-review2 -->\n")
        verdict = f"verdict: APPROVE head:{b}"
        # Controls: the line below the last reviewer line, among the block's
        # session, stamp, accepted-item and verdict lines, counts.
        for body in (f"Looks right.\n\n{sign}review-base: {a}\n{verdict}\n",
                     f"{sign}review-base: {a}\n{verdict}",
                     f"x\nreviewer: infra-review2\nreview-base: {a}\n{verdict}",
                     f"x\n{sign}accept-review-item: 7\nreview-base: {a}\n{verdict}\n\n",
                     f"x\n{sign}{verdict}\nreview-base: {a}",
                     f"x\n{sign}review-base: {a}\n{verdict}\n".replace("\n", "\r\n"),
                     f"review-base: {c}\n\nx\n{sign}review-base: {a}\n{verdict}"):
            with self.subTest(body=body):
                self.assertEqual(guard.trailer_review_base(body), a)
        # Anything above the last reviewer line, however it is wrapped or
        # stamped, counts for nothing.
        for body in (f"see:\n\n    review-base: {a}\n{sign}{verdict}",
                     f"```\nlog\n~~~\nreview-base: {a}\n```\n{sign}{verdict}",
                     f"<pre>\nreview-base: {a}\n</pre>\n{sign}{verdict}",
                     f"> quoted\u2028review-base: {a}\n{sign}{verdict}",
                     f"<!--\nreview-base: {a}\n-->\n{sign}{verdict}",
                     f"Tail of the pasted log:\nreview-base: {a}\n{sign}{verdict}",
                     f"x\n<!-- review-model-v1: provider=claude -->\nreview-base: {a}\n"
                     f"{sign}{verdict}",
                     f"x\nreviewer: quoted\nreview-base: {a}\n{sign}{verdict}",
                     # Any other line in the block.
                     f"x\n{sign}review-base: {a}\nnote\n{verdict}",
                     f"x\n{sign}more text\nreview-base: {a}\n{verdict}",
                     f"x\n{sign} review-base: {a}\n{verdict}",
                     f"x\n{sign}review-base: {a} \n{verdict}",
                     f"x\n{sign}review-base: {a.upper()}\n{verdict}",
                     f"x\n{sign}review-base:{a}\n{verdict}",
                     f"x\n{sign}review-base:\t{a}\n{verdict}",
                     f"review-base: {a}\n{verdict}\n",
                     f"x\n{sign}{verdict}",
                     # Two or more lines in the block, even naming one commit twice.
                     f"x\n{sign}review-base: {a}\nreview-base: {c}\n{verdict}",
                     f"x\n{sign}review-base: {a}\nreview-base: {a}\n{verdict}",
                     f"x\n{sign}review-base: {a}\n{verdict}\nreview-base: {c}"):
            with self.subTest(body=body):
                self.assertIsNone(guard.trailer_review_base(body))

    def test_a_verdict_in_the_layout_the_reviewer_posts_records_its_review_base(self) -> None:
        # The comment as the standing reviewer's brief has it posted: the
        # review model stamp above the signature, the review base below
        # `reviewer:`, the identity and session stamps ghapp adds, and the
        # verdict line last.
        a, b = "a" * 40, "b" * 40
        posted = ("Walked every changed file. No blocking defects found.\n\n"
                  "<!-- hold-findings-v1: W10= -->\n\n"
                  "<!-- review-model-v1: provider=codex model=default effort=high -->\n"
                  "reviewer: infra-review2\n"
                  "session: infra-review2 (team-lead team, agent infra-review2, host m3)\n"
                  f"review-base: {a}\n"
                  "<!-- shipyard-identity: agent=infra-review2 session=s host=h provider=codex -->\n"
                  "<!-- session: h/s agent: infra-review2 -->\n"
                  f"verdict: APPROVE head:{b}\n")
        self.assertEqual(guard.trailer_review_base(posted), a)
        # Control: the same comment with the line above the closing lines, as
        # the brief once placed it, records no base, so a carry refuses.
        above = posted.replace(f"review-base: {a}\n", "").replace(
            "<!-- review-model-v1", f"review-base: {a}\n<!-- review-model-v1")
        self.assertIsNone(guard.trailer_review_base(above))

    def test_the_carry_check_never_reads_the_merge_queue(self) -> None:
        # The review base is required on every base, so no merge-queue answer,
        # unreadable or not, changes the outcome.
        sha = "0" * 40
        unreadable = guard.GuardError("cannot read whether the base branch has a merge queue")
        with tempfile.TemporaryDirectory() as scratch, mock.patch.dict(os.environ, {
                "HOME": scratch, "SHIPYARD_CARRY_MIRROR_DIR": scratch,
                "SHIPYARD_CARRY_MIRROR_REMOTE": "/nonexistent"}, clear=True), \
                mock.patch.object(guard, "run_real_gh", return_value={"object": {"sha": sha}}), \
                mock.patch.object(guard, "base_has_merge_queue",
                                  side_effect=unreadable) as queue:
            refusal = guard.carry_merge_base_refusal("a/b", "main", sha, [sha], sha, sha)
            self.assertIn("cannot fetch the commits", refusal or "")
            refusal = guard.carry_merge_base_refusal("a/b", "main", sha, [sha], sha, None)
            self.assertIn("the approval records no review base", refusal or "")
        queue.assert_not_called()

    def test_an_unreadable_base_tip_is_refused(self) -> None:
        sha = "0" * 40
        with tempfile.TemporaryDirectory() as scratch, mock.patch.dict(os.environ, {
                "HOME": scratch, "SHIPYARD_CARRY_MIRROR_DIR": scratch,
                "SHIPYARD_CARRY_MIRROR_REMOTE": "/nonexistent"}, clear=True):
            for answer in ({}, {"object": {}}, {"object": {"sha": "abc"}}, [],
                           guard.GuardError("HTTP 502")):
                with self.subTest(answer=answer), mock.patch.object(
                        guard, "run_real_gh",
                        **({"side_effect": answer} if isinstance(answer, Exception)
                           else {"return_value": answer})):
                    refusal = guard.carry_merge_base_refusal("a/b", "main", sha, [sha], sha, sha)
                    self.assertIn("its merge base cannot be checked (cannot read the tip of main",
                                  refusal or "")
            # Control: a readable tip goes on to the mirror.
            with mock.patch.object(guard, "run_real_gh", return_value={"object": {"sha": sha}}):
                refusal = guard.carry_merge_base_refusal("a/b", "main", sha, [sha], sha, sha)
            self.assertIn("cannot fetch the commits", refusal or "")

    def test_a_symlinked_mirror_root_or_owner_directory_is_refused(self) -> None:
        sha = "0" * 40
        with tempfile.TemporaryDirectory() as scratch:
            real = pathlib.Path(scratch) / "real"
            real.mkdir(mode=0o700)
            (real / "a").mkdir(mode=0o700)
            linked_root = pathlib.Path(scratch) / "root-link"
            linked_root.symlink_to(real)
            owner_root = pathlib.Path(scratch) / "owner-root"
            owner_root.mkdir(mode=0o700)
            (owner_root / "a").symlink_to(real / "a")
            plain = pathlib.Path(scratch) / "plain"
            for root, expected in ((linked_root, f"{linked_root} is a symlink"),
                                   (owner_root, f"{owner_root / 'a'} is a symlink"),
                                   (plain, "cannot fetch the commits")):
                with self.subTest(root=root), mock.patch.dict(os.environ, {
                        "HOME": scratch, "SHIPYARD_CARRY_MIRROR_DIR": str(root),
                        "SHIPYARD_CARRY_MIRROR_REMOTE": "/nonexistent"}, clear=True), \
                        mock.patch.object(guard, "run_real_gh",
                                          return_value={"object": {"sha": sha}}):
                    refusal = guard.carry_merge_base_refusal("a/b", "main", sha, [sha], sha, sha)
                    self.assertIn(expected, refusal or "")
            # Nothing was written through either link.
            self.assertEqual(sorted(p.name for p in (real / "a").iterdir()), [])

    def test_git_answers_the_mirror_cannot_parse_refuse(self) -> None:
        tip, approved, newest = "1" * 40, "2" * 40, "3" * 40

        def fake(answers: dict[str, tuple[int, str]]) -> Any:
            def run(_mirror: Any, args: list[str], _timeout: int,
                    local_only: bool = False) -> subprocess.CompletedProcess:
                for key, (code, out) in answers.items():
                    if key in " ".join(args):
                        return subprocess.CompletedProcess(args, code, out, "")
                raise AssertionError(f"unexpected git {args}")
            return run

        mirror = pathlib.Path("/nonexistent")
        # An is-ancestor exit other than 0 or 1 is unreadable, never "no".
        for code, outcome in ((0, True), (1, False), (128, None), (129, None)):
            with self.subTest(code=code), mock.patch.object(
                    guard, "_mirror_git", fake({"--is-ancestor": (code, "")})):
                if outcome is None:
                    with self.assertRaises(guard._MirrorUnavailable):
                        guard._is_ancestor(mirror, tip, approved)
                else:
                    self.assertIs(guard._is_ancestor(mirror, tip, approved), outcome)
        # An unparsable first-parent count is unreadable.
        for out in ("", "x", "-1", "\u0663", "1 2"):
            with self.subTest(count=out), mock.patch.object(
                    guard, "_mirror_git", fake({"--count": (0, out)})):
                with self.assertRaises(guard._MirrorUnavailable):
                    guard._on_first_parent(mirror, tip, approved)
        with mock.patch.object(guard, "_mirror_git", fake({"--count": (0, "0"),
                                                           "--verify --quiet": (0, approved)})):
            self.assertTrue(guard._on_first_parent(mirror, tip, approved))
        # No merge base, or one git cannot name, refuses.
        for code, out in ((1, ""), (0, ""), (0, "nonsense"), (128, "")):
            with self.subTest(merge_base=(code, out)), mock.patch.object(
                    guard, "_mirror_git", fake({"refs/carry/tip": (0, tip),
                                                "merge-base --all": (code, out)})):
                self.assertEqual(
                    guard._first_parent_refusal(mirror, "main", approved, [], newest, tip, tip),
                    f"{approved[:12]} and {newest[:12]} have no merge base")

    def test_only_a_plain_branch_name_is_fetched(self) -> None:
        for name, ok in (("main", True), ("release/1.2", True), ("feature/x-y_z", True),
                         ("", False), ("-main", False), (".main", False), ("/main", False),
                         ("+main", False), ("a..b", False), ("a//b", False), ("main/", False),
                         ("main.lock", False), ("main.LOCK", False), ("ma in", False),
                         ("ma:in", False), ("refs/heads/*", False), ("main\n", False)):
            with self.subTest(name=name):
                self.assertEqual(guard._branch_name_ok(name), ok)
        sha = "0" * 40
        with tempfile.TemporaryDirectory() as scratch, mock.patch.dict(os.environ, {
                "HOME": scratch, "SHIPYARD_CARRY_MIRROR_DIR": scratch,
                "SHIPYARD_CARRY_MIRROR_REMOTE": "/nonexistent"}, clear=True):
            refusal = guard.carry_merge_base_refusal("a/b", "-main", sha, [sha], sha, sha) or ""
        self.assertIn("cannot be checked", refusal)
        self.assertIn("is not a branch name", refusal)

    def test_a_timeout_kills_the_whole_process_group(self) -> None:
        with tempfile.TemporaryDirectory() as scratch:
            pidfile = pathlib.Path(scratch) / "child.pid"
            # An alias that leaves a shell and a grandchild running, as a
            # credential helper or ssh under a hung fetch would. Killing git
            # alone leaves them holding its pipes, so the call would wait out
            # the grandchild's minute.
            alias = f"alias.hang=!sh -c 'sleep 60 & echo $! > {pidfile}; wait'"
            started = time.monotonic()
            with self.assertRaises(guard._MirrorUnavailable) as raised:
                guard._mirror_git(None, ["-c", alias, "hang"], timeout=2)
            self.assertIn("timed out", str(raised.exception))
            self.assertLess(time.monotonic() - started, 20)
            child = int(pidfile.read_text())
            for _ in range(50):
                try:
                    os.kill(child, 0)
                except ProcessLookupError:
                    break
                time.sleep(0.1)
            else:
                os.kill(child, 9)
                self.fail(f"grandchild {child} outlived the timeout")


class MergeTreeProof(unittest.TestCase):
    """_merge_tree_refusal on a scratch repository read in place."""

    def setUp(self) -> None:
        self.root = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.root, True)

    def test_a_criss_cross_has_two_merge_bases_and_does_not_carry(self) -> None:
        history = CarryHistory(self.root / "repo")
        # Criss-cross: the base merges the approved head while the pull
        # request merges the base's previous commit.
        history.git("checkout", "-q", "-B", "side", "main")
        history.git("merge", "-q", "--no-ff", "--no-edit", history.approved)
        newest = history.git("rev-parse", "HEAD")
        history.git("checkout", "-q", "-B", "pr2", history.approved)
        history.git("merge", "-q", "--no-ff", "--no-edit", "main")
        approved = history.git("rev-parse", "HEAD")
        self.assertEqual(len(history.git("merge-base", "--all", approved, newest).split()), 2)
        history.git("checkout", "-q", "-B", "head", approved)
        history.git("merge", "-q", "--no-edit", newest)
        head = history.git("rev-parse", "HEAD")
        refusal = guard._merge_tree_refusal(history.path, approved, newest, head, None)
        self.assertIn("have 2 merge bases, not one", refusal or "")

    def test_the_proof_writes_the_tree_and_refuses_a_different_one(self) -> None:
        history = CarryHistory(self.root / "repo")
        history.on_base(lambda: history.replace_line(50, "line 50 from the base\n"))
        newest = history.git("rev-parse", "main")
        head = history.merge()
        record: dict[str, Any] = {}
        self.assertIsNone(guard._merge_tree_refusal(history.path, history.approved, newest,
                                                    head, record))
        self.assertEqual(record["tree"], history.git("rev-parse", f"{head}^{{tree}}"))
        edited = history.merge(edit=lambda: history.append("guard.c", "x\n"))
        refusal = guard._merge_tree_refusal(history.path, history.approved, newest, edited, None)
        self.assertIn("is not git's merge", refusal or "")

    def test_an_unreadable_head_is_unavailable_not_a_carry(self) -> None:
        history = CarryHistory(self.root / "repo")
        newest = history.git("rev-parse", "main")
        with self.assertRaises(guard._MirrorUnavailable):
            guard._merge_tree_refusal(history.path, history.approved, newest, "f" * 40, None)


class MergeCarryRenames(unittest.TestCase):
    """The merge-only carry counts rename sources (in-process, over crafted
    comparison answers, since the git-backed fake lists no renames)."""

    APPROVED, HEAD, OLD, NEW, BASE_TIP = "a" * 40, "b" * 40, "c" * 40, "d" * 40, "e" * 40

    def carry(self, approved_source: str, head_source: str,
              base_files: list[dict[str, Any]]) -> str | None:
        def rename(source: str) -> list[dict[str, Any]]:
            return [{"filename": "b.py", "status": "renamed", "previous_filename": source,
                     "sha": "1" * 40, "patch": "@@"}]

        def fake(arguments: list[str]) -> Any:
            path = arguments[-1]
            if path.endswith(f"compare/{self.APPROVED}...{self.HEAD}"):
                return {"status": "ahead", "behind_by": 0, "total_commits": 1, "commits": [
                    {"sha": self.HEAD, "parents": [{"sha": self.APPROVED}, {"sha": self.BASE_TIP}]}]}
            if path.endswith(f"compare/{self.BASE_TIP}...main"):
                return {"status": "identical"}
            if path.endswith(f"compare/{self.BASE_TIP}...{self.APPROVED}"):
                return {"merge_base_commit": {"sha": self.OLD}, "files": rename(approved_source)}
            if path.endswith(f"compare/{self.BASE_TIP}...{self.HEAD}"):
                return {"merge_base_commit": {"sha": self.NEW}, "files": rename(head_source)}
            if path.endswith(f"compare/{self.OLD}...{self.NEW}"):
                return {"status": "ahead", "files": base_files}
            raise AssertionError(f"unexpected read {arguments}")

        def first_parent(*_: Any, merge_tree_head: str | None = None, **__: Any) -> str | None:
            # The first-parent checks pass; a merge-tree proof is not git's merge.
            return None if merge_tree_head is None else "not git's merge"

        mirror = (mock.patch.object(guard, "carry_merge_base_refusal", side_effect=first_parent)
                  if not isinstance(guard.carry_merge_base_refusal, mock.Mock)
                  else contextlib.nullcontext())
        with mock.patch.object(guard, "run_real_gh", side_effect=fake), \
                mock.patch.object(guard, "tree_modes", return_value={"b.py": 0o100644}), \
                mirror:
            return guard.merge_only_carry("o/r", "main", self.APPROVED, self.HEAD)

    @staticmethod
    def edited(name: str, previous: str | None = None) -> dict[str, Any]:
        entry = {"filename": name, "status": "renamed" if previous else "modified",
                 "sha": "2" * 40, "patch": "@@"}
        if previous:
            entry["previous_filename"] = previous
        return entry

    def test_a_base_edit_to_the_prs_rename_source_does_not_carry(self) -> None:
        refusal = self.carry("a.py", "a.py", [self.edited("a.py")])
        self.assertEqual(refusal, "a.py was changed by both the pull request and the base; "
                                  "the merge-tree rule: not git's merge")
        # Control: a base edit elsewhere carries.
        self.assertIsNone(self.carry("a.py", "a.py", [self.edited("elsewhere.py")]))

    def test_a_merge_tree_pass_that_proved_no_tree_does_not_carry(self) -> None:
        # Fail closed: a mirror check that returns no refusal but wrote no
        # tree for the merge-tree rule is not a proof.
        with mock.patch.object(guard, "carry_merge_base_refusal", return_value=None):
            refusal = self.carry("a.py", "a.py", [self.edited("a.py")])
        self.assertIn("the merge-tree rule: no tree was proved", refusal or "")

    def test_a_base_rename_of_the_prs_rename_source_does_not_carry(self) -> None:
        refusal = self.carry("a.py", "a.py", [self.edited("moved.py", previous="a.py")])
        self.assertEqual(refusal, "a.py was changed by both the pull request and the base; "
                                  "the merge-tree rule: not git's merge")

    def test_a_different_rename_source_does_not_carry(self) -> None:
        refusal = self.carry("a.py", "c.py", [])
        self.assertIsNotNone(refusal)
        self.assertIn("b.py is renamed from c.py", refusal)


class BlobSize(unittest.TestCase):
    """A whole-blob read must return exactly the blob's reported size."""

    def read(self, data: bytes, size: Any) -> bool:
        import base64
        blob = {"encoding": "base64", "content": base64.b64encode(data).decode(), "size": size}
        with mock.patch.object(guard, "run_real_gh", return_value=blob):
            return guard.blob_is_binary("o/r", "a" * 40)

    def test_truncated_or_empty_content_refuses_as_unknown(self) -> None:
        self.assertFalse(self.read(b"{}" * 10, 20))
        self.assertTrue(self.read(b"\x00\x01", 2))
        for data, size in ((b"{}" * 10, 21), (b"", 406888), (b"text", None)):
            with self.subTest(size=size), self.assertRaises(guard.GuardError) as raised:
                self.read(data, size)
            self.assertIn("cannot tell whether blob", str(raised.exception))


class TreeModes(unittest.TestCase):
    """Each file's mode is its own entry's, even behind a sibling with another mode."""

    def test_each_file_reads_its_own_entry(self) -> None:
        queries: list[str] = []

        def fake(arguments: list[str]) -> Any:
            queries.append(" ".join(arguments))
            return json.loads('''{"data": {"repository": {
            "d0": {"entries": [{"name": "a.sh", "mode": 33261}, {"name": "guard.c", "mode": 33188}]},
            "d1": {"entries": [{"name": "run", "mode": 33261}, {"name": "tool.py", "mode": 33188}]}}}}''')

        with mock.patch.object(guard, "run_real_gh", side_effect=fake):
            modes = guard.tree_modes("o/r", "abc", ["guard.c", "bin/sub/tool.py", "bin/sub/gone.txt"])
        self.assertIn('d0:object(expression:"abc:")', queries[0])
        self.assertIn('d1:object(expression:"abc:bin/sub")', queries[0])
        self.assertEqual(modes, {"guard.c": 0o100644, "bin/sub/tool.py": 0o100644,
                                 "bin/sub/gone.txt": None})


class ReviewIdentity(unittest.TestCase):
    """Who may approve, in-process."""

    HEAD = "a" * 40

    def comment(self, login: str, body: str, at: str | None = "2026-10-12T01:00:00Z",
                association: str = "COLLABORATOR") -> dict[str, Any]:
        kind = "Bot" if login.endswith("[bot]") else "User"
        return {"user": {"login": login, "type": kind}, "created_at": at, "updated_at": at,
                "body": body, "author_association": association}

    def test_an_edited_approve_never_counts_and_an_edited_hold_still_holds(self) -> None:
        # merge-queue-rehearsal#47: a pull request's own GITHUB_TOKEN edited an
        # App comment; the author stayed shipyard-local[bot] and only
        # updated_at moved.
        approve = dict(self.comment("shipyard-local[bot]", f"verdict: APPROVE head:{self.HEAD}",
                                    association="CONTRIBUTOR"),
                       updated_at="2026-10-12T01:00:00Z")
        self.assertTrue(guard.review_verdict(self.HEAD, "author", [approve], [],
                                             self.policy())[0], "control: unedited")
        edited = dict(approve, updated_at="2026-10-12T01:00:23Z")
        guard.EXCLUDED_APPROVALS.clear()
        self.assertFalse(guard.review_verdict(self.HEAD, "author", [edited], [], self.policy())[0])
        self.assertEqual(guard.EXCLUDED_APPROVALS,
                         ["shipyard-local[bot] (it was edited after it was posted)"])
        self.assertEqual(guard.approved_earlier_head(
            "c" * 40, "author", [approve], [], self.policy()), self.HEAD.lower())
        self.assertIsNone(guard.approved_earlier_head(
            "c" * 40, "author", [edited], [], self.policy()), "an edited APPROVE does not carry")
        hold = dict(self.comment("shipyard-local[bot]", f"verdict: HOLD head:{self.HEAD}",
                                 at="2026-10-12T02:00:00Z", association="CONTRIBUTOR"),
                    updated_at="2026-10-12T02:05:00Z")
        self.assertFalse(guard.review_verdict(self.HEAD, "author", [approve, hold], [],
                                              self.policy())[0])

    def test_unreadable_or_noncomparable_edit_times_count_as_edited(self) -> None:
        base = {"created_at": "2026-10-12T01:00:00Z"}
        self.assertFalse(guard.comment_edited(dict(base, updated_at="2026-10-12T01:00:00Z")))
        for updated in ("yesterday", "2026-10-12T01:00:00", 5, "", None):
            self.assertTrue(guard.comment_edited(dict(base, updated_at=updated)), updated)
        self.assertTrue(guard.comment_edited(base), "a missing updated_at")
        self.assertTrue(guard.comment_edited({"created_at": None, "updated_at": "x"}))
        # Malformed values that are equal still count as edited.
        for same in ("yesterday", "", "2026-10-12T01:00:00"):
            self.assertTrue(guard.comment_edited({"created_at": same, "updated_at": same}), same)

    def test_a_listed_humans_edited_approve_does_not_count(self) -> None:
        approve = dict(self.comment("danielraffel", f"verdict: APPROVE head:{self.HEAD}",
                                    association="OWNER"), updated_at="2026-10-12T01:00:00Z")
        listed = self.policy(("danielraffel",))
        self.assertTrue(guard.review_verdict(self.HEAD, "author", [approve], [], listed)[0])
        edited = dict(approve, updated_at="2026-10-12T01:00:09Z")
        self.assertFalse(guard.review_verdict(self.HEAD, "author", [edited], [], listed)[0])
        self.assertIsNone(guard._deciding_approval_comment(
            self.HEAD, "author", [edited], [], listed))

    def policy(self, humans: tuple[str, ...] = ()) -> dict[str, Any]:
        policy = guard.review_policy(None, "danielraffel/tartci", True)
        policy["humans"] = list(humans)
        policy["signers"] = None  # whatever this host's guards directory holds
        policy["sessions"] = None
        return policy

    def test_a_distinguishable_author_cannot_approve_their_own_head(self) -> None:
        mine = [self.comment("danielraffel", f"verdict: APPROVE head:{self.HEAD}", association="OWNER")]
        allowed, why = guard.review_verdict(self.HEAD, "danielraffel", mine, [], self.policy())
        self.assertFalse(allowed, why)
        self.assertIn("other than the PR author danielraffel", why)
        theirs = [self.comment("fable-graph", f"reviewed: {self.HEAD}")]
        listed = self.policy(("fable-graph", "danielraffel"))
        self.assertTrue(guard.review_verdict(self.HEAD, "danielraffel", theirs, [], listed)[0])
        self.assertFalse(guard.review_verdict(self.HEAD, "danielraffel", mine, [], listed)[0],
                         "listing a human never lets them approve their own pull request")

    def test_only_the_fleet_app_and_trusted_accounts_count(self) -> None:
        for association in ("NONE", "CONTRIBUTOR", "FIRST_TIME_CONTRIBUTOR", None):
            outsider = [self.comment("drive-by", f"reviewed: {self.HEAD}", association=association)]
            self.assertFalse(
                guard.review_verdict(self.HEAD, "shipyard-local[bot]", outsider, [], self.policy())[0],
                association)
        fleet = [self.comment("shipyard-local[bot]", f"reviewed: {self.HEAD}", association="CONTRIBUTOR")]
        self.assertTrue(guard.review_verdict(self.HEAD, "shipyard-local[bot]", fleet, [], self.policy())[0])

    def test_an_approved_review_on_the_head_counts(self) -> None:
        review = {"user": {"login": "fable-graph"}, "state": "APPROVED", "commit_id": self.HEAD,
                  "submitted_at": "2026-10-12T01:00:00Z", "author_association": "MEMBER"}
        listed = self.policy(("fable-graph",))
        self.assertTrue(guard.review_verdict(self.HEAD, "shipyard-local[bot]", [], [review], listed)[0])
        hold = dict(review, state="CHANGES_REQUESTED", submitted_at="2026-10-12T02:00:00Z")
        self.assertFalse(guard.review_verdict(self.HEAD, "shipyard-local[bot]", [], [review, hold], listed)[0])

    def test_a_human_approval_counts_only_when_the_base_lists_that_human(self) -> None:
        # pulp#10293: the owner's own account approved an App pull request a
        # minute before an agent armed it.
        review = {"user": {"login": "DanielRaffel"}, "state": "APPROVED", "commit_id": self.HEAD,
                  "submitted_at": "2026-10-14T17:50:05Z", "author_association": "OWNER"}
        marker = self.comment("danielraffel", f"verdict: APPROVE head:{self.HEAD}",
                              association="OWNER")
        guard.EXCLUDED_APPROVALS.clear()
        allowed, why = guard.review_verdict(self.HEAD, "shipyard-local[bot]", [], [review],
                                            self.policy())
        self.assertFalse(allowed, why)
        self.assertIn("human_reviewers", why)
        self.assertEqual(guard.EXCLUDED_APPROVALS, ["DanielRaffel"])
        self.assertFalse(guard.review_verdict(self.HEAD, "shipyard-local[bot]", [marker], [],
                                              self.policy())[0])
        listed = self.policy(("danielraffel",))
        self.assertTrue(guard.review_verdict(self.HEAD, "shipyard-local[bot]", [], [review], listed)[0])
        self.assertTrue(guard.review_verdict(self.HEAD, "shipyard-local[bot]", [marker], [], listed)[0])
        fleet = [self.comment("shipyard-local[bot]", f"verdict: APPROVE head:{self.HEAD}",
                              association="CONTRIBUTOR")]
        self.assertTrue(guard.review_verdict(self.HEAD, "shipyard-local[bot]", fleet, [],
                                             self.policy())[0])
        # An unlisted human's HOLD still stops the landing.
        hold = dict(review, state="CHANGES_REQUESTED", submitted_at="2026-10-14T18:00:00Z")
        self.assertFalse(guard.review_verdict(self.HEAD, "shipyard-local[bot]", fleet, [hold],
                                              self.policy())[0])

    def test_human_reviewers_is_read_from_the_base_config(self) -> None:
        policy = guard.review_policy('[auto_merge]\nhuman_reviewers = ["DanielRaffel"]\n',
                                     "Generous-Corp/pulp", True)
        self.assertEqual(policy["humans"], ["danielraffel"])
        self.assertEqual(guard.review_policy(None, "Generous-Corp/pulp", True)["humans"], [])

    def test_a_hold_with_no_readable_time_refuses_beside_a_newer_approval(self) -> None:
        comments = [
            self.comment("fable-graph", f"verdict: HOLD head:{self.HEAD}", at=None),
            self.comment("fable-graph", f"verdict: APPROVE head:{self.HEAD}", at="2026-10-12T05:00:00Z"),
        ]
        allowed, why = guard.review_verdict(self.HEAD, "shipyard-local[bot]", comments, [], self.policy())
        self.assertFalse(allowed, why)
        self.assertIn("posted with no readable time", why)

    def test_a_user_account_named_like_the_app_never_counts(self) -> None:
        # GitHub's GraphQL names the App `shipyard-local`, a login anyone can
        # register as a user; only the App itself is a Bot.
        for login in ("shipyard-local", "shipyard-local[bot]"):
            for association in ("NONE", "OWNER"):
                spoof = {"user": {"login": login, "type": "User"}, "author_association": association,
                         "created_at": "2026-10-12T01:00:00Z",
                         "updated_at": "2026-10-12T01:00:00Z",
                         "body": f"reviewer: pulp-review\nverdict: APPROVE head:{self.HEAD}"}
                self.assertFalse(guard.review_verdict(self.HEAD, "shipyard-local[bot]", [spoof], [],
                                                      self.policy())[0], (login, association))
        review = {"user": {"login": "shipyard-local", "type": "User"}, "state": "APPROVED",
                  "commit_id": self.HEAD, "submitted_at": "2026-10-12T01:00:00Z",
                  "author_association": "OWNER", "body": ""}
        self.assertFalse(guard.review_verdict(self.HEAD, "shipyard-local[bot]", [], [review],
                                              self.policy())[0])
        app = self.comment("shipyard-local[bot]", f"verdict: APPROVE head:{self.HEAD}",
                           association="CONTRIBUTOR")
        self.assertTrue(guard.review_verdict(self.HEAD, "shipyard-local[bot]", [app], [],
                                             self.policy())[0], "control: the App itself counts")

    def incident(self, name: str) -> tuple[dict[str, Any], str]:
        comment = review_fixture(name)
        # The trimmed capture keeps no updated_at; the live comment was
        # never edited.
        comment.setdefault("updated_at", comment.get("created_at"))
        head = guard.marker_verdict(comment["body"])[1]
        return comment, head

    def test_pulp_10315s_bare_unattributed_approve_never_counts(self) -> None:
        comment, head = self.incident("pulp-10315-unattributed-approve.json")
        guard.EXCLUDED_APPROVALS.clear()
        allowed, why = guard.review_verdict(head, "shipyard-local[bot]", [comment], [], self.policy())
        self.assertFalse(allowed, why)
        self.assertIn("shipyard-local[bot] (its session stamp is unattributed)",
                      guard.EXCLUDED_APPROVALS)

    def test_pulp_10320s_unsigned_approve_needs_an_allowed_signer(self) -> None:
        comment, head = self.incident("pulp-10320-unsigned-approve.json")
        signed = self.policy()
        signed["signers"] = ["pulp-review", "infra-review2"]
        guard.EXCLUDED_APPROVALS.clear()
        self.assertFalse(guard.review_verdict(head, "shipyard-local[bot]", [comment], [], signed)[0])
        self.assertIn("shipyard-local[bot] (it has no `reviewer: <name>` line)",
                      guard.EXCLUDED_APPROVALS)
        lines = comment["body"].rstrip("\n").split("\n")
        for signer, counts in (("pulp-review", True), ("Infra-Review2", True),
                               ("codex-g2h", False)):
            body = "\n".join([*lines[:-1], f"reviewer: {signer}", lines[-1]])
            self.assertEqual(guard.review_verdict(head, "shipyard-local[bot]",
                                                  [dict(comment, body=body)], [], signed)[0],
                             counts, signer)
        # A host with no signers file does not apply the rule.
        self.assertTrue(guard.review_verdict(head, "shipyard-local[bot]", [comment], [],
                                             self.policy())[0])

    def test_base_signer_identity_binding_accepts_only_the_stamped_host_and_agent(self) -> None:
        config = ('[auto_merge]\n'
                  'reviewer_signers = ["codex-review"]\n'
                  '[auto_merge.reviewer_signer_identities]\n'
                  'codex-review = ["Daniels-Mac-Studio-m3 agent:codex-reviewer"]\n')
        policy = guard.review_policy(config, "Generous-Corp/pulp", True)
        policy["sessions"] = None  # identity binding is repository-side, not host-local
        stamp = "<!-- session: Daniels-Mac-Studio-m3/rotating-session agent: codex-reviewer -->"
        good = self.comment("shipyard-local[bot]", f"reviewer: codex-review\n{stamp}\n"
                            f"verdict: APPROVE head:{self.HEAD}")
        self.assertTrue(guard.review_verdict(self.HEAD, "danielraffel", [good], [], policy)[0])
        for wrong in (
            "<!-- session: Daniels-M5-Studio/rotating-session agent: codex-reviewer -->",
            "<!-- session: Daniels-Mac-Studio-m3/rotating-session agent: other-agent -->",
            "<!-- session: Daniels-Mac-Studio-m3/rotating-session -->",
        ):
            bad = self.comment("shipyard-local[bot]", f"reviewer: codex-review\n{wrong}\n"
                               f"verdict: APPROVE head:{self.HEAD}")
            self.assertFalse(guard.review_verdict(self.HEAD, "danielraffel", [bad], [], policy)[0],
                             wrong)

    def test_pulp_11407s_author_lane_approve_is_refused_where_the_base_lists_reviewer_sessions(
            self) -> None:
        # pulp#11407: the authoring Codex session approved its own head
        # (comment 6568210591), signed `reviewer: pulp-review` and stamped
        # `agent: pulp-review` under its own session, and the review-verdict
        # status counted it. With the base listing the reviewer runs' session
        # globs, only such a run's APPROVE counts; a HOLD from any session
        # still holds the head.
        author, head = self.incident("pulp-11407-author-lane-approve.json")
        self.assertEqual(head, "25ee078ece3441cce0cae581ef5e7b4b7510c9c0")
        signers = '[auto_merge]\nreviewer_signers = ["pulp-review", "infra-review2"]\n'
        policy = guard.review_policy(
            signers + 'reviewer_stamp_sessions = ["fleet-pass-reviewer-*"]\n',
            "Generous-Corp/pulp", True)
        self.assertEqual(policy["stamp_sessions"], ["fleet-pass-reviewer-*"])
        policy["sessions"] = None  # the base's list applies with no host allowlist
        # The standing reviewer run's APPROVE of the same head (comment 6568664369).
        reviewer = self.comment(
            "shipyard-local[bot]",
            f"Reviewed exact head {head}.\n\nreviewer: pulp-review\n"
            "session: pulp-review (team-lead team, agent pulp-review, host m3)\n"
            "<!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-Daniels-Mac-Studio-m3-"
            f"20261102T033922Z-92868 agent: pulp-review -->\nverdict: APPROVE head:{head}\n",
            at="2026-11-02T03:55:50Z")
        hold = dict(author, body=author["body"].replace("verdict: APPROVE", "verdict: HOLD"),
                    created_at="2026-11-02T04:00:00Z", id=6568210592)
        for from_base in ("0", "1"):
            with self.subTest(from_base=from_base), \
                    mock.patch.dict(os.environ, {guard.SIGNERS_FROM_BASE_ENV: from_base}):
                guard.EXCLUDED_APPROVALS.clear()
                allowed, why = guard.review_verdict(head, "shipyard-local[bot]", [author], [], policy)
                self.assertFalse(allowed, why)
                self.assertIn(
                    "shipyard-local[bot] (its stamp session 01a18030-f638-7010-94b9-2198e940232f "
                    "is not one of the base's `reviewer_stamp_sessions` (fleet-pass-reviewer-*))",
                    guard.EXCLUDED_APPROVALS)
                self.assertTrue(guard.review_verdict(head, "shipyard-local[bot]", [reviewer], [],
                                                     policy)[0], "control: the reviewer run counts")
                allowed, why = guard.review_verdict(head, "shipyard-local[bot]", [reviewer, hold],
                                                    [], policy)
                self.assertFalse(allowed, "the author lane's HOLD still holds the head")
                self.assertIn("HOLD", why)
        # With no list on the base the rule is off and the author lane's
        # APPROVE counts: what the status did on pulp#11407.
        unset = guard.review_policy(signers, "Generous-Corp/pulp", True)
        unset["sessions"] = None
        self.assertIsNone(unset["stamp_sessions"])
        self.assertTrue(guard.review_verdict(head, "shipyard-local[bot]", [author], [], unset)[0])

    def test_reviewer_stamp_sessions_match_the_stamped_session_by_glob(self) -> None:
        policy = guard.review_policy(
            '[auto_merge]\nreviewer_signers = ["pulp-review"]\n'
            'reviewer_stamp_sessions = ["Fleet-Pass-Reviewer-*", '
            '"08fb81d8-38a3-4b20-8bcc-c34ba2a66ffb"]\n', "Generous-Corp/pulp", True)
        policy["sessions"] = None
        for stamp, allowed in (
            ("<!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-Daniels-Mac-Studio-m3-"
             "20261102T033922Z-92868 -->", True),
            ("<!-- session: Daniels-M5-Studio/FLEET-PASS-REVIEWER-m5-1 agent: pulp-review -->", True),
            ("<!-- session: Daniels-Mac-Studio-m3/08fb81d8-38a3-4b20-8bcc-c34ba2a66ffb -->", True),
            ("<!-- session: Daniels-Mac-Studio-m3/fleet-pass-repair-Daniels-Mac-Studio-m3-"
             "20261102T033922Z-1 -->", False),
            ("<!-- session: Daniels-Mac-Studio-m3/737146e7-1497-4dda-b178-f95c88c28b91 "
             "agent: pulp-review -->", False),
            ("", False),
        ):
            comment = self.comment("shipyard-local[bot]",
                                   f"reviewer: pulp-review\n{stamp}\nverdict: APPROVE head:{self.HEAD}")
            self.assertEqual(guard.review_verdict(self.HEAD, "danielraffel", [comment], [], policy)[0],
                             allowed, stamp)

    def test_reviewer_stamp_sessions_must_be_a_non_empty_list_of_globs(self) -> None:
        for bad in ('reviewer_stamp_sessions = []', 'reviewer_stamp_sessions = "a-*"',
                    'reviewer_stamp_sessions = [""]', 'reviewer_stamp_sessions = [" "]',
                    'reviewer_stamp_sessions = [1]'):
            with self.subTest(bad=bad), self.assertRaises(guard.GuardError) as refused:
                guard.review_policy(f"[auto_merge]\n{bad}\n", "Generous-Corp/pulp", True)
            self.assertIn("reviewer_stamp_sessions must be a non-empty list of session globs",
                          str(refused.exception))

    def test_the_base_config_names_signers_before_the_host_file(self) -> None:
        with tempfile.TemporaryDirectory() as scratch, \
                mock.patch.dict(os.environ, {"SHIPYARD_GHAPP_GUARDS_DIR": scratch}):
            (pathlib.Path(scratch) / guard.SIGNERS_FILE).write_text(
                json.dumps({"default": ["host-reviewer"]}))
            config = '[auto_merge]\nreviewer_signers = ["Pulp-Review"]\n'
            self.assertEqual(guard.review_policy(config, "Generous-Corp/pulp", True)["signers"],
                             ["pulp-review"])
            self.assertEqual(guard.review_policy(None, "Generous-Corp/pulp", True)["signers"],
                             ["host-reviewer"], "no config list: the host file decides")

    def test_a_signer_list_that_is_not_a_list_of_names_is_an_error(self) -> None:
        with tempfile.TemporaryDirectory() as scratch, \
                mock.patch.dict(os.environ, {"SHIPYARD_GHAPP_GUARDS_DIR": scratch}):
            (pathlib.Path(scratch) / guard.SIGNERS_FILE).write_text(
                json.dumps({"default": ["pulp-review"]}))
            for value in ('"pulp-review"', '["pulp-review", 7]', '{ default = ["pulp-review"] }'):
                with self.assertRaisesRegex(guard.GuardError, "must be a list of reviewer names"):
                    guard.review_policy(f"[auto_merge]\nreviewer_signers = {value}\n",
                                        "Generous-Corp/pulp", True)
            self.assertEqual(guard.review_policy("[auto_merge]\nreviewer_signers = []\n",
                                                 "Generous-Corp/pulp", True)["signers"], [])

    def test_the_signers_file_is_read_per_repository_and_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as scratch, \
                mock.patch.dict(os.environ, {"SHIPYARD_GHAPP_GUARDS_DIR": scratch}):
            path = pathlib.Path(scratch) / guard.SIGNERS_FILE
            self.assertIsNone(guard.reviewer_signers("Generous-Corp/pulp"), "no file: off")
            path.write_text(json.dumps({"default": ["pulp-review", "Infra-Review2"],
                                        "repos": {"danielraffel/tartci": ["tartci-review"]}}))
            self.assertEqual(guard.reviewer_signers("Generous-Corp/pulp"),
                             ["pulp-review", "infra-review2"])
            self.assertEqual(guard.reviewer_signers("DanielRaffel/Tartci"), ["tartci-review"])
            self.assertEqual(guard.review_policy(None, "Generous-Corp/pulp", True)["signers"],
                             ["pulp-review", "infra-review2"])
            path.write_text("{not json")
            self.assertEqual(guard.reviewer_signers("Generous-Corp/pulp"), [],
                             "an unreadable file admits nobody")

    LISTED = "session: pulp-review (team-lead team, agent pulp-review, host m3)"
    # The stamp `ghapp` adds on m3, whose hostname the short name `m3` maps to.
    M3_STAMP = "<!-- session: Daniels-Mac-Studio-m3/01a1-genuine agent: pulp-review -->"
    HOSTS = {"m3": ["Daniels-Mac-Studio-m3", "Daniels-Mac-Studio-m3-4"],
             "m5": ["Daniels-M5-Studio"]}

    def session_case(self, contents: str | None) -> contextlib.ExitStack:
        """A scratch guards directory holding ``contents`` as the signers file."""
        stack = contextlib.ExitStack()
        scratch = stack.enter_context(tempfile.TemporaryDirectory())
        # Restored on exit, with the pop below.
        stack.enter_context(mock.patch.dict(os.environ, {"SHIPYARD_GHAPP_GUARDS_DIR": scratch}))
        os.environ.pop("SHIPYARD_SIGNERS_FROM_BASE", None)
        if contents is not None:
            (pathlib.Path(scratch) / guard.SIGNERS_FILE).write_text(contents)
        return stack

    def app_verdict(self, *lines: str, verdict: str = "APPROVE") -> tuple[bool, str]:
        body = "\n".join(["Read-only review.", *lines, f"verdict: {verdict} head:{self.HEAD}"])
        policy = guard.review_policy('[auto_merge]\nreviewer_signers = ["pulp-review"]\n',
                                     "Generous-Corp/pulp", True)
        comment = self.comment("shipyard-local[bot]", body)
        return guard.review_verdict(self.HEAD, "danielraffel", [comment], [], policy)

    def test_a_forged_signer_line_needs_a_listed_session_line(self) -> None:
        listed = json.dumps({"default": ["pulp-review"], "sessions": [self.LISTED],
                             "session_hosts": self.HOSTS})
        stack = self.session_case(listed)
        with stack:
            # pulp#10563 at 8a4e7dd4: a Daniels-M5-Studio session signed as pulp-review.
            forged = self.app_verdict(
                "reviewer: pulp-review",
                "<!-- session: Daniels-M5-Studio//root/independent_repair_review "
                "agent: independent_repair_review -->")
            self.assertFalse(forged[0], forged[1])
            guard.EXCLUDED_APPROVALS.clear()
            self.app_verdict("session: Daniels-M5-Studio/01a0ec3e-83bb-7c72-9086-8a4048dbe113",
                             "reviewer: pulp-review")
            self.assertIn("shipyard-local[bot] (its session line `session: Daniels-M5-Studio/"
                          "01a0ec3e-83bb-7c72-9086-8a4048dbe113` is not on this host's "
                          "allowlist)", guard.EXCLUDED_APPROVALS)
            self.assertFalse(self.app_verdict(self.LISTED, "session: Daniels-M5-Studio/x",
                                              "reviewer: pulp-review")[0],
                             "every session line must be listed")
            allowed = self.app_verdict(self.LISTED, "reviewer: pulp-review", self.M3_STAMP)
            self.assertTrue(allowed[0], allowed[1])
            self.assertTrue(self.app_verdict("  " + self.LISTED + "  ", "reviewer: pulp-review",
                                             self.M3_STAMP)[0])
            self.assertFalse(self.app_verdict(self.LISTED, "reviewer: codex-g2h",
                                              self.M3_STAMP)[0],
                             "a listed session does not replace the signer rule")
            hold = self.app_verdict("session: Daniels-M5-Studio/x", "reviewer: pulp-review",
                                    verdict="HOLD")
            self.assertFalse(hold[0], "a HOLD from any session still holds")

    def test_the_session_allowlist_fails_closed_but_is_off_without_one(self) -> None:
        # (signers file, the listed line counts, warned that the rule is off)
        cases = (
            (None, True, True),                                             # no file: today's rule
            (json.dumps({"default": ["pulp-review"]}), True, True),         # no sessions key
            (json.dumps({"sessions": []}), False, False),                   # empty list: nobody
            (json.dumps({"sessions": self.LISTED}), False, False),          # not a list
            (json.dumps({"sessions": [self.LISTED, 7]}), False, False),     # not all strings
            ("{not json", False, False),                                    # unreadable
            (json.dumps(["pulp-review"]), False, False),                    # not an object
            (json.dumps({"sessions": [self.LISTED[len("session: "):]],
                         "session_hosts": self.HOSTS}), True, False),       # no prefix
            (json.dumps({"sessions": [self.LISTED]}), False, False),        # no host map
            (json.dumps({"sessions": [self.LISTED],
                         "session_hosts": {"m3": "Daniels-Mac-Studio-m3"}}), False, False),
            (json.dumps({"sessions": [self.LISTED],
                         "session_hosts": ["Daniels-Mac-Studio-m3"]}), False, False),
        )
        for contents, counts, warns in cases:
            stack = self.session_case(contents)
            with stack:
                guard._SESSIONS_WARNED = False
                errors = io.StringIO()
                with contextlib.redirect_stderr(errors):
                    allowed, why = self.app_verdict(self.LISTED, "reviewer: pulp-review",
                                                    self.M3_STAMP)
                    # With the rule off, today's behaviour: a bare signer line passes.
                    bare = self.app_verdict("reviewer: pulp-review")[0]
                self.assertEqual(allowed, counts, f"{contents}: {why}")
                self.assertEqual(bare, warns, contents)
                self.assertEqual("no `sessions` list" in errors.getvalue(), warns,
                                 f"{contents}: {errors.getvalue()!r}")
                self.assertLessEqual(errors.getvalue().count("WARNING"), 1, "warned once")

    # tartci#623's deciding APPROVE (comment 6321450475), exactly as posted: it
    # copied infra-review2's signer and session lines, and ghapp on the M5
    # Studio stamped it.
    TARTCI_623 = (
        "Exact-head re-review completed for `a26e79ebb8d841f5f2dd6eb33d349f65ebdf0df3`.\n\n"
        "The prior approval at `a5e2fe1eba87d197c7643c665167e4446d1aba2c` carries across the "
        "merge-only current head; the protected `review-verdict` check confirms every commit "
        "since is a merge of the base and every PR file remains unchanged. Required checks are "
        "green: `lint`, `python-39-tests`, `python-floor`, and `review-verdict`. No blocker "
        "found.\n\n"
        "reviewer: infra-review2\n"
        "session: infra-review2 (team-lead team, agent infra-review2, host m3)\n"
        "<!-- session: Daniels-M5-Studio/unattributed -->\n"
        "verdict: APPROVE head:a26e79ebb8d841f5f2dd6eb33d349f65ebdf0df3")
    INFRA_LINE = "session: infra-review2 (team-lead team, agent infra-review2, host m3)"

    def infra_verdict(self, body: str) -> tuple[bool, str]:
        head = "a26e79ebb8d841f5f2dd6eb33d349f65ebdf0df3"
        policy = guard.review_policy('[auto_merge]\nreviewer_signers = ["infra-review2"]\n',
                                     "danielraffel/tartci", True)
        comment = self.comment("shipyard-local[bot]", body)
        return guard.review_verdict(head, "danielraffel", [comment], [], policy)

    def test_only_the_exact_stamp_counts_and_a_variant_refuses(self) -> None:
        # Shipyard#881 review 6331485438: `<!--` + U+00A0 + `session:` passed
        # ghapp's byte check and counted here as an m3 stamp.
        genuine = "<!-- session: Daniels-Mac-Studio-m3/08fb81d8-38a3-4b20-8bcc-c34ba2a66ffb -->"
        contents = json.dumps({"default": ["infra-review2"], "sessions": [self.INFRA_LINE],
                               "session_hosts": self.HOSTS})
        stamp = "<!-- session: Daniels-M5-Studio/unattributed -->"
        with self.session_case(contents):
            allowed, why = self.infra_verdict(self.TARTCI_623.replace(stamp, genuine))
            self.assertTrue(allowed, why)
            for variant in (genuine.replace("<!-- ", "<!--\u00a0"),
                            genuine.replace("<!-- ", "<!--\u2003"),
                            genuine.replace("<!-- ", "<!--  "),
                            genuine.replace("<!-- ", "<!--"),
                            genuine.replace("session: ", "session:\u00a0"),
                            genuine.replace("session:", "SESSION:"),
                            genuine.replace("<!-- ", "<!--\t")):
                with self.subTest(variant=variant):
                    self.assertEqual(guard._SESSION_STAMP.findall(variant), [])
                    guard.EXCLUDED_APPROVALS.clear()
                    allowed, _ = self.infra_verdict(self.TARTCI_623.replace(stamp, variant))
                    self.assertFalse(allowed)
                    self.assertTrue(any("non-canonical session stamp" in row
                                        for row in guard.EXCLUDED_APPROVALS),
                                    guard.EXCLUDED_APPROVALS)
                    # Beside a genuine stamp it still refuses, never counts.
                    guard.EXCLUDED_APPROVALS.clear()
                    allowed, _ = self.infra_verdict(
                        self.TARTCI_623.replace(stamp, genuine + "\n" + variant))
                    self.assertFalse(allowed)
        # Under the repository-side rule too.
        with self.session_case(None), mock.patch.dict(os.environ,
                                                      {"SHIPYARD_SIGNERS_FROM_BASE": "1"}):
            guard.EXCLUDED_APPROVALS.clear()
            nbsp = genuine.replace("<!-- ", "<!--\u00a0")
            self.assertFalse(self.app_verdict("reviewer: pulp-review", nbsp)[0])
            self.assertIn("shipyard-local[bot] (it carries a non-canonical session stamp)",
                          guard.EXCLUDED_APPROVALS)
            self.assertTrue(self.app_verdict("reviewer: pulp-review", genuine)[0])

    def test_a_copied_session_line_needs_a_stamp_from_its_host(self) -> None:
        contents = json.dumps({"default": ["infra-review2"], "sessions": [self.INFRA_LINE],
                               "session_hosts": self.HOSTS})
        stamp = "<!-- session: Daniels-M5-Studio/unattributed -->"
        attributed = "<!-- session: Daniels-M5-Studio/01a15711-0679-70e0-81d2-4eb92dd5e038 -->"
        genuine = "<!-- session: Daniels-Mac-Studio-m3/08fb81d8-38a3-4b20-8bcc-c34ba2a66ffb -->"
        with self.session_case(contents):
            for body, why in (
                (self.TARTCI_623, "its session stamp is unattributed"),
                (self.TARTCI_623.replace(stamp, attributed),
                 "its stamp host Daniels-M5-Studio is not host m3"),
                (self.TARTCI_623.replace(stamp + "\n", ""), "it has no `ghapp` session stamp"),
                (self.TARTCI_623.replace(stamp, genuine + "\n" + attributed),
                 "it carries 2 `ghapp` session stamps"),
                (self.TARTCI_623.replace(stamp, attributed).replace("host m3", "host m9"),
                 "is not on this host's allowlist"),
            ):
                with self.subTest(why=why):
                    guard.EXCLUDED_APPROVALS.clear()
                    allowed, _ = self.infra_verdict(body)
                    self.assertFalse(allowed)
                    self.assertTrue(any(why in row for row in guard.EXCLUDED_APPROVALS),
                                    guard.EXCLUDED_APPROVALS)
            allowed, why = self.infra_verdict(self.TARTCI_623.replace(stamp, genuine))
            self.assertTrue(allowed, why)
            # Stamp hostnames compare without case, and any listed one counts.
            allowed, why = self.infra_verdict(self.TARTCI_623.replace(
                stamp, genuine.replace("Daniels-Mac-Studio-m3", "daniels-mac-studio-m3-4")))
            self.assertTrue(allowed, why)
        # A session line that names no host, or a host with no map entry.
        unhosted = "session: infra-review2 (team-lead team, agent infra-review2)"
        for listed, hosts, why in (
            (unhosted, self.HOSTS, "names no host"),
            (self.INFRA_LINE, {"m5": ["Daniels-M5-Studio"]}, "host m3 has no `session_hosts`"),
            (self.INFRA_LINE, {"m3": []}, "is not host m3"),
        ):
            body = self.TARTCI_623.replace(stamp, genuine).replace(self.INFRA_LINE, listed)
            with self.subTest(why=why), self.session_case(json.dumps(
                    {"default": ["infra-review2"], "sessions": [listed],
                     "session_hosts": hosts})):
                guard.EXCLUDED_APPROVALS.clear()
                self.assertFalse(self.infra_verdict(body)[0])
                self.assertTrue(any(why in row for row in guard.EXCLUDED_APPROVALS),
                                guard.EXCLUDED_APPROVALS)

    def test_a_genuine_verdict_passes_once_ghapp_stamps_it(self) -> None:
        # infra-review2's tartci#628 APPROVE (comment 6308128031) was posted
        # unstamped (body file or stdin); it counts with the stamp its later
        # posts through `ghapp api -f body=` carry on m3 (tartci 6328633216).
        body = ("This re-posts my tartci#628 APPROVE at head 532f9756 in the signed format, "
                "with a session line.\n\n"
                f"{self.INFRA_LINE}\n"
                "reviewer: infra-review2\n"
                "verdict: APPROVE head:a26e79ebb8d841f5f2dd6eb33d349f65ebdf0df3\n")
        contents = json.dumps({"default": ["infra-review2"], "sessions": [self.INFRA_LINE],
                               "session_hosts": self.HOSTS})
        with self.session_case(contents):
            guard.EXCLUDED_APPROVALS.clear()
            self.assertFalse(self.infra_verdict(body)[0], "unstamped, as it was posted")
            stamp = "<!-- session: Daniels-Mac-Studio-m3/08fb81d8-38a3-4b20-8bcc-c34ba2a66ffb -->"
            stamped = body.replace("verdict:", stamp + "\nverdict:")
            allowed, why = self.infra_verdict(stamped)
            self.assertTrue(allowed, why)

    def test_the_repository_side_rule_never_reads_the_host_sessions(self) -> None:
        stack = self.session_case(json.dumps({"sessions": []}))
        with stack, mock.patch.dict(os.environ, {"SHIPYARD_SIGNERS_FROM_BASE": "1"}):
            allowed, why = self.app_verdict("reviewer: pulp-review",
                                            "<!-- session: Daniels-Mac-Studio-m3/review-1 -->")
            self.assertTrue(allowed, why)

    def test_only_the_repository_side_rule_requires_a_stamp(self) -> None:
        # A host's own judgement of an unstamped, signed APPROVE is unchanged;
        # the review-verdict status refuses it.
        with self.session_case(None):
            self.assertTrue(self.app_verdict("reviewer: pulp-review")[0])
            with mock.patch.dict(os.environ, {"SHIPYARD_SIGNERS_FROM_BASE": "1"}):
                guard.EXCLUDED_APPROVALS.clear()
                self.assertFalse(self.app_verdict("reviewer: pulp-review")[0])
                self.assertIn("shipyard-local[bot] (it has no `ghapp` session stamp)",
                              guard.EXCLUDED_APPROVALS)

    def test_only_the_last_line_is_a_verdict(self) -> None:
        self.assertIsNone(guard.marker_verdict(f"verdict: APPROVE head:{self.HEAD}\nthen more"))
        self.assertEqual(guard.marker_verdict(f"prose\n\nreviewed: {self.HEAD}\n"), ("APPROVE", self.HEAD))

    def test_without_tomllib_an_existing_config_refuses(self) -> None:
        off = "[auto_merge]\narm_requires_head_approval = false\n"
        with mock.patch.dict(sys.modules, {"tomllib": None}):
            with self.assertRaises(guard.GuardError):
                guard.review_policy(off, "Generous-Corp/pulp", True)
        self.assertFalse(guard.review_policy(None, "Generous-Corp/pulp", False)["required"])
        self.assertTrue(guard.review_policy(None, "Generous-Corp/pulp", True)["required"])

    def test_the_handbook_is_review_required_by_default_case_blind(self) -> None:
        for slug in ("danielraffel/fleet-handbook", "DanielRaffel/Fleet-Handbook"):
            policy = guard.review_policy(None, slug, True)
            self.assertTrue(policy["required"], slug)
            self.assertTrue(policy["any_but_author"], slug)
        self.assertFalse(guard.review_policy(None, "danielraffel/fleet-handbook", False)["required"])

    def test_the_capacity_watchdog_requires_an_exact_head_approval(self) -> None:
        # Its base sets no `.shipyard/config.toml`, so only the list default
        # makes review-verdict gate it; unlisted, every head would pass.
        slug = "danielraffel/cmux-capacity-watchdog"
        scratch = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, scratch, True)
        with mock.patch.dict(os.environ, {"SHIPYARD_GHAPP_GUARDS_DIR": scratch}):
            os.environ.pop("SHIPYARD_SIGNERS_FROM_BASE", None)
            policy = guard.review_policy(None, slug, True)
            self.assertTrue(policy["required"], slug)
            self.assertTrue(guard.review_policy(None, "DanielRaffel/CMUX-Capacity-Watchdog", True)["required"])
            self.assertFalse(guard.review_policy(None, "danielraffel/cmux-capacity", True)["required"])
            author = "shipyard-local[bot]"
            allowed, why = guard.review_verdict(self.HEAD, author, [], [], policy)
            self.assertFalse(allowed, why)
            self.assertIn("no reviewer verdict names head", why)
            approve = self.comment(
                "shipyard-local[bot]",
                "Reviewed.\n\nreviewer: infra-review2\n"
                "<!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-m3-20261111T010000Z-1"
                " agent: infra-review2 -->\n"
                f"verdict: APPROVE head:{self.HEAD}\n",
                association="CONTRIBUTOR")
            allowed, why = guard.review_verdict(self.HEAD, author, [approve], [], policy)
            self.assertTrue(allowed, why)

    def test_the_fleet_ssh_requires_an_exact_head_approval(self) -> None:
        # Its base sets no `.shipyard/config.toml`, so only the list default
        # makes review-verdict gate it; unlisted, every head would pass.
        slug = "danielraffel/fleet-ssh"
        scratch = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, scratch, True)
        with mock.patch.dict(os.environ, {"SHIPYARD_GHAPP_GUARDS_DIR": scratch}):
            os.environ.pop("SHIPYARD_SIGNERS_FROM_BASE", None)
            policy = guard.review_policy(None, slug, True)
            self.assertTrue(policy["required"], slug)
            self.assertTrue(guard.review_policy(None, "DanielRaffel/Fleet-SSH", True)["required"])
            self.assertFalse(guard.review_policy(None, "danielraffel/fleet", True)["required"])
            author = "shipyard-local[bot]"
            allowed, why = guard.review_verdict(self.HEAD, author, [], [], policy)
            self.assertFalse(allowed, why)
            self.assertIn("no reviewer verdict names head", why)
            approve = self.comment(
                "shipyard-local[bot]",
                "Reviewed.\n\nreviewer: infra-review2\n"
                "<!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-m3-20261111T010000Z-1"
                " agent: infra-review2 -->\n"
                f"verdict: APPROVE head:{self.HEAD}\n",
                association="CONTRIBUTOR")
            allowed, why = guard.review_verdict(self.HEAD, author, [approve], [], policy)
            self.assertTrue(allowed, why)

    def test_the_spectr_requires_an_exact_head_approval(self) -> None:
        # Its base config sets no `arm_requires_head_approval`, so only the list
        # default makes review-verdict gate it; unlisted, every head would pass.
        slug = "danielraffel/spectr"
        scratch = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, scratch, True)
        with mock.patch.dict(os.environ, {"SHIPYARD_GHAPP_GUARDS_DIR": scratch}):
            os.environ.pop("SHIPYARD_SIGNERS_FROM_BASE", None)
            policy = guard.review_policy(None, slug, True)
            self.assertTrue(policy["required"], slug)
            self.assertTrue(guard.review_policy(None, "DanielRaffel/Spectr", True)["required"])
            self.assertFalse(guard.review_policy(None, "danielraffel/spec", True)["required"])
            author = "shipyard-local[bot]"
            allowed, why = guard.review_verdict(self.HEAD, author, [], [], policy)
            self.assertFalse(allowed, why)
            self.assertIn("no reviewer verdict names head", why)
            approve = self.comment(
                "shipyard-local[bot]",
                "Reviewed.\n\nreviewer: infra-review2\n"
                "<!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-m3-20261111T010000Z-1"
                " agent: infra-review2 -->\n"
                f"verdict: APPROVE head:{self.HEAD}\n",
                association="CONTRIBUTOR")
            allowed, why = guard.review_verdict(self.HEAD, author, [approve], [], policy)
            self.assertTrue(allowed, why)

    def test_the_default_repositories_match_the_rust_list(self) -> None:
        source = (SCRIPT.parent.parent / "src" / "head_approval.rs").read_text(encoding="utf-8")
        block = source.split("pub const REVIEW_REQUIRED_REPOS", 1)[1].split("];", 1)[0]
        rust = tuple(re.findall(r'"([^"]+)"', block))
        self.assertEqual(rust, guard.REVIEW_REQUIRED_REPOS)
        self.assertEqual(len(rust), 8)
        trusted = source.split("pub const TRUSTED_ASSOCIATIONS", 1)[1].split("];", 1)[0]
        self.assertEqual(tuple(re.findall(r'"([^"]+)"', trusted)), guard.TRUSTED_ASSOCIATIONS)

class HoldMakesHeadUnapprovable(unittest.TestCase):
    """pulp#11117 / pulp#11311 (2026-10-31): a counting HOLD is final for its
    head. A later APPROVE of the same unchanged head, from the same signer in
    another session or from another signer, does not count. Same rule as
    src/head_approval.rs ``latest_verdict``."""

    HEAD = "a" * 40
    OLD = "b" * 40

    def setUp(self) -> None:
        scratch = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, scratch, True)
        patcher = mock.patch.dict(os.environ, {"SHIPYARD_GHAPP_GUARDS_DIR": scratch})
        patcher.start()
        self.addCleanup(patcher.stop)
        os.environ.pop("SHIPYARD_SIGNERS_FROM_BASE", None)
        self.policy = guard.review_policy(
            '[auto_merge]\nreviewer_signers = ["pulp-review", "infra-review2"]\n',
            "Generous-Corp/pulp", True)
        guard.HELD_EXCLUSIONS.clear()

    def verdict(self, comment_id: int, at: str, signer: str, session: str, verdict: str,
                head: str) -> dict[str, Any]:
        body = (f"Review.\nreviewer: {signer}\n"
                f"<!-- session: Daniels-Mac-Studio-m3/{session} -->\nverdict: {verdict} head:{head}")
        return {"id": comment_id, "user": {"login": "shipyard-local[bot]", "type": "Bot"},
                "created_at": at, "updated_at": at, "body": body,
                "author_association": "CONTRIBUTOR"}

    def judge(self, comments: list[dict[str, Any]],
              reviews: list[dict[str, Any]] | None = None) -> tuple[bool, str]:
        return guard.review_verdict(self.HEAD, "danielraffel", comments, reviews or [], self.policy)

    def test_a_hold_then_a_later_approve_of_the_same_head_is_refused(self) -> None:
        hold = self.verdict(1, "2026-10-31T14:40:00Z", "pulp-review", "737146e7-interactive",
                            "HOLD", self.HEAD)
        approve = self.verdict(2, "2026-10-31T15:21:00Z", "pulp-review",
                               "fleet-pass-reviewer-1", "APPROVE", self.HEAD)
        # Control: the APPROVE alone counts, so the refusal is the HOLD's.
        self.assertTrue(self.judge([approve])[0])
        guard.HELD_EXCLUSIONS.clear()
        allowed, why = self.judge([hold, approve])
        self.assertFalse(allowed, why)
        self.assertIn("held by pulp-review at comment 1", why)
        self.assertEqual(guard.HELD_EXCLUSIONS,
                         ["excluded_approval:head held by pulp-review at comment 1"])
        self.assertIsNone(guard.approved_earlier_head(self.HEAD, "danielraffel",
                                                      [hold, approve], [], self.policy))

    def test_an_approve_then_a_later_hold_is_refused(self) -> None:
        allowed, why = self.judge([
            self.verdict(1, "2026-10-31T14:00:00Z", "pulp-review", "a", "APPROVE", self.HEAD),
            self.verdict(2, "2026-10-31T15:00:00Z", "pulp-review", "a", "HOLD", self.HEAD)])
        self.assertFalse(allowed, why)

    def test_a_hold_on_an_old_head_does_not_block_the_new_head(self) -> None:
        allowed, why = self.judge([
            self.verdict(1, "2026-10-31T14:00:00Z", "pulp-review", "a", "HOLD", self.OLD),
            self.verdict(2, "2026-10-31T15:00:00Z", "pulp-review", "b", "APPROVE", self.HEAD)])
        self.assertTrue(allowed, why)
        self.assertEqual(guard.HELD_EXCLUSIONS, [])

    def test_a_hold_from_a_login_that_does_not_count_is_ignored(self) -> None:
        drive_by = {"id": 9, "user": {"login": "drive-by", "type": "User"},
                    "created_at": "2026-10-31T14:00:00Z", "updated_at": "2026-10-31T14:00:00Z",
                    "author_association": "NONE",
                    "body": f"verdict: HOLD head:{self.HEAD}"}
        allowed, why = self.judge([
            drive_by,
            self.verdict(2, "2026-10-31T15:00:00Z", "pulp-review", "b", "APPROVE", self.HEAD)])
        self.assertTrue(allowed, why)

    def test_one_signers_hold_is_not_outranked_by_another_signers_approve(self) -> None:
        allowed, why = self.judge([
            self.verdict(7, "2026-10-31T14:00:00Z", "infra-review2", "a", "HOLD", self.HEAD),
            self.verdict(8, "2026-10-31T15:00:00Z", "pulp-review", "b", "APPROVE", self.HEAD)])
        self.assertFalse(allowed, why)
        self.assertEqual(guard.HELD_EXCLUSIONS,
                         ["excluded_approval:head held by infra-review2 at comment 7"])

    def test_an_approval_of_a_held_earlier_head_does_not_carry(self) -> None:
        comments = [
            self.verdict(1, "2026-10-31T14:00:00Z", "pulp-review", "a", "HOLD", self.OLD),
            self.verdict(2, "2026-10-31T15:00:00Z", "pulp-review", "b", "APPROVE", self.OLD)]
        self.assertIsNone(guard.approved_earlier_head(self.HEAD, "danielraffel", comments, [],
                                                      self.policy))


class ReviewerClaimReceipt(unittest.TestCase):
    head = "a" * 40

    def run_fixture(self, summary: object, **overrides: object) -> dict[str, object]:
        value: dict[str, object] = {
            "name": "reviewer-claim", "status": "completed", "conclusion": "success",
            "app": {"slug": "shipyard-review", "id": 42},
            "output": {"summary": json.dumps(summary)},
        }
        value.update(overrides)
        return value

    def receipt(self) -> dict[str, object]:
        return {
            "schema": "shipyard-reviewer-claim/v1", "repo": "danielraffel/Shipyard",
            "pr": 974, "head_sha": self.head, "epoch": 3, "reviewer": "pulp-review",
            "claimed_at": "2026-10-27T20:00:00Z", "deadline_at": "2099-10-27T21:00:00Z",
        }

    def test_policy_is_default_off_and_requires_both_fields(self) -> None:
        self.assertIsNone(guard.review_policy(None, "danielraffel/Shipyard", True)["claim_receipt"])
        policy = guard.review_policy(
            "[auto_merge]\nreviewer_claim_receipt = 'reviewer-claim'\n"
            "reviewer_claim_app = 'shipyard-review'\n", "danielraffel/Shipyard", True)
        self.assertEqual(policy["claim_receipt"], "reviewer-claim")
        self.assertEqual(policy["claim_app"], "shipyard-review")
        with self.assertRaises(guard.GuardError):
            guard.review_policy("[auto_merge]\nreviewer_claim_receipt = 'reviewer-claim'\n",
                                "danielraffel/Shipyard", True)
        with self.assertRaises(guard.GuardError):
            guard.review_policy(
                "[auto_merge]\nreviewer_claim_receipt = 'reviewer-claim'\n"
                "reviewer_claim_app = 'github-actions'\n",
                "danielraffel/Shipyard", True)
        with self.assertRaises(guard.GuardError):
            guard.review_policy(
                "[auto_merge]\nreviewer_claim_receipt = 'reviewer-claim'\n"
                "reviewer_claim_app = 15368\n",
                "danielraffel/Shipyard", True)

    def test_parser_requires_exact_schema_and_binds_identity(self) -> None:
        parsed = guard.parse_claim_receipt(self.run_fixture(self.receipt()), "danielraffel/Shipyard", 974,
                                           self.head, "reviewer-claim", "shipyard-review")
        self.assertEqual(parsed["epoch"], 3)
        bad = self.receipt(); bad["head_sha"] = "b" * 40
        with self.assertRaises(guard.GuardError):
            guard.parse_claim_receipt(self.run_fixture(bad), "danielraffel/Shipyard", 974, self.head,
                                      "reviewer-claim", "shipyard-review")
        bad = self.receipt(); bad["extra"] = True
        with self.assertRaises(guard.GuardError):
            guard.parse_claim_receipt(self.run_fixture(bad), "danielraffel/Shipyard", 974, self.head,
                                      "reviewer-claim", "shipyard-review")

    def test_parser_refuses_wrong_app_or_non_success(self) -> None:
        with self.assertRaises(guard.GuardError):
            guard.parse_claim_receipt(self.run_fixture(self.receipt(), app={"slug": "other"}),
                                      "danielraffel/Shipyard", 974, self.head,
                                      "reviewer-claim", "shipyard-review")
        self.assertIsNone(guard.parse_claim_receipt(
            self.run_fixture(self.receipt(), conclusion="failure"),
            "danielraffel/Shipyard", 974, self.head,
            "reviewer-claim", "shipyard-review"))

    def test_parser_ignores_expired_history(self) -> None:
        expired = self.receipt()
        expired["claimed_at"] = "2020-10-27T20:00:00Z"
        expired["deadline_at"] = "2020-10-27T21:00:00Z"
        self.assertIsNone(guard.parse_claim_receipt(
            self.run_fixture(expired), "danielraffel/Shipyard", 974,
            self.head, "reviewer-claim", "shipyard-review"))

    def test_consumers_require_one_receipt_and_deciding_reviewer(self) -> None:
        policy = {"claim_receipt": "reviewer-claim", "claim_app": "shipyard-review"}
        approval = {"signer": "pulp-review", "approved_at": "2026-10-27T20:30:00Z"}
        listing = [{"total_count": 1, "check_runs":
                    [self.run_fixture(self.receipt())]}]
        with mock.patch.object(guard, "run_real_gh", return_value=listing):
            note = guard.reviewer_claim_receipt(
                "danielraffel/Shipyard", 974, self.head, policy, approval)
        self.assertIn("epoch 3", note)

        with mock.patch.object(guard, "run_real_gh", return_value=listing):
            with self.assertRaises(guard.GuardError):
                guard.reviewer_claim_receipt(
                    "danielraffel/Shipyard", 974, self.head, policy,
                    {"signer": "pulp-review"})
        with mock.patch.object(guard, "run_real_gh", return_value=listing):
            with self.assertRaises(guard.GuardError):
                guard.reviewer_claim_receipt(
                    "danielraffel/Shipyard", 974, self.head, policy,
                    {"signer": "pulp-review", "approved_at": "2020-01-01T00:00:00Z"})

        wrong_reviewer = {"signer": "infra-review2", "approved_at": "2026-10-27T20:30:00Z"}
        with mock.patch.object(guard, "run_real_gh", return_value=listing):
            with self.assertRaises(guard.GuardError):
                guard.reviewer_claim_receipt(
                    "danielraffel/Shipyard", 974, self.head, policy, wrong_reviewer)

        duplicate = [{"total_count": 2, "check_runs": [
            self.run_fixture(self.receipt()), self.run_fixture(self.receipt())]}]
        with mock.patch.object(guard, "run_real_gh", return_value=duplicate):
            with self.assertRaises(guard.GuardError):
                guard.reviewer_claim_receipt(
                    "danielraffel/Shipyard", 974, self.head, policy, approval)

    def test_latest_failed_receipt_supersedes_older_success(self) -> None:
        policy = {"claim_receipt": "reviewer-claim", "claim_app": "shipyard-review"}
        listing = [{"total_count": 2, "check_runs": [
            self.run_fixture(self.receipt(), id=10),
            self.run_fixture(self.receipt(), id=11, conclusion="failure"),
        ]}]
        with mock.patch.object(guard, "run_real_gh", return_value=listing):
            with self.assertRaises(guard.GuardError):
                guard.reviewer_claim_receipt(
                    "danielraffel/Shipyard", 974, self.head,
                    policy, {"signer": "pulp-review", "approved_at": "2026-10-27T20:30:00Z"})

    def test_consumers_reject_partial_pages(self) -> None:
        policy = {"claim_receipt": "reviewer-claim", "claim_app": "shipyard-review"}
        with mock.patch.object(guard, "run_real_gh", return_value=[
            {"total_count": 2, "check_runs": [self.run_fixture(self.receipt())]}]):
            with self.assertRaises(guard.GuardError):
                guard.reviewer_claim_receipt(
                    "danielraffel/Shipyard", 974, self.head,
                    policy, {"signer": "pulp-review", "approved_at": "2026-10-27T20:30:00Z"})


class ReviewerClaimReceiptSafety(unittest.TestCase):
    """One isolating negative test per receipt safety condition: every other
    check passes, so only the condition under test can refuse."""

    head = "a" * 40
    repo = "danielraffel/Shipyard"

    def receipt(self, **overrides: object) -> dict[str, object]:
        value: dict[str, object] = {
            "schema": "shipyard-reviewer-claim/v1", "repo": "danielraffel/shipyard",
            "pr": 974, "head_sha": self.head, "epoch": 3, "reviewer": "pulp-review",
            "claimed_at": "2026-10-27T20:00:00Z", "deadline_at": "2099-10-27T21:00:00Z",
        }
        value.update(overrides)
        return value

    def run_fixture(self, summary: object, **overrides: object) -> dict[str, object]:
        value: dict[str, object] = {
            "name": "reviewer-claim", "status": "completed", "conclusion": "success",
            "app": {"slug": "shipyard-review", "id": 42},
            "output": {"summary": json.dumps(summary)},
        }
        value.update(overrides)
        return value

    def parse(self, summary: object, repo: str | None = None, pr: int = 974,
              policy_app: str | int = "shipyard-review", **run: object
              ) -> dict[str, Any] | None:
        return guard.parse_claim_receipt(self.run_fixture(summary, **run), repo or self.repo,
                                         pr, self.head, "reviewer-claim", policy_app)

    def consume(self, approval: dict[str, Any], summary: dict[str, object] | None = None,
                app: str | int = "shipyard-review") -> str | None:
        policy = {"claim_receipt": "reviewer-claim", "claim_app": app}
        listing = [{"total_count": 1,
                    "check_runs": [self.run_fixture(summary or self.receipt())]}]
        with mock.patch.object(guard, "run_real_gh", return_value=listing):
            return guard.reviewer_claim_receipt(self.repo, 974, self.head, policy, approval)

    def test_control_a_canonical_receipt_parses(self) -> None:
        self.assertEqual(self.parse(self.receipt())["epoch"], 3)

    def test_repo_binding_is_case_insensitive(self) -> None:
        # The producer writes the lower-cased slug; a mixed-case PR repository
        # must still accept it, in both directions.
        for receipt_repo, repo in (("generous-corp/pulp", "Generous-Corp/pulp"),
                                   ("Generous-Corp/pulp", "generous-corp/PULP")):
            with self.subTest(receipt_repo=receipt_repo, repo=repo):
                self.assertIsNotNone(self.parse(self.receipt(repo=receipt_repo), repo=repo))

    def test_repo_binding_refuses_another_repository(self) -> None:
        for receipt_repo in ("generous-corp/tartci", "generous-corp/pulp-planning", 7):
            with self.subTest(receipt_repo=receipt_repo):
                with self.assertRaisesRegex(guard.GuardError, "another pull request"):
                    self.parse(self.receipt(repo=receipt_repo), repo="Generous-Corp/pulp")

    def test_pr_binding_refuses_another_pull_request(self) -> None:
        with self.assertRaisesRegex(guard.GuardError, "another pull request"):
            self.parse(self.receipt(), pr=975)

    def test_future_dated_claim_is_refused(self) -> None:
        with self.assertRaisesRegex(guard.GuardError, "future-dated"):
            self.parse(self.receipt(claimed_at="2099-10-27T20:00:00Z"))

    def test_non_forward_deadline_is_refused(self) -> None:
        for deadline in ("2026-10-27T20:00:00Z", "2026-10-27T19:00:00Z"):
            with self.subTest(deadline=deadline):
                with self.assertRaisesRegex(guard.GuardError, "non-forward deadline"):
                    self.parse(self.receipt(deadline_at=deadline))

    def test_invalid_epoch_is_refused(self) -> None:
        for epoch in (0, -1, "3", 3.0, True, None):
            with self.subTest(epoch=epoch):
                with self.assertRaisesRegex(guard.GuardError, "invalid epoch"):
                    self.parse(self.receipt(epoch=epoch))

    def test_empty_reviewer_is_refused(self) -> None:
        for reviewer in ("", "   ", None, 5):
            with self.subTest(reviewer=reviewer):
                with self.assertRaisesRegex(guard.GuardError, "no reviewer identity"):
                    self.parse(self.receipt(reviewer=reviewer))

    def test_integer_app_policy_matches_the_app_id_only(self) -> None:
        policy = guard.review_policy(
            "[auto_merge]\nreviewer_claim_receipt = 'reviewer-claim'\nreviewer_claim_app = 42\n",
            self.repo, True)
        self.assertEqual(policy["claim_app"], 42)
        # The id decides, whatever the slug says.
        self.assertIsNotNone(self.parse(self.receipt(), policy_app=42,
                                        app={"slug": "renamed", "id": 42}))
        with self.assertRaisesRegex(guard.GuardError, "unexpected GitHub App"):
            self.parse(self.receipt(), policy_app=42, app={"slug": "shipyard-review", "id": 43})

    def test_approval_at_or_after_the_deadline_is_refused(self) -> None:
        summary = self.receipt(deadline_at="2099-10-27T21:00:00Z")
        self.assertIsNotNone(self.consume(
            {"signer": "pulp-review", "approved_at": "2099-10-27T20:59:59Z"}, summary))
        for late in ("2099-10-27T21:00:00Z", "2099-10-27T21:00:01Z"):
            with self.subTest(approved_at=late):
                with self.assertRaisesRegex(guard.GuardError, "outside the reviewer claim window"):
                    self.consume({"signer": "pulp-review", "approved_at": late}, summary)

    def approval_from(self, comment: dict[str, Any]) -> dict[str, Any]:
        with mock.patch.object(guard, "_deciding_approval_comment", return_value=comment):
            return guard.deciding_approval(self.head, "author", [comment], [], {})

    def verdict(self, **times: str) -> dict[str, Any]:
        return {"id": 1, "body": f"reviewer: pulp-review\nverdict: APPROVE head:{self.head}",
                **times}

    def test_a_verdict_edited_after_the_deadline_is_judged_at_its_edit_time(self) -> None:
        # A HOLD posted inside the window and edited into an APPROVE after the
        # deadline keeps its created_at; its edit time is outside the window.
        edited = self.approval_from(self.verdict(created_at="2026-10-27T20:30:00Z",
                                                 updated_at="2099-10-28T00:00:00Z"))
        self.assertEqual(edited["approved_at"], "2099-10-28T00:00:00Z")
        with self.assertRaisesRegex(guard.GuardError, "outside the reviewer claim window"):
            self.consume(edited)

    def test_an_unedited_or_in_window_edited_verdict_is_accepted(self) -> None:
        for times in ({"created_at": "2026-10-27T20:30:00Z"},
                      {"created_at": "2026-10-27T20:30:00Z", "updated_at": "2026-10-27T20:30:00Z"},
                      {"created_at": "2026-10-27T20:30:00Z", "updated_at": "2026-10-27T20:40:00Z"}):
            with self.subTest(times=times):
                self.assertIn("epoch 3", self.consume(self.approval_from(self.verdict(**times))))

    def test_an_unreadable_edit_time_is_refused(self) -> None:
        approval = self.approval_from(self.verdict(created_at="2026-10-27T20:30:00Z",
                                                   updated_at="not-a-time"))
        self.assertIsNone(approval["approved_at"])
        with self.assertRaisesRegex(guard.GuardError, "no readable timestamp"):
            self.consume(approval)


class ReviewerClaimReviewGate(unittest.TestCase):
    """`review_gate` itself consumes the receipt when the base enables it."""

    head = "c" * 40
    repo = "Generous-Corp/pulp"
    config = ("[auto_merge]\narm_requires_head_approval = true\n"
              "reviewer_claim_receipt = 'reviewer-claim'\nreviewer_claim_app = 'shipyard-review'\n")

    def receipt_run(self) -> dict[str, Any]:
        summary = {
            "schema": "shipyard-reviewer-claim/v1", "repo": "generous-corp/pulp",
            "pr": 11, "head_sha": self.head, "epoch": 2, "reviewer": "pulp-review",
            "claimed_at": "2026-10-27T20:00:00Z", "deadline_at": "2099-10-27T21:00:00Z",
        }
        return {"id": 5, "name": "reviewer-claim", "status": "completed",
                "conclusion": "success", "app": {"slug": "shipyard-review", "id": 42},
                "output": {"summary": json.dumps(summary)}}

    def gate(self, check_runs: list[dict[str, Any]]) -> tuple[bool, str, Any]:
        pull = {"base": {"ref": "main", "repo": {"default_branch": "main"}},
                "head": {"sha": self.head, "ref": "feature/x"},
                "user": {"login": "author"}}

        def real_gh(arguments: list[str]) -> Any:
            path = next(arg for arg in arguments if arg.startswith("repos/"))
            if "/check-runs" in path:
                return [{"total_count": len(check_runs), "check_runs": check_runs}]
            if path == f"repos/{self.repo}/pulls/11":
                return pull
            raise AssertionError(f"unexpected gh read {arguments}")

        def real_gh_or_graphql(arguments: list[str]) -> Any:
            if any("lastEditedAt" in arg for arg in arguments):
                return {"data": {"node": {"lastEditedAt": None}}}
            return real_gh(arguments)

        approval = {"verdict_comment_id": 1, "verdict_node_id": "IC_1", "verdict_from_api": True,
                    "signer": "pulp-review",
                    "approved_head": self.head, "approved_at": "2026-10-27T20:30:00Z"}
        target = {"repo": self.repo, "pr": 11, "head": self.head, "bound_head": self.head}
        with tempfile.TemporaryDirectory() as guards, \
                mock.patch.dict(os.environ, {"SHIPYARD_GHAPP_GUARDS_DIR": guards}), \
                mock.patch.object(guard, "host_review_default", return_value=True), \
                mock.patch.object(guard, "run_real_gh", side_effect=real_gh_or_graphql), \
                mock.patch.object(guard, "base_config_text", return_value=self.config), \
                mock.patch.object(guard, "_rest_pages", return_value=[]), \
                mock.patch.object(guard, "review_verdict",
                                  return_value=(True, "approved by pulp-review")), \
                mock.patch.object(guard, "self_approval", return_value=None), \
                mock.patch.object(guard, "same_session_note", return_value=None), \
                mock.patch.object(guard, "deciding_approval", return_value=approval), \
                contextlib.redirect_stderr(io.StringIO()):
            return guard.review_gate(target, self.repo, dry_run=True)

    def test_control_a_valid_receipt_is_consumed(self) -> None:
        allowed, message, _ = self.gate([self.receipt_run()])
        self.assertTrue(allowed, message)
        self.assertIn("reviewer claim epoch 2 by pulp-review consumed", message)

    def test_an_approval_without_its_receipt_is_refused(self) -> None:
        allowed, message, fix = self.gate([])
        self.assertFalse(allowed, message)
        self.assertIn("reviewer claim receipt refused", message)
        self.assertEqual(fix["cause"], "unreviewed")


class TransientReadRetry(unittest.TestCase):
    """``run_real_gh`` retries one transient failure of a read, then fails
    closed (Shipyard#1309 item 3: a single 503 read as a policy refusal)."""

    TRANSIENT = (
        "gh: Service Unavailable (HTTP 503)\n",
        "gh: HTTP 502: Bad Gateway (https://api.github.com/repos/o/r/pulls/1)\n",
        "gh: Gateway Timeout (HTTP 504)\n",
        "Post \"https://api.github.com/graphql\": http: server closed idle connection "
        "(RemoteDisconnected)\n",
        "read tcp 10.0.0.2:51234->140.82.112.6:443: read: connection reset by peer\n",
        "net/http: TLS handshake timeout\n",
    )
    FINAL = (
        "gh: Not Found (HTTP 404)\n",
        "gh: Validation Failed (HTTP 422)\n",
        "gh: Bad credentials (HTTP 401)\n",
        "gh: You have exceeded a secondary rate limit (HTTP 403)\n",
    )

    def setUp(self) -> None:
        self.sleeps: list[float] = []
        for patch in (mock.patch.object(guard.time, "sleep", side_effect=self.sleeps.append),
                      mock.patch.dict(os.environ, {"GHAPP_REAL_GH": "/nonexistent/gh"})):
            patch.start()
            self.addCleanup(patch.stop)
        self.stderr = io.StringIO()
        redirect = contextlib.redirect_stderr(self.stderr)
        redirect.__enter__()
        self.addCleanup(redirect.__exit__, None, None, None)

    @staticmethod
    def done(code: int, stdout: str = "", stderr: str = "") -> subprocess.CompletedProcess:
        return subprocess.CompletedProcess(["gh"], code, stdout, stderr)

    @staticmethod
    def timeout() -> subprocess.TimeoutExpired:
        return subprocess.TimeoutExpired(["gh"], guard.READ_TIMEOUT_SECONDS)

    def read(self, answers: list[Any], arguments: tuple[str, ...] = ("api", "repos/o/r/pulls/1")
             ) -> tuple[Any, mock.MagicMock]:
        with mock.patch.object(guard.subprocess, "run", side_effect=answers) as run:
            try:
                return guard.run_real_gh(list(arguments)), run
            except guard.GuardError as error:
                return error, run

    def test_one_transient_failure_is_retried_and_the_retry_answers(self) -> None:
        failures = [self.done(1, stderr=text) for text in self.TRANSIENT] + [self.timeout()]
        for failure in failures:
            with self.subTest(failure=getattr(failure, "stderr", failure)):
                self.sleeps.clear()
                value, run = self.read([failure, self.done(0, '{"ok": 1}')])
                self.assertEqual(value, {"ok": 1})
                self.assertEqual(run.call_count, 2)
                self.assertEqual(run.call_args_list[0], run.call_args_list[1],
                                 "the retry repeats the same read")
                self.assertEqual(run.call_args.kwargs["timeout"], guard.READ_TIMEOUT_SECONDS)
                self.assertEqual(self.sleeps, [guard.READ_RETRY_DELAY_SECONDS])
        self.assertIn("queue-arm-guard: note: cannot read live PR state: gh: Service Unavailable "
                      "(HTTP 503); a transient GitHub read, retrying once in 2s",
                      self.stderr.getvalue())

    def test_a_second_failure_still_refuses_and_says_it_retried(self) -> None:
        for second in (self.done(1, stderr="gh: HTTP 502: Bad Gateway\n"), self.timeout()):
            with self.subTest(second=second):
                self.sleeps.clear()
                error, run = self.read([self.done(1, stderr=self.TRANSIENT[0]), second])
                self.assertIsInstance(error, guard.GuardError)
                self.assertTrue(str(error).startswith("cannot read live PR state: "), error)
                self.assertTrue(str(error).endswith(" (after one retry)"), error)
                self.assertEqual(run.call_count, 2, "exactly one retry, never a third read")
                self.assertEqual(self.sleeps, [guard.READ_RETRY_DELAY_SECONDS])

    def test_an_answer_or_an_unrunnable_gh_is_never_retried(self) -> None:
        cases: list[tuple[Any, str]] = [(self.done(1, stderr=text), text.strip())
                                        for text in self.FINAL]
        cases += [(FileNotFoundError(2, "No such file", "/nonexistent/gh"), "No such file"),
                  (self.done(0, "not json"), "live PR state was not JSON")]
        for failure, expected in cases:
            with self.subTest(failure=failure):
                error, run = self.read([failure, self.done(0, "{}")])
                self.assertIsInstance(error, guard.GuardError)
                self.assertIn(expected, str(error))
                self.assertNotIn("after one retry", str(error))
                self.assertEqual(run.call_count, 1)
                self.assertEqual(self.sleeps, [])
        self.assertEqual(self.stderr.getvalue(), "")

    def test_only_a_request_that_can_only_read_is_retried(self) -> None:
        reads = (
            ("api", "repos/o/r/pulls/1"),
            ("api", "--paginate", "--slurp", "repos/o/r/issues/1/comments?per_page=100"),
            ("api", "graphql", "-f", "query=query($n:Int!){repository{pullRequest(number:$n){id}}}",
             "-F", "number=1"),
            ("api", "-H", "Accept: application/vnd.github.raw+json",
             "repos/o/r/contents/.shipyard/config.toml?ref=main"),
            ("api", "-X", "GET", "repos/o/r/pulls/1", "-f", "per_page=5"),
            ("api", "--method=GET", "repos/o/r/pulls/1"),
        )
        writes = (
            ("api", "-H", "X-HTTP-Method-Override: POST", "repos/o/r/pulls/1"),
            ("api", "--header", "x-http-method-override: DELETE", "repos/o/r/pulls/1"),
            ("api", "--header=X-HTTP-METHOD-OVERRIDE: PATCH", "repos/o/r/pulls/1"),
            ("api", "-HX-Http-Method-Override: PUT", "repos/o/r/pulls/1"),
            ("api", "-X", "POST", "repos/o/r/issues/1/comments", "-f", "body=hi"),
            ("api", "--method", "PUT", "repos/o/r/pulls/1/merge"),
            ("api", "-XDELETE", "repos/o/r/issues/comments/5"),
            ("api", "repos/o/r/issues/1/comments", "-f", "body=hi"),
            ("api", "repos/o/r/issues/1/comments", "--field=body=hi"),
            ("api", "graphql", "-f",
             "query=mutation{enablePullRequestAutoMerge(input:{pullRequestId:\"PR_1\"}){clientMutationId}}"),
            ("api", "graphql", "-F", "query=@document.graphql", "-f", "op=Mutation"),
            ("api", "graphql", "--input", "body.json"),
            ("api", "graphql", "--input=body.json"),
            ("api", "graphql", "-F", "query=@document.graphql"),
            ("api", "graphql", "--field", "query=@document.graphql"),
            ("api", "graphql", "--field=query=@document.graphql"),
            ("api", "graphql", "-fquery=@document.graphql"),
            ("api", "-X", "GET", "repos/o/r/pulls/1", "-f", "body=@x"),
            ("api", "repos/o/r/pulls/1", "-X"),
            ("pr", "merge", "1", "--auto"),
            ("pr", "view", "1", "--json", "headRefOid"),
        )
        for arguments in reads:
            with self.subTest(arguments=arguments):
                self.assertTrue(guard.read_only_gh_arguments(list(arguments)))
        for arguments in writes:
            with self.subTest(arguments=arguments):
                self.assertFalse(guard.read_only_gh_arguments(list(arguments)))
                self.sleeps.clear()
                error, run = self.read([self.done(1, stderr=self.TRANSIENT[0]), self.done(0, "{}")],
                                       arguments)
                self.assertIsInstance(error, guard.GuardError, "a write is never repeated")
                self.assertEqual(run.call_count, 1)
                self.assertEqual(self.sleeps, [])

    def test_every_read_in_the_guard_goes_through_the_retrying_reader(self) -> None:
        # Only `run_real_gh` retries. The other three readers (`run_real_gh_text`,
        # `base_config_text`, the binary-range probe) are bounded as before; this
        # pins which reads the fix covers so a new raw `subprocess.run` of gh is
        # noticed and routed through the retrying reader on purpose.
        source = SCRIPT.read_text(encoding="utf-8")
        raw = [line.strip() for line in source.splitlines()
               if "[real_gh, *arguments]" in line or "[real_gh, \"api\"" in line]
        self.assertEqual(len(raw), 4, raw)
        self.assertEqual(guard.READ_TIMEOUT_SECONDS, 30)
        self.assertEqual(guard.READ_RETRY_DELAY_SECONDS, 2.0)


class AdversarialRulingIsNoVerdict(unittest.TestCase):
    """`adversarial-ruling: OK|FIX-FIRST|BLOCK head:<sha>` is stamped like a
    verdict so must-review can trust who ruled, and is a verdict to nothing
    that counts approvals: `marker_verdict` reads None from it, so the arm
    guard, `review_verdict_status.py` (which calls this guard) and every
    comment scan here skip it."""

    ENDINGS = ("\n", "\r\n", "\r", " ", "\n\r\n \r\n", "")

    def test_marker_ruling_reads_exactly_the_marker(self) -> None:
        for ruling in ("OK", "FIX-FIRST", "BLOCK"):
            for ending in self.ENDINGS:
                body = f"Adversarial review: {ruling} head {HEAD_784}\n\nreviewer: infra-review2\n" \
                       f"adversarial-ruling: {ruling} head:{HEAD_784}{ending}"
                with self.subTest(ruling=ruling, ending=ending):
                    self.assertEqual(guard.marker_ruling(body), (ruling, HEAD_784))
                    self.assertIsNone(guard.marker_verdict(body))
        for body in (f"adversarial-ruling: OK head:{HEAD_784.upper()}",
                     f"adversarial-ruling: ok head:{HEAD_784}",
                     f"adversarial-ruling: OK head:{HEAD_784[:39]}",
                     f"adversarial-ruling: OK head {HEAD_784}",
                     f"adversarial-ruling: OK head:{HEAD_784}\nthen prose",
                     f"Adversarial review: OK head {HEAD_784}", ""):
            with self.subTest(body=body):
                self.assertIsNone(guard.marker_ruling(body))
                self.assertIsNone(guard.marker_verdict(body))

    def test_the_ruling_pattern_shares_the_verdict_patterns_shape(self) -> None:
        # Same anchors, same whitespace, same lowercase 40-hex head: a body is
        # a ruling to the stamper exactly when it is one here.
        self.assertEqual(
            guard._RULING.pattern,
            r"^[ \t]*adversarial-ruling:[ \t]*(OK|FIX-FIRST|BLOCK)[ \t]+head:[ \t]*((?:[0-9a-f]{64}|[0-9a-f]{40}))[ \t]*$")
        self.assertIn("[0-9a-f]{40}", guard._MARKER.pattern)
        self.assertNotIn("adversarial", guard._MARKER.pattern)

    def test_a_stamped_ruling_counts_as_no_verdict_in_a_comment_scan(self) -> None:
        pages = review_fixture("shipyard-784-comments.json")
        approve = next(c for c in pages[0] if c["id"] == APPROVE_784_COMMENT)
        policy = {"reviewers": [], "any_but_author": True, "humans": []}
        for ruling in ("OK", "FIX-FIRST", "BLOCK"):
            comment = comment_like(
                approve, body=f"Adversarial review: {ruling} head {HEAD_784}\n\nreviewer: infra-review2\n"
                              f"<!-- session: m3/fleet-pass-reviewer-adversarial-1 agent: infra-review2 -->\n"
                              f"adversarial-ruling: {ruling} head:{HEAD_784}\n")
            with self.subTest(ruling=ruling):
                self.assertEqual(guard.counting_verdicts(None, [comment], [], policy), [])
        # Control: the same App comment with a verdict last line is read (a
        # HOLD, which no stamp or signer rule qualifies), so the scan above
        # skipped the rulings for their marker, not for their author.
        hold = comment_like(approve, body=f"Adversarial review: BLOCK head {HEAD_784}\n\n"
                                          f"reviewer: infra-review2\n"
                                          f"verdict: HOLD head:{HEAD_784}\n")
        found = guard.counting_verdicts(None, [hold], [], policy)
        self.assertEqual([(entry[1], entry[2]) for entry in found], [("HOLD", HEAD_784)])
