"""The host-side ``review-verdict`` poster: who may post, and when it posts.

The decision itself is ``review_verdict_status.evaluate``, covered by
``test_review_verdict_status.py``; these cases cover the setup refusals, the
App binding, idempotent posting and the fail-closed paths around it.
"""

from __future__ import annotations

import os
import pathlib
import sys
import tempfile
import types
import unittest
from typing import Any
from unittest import mock

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import review_verdict_poster as poster  # noqa: E402

STATUS = poster.load_module("review_verdict_status_contract", poster.STATUS_SCRIPT)

MINTER = poster.load_module("shipyard_github_app_token_test", poster.MINTER_SCRIPT)
REPO = "octo/handbook"
HEAD = "a" * 40
APP_ID = 4242
BOT = "fleet-review-verdict[bot]"


def config(publish: str = "both", **overrides: Any) -> poster.Config:
    values = dict(app_id=APP_ID, bot_login=BOT, private_key=pathlib.Path("/k/key.pem"),
                  repos=(REPO,), publish=publish, state_dir=pathlib.Path("/s"),
                  gh=pathlib.Path("/usr/bin/gh"), rejudge_seconds=900,
                  api_url="https://api.github.com")
    values.update(overrides)
    return poster.Config(**values)


class FakeGitHub:
    """Commit statuses and check runs on one repository, as GitHub keeps
    them: newest status first, every check run with its App."""

    class GuardError(Exception):
        pass

    def __init__(self) -> None:
        self.statuses: list[dict[str, Any]] = []
        self.check_runs: list[dict[str, Any]] = []
        self.posts: list[list[str]] = []
        self.calls: list[list[str]] = []
        self.pulls: list[dict[str, Any]] = [
            {"number": 7, "head": {"sha": HEAD}, "updated_at": "2026-12-15T00:00:00Z"}]
        self.events: list[dict[str, Any]] = []

    def run_real_gh(self, arguments: list[str]) -> Any:
        self.calls.append(arguments)
        path = arguments[-1]
        if "/statuses" in path:
            return [list(self.statuses)]
        if "/check-runs" in path:
            return {"check_runs": list(self.check_runs)}
        if "/pulls?state=open" in path:
            return [list(self.pulls)]
        if path.endswith("events?per_page=100"):
            return list(self.events)
        raise AssertionError(f"unexpected read {arguments}")

    def gh_post(self, _config: poster.Config, token: str, arguments: list[str]) -> None:
        assert token == "write-token"
        self.posts.append(arguments)
        fields = dict(arg.split("=", 1) for arg in arguments if "=" in arg)
        if "/statuses/" in arguments[3]:
            self.statuses.insert(0, {"context": fields["context"], "state": fields["state"],
                                     "description": fields["description"],
                                     "creator": {"login": BOT}})
        else:
            self.check_runs.append({
                "id": len(self.check_runs) + 1, "name": fields["name"], "app": {"id": APP_ID},
                "status": fields["status"], "conclusion": fields.get("conclusion"),
                "output": {"title": fields["output[title]"]}})


class ConfigRefusals(unittest.TestCase):
    def write(self, body: str) -> pathlib.Path:
        handle = tempfile.NamedTemporaryFile("w", suffix=".toml", delete=False)
        handle.write(body)
        handle.close()
        self.addCleanup(os.unlink, handle.name)
        return pathlib.Path(handle.name)

    def body(self, app_id: int, extra: str = "") -> str:
        return (f'[review_verdict_poster]\napp_id = {app_id}\nbot_login = "{BOT}"\n'
                'private_key = "/k/key.pem"\nrepos = ["octo/handbook"]\n'
                f'state_dir = "/s"\ngh = "/usr/bin/gh"\n{extra}')

    def test_the_pull_request_app_and_github_actions_are_refused(self) -> None:
        for app_id in (3878000, 15368):
            with self.subTest(app_id=app_id), self.assertRaisesRegex(poster.PosterError,
                                                                     "dedicated verdict App"):
                poster.load_config(self.write(self.body(app_id)))

    def test_a_dedicated_app_loads_and_defaults_to_check_runs(self) -> None:
        loaded = poster.load_config(self.write(self.body(APP_ID)))
        self.assertEqual((loaded.app_id, loaded.publish), (APP_ID, "check_run"))

    def test_unknown_keys_and_relative_paths_are_refused(self) -> None:
        with self.assertRaisesRegex(poster.PosterError, "unknown keys"):
            poster.load_config(self.write(self.body(APP_ID, "rerun_actions = true\n")))
        with self.assertRaisesRegex(poster.PosterError, "absolute"):
            poster.load_config(self.write(self.body(APP_ID).replace('"/k/key.pem"', '"key.pem"')))


class KeyAndCodeOwnership(unittest.TestCase):
    def setUp(self) -> None:
        self.root = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(lambda: [p.chmod(0o700) for p in self.root.rglob("*") if p.is_dir()])
        self.keydir = self.root / "keys"
        self.keydir.mkdir(mode=0o700)
        self.key = self.keydir / "verdict.pem"
        self.key.write_text("not a real key\n")

    def test_a_0644_key_is_refused(self) -> None:
        self.key.chmod(0o644)
        with self.assertRaisesRegex(poster.PosterError, "0600"):
            poster.check_key(MINTER, self.key)

    def test_a_0600_key_in_an_open_directory_is_refused(self) -> None:
        self.key.chmod(0o600)
        self.keydir.chmod(0o755)
        with self.assertRaisesRegex(poster.PosterError, "0700"):
            poster.check_key(MINTER, self.key)

    def test_a_0600_key_in_a_0700_directory_passes(self) -> None:
        self.key.chmod(0o600)
        poster.check_key(MINTER, self.key)

    def test_code_another_user_could_change_is_refused(self) -> None:
        self.key.chmod(0o600)
        self.key.chmod(0o664)
        with self.assertRaisesRegex(poster.PosterError, "writable by group or others"):
            poster.check_trusted(self.key)
        self.key.chmod(0o600)
        # Owned by this user, which is neither root nor the user it runs as.
        with self.assertRaisesRegex(poster.PosterError, "not root or this user"):
            poster.check_trusted(self.key, uid=os.geteuid() + 1)


    def test_any_file_in_the_code_tree_another_user_could_change_is_refused(self) -> None:
        self.key.chmod(0o600)
        poster.check_tree(self.keydir)
        (self.keydir / "loaded_later.py").write_text("")
        (self.keydir / "loaded_later.py").chmod(0o646)
        with self.assertRaisesRegex(poster.PosterError, "loaded_later.py"):
            poster.check_tree(self.keydir)


class AppBinding(unittest.TestCase):
    """Only the configured App, holding nothing it does not need, may post."""

    APP = {"id": APP_ID, "slug": "fleet-review-verdict",
           "permissions": {"metadata": "read", "contents": "read", "pull_requests": "read",
                           "issues": "read", "checks": "write", "statuses": "write"}}

    def test_a_key_of_another_app_is_refused(self) -> None:
        for other in (3878000, 15368, APP_ID + 1):
            with self.subTest(app=other), self.assertRaisesRegex(poster.PosterError,
                                                                 "not the configured"):
                poster.check_app(dict(self.APP, id=other), config())

    def test_another_bot_login_is_refused(self) -> None:
        with self.assertRaisesRegex(poster.PosterError, "bot is shipyard-local"):
            poster.check_app(dict(self.APP, slug="shipyard-local"), config())

    def test_a_write_permission_beyond_statuses_and_checks_is_refused(self) -> None:
        for extra in ({"contents": "write"}, {"pull_requests": "write"}, {"actions": "write"},
                      {"administration": "read"}):
            app = dict(self.APP, permissions={**self.APP["permissions"], **extra})
            with self.subTest(extra=extra), self.assertRaisesRegex(poster.PosterError,
                                                                   "more than it needs"):
                poster.check_app(app, config())

    def test_publishing_needs_the_matching_write(self) -> None:
        app = dict(self.APP, permissions={**self.APP["permissions"], "checks": "read"})
        with self.assertRaisesRegex(poster.PosterError, "checks: write"):
            poster.check_app(app, config("check_run"))
        poster.check_app(app, config("status"))


class Publishing(unittest.TestCase):
    def setUp(self) -> None:
        self.github = FakeGitHub()
        patcher = mock.patch.object(poster, "gh_post", self.github.gh_post)
        patcher.start()
        self.addCleanup(patcher.stop)

    def publish(self, state: str, text: str, mode: str = "both") -> list[str]:
        return poster.publish(self.github, config(mode), "write-token", REPO, HEAD, state, text)

    def test_a_state_posts_exactly_once_and_a_change_posts_again(self) -> None:
        self.assertEqual(self.publish("pending", "awaiting"),
                         ["status=pending", "check_run=pending"])
        self.assertEqual(self.publish("pending", "awaiting"), [])
        self.assertEqual(len(self.github.posts), 2)
        self.assertEqual(self.publish("success", "approved: ok"),
                         ["status=success", "check_run=success"])
        self.assertEqual(self.publish("success", "approved: ok"), [])
        self.assertEqual(len(self.github.posts), 4)

    def test_a_forged_success_from_another_app_is_not_taken_as_ours(self) -> None:
        for login in ("github-actions[bot]", "shipyard-local[bot]", "FLEET-review-verdict"):
            self.github.statuses.append({"context": "review-verdict", "state": "success",
                                         "description": "approved", "creator": {"login": login}})
        for app_id in (15368, 3878000):
            self.github.check_runs.append({
                "id": app_id, "name": "review-verdict", "app": {"id": app_id},
                "status": "completed", "conclusion": "success", "output": {"title": "approved"}})
        self.assertIsNone(poster.own_status(self.github, REPO, HEAD, BOT))
        self.assertIsNone(poster.own_check_run(self.github, REPO, HEAD, APP_ID))
        self.assertEqual(self.publish("pending", "awaiting"),
                         ["status=pending", "check_run=pending"])

    def test_awaiting_is_an_in_progress_run_never_a_passing_conclusion(self) -> None:
        self.assertEqual(poster.check_run_fields("pending", "x"), ("in_progress", None))
        self.assertEqual(poster.check_run_fields("failure", "x"), ("completed", "failure"))
        self.assertEqual(poster.check_run_fields("error", "x"), ("completed", "failure"))
        self.assertEqual(poster.check_run_fields("success", "x"), ("completed", "success"))
        self.publish("pending", "awaiting", "check_run")
        self.assertNotIn("conclusion", " ".join(self.github.posts[0]))

    def test_a_refusal_that_cannot_be_posted_is_retried_then_raised(self) -> None:
        failures = []

        def refuse(*_args: Any) -> None:
            failures.append(1)
            raise RuntimeError("HTTP 502")

        with mock.patch.object(poster, "gh_post", refuse), \
                self.assertRaisesRegex(RuntimeError, "could not post status failure"):
            self.publish("failure", "held", "status")
        self.assertEqual(len(failures), 2)


class FeedPayloads(unittest.TestCase):
    """A feed event, as GitHub serves it, reads as the workflow's payload did."""

    def test_a_feed_comment_without_its_association_is_read_as_the_least_trusted(self) -> None:
        status = poster.load_module("review_verdict_status_feed", poster.STATUS_SCRIPT)
        feed = {"action": "created",
                "issue": {"number": 780, "pull_request": {"url": "https://api.github.com/x"}},
                "comment": {"id": 1, "body": f"verdict: HOLD head:{HEAD}",
                            "created_at": "2026-12-15T00:00:00Z",
                            "user": {"login": "shipyard-local[bot]", "type": "Bot"}}}
        with self.assertRaises(ValueError):
            status.comment_event(feed)
        parsed = status.comment_event(poster.feed_payload(feed))
        self.assertEqual((parsed.number, parsed.comment["author_association"]), (780, "NONE"))
        self.assertNotIn("author_association", feed["comment"])


class Passes(unittest.TestCase):
    """``run_repo``: what one pass reads, posts and never does."""

    def setUp(self) -> None:
        self.github = FakeGitHub()
        patcher = mock.patch.object(poster, "gh_post", self.github.gh_post)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.verdicts: list[tuple[str, str] | Exception] = []
        self.requests: list[Any] = []
        self.app_bot: str | None = BOT

        def evaluate(request: Any) -> Any:
            self.requests.append(request)
            verdict = self.verdicts.pop(0)
            if isinstance(verdict, Exception):
                raise verdict
            return types.SimpleNamespace(state=verdict[0], text=verdict[1], app_bot=self.app_bot)

        self.status = types.SimpleNamespace(
            evaluate=evaluate, Request=STATUS.Request,
            NothingToJudge=type("NothingToJudge", (Exception,), {}),
            is_number=lambda v: isinstance(v, int) and v > 0,
            is_sha40=lambda v: isinstance(v, str) and len(v) == 40,
            describe=lambda allowed, message: message)
        self.state: dict[str, Any] = {}

    def run_pass(self, now: float) -> bool:
        return poster.run_repo(self.status, self.github, config(), "write-token", REPO,
                               self.state, now)

    def test_an_unchanged_pull_request_is_not_judged_again_until_the_rejudge_window(self) -> None:
        self.verdicts = [("pending", "awaiting"), ("pending", "awaiting")]
        self.assertTrue(self.run_pass(1000))
        self.assertTrue(self.run_pass(1100))
        self.assertEqual(len(self.requests), 1)
        self.assertTrue(self.run_pass(1000 + 900))
        self.assertEqual((len(self.requests), len(self.github.posts)), (2, 2))

    def test_the_request_carries_only_facts(self) -> None:
        self.verdicts = [("pending", "awaiting")]
        self.run_pass(1000)
        request = self.requests[0]
        self.assertEqual((request.repo, request.head, tuple(request.pulls), request.merge_group,
                          tuple(request.comment_events)), (REPO, HEAD, (7,), None, ()))

    def test_a_hold_in_the_event_feed_reaches_evaluate_as_this_repositorys_event(self) -> None:
        self.verdicts = [("pending", "awaiting"), ("failure", "held")]
        self.run_pass(1000)
        self.github.events = [{"id": "9", "type": "IssueCommentEvent", "payload": {
            "action": "created", "issue": {"number": 7},
            "comment": {"body": f"reviewer: r\nverdict: HOLD head:{HEAD}"}}}]
        self.run_pass(1010)
        self.assertEqual(self.requests[0].comment_events, ())
        (event,) = self.requests[1].comment_events
        self.assertEqual(event["repository"], {"full_name": REPO})
        self.assertIn(f"HOLD head:{HEAD}", event["comment"]["body"])
        self.assertEqual(self.github.statuses[0]["state"], "failure")

    def test_another_pull_requests_kept_event_is_not_passed(self) -> None:
        self.state[REPO] = {"hold_events": {"8": {"at": 1000, "number": 8, "payload": {
            "comment": {"body": f"verdict: HOLD head:{HEAD}"}}}}}
        self.verdicts = [("success", "approved")]
        self.run_pass(1000)
        self.assertEqual(self.requests[0].comment_events, ())

    def test_a_head_that_cannot_be_judged_is_posted_as_failure(self) -> None:
        # An unreadable kept event, an unreadable read: evaluate refuses,
        # and the head's earlier success does not stand.
        self.verdicts = [("success", "approved"), FakeGitHub.GuardError("payload is malformed")]
        self.assertTrue(self.run_pass(1000))
        self.github.pulls[0]["updated_at"] = "2026-12-15T00:05:00Z"
        self.assertFalse(self.run_pass(1010))
        self.assertEqual(self.github.statuses[0]["state"], "failure")
        self.assertIn("cannot be judged", self.github.statuses[0]["description"])

    def test_a_head_no_open_pull_request_has_is_skipped_not_posted(self) -> None:
        self.verdicts = [self.status.NothingToJudge("no open pull request")]
        self.assertTrue(self.run_pass(1000))
        self.assertEqual(self.github.posts, [])

    def test_a_repository_naming_another_verdict_app_gets_nothing_posted(self) -> None:
        self.app_bot = "someone-else[bot]"
        self.verdicts = [("success", "approved")]
        self.assertFalse(self.run_pass(1000))
        self.assertEqual(self.github.posts, [])
        # Unset (a repository bootstrapping the App): it posts.
        self.app_bot, self.verdicts = None, [("success", "approved")]
        self.assertTrue(self.run_pass(1000))
        self.assertEqual(self.github.statuses[0]["state"], "success")

    def test_the_call_matches_the_shared_evaluate_contract(self) -> None:
        import inspect
        inspect.signature(STATUS.evaluate).bind(STATUS.Request(REPO, HEAD))
        STATUS.Request(REPO, HEAD, pulls=(7,), comment_events=({},))
        self.assertIn("app_bot", STATUS.Judgement._fields)
        self.assertTrue(issubclass(STATUS.NothingToJudge, Exception))
        self.assertTrue(callable(STATUS.pin_repository_policy))

    def test_a_pass_never_reruns_a_workflow(self) -> None:
        self.verdicts = [("success", "approved")]
        self.run_pass(1000)
        every = self.github.calls + self.github.posts
        self.assertFalse(any("actions/" in part for call in every for part in call))


if __name__ == "__main__":
    unittest.main()
