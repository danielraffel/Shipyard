"""The ``review-verdict`` status: the guard's decision, posted on the live head.

Each case runs the script as the workflow does (a real subprocess, a fake
``gh`` answering from the review-before-arm captures) and, for parity, runs
the installed ``queue-arm-guard`` on the same answers: the status is
``success`` exactly when the guard lets the head land.
"""

from __future__ import annotations

import copy
import json
import pathlib
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
from typing import Any

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import test_ghapp_queue_arm_guard as arm  # noqa: E402

STATUS = pathlib.Path(__file__).with_name("review_verdict_status.py")
SIGNERS = '[auto_merge]\nreviewer_signers = ["pulp-review", "infra-review2"]\n'
# The same base naming its verdict App, the only source of that identity.
APP_SIGNERS = SIGNERS + 'review_verdict_app = "fleet-verdict[bot]"\n'
# The stamp ghapp adds on the reviewer's host; the status refuses an App
# APPROVE without one.
STAMP = "<!-- session: Daniels-Mac-Studio-m3/review-1 -->"
SIGNED_APPROVE = f"Reviewed.\nreviewer: pulp-review\n{STAMP}\nverdict: APPROVE head:{{head}}"
REPO = "danielraffel/Shipyard"
HEAD = arm.HEAD_784
HOLD_BODY = f"Findings.\nreviewer: pulp-review\n{STAMP}\nverdict: HOLD head:{HEAD}"


class RepositorySideSwitches(unittest.TestCase):
    """The status pins the guard's switches to the repository-side rule."""

    def test_the_rebase_carry_and_review_are_on_whatever_the_host_says(self) -> None:
        import importlib.util
        import os
        from unittest import mock
        spec = importlib.util.spec_from_file_location("review_verdict_status", STATUS)
        assert spec is not None and spec.loader is not None
        status = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(status)
        seen: dict[str, str | None] = {}

        class Stop(Exception):
            pass

        def load_guard() -> None:
            seen.update({name: os.environ.get(name) for name in
                         ("SHIPYARD_REBASE_CARRY", "SHIPYARD_REVIEW_BEFORE_ARM")})
            raise Stop

        event = {"pull_request": {"number": 784, "head": {"sha": "a" * 40}}}
        with mock.patch.dict(os.environ, {"SHIPYARD_REBASE_CARRY": "0",
                                          "SHIPYARD_REVIEW_BEFORE_ARM": "0"}), \
                mock.patch.object(status, "load_guard", load_guard), \
                self.assertRaises(Stop):
            status.run("pull_request_target", event, "danielraffel/Shipyard", None)
        self.assertEqual(seen, {"SHIPYARD_REBASE_CARRY": "1", "SHIPYARD_REVIEW_BEFORE_ARM": "1"})


class AwaitingClassification(unittest.TestCase):
    """Which refusals read as waiting, and how an uncounted approval is named."""

    @classmethod
    def setUpClass(cls) -> None:
        import importlib.util
        spec = importlib.util.spec_from_file_location("review_verdict_status", STATUS)
        assert spec is not None and spec.loader is not None
        cls.status = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.status)

    def test_only_a_missing_counted_verdict_is_awaiting(self) -> None:
        decision = self.status.Decision
        self.assertTrue(decision(False, "no verdict", "unreviewed", ()).awaiting)
        self.assertTrue(decision(False, "stale", "approval_does_not_carry", ()).awaiting)
        for cause in ("hold", "unreadable", "head_moved", "unbound", "self_approval", None):
            self.assertFalse(decision(False, "x", cause, ()).awaiting, cause)
        self.assertFalse(decision(True, "ok", None, ()).awaiting)
        # A receipt the guard could not prove shares the "unreviewed" cause but
        # is a refusal of an approval that exists, not a wait.
        self.assertFalse(decision(False, "PR #1: reviewer claim receipt refused (x)",
                                  "unreviewed", ()).awaiting)

    def test_exclusion_codes_name_why_an_approval_did_not_count(self) -> None:
        code = self.status.exclusion_code
        self.assertEqual(code("its session stamp is unattributed"), "unattributed")
        self.assertEqual(code("it has no `ghapp` session stamp"), "unattributed")
        self.assertEqual(code("its stamp session s is not one of the base's "
                              "`reviewer_stamp_sessions` (a-*)"), "unlisted_stamp_session")
        self.assertEqual(code("its signer x is not one of a, b"), "uncounted_signer")
        self.assertEqual(code("not the App: a user account"), "not_the_app")
        self.assertEqual(code("drive-by"), "unlisted_human")

    def test_the_description_stays_within_githubs_limit(self) -> None:
        text = self.status.awaiting_description("a" * 40, ["unattributed"] * 30 + ["x" * 200])
        self.assertLessEqual(len(text), self.status.DESCRIPTION_LIMIT)
        self.assertTrue(text.startswith("awaiting reviewer verdict; 31 approvals excluded"))


def plain_comment_event() -> dict[str, Any]:
    """An ``issue_comment`` payload on PR 784 whose comment is no verdict."""
    return {"action": "created",
            "comment": {"id": 1, "body": "thanks", "user": {"login": "someone", "type": "User"},
                        "author_association": "NONE"},
            "issue": {"number": 784, "pull_request": {"url": "x"}}}


class ReviewVerdictStatus(unittest.TestCase):
    install = arm.ReviewBeforeArm.install
    case = arm.ReviewBeforeArm.case
    run_guard = arm.ReviewBeforeArm.run_guard
    calls = arm.ReviewBeforeArm.calls

    def setUp(self) -> None:
        self.root = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.root, True)
        # Statuses already on the head (``held_in_history``): none by default.
        self.history: list[dict[str, Any]] = []
        self.guards = self.root / "guards"
        self.guards.mkdir()
        shutil.copy(arm.SCRIPT, self.guards / "queue-arm-guard")
        shutil.copy(arm.REMOVAL, self.guards / "queue-removal-guard")
        self.scripts = self.root / "scripts"
        self.scripts.mkdir()
        shutil.copy(STATUS, self.scripts / STATUS.name)
        shutil.copy(arm.SCRIPT, self.scripts / arm.SCRIPT.name)
        shutil.copy(arm.REMOVAL, self.scripts / arm.REMOVAL.name)

    def permissive_guards(self) -> pathlib.Path:
        directory = self.root / "host-guards"
        directory.mkdir(exist_ok=True)
        (directory / "reviewer-signers.json").write_text(
            json.dumps({"default": ["codex-g2h", "pulp-review", "infra-review2"]}),
            encoding="utf-8")
        return directory

    def answers(self, trail: list[dict[str, Any]], config: str | None = None
                ) -> list[tuple[str, dict[str, Any]]]:
        pull = copy.deepcopy(arm.review_fixture("shipyard-784-pull.json"))
        pull["state"] = "open"
        answers = self.case("shipyard-784", queue=False, comments=[trail], config=config,
                            graphql=arm.opened(arm.review_fixture("shipyard-784-graphql.json")))
        answers.insert(0, ("/statuses/", {"json": {"state": "posted"}}))
        # The head's status history, read for a HOLD this job posted before.
        answers.insert(0, (f"/commits/{HEAD}/statuses?", {"pages": [self.history]}))
        # The head's own pull_request_target run, which a comment or review
        # re-runs so its check follows the verdict.
        answers.insert(0, ("/actions/runs/555/rerun", {"text": ""}))
        answers.insert(0, ("actions/runs?head_sha", {"pages": [{"total_count": 3, "workflow_runs": [
            {"id": 500, "name": "Review verdict", "event": "pull_request_target"},
            {"id": 555, "name": "Review verdict", "event": "pull_request_target"},
            {"id": 600, "name": "Other", "event": "pull_request_target"}]}]}))
        answers.insert(0, (f"/commits/{HEAD}/pulls", {"pages": [[
            {"number": 784, "state": "open", "head": {"sha": HEAD}},
            {"number": 700, "state": "closed", "head": {"sha": HEAD}},
            {"number": 701, "state": "open", "head": {"sha": arm.HOLD_784}}]]}))
        return [(needle, {"json": pull}) if needle == "/pulls/" else (needle, answer)
                for needle, answer in answers]

    def comment(self, body: str, at: str | None, **change: Any) -> dict[str, Any]:
        template = next(c for c in arm.review_fixture("shipyard-784-comments.json")[0]
                        if c["id"] == arm.APPROVE_784_COMMENT)
        return arm.comment_like(template, body=body, created_at=at, **change)

    def post(self, answers: list[tuple[str, dict[str, Any]]], event_name: str = "issue_comment",
             event: dict[str, Any] | None = None, ref: str = "refs/heads/main",
             **env: str) -> subprocess.CompletedProcess:
        (self.root / "calls").unlink(missing_ok=True)
        fake = self.install(answers)
        payload = event if event is not None else plain_comment_event()
        event_path = self.root / "event.json"
        payload.setdefault("repository", {"default_branch": "main"})
        event_path.write_text(json.dumps(payload), encoding="utf-8")
        environment = {"PATH": "/usr/bin:/bin", "GHAPP_REAL_GH": str(fake), "HOME": str(self.root),
                       "GITHUB_EVENT_NAME": event_name, "GITHUB_EVENT_PATH": str(event_path),
                       "GITHUB_REPOSITORY": REPO, "GITHUB_RUN_ID": "99", "GITHUB_REF": ref,
                       "TMPDIR": str(self.root),
                       # A host's own switches must not reach the status.
                       "SHIPYARD_REBASE_CARRY": "0", "SHIPYARD_REVIEW_BEFORE_ARM": "0",
                       # Nor its signers file, which would allow anyone here.
                       "SHIPYARD_GHAPP_GUARDS_DIR": str(self.permissive_guards())}
        environment.update(env)
        return subprocess.run([sys.executable, str(self.scripts / STATUS.name)], env=environment,
                              capture_output=True, text=True, check=False,
                              stdin=subprocess.DEVNULL)

    def posted(self) -> dict[str, str]:
        lines = [line for line in self.calls().splitlines() if "/statuses/" in line]
        self.assertEqual(len(lines), 1, self.calls())
        fields = dict(part.split("=", 1) for part in lines[0].split(" -f ")[1:])
        fields["url"] = lines[0].split()[3]
        return fields

    def judged(self, trail: list[dict[str, Any]], config: str | None = None) -> str:
        """Post the status, run the guard on the same answers, and return the
        status after checking they agree."""
        result = self.post(self.answers(trail, config))
        self.assertEqual(result.returncode, 0, result.stderr)
        posted = self.posted()
        self.assertEqual(posted["url"], f"repos/{REPO}/statuses/{HEAD}")
        self.assertEqual(posted["context"], "review-verdict")
        self.assertLessEqual(len(posted["description"]), 140)
        self.assertEqual(posted["target_url"], f"https://github.com/{REPO}/actions/runs/99")
        guard = self.run_guard(["pr", "merge", "784", "--merge", "--match-head-commit", HEAD],
                               self.answers(trail, config), REPO,
                               SHIPYARD_SIGNERS_FROM_BASE="1")
        self.assertEqual(posted["state"] == "success", guard.returncode == 0,
                         f"status {posted['state']} disagrees with the guard: {guard.stderr}")
        return posted["state"]

    def test_signers_come_only_from_the_base_whatever_the_host_lists(self) -> None:
        # Every case runs beside a host signers file that allows codex-g2h,
        # pulp-review and infra-review2; the status must not read it.
        def approve(signer: str | None) -> list[dict[str, Any]]:
            line = f"reviewer: {signer}\n" if signer else ""
            return [self.comment(f"Reviewed.\n{line}{STAMP}\nverdict: APPROVE head:{HEAD}",
                                 "2026-10-12T15:00:00Z")]
        self.assertEqual(self.judged(approve(None), SIGNERS), "pending", "unsigned")
        self.assertEqual(self.judged(approve("codex-g2h"), SIGNERS), "pending", "unlisted")
        self.assertEqual(self.judged(approve("pulp-review"), SIGNERS), "success", "listed")
        self.assertEqual(self.judged(approve("pulp-review"), None), "pending", "none listed")
        result = self.post(self.answers(approve("pulp-review"), None))
        self.assertIn("no signer list is configured on the base branch", result.stderr)

    def test_a_base_signer_list_makes_the_status_require_a_signer(self) -> None:
        # The status reads no host's signers file; the base config's list
        # applies the same rule server-side.
        config = '[auto_merge]\nreviewer_signers = ["pulp-review", "infra-review2"]\n'
        unsigned = [self.comment(f"verdict: APPROVE head:{HEAD}", "2026-10-12T15:00:00Z")]
        self.assertEqual(self.judged(unsigned, config), "pending")
        signed = [self.comment(f"Reviewed.\nreviewer: infra-review2\n{STAMP}\n"
                               f"verdict: APPROVE head:{HEAD}", "2026-10-12T15:00:00Z")]
        self.assertEqual(self.judged(signed, config), "success")

    def test_base_signer_identity_binding_is_enforced_by_the_status(self) -> None:
        config = ('[auto_merge]\n'
                  'reviewer_signers = ["codex-review"]\n'
                  '[auto_merge.reviewer_signer_identities]\n'
                  'codex-review = ["Daniels-Mac-Studio-m3 agent:codex-reviewer"]\n')

        def approve(stamp: str) -> list[dict[str, Any]]:
            return [self.comment(f"Reviewed.\nreviewer: codex-review\n{stamp}\n"
                                 f"verdict: APPROVE head:{HEAD}", "2026-10-12T15:00:00Z")]

        good = "<!-- session: Daniels-Mac-Studio-m3/rotating agent: codex-reviewer -->"
        wrong_host = "<!-- session: Daniels-M5-Studio/rotating agent: codex-reviewer -->"
        no_agent = "<!-- session: Daniels-Mac-Studio-m3/rotating -->"
        self.assertEqual(self.judged(approve(good), config), "success")
        self.assertEqual(self.judged(approve(wrong_host), config), "pending")
        self.assertEqual(self.judged(approve(no_agent), config), "pending")

    def test_pulp_11407s_author_lane_approve_fails_where_the_base_lists_reviewer_sessions(
            self) -> None:
        # pulp#11407: the authoring session's APPROVE (comment 6568210591),
        # signed `reviewer: pulp-review` under its own session stamp, turned
        # the status green. With the base listing the reviewer runs' session
        # globs only such a run's APPROVE does; a HOLD from any session fails it.
        config = ('[auto_merge]\n'
                  'reviewer_signers = ["pulp-review", "infra-review2"]\n'
                  'reviewer_stamp_sessions = ["fleet-pass-reviewer-*"]\n')
        author = ("<!-- session: Daniels-Mac-Studio-m3/01a18030-f638-7010-94b9-2198e940232f "
                  "agent: pulp-review -->")
        reviewer = ("<!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-Daniels-Mac-Studio-m3-"
                    "20261102T033922Z-92868 agent: pulp-review -->")

        def verdict(stamp: str, verdict: str, at: str, **change: Any) -> dict[str, Any]:
            return self.comment(f"Reviewed exact head {HEAD}.\n\nreviewer: pulp-review\n{stamp}\n"
                                f"verdict: {verdict} head:{HEAD}", at, **change)

        self.assertEqual(self.judged([verdict(author, "APPROVE", "2026-11-02T03:18:19Z")], config),
                         "pending")
        self.assertEqual(self.posted()["description"],
                         "awaiting reviewer verdict; 1 approval excluded: unlisted_stamp_session")
        result = self.post(self.answers([verdict(author, "APPROVE", "2026-11-02T03:18:19Z")],
                                        config))
        self.assertIn("its stamp session 01a18030-f638-7010-94b9-2198e940232f is not one of the "
                      "base's `reviewer_stamp_sessions` (fleet-pass-reviewer-*)", result.stderr)
        self.assertEqual(self.judged([verdict(reviewer, "APPROVE", "2026-11-02T03:55:50Z")],
                                     config), "success", "control: the reviewer run counts")
        self.assertEqual(self.judged([verdict(reviewer, "APPROVE", "2026-11-02T03:55:50Z"),
                                      verdict(author, "HOLD", "2026-11-02T04:00:00Z", id=2)],
                                     config), "failure", "the author lane's HOLD still holds")
        self.assertIn("HOLD", self.posted()["description"])
        self.assertEqual(self.judged([verdict(author, "APPROVE", "2026-11-02T03:18:19Z")],
                                     SIGNERS), "success",
                         "with no list on the base the rule is off: what pulp#11407 saw")

    def test_tartci_623s_copied_approve_fails_stamped_unattributed_or_unstamped(self) -> None:
        # tartci#623's deciding APPROVE (comment 6321450475) copied
        # infra-review2's signer and session lines under a
        # Daniels-M5-Studio/unattributed stamp. Posted around ghapp's stamper
        # it would carry no stamp; neither form may pass the status.
        def copied(stamp: str) -> list[dict[str, Any]]:
            return [self.comment(
                "Exact-head re-review completed.\n\nreviewer: infra-review2\n"
                "session: infra-review2 (team-lead team, agent infra-review2, host m3)\n"
                f"{stamp}verdict: APPROVE head:{HEAD}", "2026-10-12T15:00:00Z")]
        for stamp, why in (("<!-- session: Daniels-M5-Studio/unattributed -->\n",
                            "its session stamp is unattributed"),
                           ("", "it has no `ghapp` session stamp")):
            with self.subTest(why=why):
                self.assertEqual(self.judged(copied(stamp), SIGNERS), "pending")
                self.assertEqual(self.posted()["description"],
                                 "awaiting reviewer verdict; 1 approval excluded: unattributed")
                result = self.post(self.answers(copied(stamp), SIGNERS))
                self.assertIn(why, result.stderr)
        self.assertEqual(self.judged(copied(STAMP + "\n"), SIGNERS), "success", "control")

    def test_an_approve_naming_the_head_is_success(self) -> None:
        trail = [self.comment(SIGNED_APPROVE.format(head=HEAD), "2026-10-12T15:00:00Z")]
        self.assertEqual(self.judged(trail, SIGNERS), "success")
        self.assertTrue(self.posted()["description"].startswith("approved: "))

    def test_a_hold_after_an_approve_is_failure(self) -> None:
        trail = [self.comment(f"verdict: APPROVE head:{HEAD}", "2026-10-12T15:00:00Z"),
                 self.comment(f"verdict: HOLD head:{HEAD}", "2026-10-12T16:00:00Z", id=2)]
        self.assertEqual(self.judged(trail), "failure")
        self.assertIn("HOLD", self.posted()["description"])

    def test_an_untimed_hold_beats_a_newer_approve(self) -> None:
        trail = [self.comment(f"verdict: HOLD head:{HEAD}", None),
                 self.comment(f"verdict: APPROVE head:{HEAD}", "2026-10-12T17:00:00Z", id=2)]
        self.assertEqual(self.judged(trail), "failure")

    def test_an_approve_from_an_untrusted_account_is_pending(self) -> None:
        # A fork's author or a drive-by account cannot forge the status.
        trail = [self.comment(f"verdict: APPROVE head:{HEAD}", "2026-10-12T15:00:00Z",
                              user={"login": "drive-by", "type": "User"},
                              author_association="NONE")]
        self.assertEqual(self.judged(trail), "pending")

    def test_an_approve_of_another_head_is_pending_and_says_so(self) -> None:
        trail = [self.comment(SIGNED_APPROVE.format(head=arm.HOLD_784), "2026-10-12T15:00:00Z")]
        self.assertEqual(self.judged(trail, SIGNERS), "pending")
        self.assertEqual(self.posted()["description"],
                         "awaiting reviewer verdict; 1 approval excluded: not_exact_head")

    def test_no_verdict_at_the_head_is_pending_not_failure(self) -> None:
        self.assertEqual(self.judged([]), "pending")
        self.assertEqual(self.posted()["description"],
                         f"awaiting reviewer verdict for head {HEAD[:12]}")

    def test_a_counted_hold_stays_failure_with_its_description(self) -> None:
        self.assertEqual(self.judged(self.refused_trail()), "failure")
        self.assertIn("HOLD naming head", self.posted()["description"])

    def test_a_hold_on_one_pull_request_sharing_the_head_is_failure(self) -> None:
        # Waiting on #785 must not hide a HOLD that #784 carries.
        pull = copy.deepcopy(arm.review_fixture("shipyard-784-pull.json"))
        pull.update(state="open", number=785)
        answers = self.answers(self.refused_trail())
        answers[:0] = [
            (f"/commits/{HEAD}/pulls", {"pages": [[
                {"number": 784, "state": "open", "head": {"sha": HEAD}},
                {"number": 785, "state": "open", "head": {"sha": HEAD}}]]}),
            ("issues/785/comments", {"pages": [[]]}),
            ("pulls/785/reviews", {"pages": [[]]}),
            ("pulls/785", {"json": pull}),
        ]
        self.assertEqual(self.post(answers).returncode, 0)
        self.assertEqual(self.posted()["state"], "failure")

    def test_an_unreadable_review_is_failure_not_waiting(self) -> None:
        broken = [(needle, {"error": "gh: HTTP 502"}) if needle == "/comments"
                  else (needle, answer) for needle, answer in self.answers([])]
        result = self.post(broken)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.posted()["state"], "failure")

    def test_a_repository_that_does_not_require_review_is_success(self) -> None:
        config = "[auto_merge]\narm_requires_head_approval = false\n"
        self.assertEqual(self.judged([], config), "success")

    def test_a_comment_on_an_issue_posts_nothing(self) -> None:
        result = self.post([], event={"issue": {"number": 5}})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((self.root / "calls").exists())

    def test_a_review_judges_the_live_head_through_workflow_run(self) -> None:
        trail = [self.comment(SIGNED_APPROVE.format(head=HEAD), "2026-10-12T15:00:00Z")]
        event = {"workflow_run": {"pull_requests": [{"number": 784}], "head_sha": arm.HOLD_784}}
        result = self.post(self.answers(trail, SIGNERS), "workflow_run", event)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.posted()["url"], f"repos/{REPO}/statuses/{HEAD}")
        self.assertEqual(self.posted()["state"], "success")

    QUEUE_COMMIT = "c" * 40

    PARENT = "d" * 40

    def queue_event(self, number: int = 784) -> dict[str, Any]:
        # GitHub's merge_group payload: no pull_requests key; the ref's suffix
        # is the parent commit the group is built on (base_sha).
        return {"merge_group": {
            "head_ref": f"refs/heads/gh-readonly-queue/main/pr-{number}-{self.PARENT}",
            "head_sha": self.QUEUE_COMMIT, "base_ref": "refs/heads/main",
            "base_sha": self.PARENT}}

    def queue_answers(self, trail: list[dict[str, Any]], number: int = 784,
                      head: str = HEAD) -> list[tuple[str, dict[str, Any]]]:
        entry = {"position": 1, "headCommit": {"oid": self.QUEUE_COMMIT},
                 "pullRequest": {"number": number, "headRefOid": head}}
        queue = {"data": {"repository": {"mergeQueue": {"entries": {"nodes": [entry]}}}}}
        return [("entries(first:100)", {"json": queue}), *self.answers(trail, SIGNERS)]

    def test_a_hold_after_admission_fails_the_queue_entry(self) -> None:
        trail = [self.comment(SIGNED_APPROVE.format(head=HEAD), "2026-10-12T15:00:00Z"),
                 self.comment(HOLD_BODY, "2026-10-12T16:00:00Z", id=2)]
        result = self.post(self.queue_answers(trail), "merge_group", self.queue_event())
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(self.posted()["state"], "failure")

    def test_an_approved_queue_entry_passes(self) -> None:
        trail = [self.comment(SIGNED_APPROVE.format(head=HEAD), "2026-10-12T15:00:00Z")]
        result = self.post(self.queue_answers(trail), "merge_group", self.queue_event())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn(f"statuses/{HEAD}", self.calls(),
                         "the entry's check run gates the group; a status on the head would outlive it")
        self.assertNotIn("/rerun", self.calls(), "a queue entry re-runs no head check")

    def test_a_branch_form_queue_ref_with_a_short_parent_is_judged(self) -> None:
        # The queue ref in the branch form (no refs/heads/), an abbreviated
        # parent and a bare base_ref still reach the queued pull request.
        trail = [self.comment(SIGNED_APPROVE.format(head=HEAD), "2026-10-12T15:00:00Z"),
                 self.comment(HOLD_BODY, "2026-10-12T16:00:00Z", id=2)]
        event = self.queue_event()
        event["merge_group"]["head_ref"] = f"gh-readonly-queue/main/pr-784-{self.PARENT[:7]}"
        event["merge_group"]["base_ref"] = "main"
        result = self.post(self.queue_answers(trail), "merge_group", event)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(self.posted()["state"], "failure")
        self.assertIn("HOLD", self.posted()["description"])

    def test_a_queue_ref_whose_parent_is_not_the_payloads_base_sha_fails(self) -> None:
        trail = [self.comment(SIGNED_APPROVE.format(head=HEAD), "2026-10-12T15:00:00Z")]
        event = self.queue_event()
        event["merge_group"]["head_ref"] = f"gh-readonly-queue/main/pr-784-{'e' * 7}"
        result = self.post(self.queue_answers(trail), "merge_group", event)
        self.assertEqual(result.returncode, 1)
        self.assertIn("parent commit", result.stderr)

    def test_a_batch_refused_for_another_member_posts_no_status_on_this_head(self) -> None:
        # PR 11 is approved; PR 10, ahead of it in the same group, is held. The
        # group fails, but PR 11's own head is not told it was refused.
        other = "9" * 40
        entries = [{"position": 1, "headCommit": {"oid": "1" * 40},
                    "pullRequest": {"number": 10, "headRefOid": other}},
                   {"position": 2, "headCommit": {"oid": self.QUEUE_COMMIT},
                    "pullRequest": {"number": 784, "headRefOid": HEAD}}]
        queue = {"data": {"repository": {"mergeQueue": {"entries": {"nodes": entries}}}}}
        trail = [self.comment(SIGNED_APPROVE.format(head=HEAD), "2026-10-12T15:00:00Z")]
        answers = [("entries(first:100)", {"json": queue}),
                   (f"/commits/{other}/statuses?", {"pages": [[]]}),
                   *self.answers(trail, SIGNERS)]
        result = self.post(answers, "merge_group", self.queue_event())
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertNotIn(f"statuses/{HEAD}", self.calls())
        self.assertIn("no status posted", result.stdout)

    def test_a_queue_entry_whose_pull_request_moved_fails(self) -> None:
        trail = [self.comment(SIGNED_APPROVE.format(head=HEAD), "2026-10-12T15:00:00Z")]
        result = self.post(self.queue_answers(trail, head=arm.HOLD_784), "merge_group",
                           self.queue_event())
        self.assertEqual(result.returncode, 1)
        self.assertIn("the queue entry is not judged", result.stderr)

    def test_a_fork_review_with_no_listed_pull_request_judges_its_head(self) -> None:
        trail = [self.comment(f"verdict: HOLD head:{HEAD}", "2026-10-12T15:00:00Z")]
        event = {"workflow_run": {"pull_requests": [], "head_sha": HEAD}}
        result = self.post(self.answers(trail), "workflow_run", event)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"/commits/{HEAD}/pulls", self.calls())
        self.assertEqual(self.posted()["url"], f"repos/{REPO}/statuses/{HEAD}")
        self.assertEqual(self.posted()["state"], "failure")

    def test_a_review_event_is_never_run_directly(self) -> None:
        # pull_request_review runs the pull request's own workflow file, so the
        # poster must not accept it.
        result = self.post([], "pull_request_review", {"pull_request": {"number": 784}})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unsupported event", result.stderr)
        workflow = (STATUS.parent.parent / ".github" / "workflows" / "review-verdict.yml").read_text()
        on = workflow.split("\non:", 1)[1].split("\npermissions:", 1)[0]
        self.assertNotIn("pull_request_review", on)
        trigger = (STATUS.parent.parent / ".github" / "workflows"
                   / "review-verdict-trigger.yml").read_text()
        self.assertIn("permissions: {}", trigger)

    def test_every_trigger_queues_in_one_group_per_pull_request(self) -> None:
        # A review's run and a comment's run on one pull request must share a
        # concurrency group, or a stale success can land after a newer HOLD.
        root = STATUS.parent.parent
        for path in (root / ".github" / "workflows" / "review-verdict.yml",
                     root / "docs" / "review-verdict-status.md"):
            text = path.read_text(encoding="utf-8")
            groups = [line.strip() for line in text.splitlines()
                      if line.strip().startswith("group: review-verdict-")]
            self.assertEqual(groups, [
                "group: review-verdict-${{ github.event.pull_request.number || "
                "github.event.issue.number || github.event.workflow_run.pull_requests[0].number "
                "|| github.event.check_run.pull_requests[0].number "
                "|| github.event.workflow_run.head_sha || github.event.check_run.head_sha "
                "|| github.event.merge_group.head_sha }}"],
                path)

    def test_a_head_two_open_pull_requests_share_needs_both_approved(self) -> None:
        trail = [self.comment(SIGNED_APPROVE.format(head=HEAD), "2026-10-12T15:00:00Z")]
        answers = self.answers(trail, SIGNERS)
        pull = copy.deepcopy(arm.review_fixture("shipyard-784-pull.json"))
        pull.update(state="open", number=785)
        answers[:0] = [
            (f"/commits/{HEAD}/pulls", {"pages": [[
                {"number": 784, "state": "open", "head": {"sha": HEAD}},
                {"number": 785, "state": "open", "head": {"sha": HEAD}}]]}),
            ("issues/785/comments", {"pages": [[]]}),
            ("pulls/785/reviews", {"pages": [[]]}),
            ("pulls/785", {"json": pull}),
        ]
        result = self.post(answers)
        self.assertEqual(result.returncode, 0, result.stderr)
        posted = self.posted()
        self.assertEqual(posted["state"], "pending", result.stdout)
        self.assertIn("PR #784: allowed", result.stdout)
        self.assertIn("PR #785: awaiting", result.stdout)
        # Control: with only #784 on the head, the same trail is success.
        self.assertEqual(self.judged(trail, SIGNERS), "success")

    def test_a_closed_pull_request_posts_nothing(self) -> None:
        answers = self.answers([])
        closed = [(needle, {"json": dict(answer["json"], state="closed")})
                  if needle == "/pulls/" else (needle, answer) for needle, answer in answers]
        result = self.post(closed)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("/statuses/", self.calls())

    def refused_trail(self) -> list[dict[str, Any]]:
        return [self.comment(f"verdict: HOLD head:{HEAD}", "2026-10-12T15:00:00Z")]

    def approved_trail(self) -> list[dict[str, Any]]:
        return [self.comment(SIGNED_APPROVE.format(head=HEAD), "2026-10-12T15:00:00Z")]

    def test_the_head_check_is_red_when_the_verdict_is_refused(self) -> None:
        # The job is the required `review-verdict` check run on the head, so a
        # refused head must fail it, not only post a failing status.
        event = {"pull_request": {"number": 784}}
        result = self.post(self.answers(self.refused_trail()), "pull_request_target", event)
        self.assertEqual(self.posted()["state"], "failure")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertNotIn("/rerun", self.calls())

    def test_the_head_check_is_green_only_when_the_verdict_is_allowed(self) -> None:
        event = {"pull_request": {"number": 784}}
        result = self.post(self.answers(self.approved_trail(), SIGNERS),
                           "pull_request_target", event)
        self.assertEqual(self.posted()["state"], "success")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_no_approval_at_all_keeps_the_head_check_red_but_the_status_pending(self) -> None:
        event = {"pull_request": {"number": 784}}
        result = self.post(self.answers([]), "pull_request_target", event)
        self.assertEqual(self.posted()["state"], "pending")
        # The required check run still fails closed; only the status reads as waiting.
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("nothing for the author to do", result.stdout)

    def test_a_comment_re_runs_the_heads_newest_run_so_its_check_follows(self) -> None:
        # A comment's own check run sits on the default branch's tip. The head's
        # check run is only updated by re-running the head's own run, newest first.
        for trail, signers in ((self.refused_trail(), None), (self.approved_trail(), SIGNERS)):
            with self.subTest(refused=signers is None):
                result = self.post(self.answers(trail, signers))
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                calls = self.calls()
                self.assertIn(f"actions/runs?head_sha={HEAD}&event=pull_request_target", calls)
                self.assertIn("-X POST repos/danielraffel/Shipyard/actions/runs/555/rerun", calls)
                self.assertNotIn("/actions/runs/500/rerun", calls)

    def test_a_held_pull_request_on_a_later_page_still_fails_the_head(self) -> None:
        # The 101st open pull request on a shared head is on page two; its HOLD
        # (or missing verdict) must still decide the status.
        pull = copy.deepcopy(arm.review_fixture("shipyard-784-pull.json"))
        pull.update(state="open", number=785)
        filler = [{"number": 1000 + n, "state": "closed", "head": {"sha": HEAD}}
                  for n in range(99)]
        answers = self.answers(self.approved_trail(), SIGNERS)
        answers[:0] = [
            (f"/commits/{HEAD}/pulls", {"pages": [
                [{"number": 784, "state": "open", "head": {"sha": HEAD}}, *filler],
                [{"number": 785, "state": "open", "head": {"sha": HEAD}}]]}),
            ("issues/785/comments", {"pages": [[]]}),
            ("pulls/785/reviews", {"pages": [[]]}),
            ("pulls/785", {"json": pull}),
        ]
        result = self.post(answers, "pull_request_target", {"pull_request": {"number": 784}})
        self.assertIn("PR #785", result.stdout, result.stdout + result.stderr)
        self.assertNotEqual(self.posted()["state"], "success")
        self.assertNotEqual(result.returncode, 0)

    def test_the_heads_own_run_on_a_later_page_is_still_re_run(self) -> None:
        # The head's pull_request_target run listed after the first 100 must
        # still be found and re-run, or a refusal leaves its check green.
        other = [{"id": 2000 + n, "name": "Other", "event": "pull_request_target"}
                 for n in range(100)]
        answers = [
            ("actions/runs?head_sha", {"pages": [
                {"total_count": 101, "workflow_runs": other},
                {"total_count": 101, "workflow_runs": [
                    {"id": 555, "name": "Review verdict", "event": "pull_request_target"}]}]})
            if needle == "actions/runs?head_sha" else (needle, answer)
            for needle, answer in self.answers(self.refused_trail())]
        result = self.post(answers)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("-X POST repos/danielraffel/Shipyard/actions/runs/555/rerun", self.calls())

    def test_a_malformed_pull_row_fails_closed_instead_of_being_dropped(self) -> None:
        answers = self.answers(self.approved_trail(), SIGNERS)
        answers = [
            (needle, {"pages": [[
                {"number": 784, "state": "open", "head": {"sha": HEAD}},
                {},
            ]]}) if needle == f"/commits/{HEAD}/pulls" else (needle, answer)
            for needle, answer in answers
        ]
        result = self.post(answers)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("pull requests on", result.stderr)
        self.assertNotIn("/statuses/", self.calls())

    def test_a_malformed_workflow_run_fails_closed_before_refresh(self) -> None:
        answers = self.answers(self.refused_trail())
        answers = [
            (needle, {"pages": [{"total_count": 3, "workflow_runs": [
                {"id": 555, "name": "Review verdict", "event": "pull_request_target"},
                {},
                {"id": 600, "name": "Other", "event": "pull_request_target"},
            ]}]}) if needle == "actions/runs?head_sha" else (needle, answer)
            for needle, answer in answers
        ]
        result = self.post(answers)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("workflow runs on", result.stderr)
        self.assertNotIn("/actions/runs/555/rerun", self.calls())

    def test_an_incomplete_or_malformed_listing_fails_the_job(self) -> None:
        cases = {
            "runs short of total_count": ("actions/runs?head_sha", {"pages": [
                {"total_count": 150, "workflow_runs": [
                    {"id": 555, "name": "Review verdict", "event": "pull_request_target"}]}]}),
            "runs page without total_count": ("actions/runs?head_sha", {"pages": [
                {"workflow_runs": []}]}),
            "runs page not an object": ("actions/runs?head_sha", {"pages": [[]]}),
            "pulls page not a list": (f"/commits/{HEAD}/pulls", {"pages": [
                {"number": 784}]}),
            "pulls page unreadable": (f"/commits/{HEAD}/pulls", {"error": "gh: HTTP 502"}),
        }
        for label, replacement in cases.items():
            with self.subTest(label):
                answers = [replacement if needle == replacement[0] else (needle, answer)
                           for needle, answer in self.answers(self.refused_trail())]
                result = self.post(answers)
                self.assertNotEqual(result.returncode, 0, label + ": " + result.stdout)
                self.assertNotIn("actions/runs/555/rerun", self.calls(), label)
                # A deliberate refusal that names the listing, not a crash.
                self.assertRegex(result.stderr, r"are (unreadable|incomplete)|cannot read live PR state", label)

    def test_a_read_error_fails_the_job_instead_of_passing(self) -> None:
        for event_name, event in (("pull_request_target", {"pull_request": {"number": 784}}),
                                  ("issue_comment", None)):
            with self.subTest(event=event_name):
                broken = [(needle, {"error": "gh: HTTP 502"}) if needle == "/pulls/"
                          else (needle, answer)
                          for needle, answer in self.answers(self.approved_trail(), SIGNERS)]
                result = self.post(broken, event_name, event)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertNotIn("/statuses/", self.calls())

    def test_a_failed_status_post_fails_the_job(self) -> None:
        broken = [(needle, {"error": "gh: HTTP 403"}) if needle == "/statuses/"
                  else (needle, answer)
                  for needle, answer in self.answers(self.approved_trail(), SIGNERS)]
        result = self.post(broken, "pull_request_target", {"pull_request": {"number": 784}})
        self.assertNotEqual(result.returncode, 0, result.stdout)

    def test_a_refresh_that_cannot_be_requested_fails_the_job(self) -> None:
        # A stale green on the head would let a refused head merge.
        broken = [(needle, {"error": "gh: HTTP 403"}) if needle == "/actions/runs/555/rerun"
                  else (needle, answer)
                  for needle, answer in self.answers(self.refused_trail())]
        self.assertNotEqual(self.post(broken).returncode, 0)

    def test_an_unreadable_event_fails_the_job(self) -> None:
        self.post([])
        (self.root / "event.json").write_text("{not json", encoding="utf-8")
        environment = {"PATH": "/usr/bin:/bin", "GITHUB_EVENT_NAME": "issue_comment",
                       "GITHUB_EVENT_PATH": str(self.root / "event.json"),
                       "GITHUB_REPOSITORY": REPO}
        result = subprocess.run([sys.executable, str(self.scripts / STATUS.name)],
                                env=environment, capture_output=True, text=True,
                                check=False, stdin=subprocess.DEVNULL)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("error", result.stderr)

    def test_review_verdict_cannot_be_manually_dispatched(self) -> None:
        root = STATUS.parent.parent
        paths = (root / ".github/workflows/review-verdict.yml",
                 root / "src/governance_onboard.rs",
                 root / "docs/review-verdict-status.md")
        for path in paths:
            content = path.read_text(encoding="utf-8")
            self.assertNotIn("workflow_dispatch", content, path)
            self.assertNotIn("Refuse dispatch outside the default branch", content, path)
        workflow = (root / ".github/workflows/review-verdict.yml").read_text(encoding="utf-8")
        self.assertIn("pull_request_target:", workflow)
        self.assertIn("workflow_run:", workflow)

    def test_the_workflow_can_re_run_and_still_runs_on_verdicts(self) -> None:
        root = STATUS.parent.parent / ".github" / "workflows"
        workflow = (root / "review-verdict.yml").read_text(encoding="utf-8")
        for needed in ("pull_request_target:",
                       "issue_comment:", "workflow_run:", "merge_group:",
                       "actions: write", "scripts/review_verdict_status.py"):
            self.assertIn(needed, workflow)
        self.assertNotIn("continue-on-error", workflow)
        self.assertNotIn("|| true", workflow)
        trigger = (root / "review-verdict-trigger.yml").read_text(encoding="utf-8")
        self.assertIn("pull_request_review:", trigger)


# A key the variant table removes rather than sets.
MISSING = object()
# Logins GitHub never sends: empty, padded, inner space, too long, a leading
# hyphen, a control character, or not a string at all.
BAD_LOGINS = ("", " ", "   ", " someone", "someone ", "some one", "x" * 40, "-x", "x\n",
              "x[bot] ", "x[BOT]", "a@b", 5, True, None, ["someone"], {})
# Shas GitHub never sends: empty, padded, upper case, short, long, not hex,
# or not a string.
BAD_SHAS = ("", " ", HEAD.upper(), HEAD[:39], HEAD + "0", f" {HEAD}", f"{HEAD}\n",
            "g" * 40, 5, None, [HEAD], {})
# Pull request numbers and record ids GitHub never sends.
BAD_NUMBERS = (0, -1, True, False, "784", 784.0, None, [784], 2 ** 64)

OPT_OUT = "[auto_merge]\narm_requires_head_approval = false\n"


class TamperedVerdicts(unittest.TestCase):
    """Edited and deleted verdict comments, and a chosen base."""

    install = ReviewVerdictStatus.install
    case = ReviewVerdictStatus.case
    run_guard = ReviewVerdictStatus.run_guard
    calls = ReviewVerdictStatus.calls
    setUp = ReviewVerdictStatus.setUp
    permissive_guards = ReviewVerdictStatus.permissive_guards
    answers = ReviewVerdictStatus.answers
    comment = ReviewVerdictStatus.comment
    post = ReviewVerdictStatus.post
    posted = ReviewVerdictStatus.posted
    judged = ReviewVerdictStatus.judged

    def approved(self) -> list[dict[str, Any]]:
        return [self.comment(SIGNED_APPROVE.format(head=HEAD), "2026-10-12T15:00:00Z")]

    def statuses(self) -> list[str]:
        return [line for line in self.calls().splitlines() if f"statuses/{HEAD} " in line
                or line.endswith(f"statuses/{HEAD}")]

    def comment_event(self, action: str, body: str, before: str | None = None) -> dict[str, Any]:
        comment = self.comment(body, "2026-10-12T16:00:00Z", id=9)
        event: dict[str, Any] = {"action": action, "comment": comment,
                                 "issue": {"number": 784, "pull_request": {"url": "x"}}}
        if before is not None:
            event["changes"] = {"body": {"from": before}}
        return event

    def test_an_edited_approve_is_not_success(self) -> None:
        self.assertEqual(self.judged(self.approved(), SIGNERS), "success")  # control
        trail = [self.comment(SIGNED_APPROVE.format(head=HEAD), "2026-10-12T15:00:00Z",
                              updated_at="2026-10-12T15:00:23Z")]
        self.assertEqual(self.judged(trail, SIGNERS), "pending")
        self.assertIn("edited", self.posted()["description"])

    def test_a_retarget_after_the_approve_awaits_a_re_review(self) -> None:
        # A child approved on its parent's branch, then retargeted to main.
        def retargeted(answer: dict[str, Any]) -> list[tuple[str, dict[str, Any]]]:
            return [("BASE_REF_CHANGED_EVENT", answer), *self.answers(self.approved(), SIGNERS)]
        after = self.post(retargeted({"json": arm.retargeted("2026-10-12T16:00:00Z")}))
        self.assertEqual(self.posted()["state"], "pending", after.stdout + after.stderr)
        self.assertIn("approval_void:base_changed", after.stdout)
        before = self.post(retargeted({"json": arm.retargeted("2026-10-12T14:00:00Z")}))
        self.assertEqual(self.posted()["state"], "success", before.stdout + before.stderr)
        unreadable = self.post(retargeted({"error": "gh: HTTP 502"}))
        self.assertEqual(self.posted()["state"], "failure",
                         unreadable.stdout + unreadable.stderr)

    def test_an_approve_edited_in_its_own_second_is_not_success(self) -> None:
        # REST times have one-second resolution: an edit in the second the
        # comment was posted leaves updated_at == created_at. GraphQL's
        # lastEditedAt still shows it.
        edited = [("lastEditedAt", {"json": {"data": {"node": {
            "lastEditedAt": "2026-10-12T15:00:00Z"}}}}), *self.answers(self.approved(), SIGNERS)]
        result = self.post(edited)
        self.assertEqual(self.posted()["state"], "pending", result.stdout + result.stderr)
        partial = [("lastEditedAt", {"json": {"data": {"node": {"lastEditedAt": None}},
                                              "errors": [{"message": "rate limited"}]}}),
                   *self.answers(self.approved(), SIGNERS)]
        result = self.post(partial)
        self.assertEqual(self.posted()["state"], "failure", "errors beside partial data")
        unreadable = [("lastEditedAt", {"error": "gh: HTTP 502"}),
                      *self.answers(self.approved(), SIGNERS)]
        result = self.post(unreadable)
        self.assertEqual(self.posted()["state"], "failure", result.stdout + result.stderr)
        guard = self.run_guard(["pr", "merge", "784", "--merge", "--match-head-commit", HEAD],
                               edited, REPO, SHIPYARD_SIGNERS_FROM_BASE="1")
        self.assertNotEqual(guard.returncode, 0, guard.stderr)

    def test_a_deleted_hold_still_holds(self) -> None:
        # Control: the deleted comment was not a HOLD, so the APPROVE decides.
        quiet = self.post(self.answers(self.approved(), SIGNERS),
                          event=self.comment_event("deleted", "thanks"))
        self.assertEqual(self.posted()["state"], "success", quiet.stderr)
        result = self.post(self.answers(self.approved(), SIGNERS),
                           event=self.comment_event("deleted", HOLD_BODY))
        posted = self.posted()
        self.assertEqual(posted["state"], "failure", result.stdout + result.stderr)
        self.assertTrue(posted["description"].startswith(f"a HOLD naming head {HEAD[:12]}"),
                        posted)

    def test_a_hold_deleted_before_its_own_created_run_reads_still_holds(self) -> None:
        # A pull request's GITHUB_TOKEN deletes the HOLD at once; that delete
        # starts no workflow run, so the HOLD's own `created` payload is the
        # only evidence left. The listing no longer has it.
        result = self.post(self.answers(self.approved(), SIGNERS),
                           event=self.comment_event("created", HOLD_BODY))
        posted = self.posted()
        self.assertEqual(posted["state"], "failure", result.stdout + result.stderr)
        self.assertTrue(posted["description"].startswith(f"a HOLD naming head {HEAD[:12]}"))

    def test_a_removed_hold_holds_even_before_any_approve(self) -> None:
        # With no approval the head is only pending; the removed HOLD must
        # still be recorded as a failure, or a later APPROVE would count.
        self.post(self.answers([], SIGNERS), event=self.comment_event("created", HOLD_BODY))
        self.assertEqual(self.posted()["state"], "failure")

    def test_the_payload_holds_only_a_hold_naming_this_head(self) -> None:
        other = HOLD_BODY.replace(HEAD, arm.HOLD_784)
        self.post(self.answers(self.approved(), SIGNERS),
                  event=self.comment_event("created", other))
        self.assertEqual(self.posted()["state"], "success", "a HOLD of another head")
        # An APPROVE whose prose says HOLD reaches the payload judge, which
        # takes only HOLDs.
        prose = SIGNED_APPROVE.format(head=HEAD).replace("Reviewed.", "Reviewed; no HOLD.")
        self.post(self.answers(self.approved(), SIGNERS),
                  event=self.comment_event("created", prose))
        self.assertEqual(self.posted()["state"], "success", "an APPROVE in the payload")

    def test_a_hold_edited_into_an_approve_still_holds(self) -> None:
        self.post(self.answers(self.approved(), SIGNERS),
                  event=self.comment_event("edited", SIGNED_APPROVE.format(head=HEAD),
                                           before=HOLD_BODY))
        self.assertEqual(self.posted()["state"], "failure")

    def test_a_hold_this_job_posted_before_still_holds(self) -> None:
        held = {"context": "review-verdict", "state": "failure",
                "creator": {"login": "github-actions[bot]"},
                "description": f"a HOLD naming head {HEAD[:12]} makes it un-approvable"}
        self.history = [dict(held, creator={"login": "someone-else[bot]"})]
        self.assertEqual(self.judged(self.approved(), SIGNERS), "success",
                         "another creator's status is not this job's")
        self.history = [held]
        self.post(self.answers(self.approved(), SIGNERS))
        self.assertEqual(self.posted()["state"], "failure")
        # With the App named on the base, the App's own failure holds, and so
        # does the github-actions one: it may be a HOLD posted before the App
        # existed, or one the App leg could not post. A host setting naming
        # another bot changes nothing.
        host = {"REVIEW_VERDICT_APP_BOT_LOGIN": "someone-else[bot]"}
        self.history = []
        self.post(self.answers(self.approved(), APP_SIGNERS), **host)
        self.assertEqual(self.posted()["state"], "success", "control: no history")
        self.history = [dict(held, creator={"login": "someone-else[bot]"})]
        self.post(self.answers(self.approved(), APP_SIGNERS), **host)
        self.assertEqual(self.posted()["state"], "success", "a host-named creator's status")
        self.history = [held]
        self.post(self.answers(self.approved(), APP_SIGNERS), **host)
        self.assertEqual(self.posted()["state"], "failure", "the Actions history still holds")
        self.history = [dict(held, creator={"login": "fleet-verdict[bot]"})]
        self.post(self.answers(self.approved(), APP_SIGNERS), **host)
        self.assertEqual(self.posted()["state"], "failure", "the base-named App's history holds")
        self.post(self.answers(self.approved(), SIGNERS),
                  REVIEW_VERDICT_APP_BOT_LOGIN="fleet-verdict[bot]")
        self.assertEqual(self.posted()["state"], "success",
                         "a host setting alone does not name the App")

    def test_a_numberless_event_still_reads_the_heads_hold_history(self) -> None:
        # A fork's workflow_run and a check_run can list no pull request; the
        # head's status history must still hold a head whose HOLD is gone.
        held = {"context": "review-verdict", "state": "failure",
                "creator": {"login": "github-actions[bot]"},
                "description": f"a HOLD naming head {HEAD[:12]} makes it un-approvable"}
        for name in ("workflow_run", "check_run"):
            event = {name: {"pull_requests": [], "head_sha": HEAD}}
            self.history = []
            result = self.post(self.answers(self.approved(), SIGNERS), name, copy.deepcopy(event))
            self.assertEqual(self.posted()["state"], "success", f"control {name}: {result.stderr}")
            self.history = [held]
            result = self.post(self.answers(self.approved(), SIGNERS), name, copy.deepcopy(event))
            self.assertEqual(self.posted()["state"], "failure", f"{name}: {result.stdout}")
            self.assertIn(f"/commits/{HEAD}/statuses", self.calls())

    def test_a_malformed_event_payload_refuses(self) -> None:
        # Read as "not a pull request", a malformed payload would exit 0 and
        # leave the required check green.
        broken = [("pull_request_target", {}), ("pull_request_target", {"pull_request": None}),
                  ("pull_request_target", {"pull_request": {"number": "784"}}),
                  ("pull_request_target", {"pull_request": {"number": True}}),
                  ("issue_comment", {"issue": None}),
                  ("issue_comment", {"issue": {"pull_request": {"url": "x"}}}),
                  ("issue_comment", {"issue": {"number": "784", "pull_request": {"url": "x"}}})]
        for name in ("workflow_run", "check_run"):
            broken += [(name, {}), (name, {name: None}),
                       (name, {name: {"pull_requests": [], "head_sha": None}}),
                       (name, {name: {"pull_requests": []}}),
                       (name, {name: {"pull_requests": "784", "head_sha": HEAD}}),
                       (name, {name: {"pull_requests": [{"number": "784"}], "head_sha": HEAD}}),
                       (name, {name: {"pull_requests": ["x"], "head_sha": HEAD}})]
        for name, event in broken:
            result = self.post(self.answers(self.approved(), SIGNERS), name, event)
            self.assertNotEqual(result.returncode, 0, f"{name} {event}: {result.stdout}")
            self.assertNotIn("state=success", self.calls() if (self.root / "calls").exists()
                             else "", event)
        # Controls: a comment on an issue still posts nothing, and a PR with
        # no readable state is unreadable, never "closed".
        self.assertEqual(self.post([], event={"issue": {"number": 5}}).returncode, 0)
        answers = self.answers(self.approved(), SIGNERS)
        pull = next(answer["json"] for needle, answer in answers if needle == "/pulls/")
        pull.pop("state")
        result = self.post(answers, "pull_request_target", {"pull_request": {"number": 784}})
        self.assertNotEqual(result.returncode, 0, result.stdout)

    def test_a_malformed_status_in_the_history_refuses(self) -> None:
        held = {"context": "review-verdict", "state": "failure",
                "creator": {"login": "github-actions[bot]"},
                "description": f"a HOLD naming head {HEAD[:12]} makes it un-approvable"}
        # Control: a status of another context with a null description is
        # GitHub's own shape for a status posted without one.
        self.history = [dict(held, context="ci", description=None)]
        self.post(self.answers(self.approved(), SIGNERS))
        self.assertEqual(self.posted()["state"], "success", "control")
        broken = [{k: v for k, v in held.items() if k != "creator"},
                  dict(held, creator=None), dict(held, creator={}),
                  {k: v for k, v in held.items() if k != "context"},
                  dict(held, context=None),
                  {k: v for k, v in held.items() if k != "state"},
                  dict(held, state=7), dict(held, description=None),
                  dict(held, description=["x"]), "not a status"]
        for bad in broken:
            self.history = [bad]
            result = self.post(self.answers(self.approved(), SIGNERS))
            self.assertNotEqual(result.returncode, 0, f"{bad}: {result.stdout}")
            self.assertNotIn("state=success", self.calls(), bad)

    def test_an_unknown_status_state_in_the_history_refuses(self) -> None:
        held = {"context": "review-verdict", "state": "failure",
                "creator": {"login": "github-actions[bot]"},
                "description": f"a HOLD naming head {HEAD[:12]} makes it un-approvable"}
        # Controls: another context in each documented state is read, not held.
        for state in ("error", "failure", "pending", "success"):
            self.history = [dict(held, context="ci", state=state, description="x")]
            self.post(self.answers(self.approved(), SIGNERS))
            self.assertEqual(self.posted()["state"], "success", f"control {state}")
        # The HOLD text in any documented state holds: skipped, an error or
        # pending copy of it would hide the HOLD.
        for state in ("error", "failure", "pending", "success"):
            self.history = [dict(held, state=state)]
            self.post(self.answers(self.approved(), SIGNERS))
            self.assertEqual(self.posted()["state"], "failure", state)
        # A state outside the enum refuses, on this job's context and any other.
        for state in ("held", "FAILURE", "Failure", "", " failure", "queued", ["failure"], {}):
            for context in ("review-verdict", "ci"):
                self.history = [dict(held, context=context, state=state)]
                result = self.post(self.answers(self.approved(), SIGNERS))
                self.assertNotEqual(result.returncode, 0, f"{context} {state!r}: {result.stdout}")
                self.assertNotIn("state=success", self.calls(), (context, state))

    def test_an_unknown_pull_request_state_refuses(self) -> None:
        # Only "open" and "closed" are documented. A closed pull request posts
        # nothing and exits 0, so an unknown state read as closed would leave
        # an earlier green status standing.
        event = {"pull_request": {"number": 784}}

        def with_state(state: Any) -> list[tuple[str, dict[str, Any]]]:
            answers = self.answers(self.approved(), SIGNERS)
            next(answer["json"] for needle, answer in answers
                 if needle == "/pulls/")["state"] = state
            return answers

        self.assertEqual(self.post(with_state("open"), "pull_request_target",
                                   copy.deepcopy(event)).returncode, 0, "control open")
        result = self.post(with_state("closed"), "pull_request_target", copy.deepcopy(event))
        self.assertEqual(result.returncode, 0, "control closed")
        self.assertNotIn("/statuses/", self.calls())
        for state in ("pending", "OPEN", "Closed", "merged", "draft", " open", "open ",
                      5, True, ["open"], {"open": True}):
            result = self.post(with_state(state), "pull_request_target", copy.deepcopy(event))
            self.assertNotEqual(result.returncode, 0, f"{state!r}: {result.stdout}")
            self.assertIn("unreadable", result.stderr, state)
            self.assertNotIn("nothing to post", result.stdout, state)
            self.assert_refused(self.comment_event("created", "thanks"),
                                answers=with_state(state))
        # A pull request sharing the head with an unknown state is never
        # dropped from the judgment as "not open".
        for state in ("pending", "OPEN", "", None, 5, ["open"]):
            answers = [
                (needle, {"pages": [[
                    {"number": 784, "state": "open", "head": {"sha": HEAD}},
                    {"number": 785, "state": state, "head": {"sha": HEAD}},
                ]]}) if needle == f"/commits/{HEAD}/pulls" else (needle, answer)
                for needle, answer in self.answers(self.approved(), SIGNERS)
            ]
            result = self.post(answers)
            self.assertNotEqual(result.returncode, 0, f"{state!r}: {result.stdout}")
            self.assertIn("pull requests on", result.stderr, state)
            self.assertNotIn("/statuses/", self.calls(), state)

    def test_a_malformed_comment_event_refuses(self) -> None:
        approve = SIGNED_APPROVE.format(head=HEAD)
        good = self.comment_event("edited", approve, before="thanks")
        self.post(self.answers(self.approved(), SIGNERS), event=good)
        self.assertEqual(self.posted()["state"], "success", "control")
        broken = []
        for key in ("comment", "action"):
            event = self.comment_event("deleted", approve)
            event.pop(key)
            broken.append(event)
        event = self.comment_event("deleted", approve)
        event["comment"] = "text"
        broken.append(event)
        event = self.comment_event("deleted", approve)
        event["comment"].pop("body")
        broken.append(event)
        event = self.comment_event("deleted", approve)
        event["comment"]["body"] = None
        broken.append(event)
        event = self.comment_event("deleted", approve)
        event["comment"]["user"] = None
        broken.append(event)
        edited = self.comment_event("edited", approve)
        broken.append(edited)
        for changes in ({"body": None}, {"body": {}}, {"body": {"from": 3}}, "x"):
            event = self.comment_event("edited", approve)
            event["changes"] = changes
            broken.append(event)
        for event in broken:
            self.assert_refused(event)

    def assert_refused(self, event: dict[str, Any], name: str = "issue_comment",
                       answers: list[tuple[str, dict[str, Any]]] | None = None) -> None:
        result = self.post(answers if answers is not None
                           else self.answers(self.approved(), SIGNERS), name, event)
        self.assertNotEqual(result.returncode, 0, f"{event}: {result.stdout}")
        self.assertNotIn("state=success", self.calls() if (self.root / "calls").exists()
                         else "", event)

    def test_a_malformed_pull_request_marker_refuses(self) -> None:
        # Control: GitHub's own marker object is judged.
        self.post(self.answers(self.approved(), SIGNERS),
                  event=self.comment_event("created", "thanks"))
        self.assertEqual(self.posted()["state"], "success", "control")
        # A truthy non-object, a null, an empty or url-less object: none is
        # GitHub's marker, so none is read as a pull request or as an issue.
        for marker in ("x", ["x"], [], 1, 0, True, False, None, {}, {"url": ""},
                       {"url": 3}, {"html_url": "x"}):
            event = self.comment_event("created", "thanks")
            event["issue"]["pull_request"] = marker
            self.assert_refused(event)
        # Control: an issue with no marker at all is still nothing to judge.
        self.assertEqual(self.post([], event={"issue": {"number": 5}}).returncode, 0)

    def test_an_edit_without_its_earlier_body_or_an_unknown_action_refuses(self) -> None:
        approve = SIGNED_APPROVE.format(head=HEAD)
        for action in ("created", "deleted"):
            self.post(self.answers(self.approved(), SIGNERS),
                      event=self.comment_event(action, approve))
            self.assertEqual(self.posted()["state"], "success", f"control {action}")
        # An edit that removed a HOLD but carries no earlier body would let
        # the HOLD vanish: every edit must carry ``changes.body.from``.
        for changes in ({}, {"title": {"from": "x"}}, {"body": {"from": None}}, [], None):
            event = self.comment_event("edited", approve, before=HOLD_BODY)
            event["changes"] = changes
            self.assert_refused(event)
        for action in ("pinned", "", None, 5, ["edited"], {"edited": True}):
            event = self.comment_event("deleted", approve)
            event["action"] = action
            self.assert_refused(event)

    def test_a_malformed_pull_request_record_refuses(self) -> None:
        event = {"pull_request": {"number": 784}}
        result = self.post(self.answers(self.approved(), SIGNERS), "pull_request_target",
                           copy.deepcopy(event))
        self.assertEqual(result.returncode, 0, f"control: {result.stdout}{result.stderr}")

        def broken(change: Any) -> list[tuple[str, dict[str, Any]]]:
            answers = self.answers(self.approved(), SIGNERS)
            pull = next(answer["json"] for needle, answer in answers if needle == "/pulls/")
            change(pull)
            return answers

        changes = [
            lambda pull: pull.update(state=""), lambda pull: pull.update(state=None),
            lambda pull: pull.update(head="x"), lambda pull: pull.update(head={}),
            lambda pull: pull["head"].update(sha=""), lambda pull: pull["head"].update(sha=7),
            lambda pull: pull.update(base=None), lambda pull: pull["base"].update(ref=["main"]),
            lambda pull: pull["base"].update(repo="x"),
            lambda pull: pull["base"]["repo"].pop("default_branch"),
            lambda pull: pull.update(user=None), lambda pull: pull["user"].update(login=""),
        ]
        for change in changes:
            self.assert_refused(copy.deepcopy(event), "pull_request_target", broken(change))
            # The comment path reads the same record.
            self.assert_refused(self.comment_event("created", "thanks"),
                                answers=broken(change))

    def test_a_removed_hold_with_a_malformed_author_refuses(self) -> None:
        # 1653-r6-f1: a deleted HOLD whose author login (or user type, or
        # association) is not canonical would read as an untrusted identity,
        # so the HOLD would be dropped and the earlier APPROVE post success.
        result = self.post(self.answers(self.approved(), SIGNERS),
                           event=self.comment_event("deleted", HOLD_BODY))
        self.assertEqual(self.posted()["state"], "failure", "control: " + result.stderr)

        def with_user(field: str, value: Any) -> dict[str, Any]:
            event = self.comment_event("deleted", HOLD_BODY)
            target = event["comment"] if field == "author_association" else event["comment"]["user"]
            if value is MISSING:
                target.pop(field, None)
            else:
                target[field] = value
            return event

        for value in (*BAD_LOGINS, MISSING):
            self.assert_refused(with_user("login", value))
        for value in ("bot", "BOT", "", " Bot", "App", None, 5, MISSING):
            self.assert_refused(with_user("type", value))
        for value in ("owner", "Owner", "", " OWNER", "ADMIN", None, 5, ["OWNER"], MISSING):
            self.assert_refused(with_user("author_association", value))

    def test_a_status_with_a_malformed_creator_refuses(self) -> None:
        # 1653-r6-f2: a review-verdict HOLD failure whose creator login is not
        # canonical would be skipped as "not this job's", and a later APPROVE
        # would post success.
        held = {"context": "review-verdict", "state": "failure",
                "creator": {"login": "github-actions[bot]"},
                "description": f"a HOLD naming head {HEAD[:12]} makes it un-approvable"}
        self.history = [held]
        self.post(self.answers(self.approved(), SIGNERS))
        self.assertEqual(self.posted()["state"], "failure", "control")
        # A login is case-insensitive: a case variant of this job's creator,
        # and of its context, still holds.
        for variant in (dict(held, creator={"login": "GitHub-Actions[bot]"}),
                        dict(held, context="Review-Verdict")):
            self.history = [variant]
            self.post(self.answers(self.approved(), SIGNERS))
            self.assertEqual(self.posted()["state"], "failure", variant)
        for login in (*BAD_LOGINS, MISSING):
            creator = {} if login is MISSING else {"login": login}
            for context in ("review-verdict", "ci"):
                self.history = [dict(held, context=context, creator=creator)]
                result = self.post(self.answers(self.approved(), SIGNERS))
                self.assertNotEqual(result.returncode, 0, f"{login!r}: {result.stdout}")
                self.assertNotIn("state=success", self.calls(), (context, login))
        for context in ("", " ", " review-verdict", "review-verdict ", "x" * 300):
            self.history = [dict(held, context=context)]
            result = self.post(self.answers(self.approved(), SIGNERS))
            self.assertNotEqual(result.returncode, 0, f"{context!r}: {result.stdout}")
            self.assertNotIn("state=success", self.calls(), context)

    def test_a_pull_row_with_a_non_canonical_head_refuses(self) -> None:
        # 1653-r6-f3: a row whose head sha is empty or non-canonical was
        # filtered out of the shared-head judgment; it refuses the listing.
        def rows(row: dict[str, Any]) -> list[tuple[str, dict[str, Any]]]:
            return [
                (needle, {"pages": [[{"number": 784, "state": "open", "head": {"sha": HEAD}},
                                     row]]}) if needle == f"/commits/{HEAD}/pulls"
                else (needle, answer)
                for needle, answer in self.answers(self.approved(), SIGNERS)]

        control = rows({"number": 785, "state": "closed", "head": {"sha": HEAD}})
        self.post(control)
        self.assertEqual(self.posted()["state"], "success", "control")
        for sha in (*BAD_SHAS, MISSING):
            head = {} if sha is MISSING else {"sha": sha}
            result = self.post(rows({"number": 785, "state": "open", "head": head}))
            self.assertNotEqual(result.returncode, 0, f"{sha!r}: {result.stdout}")
            self.assertIn("pull requests on", result.stderr, sha)
            self.assertNotIn("/statuses/", self.calls(), sha)
        for number in (*BAD_NUMBERS, MISSING):
            row = {"state": "open", "head": {"sha": HEAD}}
            if number is not MISSING:
                row["number"] = number
            result = self.post(rows(row))
            self.assertNotEqual(result.returncode, 0, f"{number!r}: {result.stdout}")
            self.assertNotIn("/statuses/", self.calls(), number)

    def test_the_host_guard_refuses_a_non_canonical_author_or_verdict_record(self) -> None:
        # No author is never "nobody to exclude", and a verdict comment whose
        # author cannot be read is never dropped from the judgment.
        merge = ["pr", "merge", "784", "--merge", "--match-head-commit", HEAD]
        allowed = self.run_guard(merge, self.answers(self.approved(), SIGNERS), REPO,
                                 SHIPYARD_SIGNERS_FROM_BASE="1")
        self.assertEqual(allowed.returncode, 0, "control: " + allowed.stderr)
        for login in ("", " ", "some one", None, 5):
            answers = self.answers(self.approved(), SIGNERS)
            next(answer["json"] for needle, answer in answers
                 if needle == "/pulls/")["user"]["login"] = login
            guard = self.run_guard(merge, answers, REPO, SHIPYARD_SIGNERS_FROM_BASE="1")
            self.assertNotEqual(guard.returncode, 0, f"author {login!r}: {guard.stderr}")
        for login in ("", " ", "some one", None):
            approve = self.approved()
            approve[0]["user"] = dict(approve[0]["user"], login=login)
            guard = self.run_guard(merge, self.answers(approve, SIGNERS), REPO,
                                   SHIPYARD_SIGNERS_FROM_BASE="1")
            self.assertNotEqual(guard.returncode, 0, f"verdict login {login!r}: {guard.stderr}")
            self.assertIn("unreadable", guard.stderr, login)

    def test_an_edit_history_answer_must_be_well_formed(self) -> None:
        from unittest import mock
        guard = arm.guard
        never = {"data": {"node": {"lastEditedAt": None}}}
        with mock.patch.object(guard, "graphql", return_value=never):
            self.assertIsNone(guard.comment_last_edited("IC_1"), "control")
        for answer in (dict(never, errors=[]), dict(never, errors={}), dict(never, errors=""),
                       dict(never, errors=0), {"data": ["x"]}, {"data": "x"}, {"data": None},
                       {"data": {"node": "x"}}, {"data": {"node": {}}},
                       {"data": {"node": {"lastEditedAt": 5}}}, [], None):
            with mock.patch.object(guard, "graphql", return_value=answer), \
                    self.assertRaises(guard.GuardError, msg=answer):
                guard.comment_last_edited("IC_1")

    def retargeted(self, base_config: str) -> list[tuple[str, dict[str, Any]]]:
        answers = self.answers([], SIGNERS)
        pull = next(answer["json"] for needle, answer in answers if needle == "/pulls/")
        pull["base"]["ref"] = "b0"
        return [("config.toml?ref=b0", {"text": base_config}),
                ("config.toml?ref=main", {"text": SIGNERS}), *answers]

    def test_policy_comes_from_the_default_branch_and_another_base_is_refused(self) -> None:
        # The N4 attack: branch b0 turns review off; the pull request into b0
        # carries no approval at all.
        result = self.post(self.retargeted(OPT_OUT))
        posted = self.posted()
        self.assertEqual(posted["state"], "failure", result.stdout + result.stderr)
        self.assertIn("not the default branch main", posted["description"])
        self.assertNotIn("ref=b0", self.calls())

    def test_the_host_guard_reads_policy_from_the_default_branch(self) -> None:
        guard = self.run_guard(["pr", "merge", "784", "--merge", "--match-head-commit", HEAD],
                               self.retargeted(OPT_OUT), REPO, SHIPYARD_SIGNERS_FROM_BASE="1")
        self.assertNotEqual(guard.returncode, 0, guard.stderr)
        self.assertNotIn("does not require a review", guard.stderr)
        self.assertNotIn("ref=b0", self.calls())

    def test_the_host_guard_refuses_a_head_its_hold_record_holds(self) -> None:
        # The HOLD comment is gone (a pull request's token deleted it); the
        # hold hook's record on this host still names the head.
        merge = ["pr", "merge", "784", "--merge", "--match-head-commit", HEAD]
        allowed = self.run_guard(merge, self.answers(self.approved(), SIGNERS), REPO,
                                 SHIPYARD_SIGNERS_FROM_BASE="1")
        self.assertEqual(allowed.returncode, 0, "control: " + allowed.stderr)
        record = self.guards / "holds.jsonl"
        record.write_text(json.dumps({"repo": "danielraffel/shipyard", "pr": 784,
                                      "hold_head": arm.HOLD_784, "action": "none",
                                      "at": "2026-11-24T00:00:00Z"}) + "\n"
                          , encoding="utf-8")
        other = self.run_guard(merge, self.answers(self.approved(), SIGNERS), REPO,
                               SHIPYARD_SIGNERS_FROM_BASE="1")
        self.assertEqual(other.returncode, 0, "a HOLD of another head: " + other.stderr)
        with record.open("a", encoding="utf-8") as handle:
            handle.write(json.dumps({"repo": REPO, "pr": 784, "hold_head": HEAD,
                                     "at": "2026-11-24T01:00:00Z"}) + "\n")
        held = self.run_guard(merge, self.answers(self.approved(), SIGNERS), REPO,
                              SHIPYARD_SIGNERS_FROM_BASE="1")
        self.assertNotEqual(held.returncode, 0, held.stderr)
        self.assertIn("hold record", held.stderr)

    def test_a_malformed_hold_record_refuses(self) -> None:
        merge = ["pr", "merge", "784", "--merge", "--match-head-commit", HEAD]
        record = self.guards / "holds.jsonl"
        row = {"repo": REPO, "pr": 9, "hold_head": HEAD, "at": "2026-11-24T01:00:00Z"}
        # Control: a well-formed row of another pull request is no record.
        record.write_text(json.dumps(row) + "\n", encoding="utf-8")
        control = self.run_guard(merge, self.answers(self.approved(), SIGNERS), REPO,
                                 SHIPYARD_SIGNERS_FROM_BASE="1")
        self.assertEqual(control.returncode, 0, "control: " + control.stderr)
        # A row missing, or mistyping, any field the match reads could be the
        # HOLD of this head, so it refuses rather than being skipped.
        held = dict(row, pr=784)
        shapes = [{k: v for k, v in held.items() if k != key}
                  for key in ("repo", "pr", "hold_head", "at")]
        shapes += [dict(held, repo=None), dict(held, repo=7), dict(held, repo=""),
                   dict(held, pr="784"), dict(held, pr=784.0), dict(held, pr=True),
                   dict(held, pr=None), dict(held, hold_head=None), dict(held, hold_head=""),
                   dict(held, hold_head=["x"]), dict(held, at=None), dict(held, at=5),
                   dict(held, at="")]
        for bad in ("not json\n", "[1, 2]\n", "\"text\"\n",
                    *(json.dumps(shape) + "\n" for shape in shapes)):
            record.write_text(json.dumps(row) + "\n" + bad, encoding="utf-8")
            guard = self.run_guard(merge, self.answers(self.approved(), SIGNERS), REPO,
                                   SHIPYARD_SIGNERS_FROM_BASE="1")
            self.assertNotEqual(guard.returncode, 0, bad + guard.stderr)
            self.assertIn("hold record", guard.stderr)

    def test_the_host_guard_refuses_a_pull_request_into_another_base(self) -> None:
        merge = ["pr", "merge", "784", "--merge", "--match-head-commit", HEAD]
        answers = self.answers(self.approved(), SIGNERS)
        pull = next(answer["json"] for needle, answer in answers if needle == "/pulls/")
        pull["base"]["ref"] = "b0"
        guard = self.run_guard(merge, answers, REPO, SHIPYARD_SIGNERS_FROM_BASE="1")
        self.assertNotEqual(guard.returncode, 0, guard.stderr)
        self.assertIn("not the default branch main", guard.stderr)
        self.assertNotIn("ref=b0", self.calls())

    def test_the_host_guard_refuses_another_base_even_when_review_is_off(self) -> None:
        # The default branch's policy turns review off; that opt-out still
        # never lands a pull request into another base.
        merge = ["pr", "merge", "784", "--merge", "--match-head-commit", HEAD]

        def into(base: str) -> list[tuple[str, dict[str, Any]]]:
            answers = self.answers([], OPT_OUT)
            pull = next(answer["json"] for needle, answer in answers if needle == "/pulls/")
            pull["base"]["ref"] = base
            return answers

        allowed = self.run_guard(merge, into("main"), REPO, SHIPYARD_SIGNERS_FROM_BASE="1")
        self.assertEqual(allowed.returncode, 0, "control: " + allowed.stderr)
        refused = self.run_guard(merge, into("b0"), REPO, SHIPYARD_SIGNERS_FROM_BASE="1")
        self.assertNotEqual(refused.returncode, 0, refused.stderr)
        self.assertIn("not the default branch main", refused.stderr)
        self.assertNotIn("does not require a review", refused.stderr)

    def test_an_unreadable_hold_record_refuses(self) -> None:
        (self.guards / "holds.jsonl").mkdir()
        guard = self.run_guard(["pr", "merge", "784", "--merge", "--match-head-commit", HEAD],
                               self.answers(self.approved(), SIGNERS), REPO,
                               SHIPYARD_SIGNERS_FROM_BASE="1")
        self.assertNotEqual(guard.returncode, 0, guard.stderr)
        self.assertIn("hold record", guard.stderr)

    def test_an_api_comment_with_no_node_id_never_approves(self) -> None:
        trail = [self.comment(SIGNED_APPROVE.format(head=HEAD), "2026-10-12T15:00:00Z")]
        trail[0].pop("node_id")
        result = self.post(self.answers(trail, SIGNERS))
        self.assertEqual(self.posted()["state"], "failure", result.stdout + result.stderr)
        self.assertIn("node id", result.stdout + result.stderr)

    def app_gh(self, fake: pathlib.Path) -> pathlib.Path:
        """``gh`` that refuses the App token and passes anything else to ``fake``."""
        wrapper = self.root / "gh-app"
        wrapper.write_text(
            "#!/bin/sh\n"
            'if [ "$GH_TOKEN" = broken-app-token ]; then echo "HTTP 401 Bad credentials" >&2; '
            "exit 1; fi\n"
            # An App post answers with the App that posted it.
            'case "$GH_TOKEN" in good-app-token) bot="fleet-verdict[bot]";; '
            'other-app-token) bot="someone-else[bot]";; *) bot="";; esac\n'
            'if [ -n "$bot" ]; then ' f'{fake} "$@" >/dev/null || exit 1; '
            'printf \'{"state":"posted","creator":{"login":"%s"}}\\n\' "$bot"; exit 0; fi\n'
            'case "$*" in *statuses/*) [ -n "$FAIL_ACTIONS_WRITE" ] && '
            '{ echo "HTTP 500" >&2; exit 1; };; esac\n'
            f'exec {fake} "$@"\n', encoding="utf-8")
        wrapper.chmod(0o755)
        return wrapper

    def test_the_app_leg_fails_open(self) -> None:
        # The App leg on, with no App named on the base: refused, nothing posted.
        unnamed = self.post(self.answers(self.approved(), SIGNERS),
                            event_name="pull_request_target",
                            event={"pull_request": {"number": 784}},
                            REVIEW_VERDICT_APP_ID="123", REVIEW_VERDICT_APP_TOKEN="good-app-token")
        self.assertEqual(unnamed.returncode, 1, unnamed.stdout + unnamed.stderr)
        self.assertIn("names no verdict App", unnamed.stderr)
        self.assertEqual(self.statuses(), [])
        answers = self.answers(self.approved(), APP_SIGNERS)
        baseline = self.post(answers, event_name="pull_request_target",
                             event={"pull_request": {"number": 784}})
        self.assertEqual(baseline.returncode, 0, baseline.stderr)
        # A token that could not be minted: logged, Actions post unchanged.
        empty = self.post(answers, event_name="pull_request_target",
                          event={"pull_request": {"number": 784}},
                          REVIEW_VERDICT_APP_ID="123", REVIEW_VERDICT_APP_TOKEN="")
        self.assertEqual(empty.returncode, 0, empty.stderr)
        self.assertIn("::warning title=review-verdict App leg::", empty.stdout)
        self.assertEqual(len(self.statuses()), 1)
        # A refused App post: logged without the token, Actions post unchanged.
        self.install(answers)
        broken = self.post(answers, event_name="pull_request_target",
                           event={"pull_request": {"number": 784}},
                           GHAPP_REAL_GH=str(self.app_gh(self.root / "gh")),
                           REVIEW_VERDICT_APP_ID="123", REVIEW_VERDICT_APP_TOKEN="broken-app-token")
        self.assertEqual(broken.returncode, 0, broken.stderr)
        self.assertIn("the App post failed", broken.stdout)
        self.assertNotIn("broken-app-token", broken.stdout + broken.stderr)
        self.assertEqual(len(self.statuses()), 1)
        # A refusal the App cannot post fails the job after a retry, so the
        # App's last `success` is never left standing on a refused head.
        held = self.answers([], APP_SIGNERS)
        self.install(held)
        refused = self.post(held, event=plain_comment_event(),
                            GHAPP_REAL_GH=str(self.app_gh(self.root / "gh")),
                            REVIEW_VERDICT_APP_ID="123",
                            REVIEW_VERDICT_APP_TOKEN="broken-app-token")
        self.assertEqual(refused.returncode, 1, refused.stdout + refused.stderr)
        self.assertEqual(refused.stdout.count("the App post failed"), 2, "one retry")
        self.assertIn("::error title=review-verdict App leg::", refused.stdout)
        self.assertEqual(len(self.statuses()), 1, "the Actions post still happens")
        # A working App token posts the same status twice.
        self.install(answers)
        good = self.post(answers, event_name="pull_request_target",
                         event={"pull_request": {"number": 784}},
                         GHAPP_REAL_GH=str(self.app_gh(self.root / "gh")),
                         REVIEW_VERDICT_APP_ID="123", REVIEW_VERDICT_APP_TOKEN="good-app-token")
        self.assertEqual(good.returncode, 0, good.stderr)
        self.assertEqual(len(self.statuses()), 2)
        self.assertIn("posted the same status as the verdict App", good.stdout)
        # 2271-r1-f2: a valid token of another App posts, but as an App the
        # history reader ignores: never counted, so a refusal fails the job,
        # and an Actions write that also fails leaves it failed, not passed.
        for actions_write_fails in (False, True):
            self.install(held)
            other = self.post(held, event=plain_comment_event(),
                              GHAPP_REAL_GH=str(self.app_gh(self.root / "gh")),
                              REVIEW_VERDICT_APP_ID="123", REVIEW_VERDICT_APP_TOKEN="other-app-token",
                              FAIL_ACTIONS_WRITE="1" if actions_write_fails else "")
            with self.subTest(actions_write_fails=actions_write_fails):
                self.assertNotEqual(other.returncode, 0, other.stdout + other.stderr)
                self.assertEqual(other.stdout.count("not counted as posted"), 2, other.stdout)
                self.assertNotIn("posted the same status as the verdict App", other.stdout)


class CarryFromAHeldHead(unittest.TestCase):
    """The delta review's D1: APPROVE(H), HOLD(H), the HOLD deleted, the base
    merged in (H2). The approval of H carries to H2; a held head's approval
    never carries."""

    H = "a" * 40
    H2 = "b" * 40

    def setUp(self) -> None:
        import importlib.util
        spec = importlib.util.spec_from_file_location("review_verdict_status", STATUS)
        assert spec is not None and spec.loader is not None
        self.status = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.status)
        self.guard = self.status.load_guard()

    def poster_state(self, held: dict[str, str]) -> str:
        from unittest import mock
        posted: list[list[str]] = []

        def real_gh(arguments: list[str]) -> Any:
            if arguments[-1] == f"repos/{REPO}/pulls/7":
                return {"state": "open", "head": {"sha": self.H2}, "user": {"login": "author"},
                        "base": {"ref": "main", "repo": {"default_branch": "main"}}}
            if "/statuses/" in " ".join(arguments):
                posted.append(arguments)
                return {}
            raise AssertionError(arguments)

        self.guard.run_real_gh = real_gh
        carried = self.status.Decision(True, "PR #7: carried", None, (), self.H)
        with mock.patch.object(self.status, "load_guard", return_value=self.guard), \
                mock.patch.object(self.status, "open_pulls_on", return_value=[7]), \
                mock.patch.object(self.status, "decide", return_value=carried), \
                mock.patch.object(self.status, "refresh_head_check"), \
                mock.patch.object(self.status, "verdict_app_bot", return_value=None), \
                mock.patch.object(self.status, "held_in_history",
                                  side_effect=lambda guard, repo, head, *_: held.get(head)):
            self.status.run("pull_request_target", {"pull_request": {"number": 7}}, REPO, None)
        state = next(a for a in posted[-1] if a.startswith("state="))
        return state.split("=", 1)[1]

    def test_the_poster_refuses_a_carry_from_a_held_head(self) -> None:
        self.assertEqual(self.poster_state({}), "success", "control: nothing held")
        self.assertEqual(self.poster_state({self.H: "a HOLD naming head aaaa"}), "failure")

    def guard_gate(self, holds: dict[str, str | None]) -> tuple[bool, str]:
        import os
        from unittest import mock
        pull = {"base": {"ref": "main", "repo": {"default_branch": "main"}},
                "head": {"sha": self.H2, "ref": "feature/x"}, "user": {"login": "author"}}
        target = {"repo": REPO, "pr": 7, "head": self.H2, "bound_head": self.H2}
        guard = self.guard
        with tempfile.TemporaryDirectory() as guards, \
                mock.patch.dict(os.environ, {"SHIPYARD_GHAPP_GUARDS_DIR": guards}), \
                mock.patch.object(guard, "host_review_default", return_value=True), \
                mock.patch.object(guard, "run_real_gh", return_value=pull), \
                mock.patch.object(guard, "base_config_text", return_value=SIGNERS), \
                mock.patch.object(guard, "_rest_pages", return_value=[]), \
                mock.patch.object(guard, "review_verdict", return_value=(False, "no verdict")), \
                mock.patch.object(guard, "approved_earlier_head", return_value=self.H), \
                mock.patch.object(guard, "carry_limits", return_value=None), \
                mock.patch.object(guard, "merge_only_carry", return_value=None), \
                mock.patch.object(guard, "self_approval", return_value=None), \
                mock.patch.object(guard, "same_session_note", return_value=None), \
                mock.patch.object(guard, "deciding_approval", return_value={}), \
                mock.patch.object(guard, "recorded_hold",
                                  side_effect=lambda repo, number, head: holds.get(head)):
            allowed, message, _ = guard.review_gate(target, REPO, dry_run=True)
        return allowed, message

    def test_the_guard_refuses_a_carry_from_a_held_head(self) -> None:
        allowed, message = self.guard_gate({})
        self.assertTrue(allowed, "control: " + message)
        allowed, message = self.guard_gate({self.H: "2026-11-24T01:00:00Z"})
        self.assertFalse(allowed, message)
        self.assertIn("never carries", message)


class HoldRecordsStayBound(unittest.TestCase):
    """Every HOLD record is bound to the head it names: a live HOLD on the
    head is its durable marker whatever else refuses it, and another queue
    member's records never become this head's."""

    H, M, SOURCE, QUEUE = HEAD, "9" * 40, "8" * 40, "c" * 40

    def setUp(self) -> None:
        CarryFromAHeldHead.setUp(self)  # type: ignore[arg-type]

    def posted(self, targets: list[tuple[int, str]], decisions: dict[int, Any],
               held: dict[str, str], event_name: str = "pull_request_target",
               number: int = 784) -> tuple[list[str], dict[str, str]]:
        from unittest import mock
        posted: list[list[str]] = []
        pull = {"state": "open", "head": {"sha": self.H}, "user": {"login": "author"},
                "base": {"ref": "main", "repo": {"default_branch": "main"}}}

        def real_gh(arguments: list[str]) -> Any:
            if "/statuses/" in " ".join(arguments):
                posted.append(arguments)
                return {}
            return pull

        self.guard.run_real_gh = real_gh
        event = ({"merge_group": {"head_sha": self.QUEUE}} if event_name == "merge_group"
                 else {"pull_request": {"number": number}})
        with mock.patch.object(self.status, "load_guard", return_value=self.guard), \
                mock.patch.object(self.status, "event_target", return_value=(number, None)), \
                mock.patch.object(self.status, "review_targets", return_value=(targets, number)), \
                mock.patch.object(self.status, "decide",
                                  side_effect=lambda g, r, n, h: decisions[n]), \
                mock.patch.object(self.status, "refresh_head_check"), \
                mock.patch.object(self.status, "verdict_app_bot", return_value=None), \
                mock.patch.object(self.status, "held_in_history",
                                  side_effect=lambda guard, repo, head, *_: held.get(head)):
            self.status.run(event_name, event, REPO, None)
        return [a for call in posted for a in call if a.startswith("description=")], held

    def hold(self, head: str) -> Any:
        return self.status.Decision(
            False, f"PR #1: a HOLD naming head {head[:12]} makes it un-approvable (x)", None, ())

    def test_a_live_hold_outranks_another_pull_requests_refusal(self) -> None:
        # 2271-r1-f3: #785 shares the head with a live HOLD; #784 (the event's
        # pull request) is refused for its base. The posted description must
        # be the HOLD marker, so the history keeps it after the comment goes.
        wrong_base = self.status.Decision(False, "PR #784: targets release, not main",
                                          "wrong_base", ())
        described, _ = self.posted([(784, self.H), (785, self.H)],
                                   {784: wrong_base, 785: self.hold(self.H)}, {})
        self.assertEqual(len(described), 1)
        self.assertTrue(described[0].startswith(f"description=a HOLD naming head {self.H[:12]}"),
                        described)

    def test_a_queue_members_history_never_replaces_the_heads_live_hold(self) -> None:
        # 2271-r1-f3: #10 ahead in the group has a HOLD in its history; #784's
        # own live HOLD must still be what is posted on #784's head.
        described, _ = self.posted([(10, self.M), (784, self.H)],
                                   {10: self.hold(self.M), 784: self.hold(self.H)},
                                   {self.M: f"a HOLD naming head {self.M[:12]}"}, "merge_group")
        self.assertEqual(len(described), 1)
        self.assertTrue(described[0].startswith(f"description=a HOLD naming head {self.H[:12]}"),
                        described)

    def test_a_members_carry_source_hold_stays_with_the_group(self) -> None:
        # 2271-r2-f1: #10's approval is carried from a held head. The group
        # fails, but nothing is written to #784's head, which outlives it.
        carried = self.status.Decision(True, "PR #10: carried", None, (), self.SOURCE)
        approved = self.status.Decision(True, "PR #784: approved", None, ())
        described, _ = self.posted([(10, self.M), (784, self.H)], {10: carried, 784: approved},
                                   {self.SOURCE: f"a HOLD naming head {self.SOURCE[:12]}"},
                                   "merge_group")
        self.assertEqual(described, [], "no status on the head for another member's carry")
        described, _ = self.posted([(10, self.M), (784, self.H)], {10: carried, 784: approved},
                                   {}, "merge_group")
        self.assertEqual(described, [], "control: an unheld group posts nothing on the head")
        # Its own carry source still holds this head, and is written to it.
        mine = self.status.Decision(True, "PR #784: carried", None, (), self.SOURCE)
        described, _ = self.posted([(10, self.M), (784, self.H)], {10: approved, 784: mine},
                                   {self.SOURCE: f"a HOLD naming head {self.SOURCE[:12]}"},
                                   "merge_group")
        self.assertTrue(described and described[0].startswith(
            f"description=a HOLD naming head {self.H[:12]}'s approval is carried"), described)

    def test_a_malformed_repository_identity_is_refused_not_foreign(self) -> None:
        # 2271-r2-f1: a payload whose repository cannot be read may be the
        # only record of a deleted HOLD.
        for name in ("octo/", "/handbook", "octo/handbook/extra", " octo/handbook",
                     "octo handbook/x", "octo/hand book"):
            payload = {"repository": {"full_name": name}, "action": "deleted"}
            with self.subTest(name=name), self.assertRaises(self.guard.GuardError):
                self.status.removed_holds(self.guard, REPO, self.H, payload)
        self.assertEqual(self.status.removed_holds(
            self.guard, REPO, self.H, {"repository": {"full_name": "other/repo"}}), [])


class RollupMemberEdit(unittest.TestCase):
    """A rollup member's approval meets the same GraphQL edit rule."""

    def test_an_edited_member_approval_does_not_count(self) -> None:
        from unittest import mock
        guard = arm.guard

        def review(deciding: dict[str, Any], edited: str | None) -> str | None:
            with mock.patch.object(guard, "run_real_gh", return_value={"user": {"login": "a"}}), \
                    mock.patch.object(guard, "_rest_pages", return_value=[]), \
                    mock.patch.object(guard, "review_verdict", return_value=(True, "ok")), \
                    mock.patch.object(guard, "self_approval", return_value=None), \
                    mock.patch.object(guard, "deciding_approval", return_value=deciding), \
                    mock.patch.object(guard, "comment_last_edited", return_value=edited):
                return guard.member_review(REPO, 7, HEAD, {}, False)

        api = {"verdict_comment_id": 1, "verdict_node_id": "IC_1", "verdict_from_api": True}
        self.assertIsNone(review(api, None), "control: never edited")
        self.assertIn("was edited", review(api, "2026-11-24T01:00:00Z") or "")
        with self.assertRaises(guard.GuardError):
            review(dict(api, verdict_node_id=None), None)


class MalformedPayloadTable(unittest.TestCase):
    """Every payload shape the status and the guard judge by, fed a table of
    malformed variants of every field they read: each must refuse (raise),
    never skip the row or read it as something else."""

    @classmethod
    def setUpClass(cls) -> None:
        import importlib.util
        spec = importlib.util.spec_from_file_location("review_verdict_status_table", STATUS)
        assert spec is not None and spec.loader is not None
        cls.status = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.status)

    @staticmethod
    def variants(kind: str, good: Any) -> list[Any]:
        """The malformed values of one field of ``kind``, ``good`` its valid value."""
        common = [MISSING, None, [good], {}]
        if kind == "login":
            return [*BAD_LOGINS, MISSING]
        if kind == "sha":
            return [*BAD_SHAS, MISSING]
        if kind == "number":
            return [*BAD_NUMBERS, MISSING]
        if kind == "enum":
            return [*common, "", " ", f" {good}", f"{good} ", good.swapcase(), "unknown", 5]
        if kind == "text":
            return [*common, "", " ", f" {good}", f"{good} ", "x" * 300, 5, True]
        if kind == "str":
            return [*common, 5, True]
        raise AssertionError(kind)

    @staticmethod
    def with_field(record: Any, path: tuple[Any, ...], value: Any) -> Any:
        record = copy.deepcopy(record)
        target = record
        for key in path[:-1]:
            target = target[key]
        if value is MISSING:
            target.pop(path[-1], None)
        else:
            target[path[-1]] = value
        return record

    def assert_table(self, reader: Any, good: Any,
                     fields: list[tuple[tuple[Any, ...], str]], errors: Any) -> None:
        reader(copy.deepcopy(good))  # control: the canonical shape reads
        for path, kind in fields:
            here: Any = good
            for key in path:
                here = here[key]
            for value in self.variants(kind, here):
                with self.subTest(path=path, value=value), self.assertRaises(errors):
                    reader(self.with_field(good, path, value))

    def fake_guard(self, answer: Any) -> Any:
        from types import SimpleNamespace

        class GuardError(Exception):
            pass

        def run_real_gh(arguments: list[str]) -> Any:
            return copy.deepcopy(answer)

        return SimpleNamespace(GuardError=GuardError, run_real_gh=run_real_gh,
                               run_real_gh_text=lambda arguments: "")

    def test_the_issue_comment_payload(self) -> None:
        good = {"action": "deleted", "issue": {"number": 784, "pull_request": {"url": "x"}},
                "comment": {"id": 9, "body": "b", "author_association": "OWNER",
                            "user": {"login": "shipyard-local[bot]", "type": "Bot"}}}
        self.assert_table(self.status.comment_event, good, [
            (("issue", "number"), "number"), (("action",), "enum"),
            (("comment", "body"), "str"), (("comment", "user", "login"), "login"),
            (("comment", "user", "type"), "enum"),
            (("comment", "author_association"), "enum")], ValueError)
        edited = dict(good, action="edited", changes={"body": {"from": "a"}})
        self.assert_table(self.status.comment_event, edited,
                          [(("changes", "body", "from"), "str")], ValueError)

    def test_the_event_targets(self) -> None:
        self.assert_table(lambda event: self.status.event_target("pull_request_target", event),
                          {"pull_request": {"number": 784}},
                          [(("pull_request", "number"), "number")], ValueError)
        parent = "d" * 40
        good = {"merge_group": {"head_ref": f"refs/heads/gh-readonly-queue/main/pr-784-{parent}",
                                "base_ref": "refs/heads/main", "base_sha": parent}}
        self.assert_table(lambda event: self.status.event_target("merge_group", event),
                          good, [(("merge_group", "head_ref"), "text")], ValueError)
        for ref in ("refs/heads/main", f"refs/heads/gh-readonly-queue/main/pr-0-{parent}",
                    f"refs/heads/gh-readonly-queue/main/pr-784-{parent[:6]}",
                    f"gh-readonly-queue/main/pr-784-{parent[:6]}",
                    f"refs/heads/gh-readonly-queue/main/pr-784-{parent.upper()}"):
            with self.subTest(ref=ref), self.assertRaises(ValueError):
                self.status.event_target("merge_group", {"merge_group": {
                    "head_ref": ref, "base_ref": "refs/heads/main", "base_sha": parent}})
        # The branch form (no refs/heads/) and an abbreviated parent, with a
        # base_ref in either form, name the same queued pull request; the head
        # is the queue entry's, so none is returned.
        for ref, base in ((f"gh-readonly-queue/main/pr-784-{parent[:7]}", "main"),
                          (f"gh-readonly-queue/main/pr-784-{parent[:7]}", "refs/heads/main"),
                          (f"refs/heads/gh-readonly-queue/main/pr-784-{parent[:12]}", "main"),
                          (f"gh-readonly-queue/feature/x/pr-784-{parent}", "feature/x")):
            with self.subTest(ref=ref, base=base):
                self.assertEqual(self.status.event_target("merge_group", {"merge_group": {
                    "head_ref": ref, "base_ref": base, "base_sha": parent}}), (784, None))
        for change in ({"base_ref": "refs/heads/main",
                        "head_ref": f"gh-readonly-queue/release/pr-784-{parent}"},
                       {"base_sha": "e" * 40}, {"base_sha": None}):
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.status.event_target("merge_group", {"merge_group": {**good["merge_group"],
                                                                         **change}})
        # A base_sha that is not a full lowercase commit sha binds nothing, even
        # when it starts with the ref's parent: the prefix test alone would let
        # a malformed parent through to the queue read.
        short = f"refs/heads/gh-readonly-queue/main/pr-784-{parent[:7]}"
        for base_sha in (parent[:7], parent + "0", parent.upper(), parent[:39] + "g",
                         parent + "\n", 0):
            with self.subTest(base_sha=base_sha), self.assertRaisesRegex(ValueError, "base_sha"):
                self.status.event_target("merge_group", {"merge_group": {
                    "head_ref": short, "base_ref": "refs/heads/main", "base_sha": base_sha}})
        for name in ("workflow_run", "check_run"):
            self.assert_table(lambda event, name=name: self.status.event_target(name, event),
                              {name: {"pull_requests": [{"number": 784}], "head_sha": HEAD}},
                              [((name, "head_sha"), "sha"),
                               ((name, "pull_requests", 0, "number"), "number")], ValueError)

    def queue_guard(self, nodes: Any) -> Any:
        class Guard:
            class GuardError(Exception):
                pass
            def __init__(self) -> None:
                self.calls = 0
            def run_real_gh(self, _arguments: list[str]) -> Any:
                self.calls += 1
                answer = nodes[min(self.calls, len(nodes)) - 1]
                if answer == "ERROR":
                    raise self.GuardError("cannot read live PR state: HTTP 502")
                return {"data": {"repository": {"mergeQueue": {"entries": {"nodes": answer}}}}}
        return Guard()

    @staticmethod
    def queue_node(position: int, number: int, head: str, commit: str) -> dict[str, Any]:
        return {"position": position, "headCommit": {"oid": commit},
                "pullRequest": {"number": number, "headRefOid": head}}

    def test_a_merge_group_judges_every_pull_request_up_to_its_entry(self) -> None:
        status = self.status
        group = [self.queue_node(2, 11, "b" * 40, "2" * 40),
                 self.queue_node(1, 10, "a" * 40, "1" * 40),
                 self.queue_node(3, 12, "e" * 40, "3" * 40)]
        guard = self.queue_guard([group])
        self.assertEqual(status.queue_batch(guard, REPO, "main", "2" * 40, 11),
                         [(10, "a" * 40), (11, "b" * 40)])

    def test_a_merge_group_with_no_matching_or_mismatched_entry_fails_closed(self) -> None:
        status = self.status
        group = [self.queue_node(1, 10, "a" * 40, "1" * 40)]
        for commit, number in (("9" * 40, 10), ("1" * 40, 99)):
            guard = self.queue_guard([group])
            with self.subTest(commit=commit), mock.patch.object(status.time, "sleep") as sleep, \
                    self.assertRaises(guard.GuardError):
                status.queue_batch(guard, REPO, "main", commit, number)
            self.assertEqual(guard.calls, 3)
            self.assertEqual(sleep.call_count, 2)

    def test_a_merge_group_entry_that_appears_late_is_found_and_read_errors_never_pass(self) -> None:
        status = self.status
        group = [self.queue_node(1, 10, "a" * 40, "1" * 40)]
        guard = self.queue_guard([[], "ERROR", group])
        with mock.patch.object(status.time, "sleep"):
            self.assertEqual(status.queue_batch(guard, REPO, "main", "1" * 40, 10),
                             [(10, "a" * 40)])
        self.assertEqual(guard.calls, 3)
        always_down = self.queue_guard(["ERROR"])
        with mock.patch.object(status.time, "sleep"), \
                self.assertRaises(always_down.GuardError):
            status.queue_batch(always_down, REPO, "main", "1" * 40, 10)
        self.assertEqual(always_down.calls, 3)

    def test_a_merge_group_payload_has_no_pull_request_list(self) -> None:
        event = {"merge_group": {
            "head_ref": f"refs/heads/gh-readonly-queue/main/pr-10-{'a' * 40}",
            "head_sha": "c" * 40, "base_ref": "refs/heads/main", "base_sha": "a" * 40}}
        self.assertNotIn("pull_requests", event["merge_group"])
        self.assertEqual(self.status.event_target("merge_group", event), (10, None))

    def test_a_hold_deleted_from_an_earlier_group_member_still_holds_the_group(self) -> None:
        # A queue commit carries every member ahead of the matched one, so the
        # sticky-HOLD history is read for each of their heads, not only the
        # matched pull request's.
        asked: list[str] = []

        def history(_guard: Any, _repo: str, head: str, *_: Any) -> str | None:
            asked.append(head)
            return "a HOLD naming head" if head == "a" * 40 else None

        targets = [(10, "a" * 40), (11, "b" * 40), (12, HEAD)]
        with mock.patch.object(self.status, "held_in_history", history):
            held = self.status.held_member(object(), REPO, targets, HEAD)
            self.assertEqual(held, "queued PR #10 stays held: a HOLD naming head")
            asked.clear()
            self.assertIsNone(self.status.held_member(object(), REPO, targets[1:], HEAD))
            self.assertEqual(asked, ["b" * 40], "the matched head is read by its own path")

    def test_transient_queue_reads_retry_three_times(self) -> None:
        status = self.status
        class Guard:
            class GuardError(Exception):
                pass
            def __init__(self) -> None:
                self.calls = 0
            def run_real_gh(self, _arguments: list[str]) -> Any:
                self.calls += 1
                if self.calls < 3:
                    raise self.GuardError("gh: HTTP 502 Bad Gateway")
                return {"ok": True}
        guard = Guard()
        with mock.patch.object(status.time, "sleep") as sleep:
            status.install_read_retries(guard)
            self.assertEqual(guard.run_real_gh(["api", "repos/x"]), {"ok": True})
        self.assertEqual(guard.calls, 3)
        self.assertEqual(sleep.call_count, 2)

    def test_the_pull_request_record(self) -> None:
        good = {"state": "open", "head": {"sha": HEAD}, "user": {"login": "someone"},
                "base": {"ref": "main", "repo": {"default_branch": "main"}}}

        def read(pull: Any) -> Any:
            guard = self.fake_guard(pull)
            try:
                return self.status.read_pull(guard, REPO, 784)
            except guard.GuardError as error:
                raise LookupError(str(error)) from error

        self.assert_table(read, good, [
            (("state",), "enum"), (("head", "sha"), "sha"), (("base", "ref"), "text"),
            (("base", "repo", "default_branch"), "text"), (("user", "login"), "login")],
            LookupError)

    def test_the_pull_requests_on_a_head(self) -> None:
        def read(row: Any) -> Any:
            guard = self.fake_guard([[{"number": 1, "state": "open", "head": {"sha": HEAD}}, row]])
            try:
                return self.status.open_pulls_on(guard, REPO, HEAD)
            except guard.GuardError as error:
                raise LookupError(str(error)) from error

        self.assert_table(read, {"number": 784, "state": "open", "head": {"sha": HEAD}}, [
            (("number",), "number"), (("state",), "enum"), (("head", "sha"), "sha")],
            LookupError)

    def test_the_status_history(self) -> None:
        def read(row: Any) -> Any:
            guard = self.fake_guard([[row]])
            try:
                return self.status.held_in_history(guard, REPO, HEAD)
            except guard.GuardError as error:
                raise LookupError(str(error)) from error

        good = {"context": "ci", "state": "failure", "description": "x",
                "creator": {"login": "github-actions[bot]"}}
        self.assert_table(read, good, [
            (("context",), "text"), (("state",), "enum"), (("creator", "login"), "login")],
            LookupError)
        for value in (5, True, ["x"], {}):
            with self.subTest(description=value), self.assertRaises(LookupError):
                read(dict(good, description=value))

    def test_the_workflow_runs(self) -> None:
        def read(page: Any) -> Any:
            guard = self.fake_guard([page])
            try:
                return self.status.refresh_head_check(guard, REPO, HEAD)
            except guard.GuardError as error:
                raise LookupError(str(error)) from error

        good = {"total_count": 1, "workflow_runs": [
            {"id": 555, "name": "Review verdict", "event": "pull_request_target"}]}
        self.assert_table(read, good, [
            (("workflow_runs", 0, "id"), "number"), (("workflow_runs", 0, "name"), "text"),
            (("workflow_runs", 0, "event"), "enum")], LookupError)
        for count in (-1, True, "1", None, 1.0):
            with self.subTest(total_count=count), self.assertRaises(LookupError):
                read(dict(good, total_count=count))

    def test_the_guards_verdict_records(self) -> None:
        guard = arm.guard
        approve = f"verdict: APPROVE head:{HEAD}"

        def check(records: Any) -> None:
            refusal = guard.verdict_records_refusal(*records)
            if refusal is not None:
                raise LookupError(refusal)

        comment = {"id": 1, "body": approve, "author_association": "OWNER",
                   "user": {"login": "someone", "type": "User"}}
        review = {"id": 2, "state": "CHANGES_REQUESTED", "commit_id": HEAD,
                  "author_association": "MEMBER", "user": {"login": "someone", "type": "User"}}
        self.assert_table(check, [[comment], []], [
            ((0, 0, "user", "login"), "login"), ((0, 0, "user", "type"), "enum"),
            ((0, 0, "author_association"), "enum"), ((0, 0, "body"), "str")], LookupError)
        self.assert_table(check, [[], [review]], [
            ((1, 0, "state"), "enum"), ((1, 0, "commit_id"), "sha"),
            ((1, 0, "user", "login"), "login"), ((1, 0, "user", "type"), "enum"),
            ((1, 0, "author_association"), "enum")], LookupError)
        # Controls: a record with no verdict is never judged, so none of its
        # identity fields is checked.
        check([[{"id": 3, "body": "thanks", "user": None}],
               [{"id": 4, "state": "COMMENTED", "user": None, "commit_id": None}]])
        # A listing row that is not an object refuses rather than being dropped.
        from unittest import mock
        with mock.patch.object(guard, "run_real_gh", return_value=[[comment, "x"]]), \
                self.assertRaises(guard.GuardError):
            guard._rest_pages("repos/x/y/issues/1/comments")

    def test_the_guards_hold_record_rows(self) -> None:
        guard = arm.guard
        from unittest import mock
        root = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, root, True)

        def read(row: Any) -> Any:
            (root / "holds.jsonl").write_text(json.dumps(row) + "\n", encoding="utf-8")
            with mock.patch.object(guard, "_guards_dir", return_value=root):
                try:
                    return guard.recorded_hold(REPO, 784, HEAD)
                except guard.GuardError as error:
                    raise LookupError(str(error)) from error

        good = {"repo": REPO, "pr": 9, "hold_head": HEAD, "at": "2026-11-24T01:00:00Z"}
        self.assert_table(read, good, [
            (("pr",), "number"), (("hold_head",), "sha"), (("at",), "text")], LookupError)
        for repo in ("", " ", f" {REPO}", "nope", "a/b/c", "a b/c", None, 5, MISSING):
            with self.subTest(repo=repo), self.assertRaises(LookupError):
                read(self.with_field(good, ("repo",), repo))

    def test_the_status_and_the_guard_agree_on_logins_and_shas(self) -> None:
        for value in ("someone", "shipyard-local[bot]", "app/shipyard-local", "a", "a" * 39, "A-b-1",
                      *BAD_LOGINS):
            self.assertEqual(self.status.is_login(value), arm.guard.is_login(value), value)
        for value in (HEAD, *BAD_SHAS):
            self.assertEqual(self.status.is_sha40(value), arm.guard.is_api_sha(value), value)


class HostCallerParity(unittest.TestCase):
    """``evaluate`` is the one decision behind the status. A host caller
    drives it with only a ``Request`` (facts, never policy), under host
    settings that would loosen it if any reached the decision, and must get
    what the workflow (``run``) gets on the same answers."""

    install = ReviewVerdictStatus.install
    case = ReviewVerdictStatus.case
    calls = ReviewVerdictStatus.calls
    setUp = ReviewVerdictStatus.setUp
    permissive_guards = ReviewVerdictStatus.permissive_guards
    answers = ReviewVerdictStatus.answers
    comment = ReviewVerdictStatus.comment
    post = ReviewVerdictStatus.post
    posted = ReviewVerdictStatus.posted
    QUEUE_COMMIT = ReviewVerdictStatus.QUEUE_COMMIT
    PARENT = ReviewVerdictStatus.PARENT
    queue_event = ReviewVerdictStatus.queue_event
    comment_event = TamperedVerdicts.comment_event
    DRIVER = (
        "import json, sys\n"
        "sys.path.insert(0, sys.argv[1])\n"
        "import review_verdict_status as s\n"
        "try:\n"
        "    v = s.evaluate(s.Request(**json.loads(sys.argv[2])))\n"
        "    print(json.dumps({'state': v.state, 'text': v.text}))\n"
        "except Exception as e:\n"
        "    if type(e).__name__ not in ('NothingToJudge', 'TargetsUnresolved', 'GuardError'):\n"
        "        raise\n"
        "    print(json.dumps({'state': type(e).__name__, 'text': str(e)}))\n")

    def hostile(self) -> dict[str, str]:
        """Host settings that would each loosen the decision if read."""
        return {"SHIPYARD_REBASE_CARRY": "0", "SHIPYARD_REVIEW_BEFORE_ARM": "0",
                "SHIPYARD_SIGNERS_FROM_BASE": "0",
                "SHIPYARD_GHAPP_GUARDS_DIR": str(self.permissive_guards()),
                "REVIEW_VERDICT_APP_BOT_LOGIN": "someone-else[bot]"}

    def evaluated(self, answers: list[tuple[str, dict[str, Any]]], **request: Any) -> dict[str, str]:
        (self.root / "calls").unlink(missing_ok=True)
        fake = self.install(answers)
        environment = {"PATH": "/usr/bin:/bin", "GHAPP_REAL_GH": str(fake),
                       "HOME": str(self.root), "TMPDIR": str(self.root), **self.hostile()}
        result = subprocess.run(
            [sys.executable, "-c", self.DRIVER, str(self.scripts),
             json.dumps({"repo": REPO, "head": HEAD, **request})],
            env=environment, capture_output=True, text=True, check=False,
            stdin=subprocess.DEVNULL)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout.strip().splitlines()[-1])

    def workflow(self, answers: list[tuple[str, dict[str, Any]]], event_name: str = "issue_comment",
                 event: dict[str, Any] | None = None) -> dict[str, str]:
        (self.root / "calls").unlink(missing_ok=True)
        result = self.post(answers, event_name, event, **self.hostile())
        calls = self.root / "calls"
        posted = calls.exists() and "/statuses/" in calls.read_text()
        return self.posted() if posted else {"stderr": result.stderr}

    def approve(self, signer: str = "pulp-review") -> list[dict[str, Any]]:
        return [self.comment(f"Reviewed.\nreviewer: {signer}\n{STAMP}\nverdict: APPROVE head:{HEAD}",
                             "2026-10-12T15:00:00Z")]

    def held_by(self, creator: str) -> list[dict[str, Any]]:
        return [{"context": "review-verdict", "state": "failure", "creator": {"login": creator},
                 "description": f"a HOLD naming head {HEAD[:12]} makes it un-approvable"}]

    def test_unbound_review_targets(self) -> None:
        # The host gives no pull request: evaluate finds #784 on the head
        # itself and judges it exactly as the workflow does.
        for trail, state in ((self.approve(), "success"), ([], "pending")):
            answers = self.answers(trail, SIGNERS)
            self.assertEqual(self.workflow(answers)["state"], state)
            self.assertEqual(self.evaluated(answers)["state"], state)
        # A merge group whose ref does not bind its pull request is refused
        # by both, before any queue read.
        event = self.queue_event()
        event["merge_group"]["head_ref"] = "refs/heads/not-a-queue-ref"
        answers = self.answers(self.approve(), SIGNERS)
        self.assertIn("names no queued pull request", self.workflow(answers, "merge_group", event)["stderr"])
        got = self.evaluated(answers, merge_group=event["merge_group"])
        self.assertEqual(got["state"], "TargetsUnresolved")
        self.assertIn("names no queued pull request", got["text"])
        event = self.queue_event()
        event["merge_group"]["base_sha"] = "e" * 40
        got = self.evaluated(answers, merge_group=event["merge_group"])
        self.assertEqual(got["state"], "TargetsUnresolved", "a parent the payload does not carry")
        event = self.queue_event()
        event["merge_group"]["head_ref"] = event["merge_group"]["head_ref"][:-33]
        event["merge_group"]["base_sha"] = self.PARENT[:7]
        got = self.evaluated(answers, merge_group=event["merge_group"])
        self.assertEqual(got["state"], "TargetsUnresolved", "an abbreviated base_sha")
        self.assertIn("base_sha", got["text"])

    def test_inherited_approval_policy(self) -> None:
        # The host lists codex-g2h as a signer, turns review and the carry
        # off, and names another verdict App; none of it reaches either path.
        for config in (SIGNERS, None):
            answers = self.answers(self.approve("codex-g2h"), config)
            self.assertEqual(self.workflow(answers)["state"], "pending", config)
            self.assertEqual(self.evaluated(answers)["state"], "pending", config)
        # The base names the verdict App; its HOLD history holds on both
        # paths, whatever the host says the App is.
        self.history = self.held_by("fleet-verdict[bot]")
        answers = self.answers(self.approve(), APP_SIGNERS)
        self.assertEqual(self.workflow(answers)["state"], "failure")
        self.assertEqual(self.evaluated(answers)["state"], "failure")
        # The host's own App name holds nothing.
        self.history = self.held_by("someone-else[bot]")
        answers = self.answers(self.approve(), APP_SIGNERS)
        self.assertEqual(self.evaluated(answers)["state"], "success")

    def test_suppressed_hold_evidence(self) -> None:
        # An unrelated hard refusal (an unreadable edit time) plus a HOLD only
        # the comment event still carries: both paths post the durable HOLD
        # marker, and the host path needs no pull request number for it.
        answers = [("lastEditedAt", {"error": "gh: HTTP 502"}), *self.answers(self.approve(), SIGNERS)]
        event = self.comment_event("created", HOLD_BODY)
        marker = f"a HOLD naming head {HEAD[:12]}"
        self.assertTrue(self.workflow(answers, event=copy.deepcopy(event))["description"].startswith(marker))
        hold = dict(copy.deepcopy(event), repository={"full_name": REPO})
        got = self.evaluated(answers, comment_events=[hold])
        self.assertEqual(got["state"], "failure")
        self.assertTrue(got["text"].startswith(marker), got)

    def test_unbound_supplemental_hold_records(self) -> None:
        answers = self.answers(self.approve(), SIGNERS)
        hold = dict(self.comment_event("created", HOLD_BODY), repository={"full_name": REPO})
        self.assertEqual(self.evaluated(answers, comment_events=[hold])["state"], "failure")
        elsewhere = dict(copy.deepcopy(hold), repository={"full_name": "someone/else"})
        self.assertEqual(self.evaluated(answers, comment_events=[elsewhere])["state"], "success",
                         "a record of another repository")
        other_head = dict(self.comment_event("created", HOLD_BODY.replace(HEAD, arm.HOLD_784)),
                          repository={"full_name": REPO})
        self.assertEqual(self.evaluated(answers, comment_events=[other_head])["state"], "success",
                         "a record of another head")
        nameless = self.comment_event("created", HOLD_BODY)
        self.assertEqual(self.evaluated(answers, comment_events=[nameless])["state"], "GuardError",
                         "a record naming no repository is refused, never read as no HOLD")


if __name__ == "__main__":
    unittest.main()
