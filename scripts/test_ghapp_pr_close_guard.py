from __future__ import annotations

import base64
import contextlib
import hashlib
import importlib.util
import io
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock


SCRIPT = pathlib.Path(__file__).with_name("ghapp_pr_close_guard.py")
SPEC = importlib.util.spec_from_file_location("ghapp_pr_close_guard", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
guard = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(guard)


class PrCloseGuardTests(unittest.TestCase):
    def run_guard(
        self,
        args: list[str],
        responses: dict[str, dict[str, object]] | None = None,
        **env: str,
    ) -> tuple[int, str, list[str]]:
        stderr = io.StringIO()
        endpoints: list[str] = []

        def api_json(endpoint: str) -> dict[str, object]:
            endpoints.append(endpoint)
            if responses is None or endpoint not in responses:
                raise guard.GuardError(f"unexpected endpoint: {endpoint}")
            return responses[endpoint]

        with (
            mock.patch.dict(os.environ, env, clear=True),
            contextlib.redirect_stderr(stderr),
        ):
            return guard.main(args, api_json=api_json), stderr.getvalue(), endpoints

    def test_harmless_commands_are_allowed_without_network(self) -> None:
        self.assertEqual(self.run_guard(["pr", "view", "7476"])[0], 0)
        self.assertEqual(self.run_guard(["api", "repos/o/r/pulls/7476"])[0], 0)

    def test_pr_close_accepts_flags_before_selector(self) -> None:
        self.assertEqual(
            guard.close_request(["pr", "close", "-R", "o/r", "--delete-branch", "7"]),
            guard.CloseRequest(repo="o/r", pr=7),
        )

    def test_compare_relation_contract(self) -> None:
        cases = {
            "ahead": ({"status": "ahead", "ahead_by": 3, "behind_by": 0}, False),
            "behind": ({"status": "behind", "ahead_by": 0, "behind_by": 3}, True),
            "identical": ({"status": "identical", "ahead_by": 0, "behind_by": 0}, True),
            "diverged": ({"status": "diverged", "ahead_by": 2, "behind_by": 4}, False),
        }
        for name, (comparison, expected) in cases.items():
            with self.subTest(name=name):
                self.assertEqual(guard.head_is_contained(comparison), expected)

    def test_exact_7476_ahead_tuple_is_not_integrated(self) -> None:
        responses = {
            "repos/Generous-Corp/pulp/pulls/7476": {
                "head": {"sha": "6c7ece533b36775055860b55d0cc45e3f8e3962c"},
                "base": {"ref": "main"},
            },
            "repos/Generous-Corp/pulp/commits/main": {
                "sha": "aa630815630ca259b743651dacdc335f3d94a39a"
            },
            "repos/Generous-Corp/pulp/compare/aa630815630ca259b743651dacdc335f3d94a39a...6c7ece533b36775055860b55d0cc45e3f8e3962c": {
                "status": "ahead",
                "ahead_by": 3,
                "behind_by": 0,
            },
        }
        code, message, endpoints = self.run_guard(
            ["pr", "close", "7476", "--repo", "Generous-Corp/pulp"], responses
        )
        self.assertEqual(code, 1)
        self.assertIn("3 unique commit(s)", message)
        self.assertIn(
            "repos/Generous-Corp/pulp/compare/aa630815630ca259b743651dacdc335f3d94a39a...6c7ece533b36775055860b55d0cc45e3f8e3962c",
            endpoints,
        )

    def test_behind_and_identical_heads_may_close_as_integrated(self) -> None:
        for status, behind_by in (("behind", 3), ("identical", 0)):
            with self.subTest(status=status):
                responses = {
                    "repos/o/r/pulls/7": {
                        "head": {"sha": "h" * 40},
                        "base": {"ref": "main"},
                    },
                    "repos/o/r/commits/main": {"sha": "b" * 40},
                    f"repos/o/r/compare/{'b' * 40}...{'h' * 40}": {
                        "status": status,
                        "ahead_by": 0,
                        "behind_by": behind_by,
                    },
                }
                self.assertEqual(
                    self.run_guard(["pr", "close", "7", "-R", "o/r"], responses)[0],
                    0,
                )

    def test_head_or_base_movement_during_proof_fails_closed(self) -> None:
        base = "b" * 40
        original_head = "h" * 40
        moved_head = "n" * 40
        pulls_seen = 0

        def moving_query(endpoint: str) -> dict[str, object]:
            nonlocal pulls_seen
            if endpoint == "repos/o/r/pulls/7":
                pulls_seen += 1
                return {
                    "head": {"sha": original_head if pulls_seen == 1 else moved_head},
                    "base": {"ref": "main"},
                }
            if endpoint == "repos/o/r/commits/main":
                return {"sha": base}
            if endpoint == f"repos/o/r/compare/{base}...{original_head}":
                return {"status": "behind", "ahead_by": 0, "behind_by": 1}
            self.fail(f"unexpected endpoint: {endpoint}")

        with self.assertRaisesRegex(guard.GuardError, "moved during closure proof"):
            guard.containment_evidence(
                guard.CloseRequest(repo="o/r", pr=7), moving_query
            )

    def test_diverged_head_is_refused(self) -> None:
        responses = {
            "repos/o/r/pulls/7": {
                "head": {"sha": "h" * 40},
                "base": {"ref": "main"},
            },
            "repos/o/r/commits/main": {"sha": "b" * 40},
            f"repos/o/r/compare/{'b' * 40}...{'h' * 40}": {
                "status": "diverged",
                "ahead_by": 2,
                "behind_by": 4,
            },
        }
        code, message, _ = self.run_guard(["pr", "close", "7", "-R", "o/r"], responses)
        self.assertEqual(code, 1)
        self.assertIn("diverged", message)

    def test_diverged_history_may_close_only_when_changed_content_matches(self) -> None:
        base = "b" * 40
        head = "h" * 40
        blob = "c" * 40
        responses = {
            "repos/o/r/pulls/7": {
                "head": {"sha": head},
                "base": {"ref": "main"},
            },
            "repos/o/r/commits/main": {"sha": base},
            f"repos/o/r/compare/{base}...{head}": {
                "status": "diverged",
                "ahead_by": 2,
                "behind_by": 4,
                "files": [
                    {"status": "modified", "filename": "src/lib.rs", "sha": blob}
                ],
            },
            f"repos/o/r/git/trees/{base}": {
                "truncated": False,
                "tree": [
                    {"path": "src", "mode": "040000", "type": "tree", "sha": "d" * 40}
                ],
            },
            f"repos/o/r/git/trees/{'d' * 40}": {
                "truncated": False,
                "tree": [
                    {"path": "lib.rs", "mode": "100644", "type": "blob", "sha": blob}
                ],
            },
            f"repos/o/r/git/trees/{head}": {
                "truncated": False,
                "tree": [
                    {"path": "src", "mode": "040000", "type": "tree", "sha": "e" * 40}
                ],
            },
            f"repos/o/r/git/trees/{'e' * 40}": {
                "truncated": False,
                "tree": [
                    {"path": "lib.rs", "mode": "100644", "type": "blob", "sha": blob}
                ],
            },
        }
        self.assertEqual(
            self.run_guard(["pr", "close", "7", "-R", "o/r"], responses)[0],
            0,
        )
        responses[f"repos/o/r/git/trees/{'d' * 40}"]["tree"][0]["sha"] = "f" * 40
        self.assertEqual(
            self.run_guard(["pr", "close", "7", "-R", "o/r"], responses)[0],
            1,
        )

    def test_truncated_file_evidence_cannot_prove_content_containment(self) -> None:
        files = [
            {"status": "modified", "filename": f"src/{index}.rs", "sha": "c" * 40}
            for index in range(300)
        ]
        self.assertFalse(
            guard.changed_content_is_contained(
                "o/r",
                "b" * 40,
                "h" * 40,
                {"files": files},
                lambda endpoint: self.fail(f"unexpected query: {endpoint}"),
            )
        )

    def test_tree_mode_difference_cannot_prove_content_containment(self) -> None:
        base = "b" * 40
        head = "h" * 40
        blob = "c" * 40
        responses = {
            f"repos/o/r/git/trees/{base}": {
                "truncated": False,
                "tree": [
                    {"path": "tool", "mode": "100644", "type": "blob", "sha": blob}
                ],
            },
            f"repos/o/r/git/trees/{head}": {
                "truncated": False,
                "tree": [
                    {"path": "tool", "mode": "100755", "type": "blob", "sha": blob}
                ],
            },
        }
        self.assertFalse(
            guard.changed_content_is_contained(
                "o/r",
                base,
                head,
                {"files": [{"status": "modified", "filename": "tool", "sha": blob}]},
                lambda endpoint: responses[endpoint],
            )
        )

    def test_tree_lookup_cache_reuses_shared_parent_tree(self) -> None:
        commit = "b" * 40
        calls: list[str] = []

        def query(endpoint: str) -> dict[str, object]:
            calls.append(endpoint)
            return {
                "truncated": False,
                "tree": [
                    {"path": "   ", "mode": "100644", "type": "blob", "sha": "d" * 40},
                    {"path": "a", "mode": "100644", "type": "blob", "sha": "a" * 40},
                    {"path": "b", "mode": "100644", "type": "blob", "sha": "c" * 40},
                ],
            }

        cache: guard.TreeCache = {}
        self.assertIsNotNone(guard.tree_entry_for_path("o/r", commit, "a", query, cache))
        self.assertIsNotNone(guard.tree_entry_for_path("o/r", commit, "b", query, cache))
        self.assertEqual(calls, [f"repos/o/r/git/trees/{commit}"])

    HEAD = "h" * 40
    BASE = "b" * 40
    MERGE = "m" * 40
    BLOB = "c" * 40
    SEARCH = (
        "search/issues?q=repo%3Ao%2Fr%20is%3Apr%20is%3Amerged%20%237%20in%3Abody&per_page=10"
    )

    def tree(self, path_sha: str) -> dict[str, object]:
        return {
            "truncated": False,
            "tree": [{"path": "f.rs", "mode": "100644", "type": "blob", "sha": path_sha}],
        }

    def successor_responses(self) -> dict[str, dict[str, object]]:
        """A diverged PR #7 whose content a merged PR #9 already holds."""

        return {
            "repos/o/r/pulls/7": {"head": {"sha": self.HEAD}, "base": {"ref": "main"}},
            "repos/o/r/commits/main": {"sha": self.BASE},
            f"repos/o/r/compare/{self.BASE}...{self.HEAD}": {
                "status": "diverged",
                "ahead_by": 1,
                "behind_by": 2,
                "files": [{"status": "modified", "filename": "f.rs", "sha": self.BLOB}],
            },
            f"repos/o/r/git/trees/{self.BASE}": self.tree("0" * 40),
            f"repos/o/r/git/trees/{self.HEAD}": self.tree(self.BLOB),
            self.SEARCH: {"items": [{"number": 7}, {"number": 9}]},
            "repos/o/r/pulls/9": {
                "merged": True,
                "merged_at": "2026-12-01T00:00:00Z",
                "base": {"ref": "main"},
                "body": "Supersedes #7.\n",
                "merge_commit_sha": self.MERGE,
            },
            f"repos/o/r/compare/{self.MERGE}...{self.BASE}": {
                "status": "ahead",
                "ahead_by": 2,
                "behind_by": 0,
            },
            f"repos/o/r/compare/{self.MERGE}...{self.HEAD}": {
                "status": "diverged",
                "ahead_by": 1,
                "behind_by": 1,
                "files": [{"status": "modified", "filename": "f.rs", "sha": self.BLOB}],
            },
            f"repos/o/r/git/trees/{self.MERGE}": self.tree(self.BLOB),
        }

    def close7(self, responses: dict[str, dict[str, object]]) -> tuple[int, str]:
        code, message, _ = self.run_guard(["pr", "close", "7", "-R", "o/r"], responses)
        return code, message

    def test_merged_successor_that_names_the_pr_and_holds_its_content_allows_close(self) -> None:
        code, message = self.close7(self.successor_responses())
        self.assertEqual(code, 0)
        self.assertIn("merged successor #9", message)

    def test_successor_proof_without_a_successor_is_refused(self) -> None:
        responses = self.successor_responses()
        responses[self.SEARCH] = {"items": []}
        code, message = self.close7(responses)
        self.assertEqual(code, 1)
        self.assertIn("unique commit(s)", message)

    def test_successor_refusal_cases(self) -> None:
        def unmerged(r):
            r["repos/o/r/pulls/9"]["merged"] = False

        def no_merged_at(r):
            r["repos/o/r/pulls/9"]["merged_at"] = None

        def other_base(r):
            r["repos/o/r/pulls/9"]["base"] = {"ref": "release"}

        def other_number(r):
            r["repos/o/r/pulls/9"]["body"] = "Supersedes #70 and #17"

        def no_keyword(r):
            r["repos/o/r/pulls/9"]["body"] = "Related to #7"

        def other_repo(r):
            r["repos/o/r/pulls/9"]["body"] = "Supersedes x/y#7"

        def unreachable(r):
            r[f"repos/o/r/compare/{self.MERGE}...{self.BASE}"] = {
                "status": "diverged",
                "ahead_by": 1,
                "behind_by": 1,
            }

        def missing_content(r):
            r[f"repos/o/r/git/trees/{self.MERGE}"] = self.tree("f" * 40)

        def truncated(r):
            r[f"repos/o/r/compare/{self.MERGE}...{self.HEAD}"]["files"] = [
                {"status": "modified", "filename": "f.rs", "sha": self.BLOB}
            ] * 300

        def api_failure(r):
            del r["repos/o/r/pulls/9"]

        def search_failure(r):
            del r[self.SEARCH]

        cases = (
            unmerged, no_merged_at, other_base, other_number, no_keyword, other_repo,
            unreachable, missing_content, truncated, api_failure, search_failure,
        )
        for case in cases:
            with self.subTest(case=case.__name__):
                responses = self.successor_responses()
                case(responses)
                self.assertEqual(self.close7(responses)[0], 1)

    def test_same_path_with_different_content_is_refused_and_named(self) -> None:
        responses = self.successor_responses()
        responses[f"repos/o/r/git/trees/{self.MERGE}"] = self.tree("e" * 40)
        code, message = self.close7(responses)
        self.assertEqual(code, 1)
        self.assertIn("does not hold the PR head's content at f.rs", message)

    def test_deleted_path_must_be_absent_from_the_successor(self) -> None:
        def deleting(successor_tree: dict[str, object]) -> dict[str, dict[str, object]]:
            responses = self.successor_responses()
            files = [{"status": "removed", "filename": "f.rs", "sha": self.BLOB}]
            responses[f"repos/o/r/compare/{self.BASE}...{self.HEAD}"]["files"] = files
            responses[f"repos/o/r/compare/{self.MERGE}...{self.HEAD}"]["files"] = files
            empty = {"truncated": False, "tree": []}
            # The live base still has the file, so the plain containment proof fails.
            responses[f"repos/o/r/git/trees/{self.BASE}"] = self.tree(self.BLOB)
            responses[f"repos/o/r/git/trees/{self.HEAD}"] = empty
            responses[f"repos/o/r/git/trees/{self.MERGE}"] = successor_tree
            return responses

        code, message = self.close7(deleting({"truncated": False, "tree": []}))
        self.assertEqual(code, 0, message)
        code, message = self.close7(deleting(self.tree(self.BLOB)))
        self.assertEqual(code, 1)
        self.assertIn("at f.rs", message)

    def test_successor_proof_fails_closed_when_the_head_moves(self) -> None:
        responses = self.successor_responses()
        seen = 0

        def moving(endpoint: str) -> dict[str, object]:
            nonlocal seen
            if endpoint == "repos/o/r/pulls/7":
                seen += 1
                if seen > 1:
                    return {"head": {"sha": "n" * 40}, "base": {"ref": "main"}}
            return responses[endpoint]

        with self.assertRaisesRegex(guard.GuardError, "moved during successor proof"):
            guard.successor_evidence(guard.CloseRequest(repo="o/r", pr=7), moving)

    def test_successor_may_not_be_the_pr_itself(self) -> None:
        responses = self.successor_responses()
        responses[self.SEARCH] = {"items": [{"number": 7}]}
        self.assertEqual(self.close7(responses)[0], 1)

    def test_body_names_pr_matches_only_the_exact_number(self) -> None:
        self.assertTrue(guard.body_names_pr("Replaces https://github.com/o/r/pull/7", "o/r", 7))
        self.assertTrue(guard.body_names_pr("supersedes #3, #7", "o/r", 7))
        self.assertFalse(guard.body_names_pr("Supersedes https://github.com/x/r/pull/7", "o/r", 7))
        self.assertFalse(guard.body_names_pr("Supersedes #77", "o/r", 7))
        self.assertFalse(guard.body_names_pr(None, "o/r", 7))

    def test_raw_rest_close_is_recognized(self) -> None:
        self.assertEqual(
            guard.close_request(
                ["api", "-X", "PATCH", "repos/o/r/pulls/7", "-f", "state=closed"]
            ),
            guard.CloseRequest(repo="o/r", pr=7),
        )

    def test_rest_endpoint_accepts_leading_slash_and_query(self) -> None:
        self.assertEqual(
            guard.close_request(
                ["api", "-X", "PATCH", "/repos/o/r/pulls/7?apiVersion=2022", "-f", "state=closed"]
            ),
            guard.CloseRequest(repo="o/r", pr=7),
        )

    def test_rest_state_in_endpoint_query_is_recognized(self) -> None:
        self.assertEqual(
            guard.close_request(
                ["api", "-XPATCH", "repos/o/r/pulls/7?state=%63losed"]
            ),
            guard.CloseRequest(repo="o/r", pr=7),
        )

    def test_attached_short_options_are_recognized(self) -> None:
        self.assertEqual(
            guard.close_request(
                ["api", "-XPATCH", "repos/o/r/pulls/7", "-fstate=closed"]
            ),
            guard.CloseRequest(repo="o/r", pr=7),
        )

    def test_flag_value_that_looks_like_endpoint_cannot_hide_real_endpoint(self) -> None:
        self.assertEqual(
            guard.close_request(
                [
                    "api",
                    "-q",
                    "graphql",
                    "repos/o/r/pulls/7",
                    "-XPATCH",
                    "-fstate=closed",
                ]
            ),
            guard.CloseRequest(repo="o/r", pr=7),
        )

    def test_typed_state_file_close_is_recognized_and_stdin_fails_closed(self) -> None:
        with mock.patch("pathlib.Path.read_text", return_value="closed"):
            self.assertEqual(
                guard.close_request(
                    ["api", "repos/o/r/pulls/7", "-XPATCH", "-Fstate=@/tmp/state"]
                ),
                guard.CloseRequest(repo="o/r", pr=7),
            )
        code, message, _ = self.run_guard(
            ["api", "repos/o/r/pulls/7", "-XPATCH", "-Fstate=@-"]
        )
        self.assertEqual(code, 1)
        self.assertIn("stdin", message)
        self.assertEqual(
            guard.close_request(["pr", "close", "7", "-Ro/r"]),
            guard.CloseRequest(repo="o/r", pr=7),
        )

    def test_raw_rest_input_file_close_is_recognized(self) -> None:
        with mock.patch("pathlib.Path.read_text", return_value='{"state":"closed"}'):
            self.assertEqual(
                guard.close_request(
                    [
                        "api",
                        "repos/o/r/pulls/7",
                        "--method",
                        "PATCH",
                        "--input",
                        "/tmp/request.json",
                    ]
                ),
                guard.CloseRequest(repo="o/r", pr=7),
            )

    def test_uninspectable_stdin_patch_fails_closed(self) -> None:
        code, message, _ = self.run_guard(
            [
                "api",
                "repos/o/r/pulls/7",
                "--method",
                "PATCH",
                "--input",
                "-",
            ]
        )
        self.assertEqual(code, 1)
        self.assertIn("stdin", message)

    def test_issue_body_patch_from_stdin_is_allowed_for_a_plain_issue(self) -> None:
        def issue_only(endpoint: str) -> dict[str, object]:
            if endpoint == "repos/o/r/pulls/7":
                raise guard.NotFound(f"missing {endpoint}")
            if endpoint == "repos/o/r/issues/7":
                return {"number": 7}
            self.fail(f"unexpected endpoint: {endpoint}")

        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            code = guard.main(
                ["api", "repos/o/r/issues/7", "--method", "PATCH", "--input", "-"],
                api_json=issue_only,
            )
        self.assertEqual(code, 0, stderr.getvalue())

    def test_issue_endpoint_patch_from_stdin_is_guarded_when_number_is_a_pr(self) -> None:
        def pr_alias(endpoint: str) -> dict[str, object]:
            if endpoint == "repos/o/r/pulls/7":
                raise guard.NotFound(f"missing {endpoint}")
            if endpoint == "repos/o/r/issues/7":
                return {"number": 7, "pull_request": {"url": "https://api.github.test/pulls/7"}}
            self.fail(f"unexpected endpoint: {endpoint}")

        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            code = guard.main(
                ["api", "repos/o/r/issues/7", "--method", "PATCH", "--input", "-"],
                api_json=pr_alias,
            )
        self.assertEqual(code, 1)

    def test_raw_graphql_close_is_refused_without_bypass(self) -> None:
        code, message, _ = self.run_guard(
            [
                "api",
                "graphql",
                "-f",
                "query=mutation { closePullRequest(input:{pullRequestId:\"x\"}) { clientMutationId } }",
            ]
        )
        self.assertEqual(code, 1)
        self.assertIn("closePullRequest", message)

    def test_graphql_endpoint_is_recognized_after_flags(self) -> None:
        code, message, _ = self.run_guard(
            [
                "api",
                "-XPOST",
                "graphql",
                "-fquery=mutation { closePullRequest(input:{pullRequestId:\"x\"}) { clientMutationId } }",
            ]
        )
        self.assertEqual(code, 1)
        self.assertIn("closePullRequest", message)

    def test_last_repeated_method_flag_controls_close_classification(self) -> None:
        self.assertEqual(
            guard.close_request(
                [
                    "api",
                    "-XGET",
                    "-XPATCH",
                    "repos/o/r/pulls/7",
                    "-fstate=closed",
                ]
            ),
            guard.CloseRequest(repo="o/r", pr=7),
        )

    def test_encoded_close_endpoints_are_canonicalized(self) -> None:
        self.assertEqual(
            guard.close_request(
                ["api", "-XPATCH", "repos/o/r/%70ulls/7", "-fstate=closed"]
            ),
            guard.CloseRequest(repo="o/r", pr=7),
        )
        code, message, _ = self.run_guard(
            [
                "api",
                "%67raphql",
                "-fquery=mutation { closePullRequest(input:{pullRequestId:\"x\"}) { clientMutationId } }",
            ]
        )
        self.assertEqual(code, 1)
        self.assertIn("closePullRequest", message)

    def test_rest_endpoint_placeholders_are_resolved_before_close_classification(self) -> None:
        with mock.patch.dict(os.environ, {"GH_REPO": "o/r"}, clear=True):
            self.assertEqual(
                guard.close_request(
                    [
                        "api",
                        "repos/{owner}/{repo}/pulls/7",
                        "-XPATCH",
                        "-fstate=closed",
                    ]
                ),
                guard.CloseRequest(repo="o/r", pr=7),
            )

    def test_graphql_mutation_in_endpoint_query_is_refused(self) -> None:
        code, message, _ = self.run_guard(
            [
                "api",
                "-XPOST",
                "graphql?query=mutation%20%7BclosePullRequest(input:%7BpullRequestId:%22x%22%7D)%7BclientMutationId%7D%7D",
            ]
        )
        self.assertEqual(code, 1)
        self.assertIn("closePullRequest", message)

    def test_graphql_comments_cannot_hide_close_mutation(self) -> None:
        code, message, _ = self.run_guard(
            [
                "api",
                "graphql",
                "-f",
                "query=mutation { closePullRequest # comment\n (input:{pullRequestId:\"x\"}) { clientMutationId } }",
            ]
        )
        self.assertEqual(code, 1)
        self.assertIn("closePullRequest", message)

    def test_graphql_ignored_comma_cannot_hide_close_mutation(self) -> None:
        code, message, _ = self.run_guard(
            [
                "api",
                "graphql",
                "-f",
                "query=mutation { closePullRequest,(input:{pullRequestId:\"x\"}) { clientMutationId } }",
            ]
        )
        self.assertEqual(code, 1)
        self.assertIn("closePullRequest", message)

    def test_hash_inside_graphql_string_is_not_treated_as_a_comment(self) -> None:
        compact = guard.compact_graphql(
            'mutation { closePullRequest(reason: "# retained") { clientMutationId } }'
        )
        self.assertIn("closepullrequest(", compact)

    def test_equivalent_absolute_github_api_authorities_are_inspected(self) -> None:
        for endpoint in (
            "https://API.GITHUB.COM/repos/o/r/pulls/7",
            "https://api.github.com:443/repos/o/r/pulls/7",
        ):
            with self.subTest(endpoint=endpoint):
                self.assertEqual(
                    guard.close_request(["api", "-XPATCH", endpoint, "-fstate=closed"]),
                    guard.CloseRequest(repo="o/r", pr=7),
                )

    def test_uninspectable_absolute_api_authority_fails_closed(self) -> None:
        for endpoint in (
            "https://example.com/repos/o/r/pulls/7",
            "http://api.github.com/repos/o/r/pulls/7",
            "https://api.github.com:444/repos/o/r/pulls/7",
            "https://api.github.com:not-a-port/repos/o/r/pulls/7",
        ):
            with self.subTest(endpoint=endpoint):
                code, message, _ = self.run_guard(["api", endpoint])
                self.assertEqual(code, 1)
                self.assertIn("absolute API endpoint", message)

    def test_graphql_stdin_body_fails_closed(self) -> None:
        for args in (
            ["api", "graphql", "--input", "-"],
            ["api", "graphql", "-fquery=@-"],
        ):
            with self.subTest(args=args):
                code, message, _ = self.run_guard(args)
                self.assertEqual(code, 1)
                self.assertIn("stdin", message)

    def test_raw_graphql_input_file_close_is_refused(self) -> None:
        mutation = (
            '{"query":"mutation { closePullRequest(input:{pullRequestId:\\\"x\\\"}) '
            '{ clientMutationId } }"}'
        )
        with mock.patch("pathlib.Path.read_text", return_value=mutation):
            code, message, _ = self.run_guard(
                ["api", "graphql", "--input", "/tmp/request.json"]
            )
        self.assertEqual(code, 1)
        self.assertIn("closePullRequest", message)

    def test_graphql_input_decodes_escaped_close_mutation_name(self) -> None:
        mutation = (
            r'{"query":"mutation { closePull\u0052equest(input:{pullRequestId:\"x\"}) '
            r'{ clientMutationId } }"}'
        )
        with mock.patch("pathlib.Path.read_text", return_value=mutation):
            code, message, _ = self.run_guard(
                ["api", "graphql", "--input", "/tmp/request.json"]
            )
        self.assertEqual(code, 1)
        self.assertIn("closePullRequest", message)

    def test_enterprise_hostname_is_bound_to_every_evidence_query(self) -> None:
        request = guard.CloseRequest(repo="o/r", pr=7, hostname="ghe.example.com")
        with mock.patch.object(guard, "command_json", return_value={"ok": True}) as command:
            query = guard.evidence_query(request, lambda _endpoint: self.fail("fallback"))
            self.assertEqual(query("repos/o/r/pulls/7"), {"ok": True})
        command.assert_called_once_with(
            ["api", "--hostname", "ghe.example.com", "repos/o/r/pulls/7"]
        )

    def test_rest_issue_close_is_allowed_only_when_number_is_not_a_pr(self) -> None:
        def issue_only(endpoint: str) -> dict[str, object]:
            if endpoint == "repos/o/r/pulls/7":
                raise guard.NotFound(f"missing {endpoint}")
            if endpoint == "repos/o/r/issues/7":
                return {"number": 7}
            self.fail(f"unexpected endpoint: {endpoint}")

        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            code = guard.main(
                ["api", "-X", "PATCH", "repos/o/r/issues/7", "-f", "state=closed"],
                api_json=issue_only,
            )
        self.assertEqual(code, 0)

    def test_issue_alias_fails_closed_when_pull_read_is_ambiguous(self) -> None:
        def ambiguous(endpoint: str) -> dict[str, object]:
            if endpoint == "repos/o/r/pulls/7":
                raise guard.NotFound(f"missing {endpoint}")
            if endpoint == "repos/o/r/issues/7":
                return {"number": 7, "pull_request": {"url": "https://api.github.test/pulls/7"}}
            self.fail(f"unexpected endpoint: {endpoint}")

        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            code = guard.main(
                ["issue", "close", "7", "-R", "o/r"],
                api_json=ambiguous,
            )
        self.assertEqual(code, 1)
        self.assertIn("could not be inspected", stderr.getvalue())

    def test_high_level_issue_close_is_checked_for_pr_aliasing(self) -> None:
        self.assertEqual(
            guard.close_request(["issue", "close", "7", "-R", "o/r"]),
            guard.CloseRequest(repo="o/r", pr=7, allow_non_pr=True),
        )

    def test_high_level_close_accepts_inherited_repo_flag_before_subcommand(self) -> None:
        self.assertEqual(
            guard.close_request(["pr", "-R", "o/r", "close", "7"]),
            guard.CloseRequest(repo="o/r", pr=7),
        )

    def test_high_level_enterprise_repo_binds_evidence_hostname(self) -> None:
        self.assertEqual(
            guard.close_request(
                ["issue", "--repo", "ghe.example.com/o/r", "close", "7"]
            ),
            guard.CloseRequest(
                repo="o/r",
                pr=7,
                allow_non_pr=True,
                hostname="ghe.example.com",
            ),
        )

    def test_malformed_or_unreadable_evidence_fails_closed(self) -> None:
        code, message, _ = self.run_guard(["pr", "close", "7", "-R", "o/r"], {})
        self.assertEqual(code, 1)
        self.assertIn("could not prove", message)

    def test_loud_override_allows_deliberate_nonintegrated_close(self) -> None:
        code, message, endpoints = self.run_guard(
            ["pr", "close", "7", "-R", "o/r"],
            {},
            GHAPP_ALLOW_UNINTEGRATED_PR_CLOSE="1",
        )
        self.assertEqual(code, 0)
        self.assertIn("WARNING", message)
        self.assertEqual(endpoints, [])


class OpenSuccessorCloseTests(unittest.TestCase):
    """A `superseded` #900 may close into the approved open #784 that holds it.

    End to end: the real close guard as a subprocess, the real queue-arm-guard
    as the approval judge (captured Shipyard #784 as the successor) and a fake
    native gh.
    """

    REPO = "danielraffel/Shipyard"
    Q_HEAD = "9" * 40
    BASE = "b" * 40

    def setUp(self) -> None:
        self.root = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.root, True)
        self.guards = self.root / "guards"
        self.guards.mkdir()
        here = SCRIPT.parent
        shutil.copy(here / "ghapp_queue_arm_guard.py", self.guards / "queue-arm-guard")
        shutil.copy(here / "ghapp_queue_removal_guard.py", self.guards / "queue-removal-guard")
        fixtures = here.parent / "tests/fixtures/github/review_before_arm"

        def load(name: str) -> object:
            return json.loads((fixtures / f"shipyard-784-{name}.json").read_text("utf-8"))

        self.target = load("pull")
        self.target["state"] = "open"
        self.p_head = self.target["head"]["sha"]
        self.target_comments = load("comments")
        self.reviews = load("reviews")
        self.closing = {
            "state": "open",
            "head": {"sha": self.Q_HEAD, "ref": "old-branch", "repo": {"full_name": self.REPO}},
            "base": {"ref": "main", "repo": {"full_name": self.REPO}},
            "labels": [{"name": "superseded"}],
        }
        self.comment = {
            "id": 1,
            "body": "Closing as superseded by #784: same commits.",
            "user": {"login": "shipyard-local[bot]", "type": "Bot"},
            "author_association": "NONE",
        }
        self.ancestry = {"status": "behind", "ahead_by": 0, "behind_by": 2}
        self.ancestry_error: str | None = None
        self.later_closing: dict[str, object] | None = None

    def run_close(self) -> subprocess.CompletedProcess:
        answers = [
            ("lastEditedAt", {"data": {"node": {"lastEditedAt": None}}}),
            ("BASE_REF_CHANGED_EVENT", {"data": {"repository": {"pullRequest": {
                "baseRefName": "main", "timelineItems": {
                    "filteredCount": 0, "pageInfo": {"hasNextPage": False}, "nodes": []}}}}}),
            ("contents/.shipyard/config.toml", "gh: Not Found (HTTP 404)"),
            ("search/issues", {"items": []}),
            ("commits/main", {"sha": self.BASE}),
            (f"compare/{self.BASE}...", {"status": "diverged", "ahead_by": 2, "behind_by": 1}),
            (f"compare/{self.p_head}...", self.ancestry_error or self.ancestry),
            ("issues/900/comments", [[self.comment]]),
            ("issues/784/comments", self.target_comments),
            ("pulls/784/reviews", self.reviews),
            ("pulls/900/reviews", [[]]),
            ("pulls/784", self.target),
            ("pulls/900", [self.closing, self.later_closing or self.closing]),
        ]
        table = self.root / "answers.json"
        table.write_text(json.dumps(answers), encoding="utf-8")
        fake = self.root / "gh"
        # A string answer is a failed read; `pulls/900` moves after four reads.
        fake.write_text(
            f"#!{sys.executable}\n"
            "import json, pathlib, sys\n"
            "argv = ' '.join(sys.argv[1:])\n"
            f"root = pathlib.Path({str(self.root)!r})\n"
            "for needle, answer in json.loads((root / 'answers.json').read_text()):\n"
            "    if needle not in argv:\n"
            "        continue\n"
            "    if needle == 'pulls/900':\n"
            "        seen = root / 'seen'\n"
            "        count = len(seen.read_text()) if seen.exists() else 0\n"
            "        seen.write_text('x' * (count + 1))\n"
            "        answer = answer[count >= 4]\n"
            "    if isinstance(answer, str):\n"
            "        sys.exit(answer)\n"
            "    print(json.dumps(answer)); sys.exit(0)\n"
            "sys.exit('unexpected gh call: ' + argv)\n",
            encoding="utf-8",
        )
        fake.chmod(0o700)
        (self.root / "seen").unlink(missing_ok=True)
        return subprocess.run(
            [sys.executable, str(SCRIPT), "pr", "close", "900", "--repo", self.REPO],
            env={"PATH": "/usr/bin:/bin", "HOME": str(self.root), "GHAPP_REAL_GH": str(fake),
                 "SHIPYARD_GHAPP_GUARDS_DIR": str(self.guards)},
            capture_output=True, text=True, check=False, timeout=60,
        )

    def assert_refused(self, why: str) -> None:
        result = self.run_close()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(why, result.stderr)

    def judge(self, approval: dict[str, object] | None) -> None:
        """Replace the judge with one that allows the head with `approval`."""
        (self.guards / "queue-arm-guard").write_text(
            "def verdict_listing(repo, number):\n"
            f"    return [{self.comment!r}], []\n"
            "def review_gate(classification, repo, dry_run=False):\n"
            f"    approval = {approval!r}\n"
            "    if approval is not None:\n"
            "        classification['approval'] = approval\n"
            "    return True, 'allowed', None\n",
            encoding="utf-8",
        )

    def test_approved_successor_holding_the_head_allows_the_close(self) -> None:
        result = self.run_close()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"open successor #784, approved at {self.p_head}", result.stderr)

    def test_identical_heads_allow_the_close(self) -> None:
        self.ancestry = {"status": "identical", "ahead_by": 0, "behind_by": 0}
        self.assertEqual(self.run_close().returncode, 0)

    def test_head_moved_past_the_successor_is_refused(self) -> None:
        self.ancestry = {"status": "diverged", "ahead_by": 1, "behind_by": 2}
        self.assert_refused(f"#784 head does not contain head {self.Q_HEAD}")

    def test_head_moving_during_the_proof_is_refused(self) -> None:
        self.later_closing = {**self.closing, "head": {**self.closing["head"], "sha": "8" * 40}}
        self.assert_refused("moved during the open-successor proof")

    def test_unreadable_compare_is_refused(self) -> None:
        self.ancestry_error = "gh: Server Error (HTTP 502)"
        self.assert_refused("HTTP 502")

    def test_unapproved_successor_is_refused(self) -> None:
        self.target_comments = [[]]
        self.assert_refused("no APPROVE of its exact head")

    def test_successor_approved_at_an_older_head_is_refused(self) -> None:
        self.target["head"]["sha"] = self.p_head = "7" * 40
        self.assert_refused("no APPROVE of its exact head")

    def test_carried_rollup_or_absent_approval_is_refused_even_when_allowed(self) -> None:
        for approval in (
            {"approved_head": "6" * 40},
            {"approved_head": self.p_head, "rollup": []},
            None,
        ):
            with self.subTest(approval=approval):
                self.judge(approval)
                self.assert_refused("no APPROVE of its exact head")
        # Control: the same stand-in judge with an exact-head approval allows.
        self.judge({"approved_head": self.p_head})
        self.assertEqual(self.run_close().returncode, 0)

    def test_a_missing_judge_is_refused(self) -> None:
        (self.guards / "queue-arm-guard").unlink()
        self.assert_refused("queue-arm-guard is not installed")

    def test_fork_successor_is_refused(self) -> None:
        self.target["head"]["repo"]["full_name"] = "someone/Shipyard"
        self.assert_refused("#784 is not a same-repository pull request")

    def test_closed_successor_is_refused(self) -> None:
        self.target["state"] = "closed"
        self.assert_refused("#784 is not open")

    def test_successor_sharing_the_head_branch_is_refused(self) -> None:
        self.closing["head"]["ref"] = self.target["head"]["ref"]
        self.assert_refused("shares #900's head branch")

    def test_missing_label_is_refused(self) -> None:
        self.closing["labels"] = [{"name": "bug"}]
        self.assert_refused("#900 is not labelled `superseded`")

    def test_comment_must_name_the_successor_and_come_from_member_or_app(self) -> None:
        for change in (
            {"body": "see #784"},
            {"body": "not superseded by #784"},
            {"user": {"login": "someone", "type": "User"}},
        ):
            with self.subTest(change=change):
                original = dict(self.comment)
                self.comment.update(change)
                self.assert_refused("no `superseded by #N` comment names a successor")
                self.comment = original


class LandedCommitCloseTests(unittest.TestCase):
    """PR #7 whose change reached the default branch by a direct commit.

    History, oldest first: OLD, FORK (the PR started here), LANDED (holds the
    change), TIP (live base, where the text was edited again). OFF is on no
    branch. GitHub's answers are computed from the file contents below.
    """

    OLD, FORK, LANDED, TIP, HEAD, OFF = (digit * 40 for digit in "123456")

    def setUp(self) -> None:
        before = b"title\nold rule\nshared line\nend\n"
        after = b"title\nnew rule one\nshared line\nnew rule two\nshared line\nend\n"
        self.trees: dict[str, dict[str, object]] = {
            self.OLD: {"doc.md": after},
            self.FORK: {"doc.md": before},
            self.HEAD: {"doc.md": after},
            self.LANDED: {"doc.md": after + b"a later note\n"},
            self.TIP: {"doc.md": b"rewritten\n"},
            self.OFF: {"doc.md": after},
        }
        self.status = {"doc.md": "modified"}
        self.mode: dict[str, str] = {}
        self.comment = {
            "body": f"The work is on main.\nContent landed in commit {self.LANDED}",
            "user": {"login": "shipyard-local[bot]", "type": "Bot"},
            "author_association": "NONE",
        }
        self.default_branch = "main"
        self.head = self.HEAD
        self.head_after_proof = self.HEAD
        self.blobs: dict[str, bytes] = {}
        self.blob_answer: dict[str, object] = {}

    def query(self, endpoint: str) -> dict[str, object]:
        if endpoint.startswith("search/issues"):
            return {"items": []}
        rest = endpoint.removeprefix("repos/o/r/")
        if rest == "pulls/7":
            return {
                "state": "open",
                "labels": [],
                "head": {"sha": self.head, "ref": "topic", "repo": {"full_name": "o/r"}},
                "base": {
                    "ref": "main",
                    "repo": {"full_name": "o/r", "default_branch": self.default_branch},
                },
            }
        if rest == "commits/main":
            return {"sha": self.TIP}
        if rest.startswith("compare/"):
            return self.compare(*rest.removeprefix("compare/").split("..."))
        if rest.startswith("git/trees/"):
            commit = rest.removeprefix("git/trees/")
            if commit == self.LANDED:
                self.head = self.head_after_proof
            return {"truncated": False, "tree": [
                {"path": path, "type": "blob", "sha": self.blob(data),
                 "mode": self.mode.get(commit, "100644")}
                for path, data in self.trees[commit].items()
            ]}
        data = self.blobs[rest.removeprefix("git/blobs/")]
        content = base64.encodebytes(data).decode("ascii")
        return {"encoding": "base64", "size": len(data), "content": content, **self.blob_answer}

    def blob(self, data: bytes) -> str:
        sha = hashlib.sha1(data).hexdigest()
        self.blobs[sha] = data
        return sha

    def compare(self, first: str, second: str) -> dict[str, object]:
        if second == self.HEAD:
            files = [{"filename": path, "status": status, "previous_filename": "doc.md",
                      "sha": self.blob(self.trees[self.HEAD].get(path, b""))}
                     for path, status in self.status.items()]
            return {"status": "diverged", "ahead_by": 1, "behind_by": 2, "files": files,
                    "merge_base_commit": {"sha": self.FORK}}
        if self.OFF in (first, second):
            return {"status": "diverged", "ahead_by": 1, "behind_by": 1}
        line = [self.OLD, self.FORK, self.LANDED, self.TIP]
        gap = line.index(second) - line.index(first)
        status = "ahead" if gap > 0 else "behind" if gap < 0 else "identical"
        return {"status": status, "ahead_by": max(gap, 0), "behind_by": max(-gap, 0)}

    def close(self, *extra: str) -> tuple[int, str]:
        judge = mock.Mock()
        judge.verdict_listing.return_value = ([self.comment], [])
        stderr = io.StringIO()
        with (
            mock.patch.dict(os.environ, {}, clear=True),
            mock.patch.object(guard, "load_review_guard", return_value=judge),
            contextlib.redirect_stderr(stderr),
        ):
            code = guard.main(["pr", "close", "7", "-R", "o/r", *extra], api_json=self.query)
        return code, stderr.getvalue()

    def assert_refused(self, why: str) -> None:
        code, message = self.close()
        self.assertEqual(code, 1, message)
        self.assertIn(why, message)

    def test_commit_that_holds_the_change_allows_the_close(self) -> None:
        code, message = self.close()
        self.assertEqual(code, 0, message)
        self.assertIn(f"the change of head {self.HEAD} landed in main commit {self.LANDED}", message)

    def test_one_missing_line_is_refused(self) -> None:
        self.trees[self.LANDED]["doc.md"] = (
            b"title\nnew rule one\nshared line\nshared line\nend\n"
        )
        self.assert_refused("doc.md lacks an added line")

    def test_line_the_fork_already_had_does_not_stand_in_for_the_added_one(self) -> None:
        self.trees[self.FORK]["doc.md"] = b"title\nshared line\nend\n"
        self.trees[self.HEAD]["doc.md"] = b"title\nshared line\nnew\nshared line\nend\n"
        self.trees[self.LANDED]["doc.md"] = b"title\nnew\nshared line\nend\n"
        self.assert_refused("doc.md lacks an added line")

    def test_scattered_lines_are_refused(self) -> None:
        self.trees[self.FORK]["doc.md"] = b"title\nend\n"
        self.trees[self.HEAD]["doc.md"] = b"title\nfirst\nsecond\nend\n"
        self.trees[self.LANDED]["doc.md"] = b"second\ntitle\nfirst\nend\n"
        self.assert_refused("does not have the added lines as one block")

    def test_removed_line_that_is_still_there_is_refused(self) -> None:
        self.trees[self.LANDED]["doc.md"] += b"old rule\n"
        self.assert_refused("doc.md still has a removed line")

    def test_removal_only_change_needs_an_identical_file(self) -> None:
        self.trees[self.HEAD]["doc.md"] = b"title\nshared line\nend\n"
        self.trees[self.LANDED]["doc.md"] = b"something else\n"
        self.assert_refused("only an identical file would prove it")
        self.trees[self.LANDED]["doc.md"] = self.trees[self.HEAD]["doc.md"]
        self.assertEqual(self.close()[0], 0)

    def test_every_file_must_have_landed(self) -> None:
        self.trees[self.HEAD]["more.md"] = b"second file\n"
        self.status["more.md"] = "added"
        self.assert_refused("more.md is not there")
        self.trees[self.LANDED]["more.md"] = b"second file\n"
        self.assertEqual(self.close()[0], 0)

    def test_deleted_file_must_be_gone(self) -> None:
        self.trees[self.FORK]["gone.md"] = self.trees[self.LANDED]["gone.md"] = b"x\n"
        self.status["gone.md"] = "removed"
        self.assert_refused("gone.md is not removed there")
        del self.trees[self.LANDED]["gone.md"]
        self.assertEqual(self.close()[0], 0)

    def test_commit_older_than_the_pr_is_refused(self) -> None:
        self.comment["body"] = f"Content landed in commit {self.OLD}"
        self.assert_refused("not later than the commit the PR started from")

    def test_commit_off_the_base_is_refused(self) -> None:
        self.comment["body"] = f"Content landed in commit {self.OFF}"
        self.assert_refused("it is not on the live base")

    def test_base_other_than_the_default_branch_is_refused(self) -> None:
        self.default_branch = "trunk"
        self.assert_refused("its base main is not the default branch")

    def test_comment_must_name_a_full_sha_and_come_from_member_or_app(self) -> None:
        for change in (
            {"body": f"Content landed in commit {self.LANDED[:12]}"},
            {"body": f"Not sure the content landed in commit {self.LANDED}"},
            {"body": f"see {self.LANDED}"},
            {"user": {"login": "someone", "type": "User"}},
        ):
            with self.subTest(change=change):
                original = dict(self.comment)
                self.comment.update(change)
                self.assert_refused("no `content landed in commit <sha>` comment")
                self.comment = original

    def test_unreadable_binary_or_large_content_is_refused(self) -> None:
        for answer, why in (
            ({"content": "%%%"}, "not valid base64"),
            ({"encoding": "none"}, "no readable content"),
            ({"size": 1}, "is truncated"),
        ):
            with self.subTest(why=why):
                self.blob_answer = answer
                self.assert_refused(why)
        self.blob_answer = {}
        for data, why in (
            (b"new rule one\n\0", "binary or too large"),
            (b"x" * (guard.MAX_LANDED_BLOB_BYTES + 1), "binary or too large"),
            (b"x\n" * (guard.MAX_LANDED_LINES + 1), "too many lines"),
        ):
            with self.subTest(why=why, size=len(data)):
                self.trees[self.LANDED]["doc.md"] = data
                self.assert_refused(why)

    def test_mode_change_and_rename_are_refused(self) -> None:
        self.mode[self.LANDED] = "100755"
        self.assert_refused("doc.md has another file mode or type")
        self.mode.clear()
        self.trees[self.HEAD]["new.md"] = self.trees[self.LANDED]["new.md"] = b"text\n"
        self.status = {"new.md": "renamed"}
        self.assert_refused("new.md is renamed")

    def test_incomplete_file_list_is_refused(self) -> None:
        self.status = {}
        with mock.patch.object(guard, "containment_evidence", return_value=(
            False, "status=diverged ahead_by=1 behind_by=2",
        )):
            self.assert_refused("list of changed files is empty or incomplete")
            self.status = {f"file-{number}": "added" for number in range(300)}
            self.assert_refused("list of changed files is empty or incomplete")

    def test_head_moving_during_the_proof_is_refused(self) -> None:
        self.head_after_proof = self.OFF
        self.assert_refused("moved during landed-commit proof")

    def test_enterprise_host_is_refused(self) -> None:
        reason = guard.landed_commit_evidence(
            guard.CloseRequest("o/r", 7, hostname="ghe.example"), self.query
        )
        self.assertEqual(reason, (None, "comments cannot be read on another host"))


if __name__ == "__main__":
    unittest.main()
