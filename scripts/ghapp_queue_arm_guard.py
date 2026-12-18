#!/usr/bin/env python3
"""Refuse arming or enqueuing a pull request whose live queue state makes it harmful.

Intercepted (through the App-authenticated ``ghapp`` wrapper):

* ``pr merge ... --auto``;
* plain ``pr merge <pr>`` when the PR's base branch has a merge queue (there
  a plain merge enqueues);
* ``api graphql`` documents containing ``enablePullRequestAutoMerge`` or
  ``enqueuePullRequest``, whether passed as ``-f/-F query=``, ``query=@file``
  or ``--input file``. A GraphQL body read from stdin cannot be inspected and
  is refused as ambiguous.

Each intercepted PR's live state is read with the same GraphQL shape as
``shipyard landing --pr`` and classified by the Python twin of
``src/pr_queue_state.rs``. Both implementations assert against the shared
real-response corpus in ``tests/fixtures/github/``.

Refused: ``queued``, ``armed_not_queued``, ``ejected`` with no new head since
the last removal, ``merged``, ``closed`` and anything unreadable. Allowed:
``never_armed`` and ``ejected`` after a new head.

A same-head re-enqueue is allowed only when an authority states that the
ejection does not implicate the head. There are exactly two such authorities.
GitHub is one: ``invalid_merge_commit`` says GitHub failed to build the merge
commit. The repository is the other: it may declare a batch attributor under
``[queue.attribution]`` in ``.shipyard/config.toml``, which the guard asks
about the ejecting ``merge_group`` run and which must positively certify the
head as un-implicated. With no attributor declared the guard reads nothing
extra and behaves exactly as before.

The guard deliberately does NOT infer un-implication itself from the shape of
the batch failure. "The batch failed at a non-test step, so no test failed, so
the head is innocent" is unsound: a compile error is the most common way a head
breaks a batch and produces no test-failure evidence at all. Which of a
repository's steps can be influenced by repository content is knowledge the
repository has and Shipyard does not, so Shipyard asks instead of guessing.

Shipyard's own exact-head, audited enqueue path carries an internal marker
and bypasses the guard; an operator override exists and always prints a
WARNING. Both are documented for humans in docs/ghapp-guards.md and are kept
out of refusal text. Before each of those landings Shipyard runs this file
itself with ``SHIPYARD_QUEUE_ARM_REVIEW_ONLY=1`` (see ``review_only``): the
review rule below, unchanged, and nothing else, whether or not its ``gh`` is
the ``ghapp`` wrapper. Both that switch and the internal marker are honoured
only with the one-shot nonce Shipyard issues for that exact call (the removal
guard's ``consume_nonce``); without it they are ignored and the full rules
apply.

Every queue mutation is attributed on GitHub to the same App actor whether
Shipyard or an agent issued it, so the guard records each one it judges in
``queue-arms.jsonl`` (next to the removal guard's ``queue-removals.jsonl``):
time, host, session (``CLAUDE_CODE_SESSION_ID``, else
``CODEX_COMPANION_SESSION_ID``, else ``unattributed``), repository, pull
request, head, verb and verdict. ``shipyard who --pr N`` joins those records
to the pull request's timeline. A missing session never refuses anything.

Review before arm or merge
--------------------------

An arm, an enqueue or a direct merge (``pr merge`` on a queue-less base or with
``--admin``, REST ``PUT pulls/<n>/merge``, GraphQL ``mergePullRequest``) also
needs a reviewer verdict naming the exact head, in the repositories that
require one. The protected base's ``.shipyard/config.toml`` decides when it
sets ``[auto_merge] arm_requires_head_approval``. Otherwise the repositories in
REVIEW_REQUIRED_REPOS require one. It is on unless the host opted out with a
``review-before-arm.opt-out`` record in the guards directory, written with a
reason by ``shipyard guards install --opt-out-review-before-arm`` (anything
else at that path keeps it on; the opt-out is printed on every landing and
recorded in the arms ledger). With it
off the guard reads nothing for this rule, so it is inert whatever the config
or Python. With it on, a config that cannot be read or parsed refuses rather
than loosening.

An approval does not count for the agent that posted it: ``ghapp`` stamps
each verdict comment with ``<!-- session: <host>/<session> -->``, plus
``agent: <id>`` when ``SHIPYARD_AGENT_ID`` is set, and an arm whose agent id
equals the deciding approval's is refused. A session alone never refuses:
every agent of one Claude Code team shares ``CLAUDE_CODE_SESSION_ID``, so an
arm from the approving session only warns and is flagged in the arms ledger.
An unstamped verdict, or either side without an agent id, counts exactly as
before. This is the Python twin of
src/head_approval.rs; both read the policy from the base branch, never from
the head being armed.

A verdict is the last non-blank line of a pull-request comment,
``verdict: APPROVE head:<sha>`` or ``reviewed: <sha>`` (``verdict: HOLD
head:<sha>`` holds), or a review in state APPROVED / CHANGES_REQUESTED on the
head. An adversary's ruling, ``adversarial-ruling: OK|FIX-FIRST|BLOCK
head:<sha>`` on the last line (``marker_ruling``), is stamped like a verdict
so the fleet's must-review can trust who ruled, and is never a verdict here:
``marker_verdict`` reads nothing from it, so no ruling approves or holds a
head. A counting HOLD naming the head is final for it: no APPROVE naming the
same head, from any reviewer, before or after the HOLD, counts, and an
approval does not carry from a held head; only a new head (a push) can be
approved; each APPROVE ignored this way is reported as
``excluded_approval:head held by <signer> at <comment|review> <id>``.
Otherwise the latest verdict naming the head decides. When the base config
lists ``reviewer_identities``, only those count. Otherwise an approval counts
only from the fleet App (every agent posts as it through ghapp), or from an account the base lists in ``[auto_merge]
human_reviewers`` (empty by default) whose ``author_association`` is OWNER,
MEMBER or COLLABORATOR: any agent holding the owner's own gh login could post
a human approval. Each human approval excluded this way is printed and recorded
in the arms ledger (``excluded_approvals``). A HOLD from an OWNER, MEMBER or
COLLABORATOR still counts. Never other accounts (the repositories are public),
and never a distinguishable pull-request author.

The request must bind the head it lands: ``--match-head-commit <sha>``,
``expectedHeadOid``, or REST ``sha=``, equal to the head the verdict approved.

A merge-only update of an approved head carries the approval to the new head
only when every commit since is a two-parent merge whose merged parent is on
the base, and every file the pull request changes has the same blob at the new
head as at the approved head. A file the base also changed since, or any
binary change in the pull request, needs a new verdict.

A rebase of an approved head carries the approval only on a host that turned
the rebase carry on (``SHIPYARD_REBASE_CARRY=1`` or a ``rebase-carry`` file in
the guards directory), and only when all of these hold: the pull request's
diff has the same ``git patch-id --stable`` before and after; it changes the
same files with the same status; the base touched (changed, renamed or
deleted) none of those files between the two merge bases and every one keeps
its approved blob and mode, so re-applying the approved diff gives exactly the
new tree; and no required check on the new head has concluded ``skipped`` or
``neutral`` or reused a receipt. Every carry appends a line to
``carries.jsonl`` in the guards directory.

There is no override for this rule. ``GHAPP_ALLOW_UNREVIEWED_ARM=1`` is
refused: the guard says so and appends an audit line, and the refusal stands.
``GHAPP_ALLOW_QUEUE_REARM`` does not stand in for a review either.
"""

from __future__ import annotations

import importlib.machinery
import importlib.util
import json
import os
import pathlib
import posixpath
import re
import stat
import subprocess
import sys
import time
import urllib.parse
from datetime import datetime, timedelta, timezone
from types import ModuleType
from typing import Any


ARM_MUTATIONS = ("enablepullrequestautomerge", "enqueuepullrequest")
RETRY_HAZARD_REASONS = ("failed_checks", "merge_conflict")
SAME_HEAD_REQUEUE_ALLOWED_REASONS = ("invalid_merge_commit",)
# Removal reasons a batch attributor may speak to. `merge_conflict` is absent on
# purpose: a conflict is a property of the head against its base, so it
# implicates the head no matter why the batch's checks failed.
BATCH_ATTRIBUTABLE_REASONS = ("failed_checks",)
# The only verdicts that certify a head. A verdict naming what was *not* found
# ("no test failure", "unknown") is not a certification; see the docstring.
CERTIFYING_VERDICTS = ("infrastructure", "other_pull_request")
ATTRIBUTOR_TIMEOUT_SECONDS = 120
# The ejecting run is searched by creation time around the removal, not by
# recency: on a busy queue every workflow of every failed group is its own run,
# so "the latest N failed runs" covers only the last hour or so.
MERGE_GROUP_RUN_WINDOW = timedelta(hours=6)
MERGE_GROUP_RUN_SKEW = timedelta(minutes=5)
MERGE_GROUP_RUN_PAGE = 100
MERGE_GROUP_RUN_MAX_PAGES = 3
# How much of a failed attributor's stderr a refusal quotes: enough to carry a
# traceback's final exception line, never a whole log.
ATTRIBUTOR_STDERR_TAIL_LINES = 5
ATTRIBUTOR_STDERR_TAIL_CHARS = 600
MERGE_GROUP_ANCESTRY_PROBES = 3
# Repositories that require a reviewer verdict on the exact head before arming
# when their base config does not say. Kept equal to REVIEW_REQUIRED_REPOS in
# src/head_approval.rs (a test reads both).
REVIEW_REQUIRED_REPOS = (
    "Generous-Corp/pulp",
    "Generous-Corp/vellum",
    "danielraffel/fleet-handbook",
    "danielraffel/tartci",
    "danielraffel/Shipyard",
    "danielraffel/cmux-capacity-watchdog",
    "danielraffel/fleet-ssh",
    "danielraffel/spectr",
)
FLEET_AUTHOR = "shipyard-local"
REVIEW_OVERRIDE_ENV = "GHAPP_ALLOW_UNREVIEWED_ARM"
# `1` forces review on for one process (the review-verdict status uses it);
# nothing in the environment turns it off.
HOST_ENABLE_ENV = "SHIPYARD_REVIEW_BEFORE_ARM"
# The only way off: a file in the guards directory, holding the reason.
HOST_OPT_OUT_FILE = "review-before-arm.opt-out"
# The arms ledger, the mirror of the removal guard's queue-removals.jsonl.
ARMS_LOG_ENV = "SHIPYARD_QUEUE_ARMS_LOG"
SESSION_ENVS = ("CLAUDE_CODE_SESSION_ID", "CODEX_COMPANION_SESSION_ID")
# Per-agent identity the orchestrator sets; only it can refuse a self-approval.
AGENT_ENV = "SHIPYARD_AGENT_ID"
# `1`: Shipyard asks for the review rule alone before its own landing (see
# review_only). It judges queue state itself.
REVIEW_ONLY_ENV = "SHIPYARD_QUEUE_ARM_REVIEW_ONLY"
# Which Shipyard path is landing, for the arms ledger.
CALLER_ENV = "SHIPYARD_QUEUE_ARM_CALLER"
UNATTRIBUTED = "unattributed"
# `<!-- session: <host>/<session>[ agent: <id>] -->`, stamped by ghapp on
# verdict comments: exactly the ASCII form the stamper writes, single spaces
# and printable ASCII only. Same pattern as src/head_approval.rs stamp_pattern.
_SESSION_STAMP = re.compile(
    r"<!-- session: ([!-.0-~]+)/([!-~]+?)(?: agent: ([!-~]+?))? -->")
# Anything else that reads like a stamp: other spacing or case, or Unicode
# whitespace (Shipyard#881 review: `<!--` + U+00A0 + `session:` passed ghapp's
# byte check and counted here as an m3 stamp). An App APPROVE carrying one is
# refused, never read as stamped.
_STAMP_VARIANT = re.compile(r"<!--\s*session\s*:", re.IGNORECASE)


def noncanonical_stamp(body: str) -> bool:
    """Whether ``body`` has stamp-like text that is not an exact stamp."""
    return _STAMP_VARIANT.search(_SESSION_STAMP.sub("", body)) is not None
# The rebase carry (see rebase_carry) is a separate switch, off by default.
REBASE_CARRY_ENV = "SHIPYARD_REBASE_CARRY"
REBASE_CARRY_FILE = "rebase-carry"
REBASE_CARRY_LOG = "carries.jsonl"
# Paths whose change means an approval never carries to a new head: a carry
# must never be the way a workflow, the CI contract, the guards or Shipyard's
# own arm code, or signing and release automation lands unreviewed. The base's
# `[auto_merge] carry_excluded_paths` replaces the list,
# `carry_excluded_paths_extra` adds to it, and `carry_excluded_paths_allow`
# re-includes default paths outside PROTECTED_CARRY_PATHS (see carry_paths).
# Same as src/head_approval.rs DEFAULT_CARRY_EXCLUDED_PATHS.
DEFAULT_CARRY_EXCLUDED_PATHS = (
    ".github/workflows/**",
    ".agents/contract.toml",
    ".shipyard/**",
    "tools/ci/**",
    "scripts/ghapp*",
    "src/head_approval*",
    "src/head_approval/**",
    "src/queue_arm_gate*",
    "src/auto_arm*",
    "src/auto_arm/**",
    "src/ghapp_guards*",
    "src/app/ship_cmd/auto_arm*",
    "src/app/merge_steward_cmd/native_arm*",
    "release-please-config.json",
    ".release-please-manifest.json",
    "**/*codesign*",
    "**/*notariz*",
    "**/*signing*",
)
# Default exclusions no `carry_excluded_paths_allow` entry re-includes:
# workflows, the CI contract, the carry policy itself, the guards and
# Shipyard's arm code, and signing. A `**/` name glob is enforced on every match
# (see carry_excluded) rather than when the allow list is read. Same as
# src/head_approval.rs PROTECTED_CARRY_PATHS.
PROTECTED_CARRY_PATHS = (
    ".github/workflows/**",
    ".agents/contract.toml",
    ".shipyard/config.toml",
    "tools/ci/**",
    "scripts/ghapp*",
    "src/head_approval*",
    "src/head_approval/**",
    "src/queue_arm_gate*",
    "src/auto_arm*",
    "src/auto_arm/**",
    "src/ghapp_guards*",
    "src/app/ship_cmd/auto_arm*",
    "src/app/merge_steward_cmd/native_arm*",
    "**/*codesign*",
    "**/*notariz*",
    "**/*signing*",
)
# An approval carries across at most this many base merges, and for at most
# this long after its verdict; past either, the head needs a new verdict.
MAX_CARRY_MERGES = 3
MAX_CARRY_AGE = timedelta(hours=48)
# A line in an APPROVE that keeps its approval to the exact head named.
_NO_CARRY_LINE = re.compile(r"^[ \t]*carry[ \t]*:[ \t]*no[ \t]*$", re.MULTILINE | re.IGNORECASE)
# The guards directory's override audit log.
OVERRIDES_LOG = "overrides.jsonl"
# A required check that concluded one of these on the new head did not run in full.
NOT_RUN_IN_FULL = ("skipped", "neutral")
# The annotation a job prints when it decides whether a receipt is reused.
RECEIPT_DECISION_TITLE = "shipyard-receipt-decision"
# Tier records: check runs named TIER_RECORD_PREFIX + <check>, created by the
# App the base names in `[queue] tier_record_app`, saying which test tier a run
# attempt ran. Never the Actions app, whose records a pull request job could
# PATCH, nor the fleet App every agent posts as. Same as src/deferred_tier.rs.
TIER_RECORD_PREFIX = "shipyard-test-tier/"
TIER_RECORD_SCHEMA = "shipyard-test-tier/v1"
# Optional repository-side proof that a durable reviewer claim was consumed.
# Both the queue-arm guard and the review-verdict workflow call the parser
# below, so enabling this policy cannot make the two decisions diverge.
CLAIM_RECEIPT_KEY = "reviewer_claim_receipt"
CLAIM_APP_KEY = "reviewer_claim_app"
CLAIM_RECEIPT_SCHEMA = "shipyard-reviewer-claim/v1"
ACTIONS_APP = "github-actions"
# GitHub Actions' App id is shared by every workflow and cannot be used as a
# durable reviewer authority.  A claim policy naming it is refused at parse
# time rather than silently turning the optional gate into a shared token.
SHARED_CLAIM_APP_ID = 15368
DEFERRED_TIER = "deferred"
# The log group the runner prints in "Set up job" listing the token's scopes.
TOKEN_PERMISSIONS_HEADER = "GITHUB_TOKEN Permissions"
# The workflow_dispatch input naming the pull request whose merge ref
# (refs/pull/<n>/merge) the full lane checks out.
FULL_LANE_PR_INPUT = "pr_number"
TRUSTED_ASSOCIATIONS = ("OWNER", "MEMBER", "COLLABORATOR")
# Every ``author_association`` GitHub documents. Any other value is
# unreadable: read as untrusted, a HOLD from a trusted account would be dropped.
AUTHOR_ASSOCIATIONS = frozenset({
    "COLLABORATOR", "CONTRIBUTOR", "FIRST_TIMER", "FIRST_TIME_CONTRIBUTOR", "MANNEQUIN",
    "MEMBER", "NONE", "OWNER"})
# Every ``user.type`` GitHub documents. A missing type would read the fleet
# App as a user account and drop its HOLD.
USER_TYPES = frozenset({"Bot", "Organization", "User"})
# Every pull request review state the REST API documents, exactly as it
# spells them.
REVIEW_STATES = frozenset({"APPROVED", "CHANGES_REQUESTED", "COMMENTED", "DISMISSED", "PENDING"})
# A GitHub login: alphanumerics and hyphens, at most 39 characters, starting
# with an alphanumeric; an App's bot user adds ``[bot]``, and GraphQL names
# an App ``app/<slug>``. Same as
# scripts/review_verdict_status.py LOGIN.
LOGIN = re.compile(r"(?:app/)?[A-Za-z0-9][A-Za-z0-9-]{0,38}(?:\[bot\])?")
# A commit sha as GitHub's REST API answers it: 40 lowercase hex.
API_SHA = re.compile(r"(?:[0-9a-f]{64}|[0-9a-f]{40})\Z")


def is_login(value: Any) -> bool:
    """A canonical GitHub login: a string matching ``LOGIN`` exactly (never
    empty, padded, or carrying any other character)."""
    return isinstance(value, str) and LOGIN.fullmatch(value) is not None


def in_enum(value: Any, allowed: frozenset[str]) -> bool:
    """One of ``allowed`` exactly: a string, so an unhashable value refuses
    rather than raising ``TypeError``."""
    return isinstance(value, str) and value in allowed


def is_api_sha(value: Any) -> bool:
    """A commit sha as the REST API answers it: 40 lowercase hex characters."""
    return isinstance(value, str) and API_SHA.fullmatch(value) is not None


MERGE_MUTATIONS = ("mergepullrequest",)
# Same pattern as src/head_approval.rs marker_verdict.
_MARKER = re.compile(
    r"^[ \t]*(?:reviewed:[ \t]*((?:[0-9a-f]{64}|[0-9a-f]{40}))"
    r"|verdict:[ \t]*(APPROVE|HOLD)[ \t]+head:[ \t]*((?:[0-9a-f]{64}|[0-9a-f]{40})))[ \t]*$"
)
# The adversary's ruling on the last line of an "Adversarial review" comment,
# exactly `adversarial-ruling: OK|FIX-FIRST|BLOCK head:<40 lowercase hex>`.
# verdict-session-stamp stamps it with the posting session, so the fleet's
# must-review can trust who ruled; nothing that counts approvals reads it:
# _MARKER does not match it, so marker_verdict (this guard, the review-verdict
# status, every twin) returns None for a ruling. Same pattern as the stamper's.
_RULING = re.compile(
    r"^[ \t]*adversarial-ruling:[ \t]*(OK|FIX-FIRST|BLOCK)[ \t]+head:[ \t]*((?:[0-9a-f]{64}|[0-9a-f]{40}))[ \t]*$"
)
OPERATOR_NOTE = (
    "An explicit authority override exists for operators; see docs/ghapp-guards.md."
)
REST_AUTO_MERGE_NOTE = (
    "REST pulls/<n>.auto_merge is null for every queued PR (GitHub consumes "
    "auto-merge on enqueue); never read it as 'unarmed'."
)

_TIMELINE = (
    "timelineItems(last:100,itemTypes:[PULL_REQUEST_COMMIT,HEAD_REF_FORCE_PUSHED_EVENT,"
    "ADDED_TO_MERGE_QUEUE_EVENT,REMOVED_FROM_MERGE_QUEUE_EVENT,AUTO_MERGE_ENABLED_EVENT,"
    "AUTO_MERGE_DISABLED_EVENT,MERGED_EVENT]){pageInfo{hasPreviousPage} nodes{__typename "
    "... on PullRequestCommit{commit{oid}} "
    "... on HeadRefForcePushedEvent{createdAt afterCommit{oid}} "
    "... on AddedToMergeQueueEvent{createdAt} "
    "... on RemovedFromMergeQueueEvent{createdAt reason beforeCommit{oid parents(first:3){nodes{oid}}}} "
    "... on AutoMergeEnabledEvent{createdAt} ... on AutoMergeDisabledEvent{createdAt} "
    "... on MergedEvent{createdAt}}}"
)
_PR_FIELDS = (
    "number state headRefOid headRefName isCrossRepository baseRefName isInMergeQueue mergeQueueEntry{state position} "
    "autoMergeRequest{enabledAt} repository{nameWithOwner} labels(first:100){totalCount nodes{name}} "
    + _TIMELINE
)
# Labels that keep a pull request out of admission. Mirrors
# `excluded_admission_label` in src/merge_steward.rs (a Rust test checks the
# two agree): the exact labels, plus any `PARKED/<platform>`. Compared
# case-insensitively, as GitHub compares label names.
ADMISSION_HOLD_LABELS = (
    "owner-decision",
    "superseded",
    "shipyard:hold",
    "shipyard:no-auto-merge",
)
ADMISSION_HOLD_PREFIX = "parked/"
PR_BY_NUMBER_QUERY = (
    "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name)"
    "{pullRequest(number:$number){" + _PR_FIELDS + "}}}"
)
PR_BY_ID_QUERY = "query($id:ID!){node(id:$id){... on PullRequest{" + _PR_FIELDS + "}}}"
BASE_QUEUE_QUERY = (
    "query($owner:String!,$name:String!,$base:String!){repository(owner:$owner,name:$name)"
    "{mergeQueue(branch:$base){id}}}"
)


class GuardError(RuntimeError):
    """The guard cannot prove the request is safe."""


# ---------------------------------------------------------------------------
# Request parsing: reuse the removal guard's helpers rather than a second copy.
# ---------------------------------------------------------------------------


def _load_request_parser() -> ModuleType | None:
    here = pathlib.Path(__file__).resolve().parent
    for name in ("ghapp_queue_removal_guard.py", "queue-removal-guard"):
        candidate = here / name
        if not candidate.is_file():
            continue
        loader = importlib.machinery.SourceFileLoader("_ghapp_request_parser", str(candidate))
        spec = importlib.util.spec_from_loader(loader.name, loader)
        if spec is None:
            continue
        module = importlib.util.module_from_spec(spec)
        try:
            loader.exec_module(module)
        except Exception:  # noqa: BLE001 - any failure means "parser unavailable"
            continue
        if all(
            hasattr(module, attribute)
            for attribute in ("api_target", "graphql_document", "option_values", "GuardError")
        ):
            return module
    return None


PARSER = _load_request_parser()


# ---------------------------------------------------------------------------
# Classifier: the Python twin of src/pr_queue_state.rs.
# ---------------------------------------------------------------------------


def _pull_request(response: Any) -> dict[str, Any] | None:
    if not isinstance(response, dict):
        return None
    data = response.get("data")
    if isinstance(data, dict):
        repository = data.get("repository")
        if isinstance(repository, dict) and isinstance(repository.get("pullRequest"), dict):
            return repository["pullRequest"]
        if isinstance(data.get("node"), dict):
            return data["node"]
    if "state" in response:
        return response
    return None


def _typename(node: Any) -> str:
    return node.get("__typename", "") if isinstance(node, dict) else ""


def _oid(value: Any) -> str | None:
    oid = value.get("oid") if isinstance(value, dict) else None
    return oid if isinstance(oid, str) and oid else None


def _pushed_oid(node: Any) -> str | None:
    """The commit a new-head timeline item put on the branch."""
    typename = _typename(node)
    if typename == "PullRequestCommit":
        return _oid(node.get("commit"))
    if typename == "HeadRefForcePushedEvent":
        return _oid(node.get("afterCommit"))
    return None


def _authoritative_push_oid(node: Any) -> str | None:
    """The commit a server-timestamped force-push event put on the branch."""
    if _typename(node) != "HeadRefForcePushedEvent":
        return None
    return _oid(node.get("afterCommit"))


def _removed_head(node: dict[str, Any], known: list[str]) -> str | None:
    """The head a ``RemovedFromMergeQueueEvent`` removed.

    ``beforeCommit`` is the merge-group commit the queue built; its second
    parent is the removed head. Accepted only when it is one of ``known``
    (commits this pull request is seen to have had); ``beforeCommit`` itself is
    accepted when it already is one of them.
    """
    before = node.get("beforeCommit")
    if not isinstance(before, dict):
        return None
    lowered = {oid.lower() for oid in known}
    oid = _oid(before)
    if oid and oid.lower() in lowered:
        return oid
    parents = before.get("parents")
    parent_nodes = parents.get("nodes") if isinstance(parents, dict) else None
    if not isinstance(parent_nodes, list):
        return None
    oids = [_oid(parent) for parent in parent_nodes]
    if len(oids) == 2 and oids[1] and oids[1].lower() in lowered:
        return oids[1]
    return None


def _removal_of(node: dict[str, Any], head: str) -> str:
    """Classify whether a removal names ``head``, another head, or neither."""
    before = node.get("beforeCommit")
    if not isinstance(before, dict):
        return "unattributable"
    oid = _oid(before)
    if oid and oid.lower() == head.lower():
        return "head"
    parents = before.get("parents")
    parent_nodes = parents.get("nodes") if isinstance(parents, dict) else None
    if not isinstance(parent_nodes, list):
        return "unattributable"
    oids = [_oid(parent) for parent in parent_nodes]
    if any(oid and oid.lower() == head.lower() for oid in oids):
        return "head"
    return "other" if len(oids) == 2 else "unattributable"


def _same_head_re_add(
    nodes: list[Any],
    removed_heads: list[str | None],
    removal: int,
    add: int,
    queued_head: str | None,
) -> bool | None:
    """Whether the first re-add after a hazard removal re-added the removed head.

    Decided by SHA against the next removal's head, or against ``queued_head``
    (``headRefOid`` while still queued) when no removal follows. ``None`` when
    the SHAs cannot say; the caller falls back to timeline order.
    """
    removed = removed_heads[removal]
    if removed is None:
        return None
    re_added: str | None = queued_head
    for index in range(add + 1, len(nodes)):
        if _typename(nodes[index]) == "RemovedFromMergeQueueEvent":
            re_added = removed_heads[index]
            break
    if re_added is None:
        return None
    return re_added.lower() == removed.lower()


def _new_head_since(
    nodes: list[Any],
    index: int,
    removed: str | None,
    head: str | None,
    timeline_complete: bool | None,
    evidence: tuple[Any, Any] = (None, None),
) -> tuple[bool, str]:
    """Whether ``head`` differs from the head removed at ``index``, and on what basis.

    By SHA when the removal names its head. Otherwise only a later
    server-timestamped ``HeadRefForcePushedEvent`` whose oid is ``head`` is
    accepted, only when no earlier force-push or PullRequestCommit names ``head`` and the window is
    complete (``timeline_complete is True``): in a truncated or unmeasured
    window an earlier push of ``head`` may be on an unread page. Commit
    timeline order and check-suite creation time are not push evidence. A
    normal push is accepted on an attached repository activity row
    (``_activity_push_after_removal``, basis ``activity_push_after_removal``).
    With neither, no new head is assumed, so a re-arm is refused. Mirrors
    ``new_head_since`` in ``src/pr_queue_state.rs``.
    """
    if head is None:
        return False, "no_evidence"
    if removed is not None:
        return removed.lower() != head.lower(), "removed_head_sha"
    if timeline_complete is True and _push_after_removal(nodes, index, head):
        return True, "push_after_removal"
    if _activity_push_after_removal(evidence, nodes, index, head):
        return True, "activity_push_after_removal"
    return False, "no_evidence"


def _timestamp(value: Any) -> datetime | None:
    if not isinstance(value, str):
        return None
    try:
        return datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        return None


def _push_after_removal(nodes: list[Any], index: int, head: str) -> bool:
    """Whether a later server-timestamped force-push put ``head`` on the branch."""
    # A force-push back to a head already visible before this removal (by an
    # earlier force-push or an earlier PullRequestCommit) is not a new
    # arrival; it only proves the branch was rewritten to the same SHA. A
    # PullRequestCommit's placement is author-controlled, but here it can only
    # keep the removal charged, so trusting it fails closed.
    if any(
        oid and oid.lower() == head.lower()
        for node in nodes[:index]
        if (oid := _pushed_oid(node))
    ):
        return False
    return any(
        oid and oid.lower() == head.lower()
        for node in nodes[index + 1 :]
        if (oid := _authoritative_push_oid(node))
    )


PUSH_ACTIVITY_KEY = "pushActivity"
PUSH_ACTIVITY_PAGE = 100
_ACTIVITY_CACHE: dict[tuple[str, int, str, str], Any] = {}


def _evidence(response: Any) -> tuple[Any, Any]:
    """``(pull request node, pushActivity attachment)`` of a queue response."""
    activity = response.get(PUSH_ACTIVITY_KEY) if isinstance(response, dict) else None
    return _pull_request(response), activity


def _activity_rows(
    evidence: tuple[Any, Any],
) -> list[tuple[str, str, datetime, str]] | None:
    """The attached activity rows as ``(after, activity_type, timestamp, before)``, newest first.

    ``None`` when there is no usable page: nothing attached, a fetch error, a
    fork or unknown head repository, a head ref that differs from the pull
    request's, more than one page of rows, rows out of order, or any row that
    is not a well-formed activity on ``refs/heads/<headRef>``. One bad row
    voids the page. Mirrors ``activity_rows`` in ``src/pr_queue_state.rs``.
    """
    pr, activity = evidence
    if not isinstance(activity, dict) or "error" in activity:
        return None
    if activity.get("crossRepository") is not False:
        return None
    head_ref = activity.get("headRef")
    if not isinstance(head_ref, str) or not head_ref:
        return None
    if isinstance(pr, dict):
        if pr.get("isCrossRepository") is True:
            return None
        name = pr.get("headRefName")
        if isinstance(name, str) and name != head_ref:
            return None
    rows = activity.get("rows")
    if not isinstance(rows, list) or len(rows) > PUSH_ACTIVITY_PAGE:
        return None
    full_ref = f"refs/heads/{head_ref}"
    parsed: list[tuple[str, str, datetime, str]] = []
    for row in rows:
        if not isinstance(row, dict):
            return None
        after, kind, before = row.get("after"), row.get("activity_type"), row.get("before")
        if not isinstance(after, str) or not after or not isinstance(kind, str):
            return None
        if not isinstance(before, str) or not before:
            return None
        if row.get("ref") != full_ref:
            return None
        at = _timestamp(row.get("timestamp"))
        if at is None or (parsed and parsed[-1][2] < at):
            return None
        parsed.append((after, kind, at, before))
    return parsed


def _activity_push_after_removal(
    evidence: tuple[Any, Any], nodes: list[Any], index: int, head: str
) -> bool:
    """Whether the attached activity page proves ``head`` was pushed after the removal.

    Needs a usable page that reaches back past the removal (a row strictly
    older than its ``createdAt``) and is not full unless its oldest row is
    ``branch_creation``, a first row after the removal whose ``before`` is not
    ``head``, no row at or before the removal and no
    earlier ``HeadRefForcePushedEvent`` naming ``head``, and a ``push`` or
    ``force_push`` row of ``head`` strictly later than the removal. A
    PullRequestCommit's timeline position is author-controlled and is not
    consulted. Mirrors ``activity_push_after_removal`` in
    ``src/pr_queue_state.rs``.
    """
    rows = _activity_rows(evidence)
    if rows is None or not 0 <= index < len(nodes) or not isinstance(nodes[index], dict):
        return False
    removed_at = _timestamp(nodes[index].get("createdAt"))
    if removed_at is None:
        return False
    lowered = head.lower()
    if not any(at < removed_at for _, _, at, _ in rows):
        return False
    # A full page proves nothing about older pushes unless its oldest row is
    # the branch's creation: an earlier push of the head may be on the next page.
    if len(rows) >= PUSH_ACTIVITY_PAGE and rows[-1][1] != "branch_creation":
        return False
    # The first push after the removal must move the branch off another commit.
    later = [row for row in rows if row[2] > removed_at]
    if later and later[-1][3].lower() == lowered:
        return False
    if any(at <= removed_at and after.lower() == lowered for after, _, at, _ in rows):
        return False
    if any(
        oid and oid.lower() == lowered
        for node in nodes[:index]
        if (oid := _authoritative_push_oid(node))
    ):
        return False
    return any(
        at > removed_at and after.lower() == lowered and kind in ("push", "force_push")
        for after, kind, at, _ in rows
    )


def push_activity_wanted(response: Any) -> bool:
    """Whether a removal naming no head is left that the timeline force-push rule does not settle."""
    pr = _pull_request(response)
    if pr is None:
        return False
    state = pr.get("state")
    if not isinstance(state, str) or state.upper() != "OPEN":
        return False
    head = pr.get("headRefOid")
    timeline = pr.get("timelineItems")
    nodes = timeline.get("nodes") if isinstance(timeline, dict) else None
    if not isinstance(head, str) or not head or not isinstance(nodes, list):
        return False
    page_info = timeline.get("pageInfo")
    has_previous = page_info.get("hasPreviousPage") if isinstance(page_info, dict) else None
    complete = (not has_previous) if isinstance(has_previous, bool) else None
    known = [oid for oid in (_pushed_oid(node) for node in nodes) if oid] + [head]
    for index, node in enumerate(nodes):
        if _typename(node) != "RemovedFromMergeQueueEvent":
            continue
        reason = node.get("reason")
        if isinstance(reason, str) and reason.lower() == "merged":
            continue
        if _removal_of(node, head) != "unattributable" and _removed_head(node, known) is not None:
            continue
        if complete is True and _push_after_removal(nodes, index, head):
            continue
        return True
    return False


def push_activity_path(repo: str, head_ref: str) -> str | None:
    """The one activity page's REST path, or ``None`` for a name that would need escaping."""
    plain = re.compile(r"[A-Za-z0-9._/-]+")
    if not plain.fullmatch(repo or "") or not plain.fullmatch(head_ref or ""):
        return None
    return f"repos/{repo}/activity?ref=refs/heads/{head_ref}&per_page={PUSH_ACTIVITY_PAGE}"


def attach_push_activity(response: Any, repo: str | None, fetch: Any) -> Any:
    """``response`` with the head branch's activity page under ``PUSH_ACTIVITY_KEY``.

    Read only when ``push_activity_wanted``; one page per (pull request, head)
    for this process. ``fetch(path)`` is the App-token REST read; it raises
    ``GuardError`` on a failed or non-2xx read. A fork head, an unreadable head
    ref, a fetch error or a body that is not a list attaches ``{"error": ...}``,
    which the classifier reads as no evidence. Mirrors
    ``attach_push_activity`` in ``src/pr_queue_state.rs``.
    """
    if not isinstance(response, dict) or PUSH_ACTIVITY_KEY in response:
        return response
    if not push_activity_wanted(response):
        return response
    pr = _pull_request(response) or {}
    attachment: Any
    head_ref, number, head = pr.get("headRefName"), pr.get("number"), pr.get("headRefOid")
    if pr.get("isCrossRepository") is not False:
        attachment = {"error": "the head is not proven to be in the base repository"}
    elif not isinstance(head_ref, str) or not isinstance(number, int) or not isinstance(head, str):
        attachment = {"error": "headRefName, number or headRefOid is missing"}
    elif not isinstance(repo, str) or (path := push_activity_path(repo, head_ref)) is None:
        attachment = {"error": "the repository or head ref name cannot be put in a query string"}
    else:
        key = (repo.lower(), number, head.lower(), head_ref)
        if key in _ACTIVITY_CACHE:
            attachment = _ACTIVITY_CACHE[key]
        else:
            try:
                rows = fetch(path)
            except GuardError as error:
                attachment = {"error": f"the activity page is unreadable: {error}"}
            else:
                attachment = (
                    {"headRef": head_ref, "crossRepository": False, "rows": rows}
                    if isinstance(rows, list)
                    else {"error": "the activity page is not a JSON array"}
                )
            _ACTIVITY_CACHE[key] = attachment
    return {**response, PUSH_ACTIVITY_KEY: attachment}


def _ejections_of_head(
    nodes: list[Any],
    removed_heads: list[str | None],
    head: str | None,
    timeline_complete: bool | None,
    evidence: tuple[Any, Any] = (None, None),
) -> int:
    """``failed_checks`` / ``merge_conflict`` removals of ``head``.

    A removal that names its head counts when that head is ``head``; one that
    names none counts unless a later server-timestamped force-push proves that
    it predates the current head, and that proof needs a complete timeline
    (``hasPreviousPage: false``): in a truncated or unmeasured window an
    earlier push of the same head may be on an unread page. An attached
    repository activity push row of the head after the removal
    (``_activity_push_after_removal``) also clears it. Mirrors
    ``PrQueueReport::ejections_of_current_head``.
    """
    if head is None:
        return 0
    count = 0
    for index, node in enumerate(nodes):
        if _typename(node) != "RemovedFromMergeQueueEvent":
            continue
        reason = node.get("reason") if isinstance(node.get("reason"), str) else ""
        if reason.lower() not in RETRY_HAZARD_REASONS:
            continue
        removal_kind = _removal_of(node, head)
        if removal_kind == "head":
            charged = True
        elif removal_kind == "other":
            charged = False
        else:
            charged = not (
                (timeline_complete is True and _push_after_removal(nodes, index, head))
                or _activity_push_after_removal(evidence, nodes, index, head)
            )
        if charged:
            count += 1
    return count


def classify_pr_queue_state(response: Any) -> dict[str, Any]:
    """Classify a GraphQL pull-request response. Unreadable input is ``unknown``."""
    errors = response.get("errors") if isinstance(response, dict) else None
    if isinstance(errors, list) and errors:
        messages = "; ".join(
            str(error.get("message")) for error in errors if isinstance(error, dict)
        )
        return {"class": "unknown", "detail": f"GraphQL errors: {messages}"}
    pr = _pull_request(response)
    if pr is None:
        return {"class": "unknown", "detail": "response carries no pull request object"}
    state = pr.get("state")
    if not isinstance(state, str):
        return {"class": "unknown", "detail": "state is missing"}
    in_queue = pr.get("isInMergeQueue")
    if not isinstance(in_queue, bool):
        return {"class": "unknown", "detail": "isInMergeQueue is missing"}
    timeline = pr.get("timelineItems")
    nodes = timeline.get("nodes") if isinstance(timeline, dict) else None
    if not isinstance(nodes, list):
        return {"class": "unknown", "detail": "timelineItems.nodes is missing"}
    page_info = timeline.get("pageInfo") if isinstance(timeline, dict) else None
    has_previous = page_info.get("hasPreviousPage") if isinstance(page_info, dict) else None
    timeline_complete = (not has_previous) if isinstance(has_previous, bool) else None

    head = pr.get("headRefOid")
    head = head if isinstance(head, str) and head else None
    evidence = _evidence(response)
    # Every commit this pull request is seen to have had: a removed head read
    # off a merge-group commit is trusted only when it is one of these.
    known_heads = [oid for oid in (_pushed_oid(node) for node in nodes) if oid]
    if head:
        known_heads.append(head)
    removed_heads = [
        _removed_head(node, known_heads) if _typename(node) == "RemovedFromMergeQueueEvent" else None
        for node in nodes
    ]

    requeues = 0
    # The hazard removal awaiting its first re-add, and whether a push has
    # followed it in timeline order (the fallback when SHAs cannot decide).
    hazard_pending: tuple[int, bool] | None = None
    last_removal: tuple[int, str, str | None] | None = None
    last_new_head: int | None = None
    for index, node in enumerate(nodes):
        typename = _typename(node)
        if typename in ("PullRequestCommit", "HeadRefForcePushedEvent"):
            if _authoritative_push_oid(node) is not None and hazard_pending is not None:
                hazard_pending = (hazard_pending[0], True)
            last_new_head = index
        elif typename == "RemovedFromMergeQueueEvent":
            reason = node.get("reason") if isinstance(node.get("reason"), str) else "UNKNOWN"
            hazard_pending = (index, False) if reason.lower() in RETRY_HAZARD_REASONS else None
            at = node.get("createdAt") if isinstance(node.get("createdAt"), str) else None
            last_removal = (index, reason, at)
        elif typename == "AddedToMergeQueueEvent":
            if hazard_pending is not None:
                removal, pushed = hazard_pending
                same = _same_head_re_add(
                    nodes, removed_heads, removal, index, head if in_queue else None
                )
                if (not pushed) if same is None else same:
                    requeues += 1
            hazard_pending = None

    last_ejection = None
    if last_removal is not None and last_removal[1].lower() != "merged":
        index, reason, at = last_removal
        removed = removed_heads[index]
        new_head_since, basis = _new_head_since(
            nodes, index, removed, head, timeline_complete, evidence
        )
        last_ejection = {
            "reason": reason,
            "at": at,
            "new_head_since": new_head_since,
            "removed_head": removed,
            "new_head_basis": basis,
            "merge_group_commit": _oid(nodes[index].get("beforeCommit")),
        }

    entry = pr.get("mergeQueueEntry") if isinstance(pr.get("mergeQueueEntry"), dict) else None
    auto_merge = (
        pr.get("autoMergeRequest") if isinstance(pr.get("autoMergeRequest"), dict) else None
    )
    repository = pr.get("repository")
    result: dict[str, Any] = {
        "pr": pr.get("number"),
        "head": head,
        "repo": repository.get("nameWithOwner") if isinstance(repository, dict) else None,
        "requeues_without_new_head": requeues,
        "ejections_of_current_head": _ejections_of_head(
            nodes, removed_heads, head, timeline_complete, evidence
        ),
        "last_ejection": last_ejection,
        "timeline_complete": timeline_complete,
    }
    upper = state.upper()
    if upper == "MERGED":
        result["class"] = "merged"
    elif upper == "CLOSED":
        result["class"] = "closed"
    elif upper != "OPEN":
        result.update({"class": "unknown", "detail": f"unrecognized pull request state {state}"})
    elif in_queue:
        result.update(
            {
                "class": "queued",
                "entry_state": entry.get("state") if entry else None,
                "position": entry.get("position") if entry else None,
            }
        )
    elif auto_merge is not None:
        result.update({"class": "armed_not_queued", "enabled_at": auto_merge.get("enabledAt")})
    elif last_ejection is not None:
        result.update(
            {
                "class": "ejected",
                "reason": last_ejection["reason"],
                "at": last_ejection["at"],
                "new_head_since_removal": last_ejection["new_head_since"],
            }
        )
    elif timeline_complete is False and last_removal is None and last_new_head is None:
        # A truncated window with no removal and no new head could be hiding an
        # older same-head ejection; that is not "never armed".
        result.update(
            {
                "class": "unknown",
                "detail": "timelineItems window is truncated and contains no queue removal and "
                "no new head, so an older ejection of this head cannot be ruled out",
            }
        )
    else:
        result["class"] = "never_armed"
    return result


def decide(
    classification: dict[str, Any],
    attribution: dict[str, Any] | None = None,
    environment: dict[str, Any] | None = None,
) -> tuple[bool, str]:
    """Return ``(allowed, message)`` for one classified pull request.

    ``attribution`` is a repository batch attributor's verdict about the run
    that ejected this pull request, or ``None`` when no attributor is declared,
    the ejecting run could not be resolved, or the verdict did not certify. Only
    a verdict whose ``certified`` is exactly ``True`` can turn a same-head
    refusal into an allow; every other value leaves the refusal in place.

    ``environment`` is :func:`assess_environment_requeue`'s verdict, or
    ``None`` when it does not apply. Only ``allowed`` exactly ``True`` turns a
    same-head ``failed_checks`` refusal into an allow; otherwise its reason is
    appended to the refusal so the caller sees why the one environment
    re-enqueue was not available.

    Refusal text names the correct path only. Override mechanisms are
    documented for operators in docs/ghapp-guards.md and deliberately not
    spelled out here, where an agent would read them as the next step.
    """
    number = classification.get("pr", "?")
    label = f"PR #{number}"
    land = f"`shipyard ship --pr {number}`"
    klass = classification.get("class")
    reason = str(classification.get("reason") or "unknown")
    at = classification.get("at") or "an unknown time"
    if klass == "never_armed":
        return True, f"{label} is not armed and not queued"
    if klass == "ejected" and classification.get("new_head_since_removal"):
        return True, f"{label} was removed ({reason}) and has a new head since"
    if klass == "ejected" and reason.lower() in SAME_HEAD_REQUEUE_ALLOWED_REASONS:
        return True, f"{label} was removed ({reason}); GitHub-side, nothing against this head"
    if klass == "queued":
        position = classification.get("position")
        where = f" at position {position}" if position is not None else ""
        return False, (
            f"{label} is already in the merge queue{where}; nothing to do. "
            "REST auto_merge=null is expected: " + REST_AUTO_MERGE_NOTE
        )
    if klass == "armed_not_queued":
        since = classification.get("enabled_at") or "an unknown time"
        return False, (
            f"{label} is already armed since {since}; the queue will pick it up. Nothing to do."
        )
    if klass == "ejected" and reason.lower() in RETRY_HAZARD_REASONS:
        certified = bool(attribution and attribution.get("certified") is True)
        if certified and reason.lower() in BATCH_ATTRIBUTABLE_REASONS:
            return True, (
                f"{label} was ejected for {reason} at {at}, and this repository's batch "
                f"attributor certified the ejecting batch against this head: "
                f"{attribution.get('detail', 'no detail given')}"
            )
        if (
            environment
            and environment.get("allowed") is True
            and reason.lower() == "failed_checks"
        ):
            return True, (
                f"{label} was ejected for {reason} at {at} by an environment failure or an "
                f"interruption, and this re-enqueue is allowed: {environment.get('reason')}. "
                + "; ".join(_describe_step(step) for step in environment.get("evidence") or [])
            )
        note = f" {attribution['detail']}" if attribution and attribution.get("detail") else ""
        if environment and environment.get("reason"):
            note += f" Environment re-enqueue refused: {environment['reason']}."
        return False, (
            f"{label} was ejected for {reason} at {at}; re-enqueuing the same head under "
            f"ALLGREEN fails its batch-mates. Push a fix first, then {land}. If the batch "
            f"failed on infrastructure rather than this head, give it a new head with "
            f"`gh pr update-branch {number}` (branch-refresh-guard allows that for a head the "
            f"queue removed) and then {land}.{note}"
        )
    if klass == "ejected":
        return False, (
            f"{label} was removed from the queue ({reason}) at {at} and the head has not "
            f"changed; confirm with whoever dequeued it, then give it a new head (a fix, or "
            f"`gh pr update-branch {number}`, which branch-refresh-guard allows for a head the "
            f"queue removed) and land it with {land}."
        )
    if klass in ("merged", "closed"):
        return False, f"{label} is {klass}; there is nothing to arm"
    return False, (
        f"{label} merge-queue state could not be determined "
        f"({classification.get('detail', 'unknown')}); refusing to arm blind"
    )


# ---------------------------------------------------------------------------
# Review before arm: the twin of src/head_approval.rs.
# ---------------------------------------------------------------------------


def _normalized_login(login: str) -> str:
    login = login[len("app/"):] if login.startswith("app/") else login
    login = login[: -len("[bot]")] if login.endswith("[bot]") else login
    return login.lower()


def marker_verdict(body: str) -> tuple[str, str] | None:
    """``(APPROVE|HOLD, head)`` from a comment's last non-blank line."""
    lines = [line for line in body.splitlines() if line.strip()]
    if not lines:
        return None
    match = _MARKER.match(lines[-1])
    if match is None:
        return None
    if match.group(1):
        return "APPROVE", match.group(1)
    return match.group(2), match.group(3)


def marker_ruling(body: str) -> tuple[str, str] | None:
    """``(OK|FIX-FIRST|BLOCK, head)`` from a comment's last non-blank line.

    Never an approval and never a HOLD: ``marker_verdict`` returns ``None``
    for the same body. The stamper stamps a body this reads, so the fleet's
    must-review can trust who ruled."""
    lines = [line for line in body.splitlines() if line.strip()]
    match = _RULING.match(lines[-1]) if lines else None
    return (match.group(1), match.group(2)) if match else None


def valid_opt_out() -> str | None:
    """The reason of this host's opt-out, or ``None`` when there is no valid one.

    Only a regular file holding the JSON ``shipyard guards install
    --opt-out-review-before-arm`` writes, with a non-empty ``reason``, ``at``
    and ``by``, counts. A directory, an empty or hand-made file, or garbage
    leaves review on (and ``guards status`` fails on it). The Rust twin is
    ``head_approval::read_opt_out``.
    """
    path = _guards_dir() / HOST_OPT_OUT_FILE
    try:
        if not path.is_file():
            return None
        record = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if not isinstance(record, dict):
        return None
    fields = [record.get(key) for key in ("reason", "at", "by")]
    if not all(isinstance(value, str) and value.strip() for value in fields):
        return None
    return fields[0].strip()


def host_review_default() -> bool:
    """Whether this host applies REVIEW_REQUIRED_REPOS: on unless the guards
    directory holds a valid opt-out (see ``valid_opt_out``)."""
    if os.environ.get(HOST_ENABLE_ENV) == "1":
        return True
    return valid_opt_out() is None


def opt_out_reason() -> str:
    """The recorded reason of this host's opt-out, for messages and the ledger."""
    return valid_opt_out() or "no valid opt-out"


def host_name() -> str:
    import socket
    return socket.gethostname().split(".")[0] or "unknown-host"


def session_id() -> str:
    """This process's agent session, or ``unattributed``; never an error."""
    for name in SESSION_ENVS:
        value = os.environ.get(name, "").strip()
        if value:
            return value
    return UNATTRIBUTED


def agent_id() -> str | None:
    """This process's per-agent id (``SHIPYARD_AGENT_ID``), when set."""
    return os.environ.get(AGENT_ENV, "").strip() or None


def stamped_session(body: Any) -> str | None:
    """The session a verdict comment was stamped with, if any."""
    if not isinstance(body, str):
        return None
    found = _SESSION_STAMP.findall(body)
    return found[-1][1] if found else None


def stamped_agent(body: Any) -> str | None:
    """The agent id a verdict comment was stamped with, if any."""
    if not isinstance(body, str):
        return None
    found = _SESSION_STAMP.findall(body)
    return (found[-1][2] or None) if found else None


def stamped_identity(body: Any) -> str | None:
    """The provider-neutral ``host agent:id`` identity in a ghapp stamp."""
    if not isinstance(body, str):
        return None
    found = _SESSION_STAMP.findall(body)
    if not found or not found[-1][2]:
        return None
    host, _session, agent = found[-1]
    return f"{host} agent:{agent}".lower()


def writer_identity() -> dict[str, str]:
    """``session`` (and ``agent`` when set) for every row a guard writes, so a
    row says which process wrote it."""
    agent = agent_id()
    return {"session": session_id(), **({"agent": agent} if agent else {})}


def arms_log_path() -> pathlib.Path:
    configured = os.environ.get(ARMS_LOG_ENV)
    if configured:
        return pathlib.Path(configured)
    state = os.environ.get("XDG_STATE_HOME") or str(pathlib.Path.home() / ".local" / "state")
    return pathlib.Path(state) / "shipyard" / "queue-arms.jsonl"


def record_arms(targets: list[dict[str, Any]] | None, repo: str | None, verdict: str,
                review: str) -> None:
    """Append one ledger entry per judged target. Never raises: the ledger
    attributes landings, it does not gate them."""
    if not targets:
        return
    try:
        path = arms_log_path()
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("a", encoding="utf-8") as log:
            for target in targets:
                log.write(json.dumps({
                    "at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
                    "host": host_name(),
                    "session": session_id(),
                    "repo": target.get("repo") or repo,
                    "pr": target.get("pr"),
                    "head": target.get("head"),
                    "verb": target.get("action", "arm"),
                    "verdict": verdict,
                    "review": review,
                    **({"agent": agent_id()} if agent_id() else {}),
                    **({"same_session_approval": True}
                       if target.get("same_session_approval") else {}),
                    **({"excluded_approvals": target["excluded_approvals"]}
                       if target.get("excluded_approvals") else {}),
                    **({"node": target["node"]} if target.get("node") else {}),
                    **_approval_fields(target.get("approval")),
                    **({"caller": os.environ[CALLER_ENV]} if os.environ.get(CALLER_ENV) else {}),
                }, sort_keys=True) + "\n")
    except OSError as error:
        print(f"queue-arm-guard: note: the arms ledger was not written: {error}", file=sys.stderr)


def _approval_fields(approval: Any) -> dict[str, Any]:
    """The deciding verdict's comment id and signer, for the arms ledger."""
    if not isinstance(approval, dict):
        return {}
    return {key: approval[key] for key in ("verdict_comment_id", "verdict_review_id", "signer",
                                           "approved_head")
            if approval.get(key) is not None}


def _guards_dir() -> pathlib.Path:
    return pathlib.Path(
        os.environ.get("SHIPYARD_GHAPP_GUARDS_DIR")
        or pathlib.Path.home() / ".config" / "shipyard" / "guards"
    )


# `[auto_merge]` keys choosing what authorizes a head; same as
# src/head_approval/guard.rs. `approval_source = "guard"` takes authorization
# from the fleet trust root's admission check run, posted by its own App,
# which no agent holds; "comments" (the default) is the transition fallback.
APPROVAL_SOURCE_KEY = "approval_source"
GUARD_CHECK_KEY = "guard_admission_check"
GUARD_APP_ID_KEY = "guard_app_id"
DEFAULT_GUARD_CHECK = "fleet-guard/admission"
# Guards-directory file that makes this host refuse comment-mode policies.
HOST_REQUIRE_GUARD_FILE = "require-guard-admission"
SHARED_ADMISSION_SLUGS = frozenset({"github-actions", "shipyard-local"})


def approval_source(section: dict[str, Any]) -> dict[str, Any]:
    """``{"source": "comments"}``, ``{"source": "guard", "check", "app_id"}``, or
    ``{"source": "misconfigured", "detail"}``. A base that asks for guard mode
    with unusable settings is refused, never judged by comments."""
    value = section.get(APPROVAL_SOURCE_KEY)
    if value is None or value == "comments":
        return {"source": "comments"}
    if value != "guard":
        return {"source": "misconfigured",
                "detail": f"[auto_merge] {APPROVAL_SOURCE_KEY} must be \"guard\" or "
                          f"\"comments\", not {value!r}"}
    app_id = section.get(GUARD_APP_ID_KEY)
    if type(app_id) is not int or app_id <= 0:
        return {"source": "misconfigured",
                "detail": f"[auto_merge] {APPROVAL_SOURCE_KEY} = \"guard\" needs a positive "
                          f"{GUARD_APP_ID_KEY}, not {app_id!r}"}
    if app_id == SHARED_CLAIM_APP_ID:
        return {"source": "misconfigured",
                "detail": f"[auto_merge] {GUARD_APP_ID_KEY} may not be GitHub Actions "
                          f"({SHARED_CLAIM_APP_ID}): any workflow can post as it"}
    check = section.get(GUARD_CHECK_KEY, DEFAULT_GUARD_CHECK)
    if not isinstance(check, str) or not check.strip():
        return {"source": "misconfigured",
                "detail": f"[auto_merge] {GUARD_CHECK_KEY} must be a non-empty check name"}
    return {"source": "guard", "check": check.strip(), "app_id": app_id}


def host_requires_guard() -> bool:
    """Whether this host refuses comment-mode policies (a
    ``require-guard-admission`` file in the guards directory)."""
    return (_guards_dir() / HOST_REQUIRE_GUARD_FILE).is_file()


def _admission_record(run: dict[str, Any], head: str) -> tuple[str, str] | str:
    """``(policy_sha, classification)`` when the run's ``external_id`` binds
    ``head``, else why it does not."""
    raw = run.get("external_id")
    if not isinstance(raw, str) or not raw.strip():
        return "no external_id"
    try:
        record = json.loads(raw)
    except json.JSONDecodeError as error:
        return f"external_id is not JSON: {error}"
    if not isinstance(record, dict):
        return "external_id is not an object"
    bound = record.get("head_sha")
    if not isinstance(bound, str) or bound.strip().lower() != head.lower():
        return "external_id names another head"
    policy_sha = record.get("policy_sha")
    if not (isinstance(policy_sha, str) and re.fullmatch(r"(?:[0-9a-f]{64}|[0-9a-f]{40})", policy_sha.strip())):
        return "external_id has no full policy_sha"
    classification = record.get("classification")
    if not isinstance(classification, str) or not classification.strip():
        return "external_id has no classification"
    return policy_sha.strip().lower(), classification.strip()


def judge_admission(runs: list[dict[str, Any]], head: str, check: str, app_id: int,
                    notes: list[str]) -> tuple[str, str, dict[str, Any] | None]:
    """``(state, why, approval)`` for ``head`` from its check runs: state is
    ``admitted``, ``waiting`` or ``refused``. Only runs named ``check`` on
    ``head`` from App ``app_id`` count, and the newest (highest id) decides.
    Same rule as src/head_approval/guard.rs ``judge``."""
    counting: list[dict[str, Any]] = []
    for run in runs:
        if run.get("name") != check:
            continue
        app = run.get("app") if isinstance(run.get("app"), dict) else {}
        run_id = run.get("id")
        if app.get("id") != app_id or app.get("slug") in SHARED_ADMISSION_SLUGS:
            notes.append(f"excluded_admission:run {run_id} from app {app.get('id')} "
                         f"({app.get('slug')})")
            continue
        if str(run.get("head_sha") or "").lower() != head.lower():
            notes.append(f"excluded_admission:run {run_id} is on another head")
            continue
        counting.append(run)
    if not counting:
        return "waiting", f"no `{check}` check run from App {app_id} on this head yet", None
    run = max(counting, key=lambda item: item.get("id") if isinstance(item.get("id"), int) else 0)
    run_id = run.get("id")
    if str(run.get("status") or "").lower() != "completed":
        return "waiting", f"`{check}` run {run_id} has not completed", None
    conclusion = str(run.get("conclusion") or "none").lower()
    if conclusion != "success":
        return "refused", f"`{check}` run {run_id} concluded {conclusion}", None
    record = _admission_record(run, head)
    if isinstance(record, str):
        notes.append(f"excluded_admission:run {run_id}: {record}")
        return "waiting", f"`{check}` run {run_id} does not bind this head ({record})", None
    policy_sha, classification = record
    return "admitted", (f"`{check}` admission (run {run_id}, {classification}, policy "
                        f"{policy_sha[:12]})"), {
        "approved_head": head.lower(), "admission_check": check, "admission_app_id": app_id,
        "admission_run_id": run_id, "policy_sha": policy_sha, "classification": classification}


def admission_gate(repo: str, number: int, head: str, source: dict[str, Any],
                   classification: dict[str, Any]) -> tuple[bool, str, dict[str, Any] | None] | None:
    """The gate under a non-comment policy, or ``None`` when comments decide.
    Reads only the head's admission check runs; no comment or review counts."""
    label = f"PR #{number}"
    read = (f"ghapp api 'repos/{repo}/commits/{head}/check-runs?check_name="
            f"{source.get('check', DEFAULT_GUARD_CHECK)}'")
    if source["source"] == "comments":
        if not host_requires_guard():
            return None
        why = (f"this host requires fleet-guard admission ({HOST_REQUIRE_GUARD_FILE}), but the "
               f"base's [auto_merge] {APPROVAL_SOURCE_KEY} selects comments")
        return False, f"{label} ({repo}): {why}", review_fix(
            "admission_missing", why, repo, number, head, read, False)
    if source["source"] == "misconfigured":
        return False, f"{label} ({repo}): {source['detail']}", review_fix(
            "admission_missing", source["detail"], repo, number, head, read, False)
    check, app_id = source["check"], source["app_id"]
    try:
        runs = _rest_check_runs(repo, head, check)
    except GuardError as error:
        why = f"its admission check cannot be read ({error})"
        return False, f"{label} ({repo}): {why}", review_fix(
            "unreadable", why, repo, number, head, read, True)
    notes: list[str] = []
    state, why, approval = judge_admission(runs, head, check, app_id, notes)
    if notes:
        classification["excluded_admissions"] = notes
    if state == "admitted":
        classification["approval"] = approval
        return True, f"{label} ({repo}): {why}", None
    cause = "admission_missing" if state == "waiting" else "admission_refused"
    return False, (f"{label} ({repo}): not admitted: {why}. This base takes authorization "
                   "from the fleet admission check only; reviewer comments do not count"), \
        review_fix(cause, why, repo, number, head, read, state == "waiting")


def _rest_check_runs(repo: str, head: str, check: str) -> list[dict[str, Any]]:
    value = run_real_gh(["api", "--paginate", "--slurp",
                         f"repos/{repo}/commits/{head}/check-runs?check_name="
                         f"{urllib.parse.quote(check, safe='')}&filter=all&per_page=100"])
    pages = value if isinstance(value, list) else [value]
    runs: list[dict[str, Any]] = []
    for page in pages:
        rows = page.get("check_runs") if isinstance(page, dict) else None
        if not isinstance(rows, list):
            raise GuardError("check-runs did not answer a check_runs list")
        runs.extend(row for row in rows if isinstance(row, dict))
    return runs


# ---------------------------------------------------------------------------
# Review items: exceptions a base's own guard leaves for the reviewer.
# ---------------------------------------------------------------------------

# `[auto_merge]` keys. Both unset is off: nothing below is read. A base that
# sets one sets both, or every head is refused.
REVIEW_ITEMS_CHECK_KEY = "review_items_check"
REVIEW_ITEMS_WORKFLOW_KEY = "review_items_workflow"
# The only event whose run is trusted: ``pull_request_target`` always runs the
# default branch's definition of the workflow, never the pull request's.
REVIEW_ITEMS_EVENT = "pull_request_target"
# The one annotation on the items job's own check run that lists the items.
REVIEW_ITEMS_TITLE = "review-items"
_REVIEW_ITEM_LINE = re.compile(r"review-item: ([a-z][a-z0-9-]*:\S{1,240})")
_REVIEW_ITEMS_COUNT = re.compile(r"review-items-count: (0|[1-9][0-9]{0,3})")
# One line of the accept trailer: exactly this, from column 0, nothing else on the line.
_ACCEPT_TRAILER_LINE = re.compile(r"accept-review-item: (\S+)")
_WORKFLOW_PATH = re.compile(r"\.github/workflows/[A-Za-z0-9._-]+\.ya?ml")
_CHECK_RUN_URL = re.compile(r"https://api\.github\.com/repos/([^/]+/[^/]+)/check-runs/([0-9]+)")
# Set by _review_gate once the policy and the verdicts are read, for
# _review_items_checked; cleared by review_gate.
REVIEW_CONTEXT: dict[str, Any] = {}
# One read per head and policy in a process: the status judges every open
# pull request sharing a head, and their items are the same.
_REVIEW_ITEMS_CACHE: dict[tuple[str, str, str, str], tuple[str, Any]] = {}


def review_items_policy(section: dict[str, Any]) -> dict[str, str] | None:
    """``{"check", "workflow"}`` from ``[auto_merge]``, ``None`` when off, or
    ``{"error"}`` for a half or malformed setting, which refuses every head
    (``_review_items_checked``): a base that asks for review items is never
    judged without them. Only the gate refuses; posting a verdict does not."""
    try:
        return _review_items_policy(section)
    except GuardError as error:
        return {"error": str(error)}


def _review_items_policy(section: dict[str, Any]) -> dict[str, str] | None:
    check = section.get(REVIEW_ITEMS_CHECK_KEY)
    workflow = section.get(REVIEW_ITEMS_WORKFLOW_KEY)
    if check is None and workflow is None:
        return None
    if not (isinstance(check, str) and check.strip() and check == check.strip()
            and len(check) <= 255):
        raise GuardError(f"the base's .shipyard/config.toml [auto_merge] {REVIEW_ITEMS_CHECK_KEY} "
                         f"must be the items job's check-run name, not {check!r}")
    if not (isinstance(workflow, str) and _WORKFLOW_PATH.fullmatch(workflow)):
        raise GuardError(f"the base's .shipyard/config.toml [auto_merge] "
                         f"{REVIEW_ITEMS_WORKFLOW_KEY} must name the workflow file that posts "
                         f"`{check}` (for example \".github/workflows/review-items.yml\"), not "
                         f"{workflow!r}: any workflow can post a check run of that name")
    return {"check": check, "workflow": workflow}


def parse_review_items(message: Any) -> list[str] | str:
    """The ids an items annotation lists, or why it is malformed.

    Every non-blank line is ``review-item: <id>`` or the one
    ``review-items-count: <n>`` line, and ``n`` is the number of ids, so a
    truncated or appended list never reads as a shorter one."""
    if not isinstance(message, str):
        return "its message is not text"
    items: list[str] = []
    counts: list[int] = []
    for line in message.splitlines():
        line = line.strip()
        if not line:
            continue
        item = _REVIEW_ITEM_LINE.fullmatch(line)
        count = _REVIEW_ITEMS_COUNT.fullmatch(line)
        if item is not None:
            if item.group(1) in items:
                return f"it lists {item.group(1)} twice"
            items.append(item.group(1))
        elif count is not None:
            counts.append(int(count.group(1)))
        else:
            return f"line {line[:80]!r} is neither `review-item: <id>` nor `review-items-count: <n>`"
    if len(counts) != 1:
        return f"it has {len(counts)} `review-items-count:` lines, not exactly one"
    if counts[0] != len(items):
        return f"it counts {counts[0]} items but lists {len(items)}"
    return items


def _text(value: Any) -> bool:
    return isinstance(value, str)


def _sha(value: Any) -> bool:
    return isinstance(value, str) and re.fullmatch(r"(?:[0-9a-f]{64}|[0-9a-f]{40})", value) is not None


def _optional_text(value: Any) -> bool:
    return value is None or isinstance(value, str)


def _row_id(value: Any) -> bool:
    return is_number_id(value)


# Every field each row of a listing must carry, well typed, before any row is filtered: a row
# that cannot be read could be the one that decides, so it makes the whole listing unreadable.
RUN_FIELDS = {"id": _row_id, "name": _text, "path": _text, "event": _text, "head_sha": _sha,
              "status": _text, "conclusion": _optional_text}
JOB_FIELDS = {"id": _row_id, "name": _text, "run_id": _row_id, "head_sha": _sha, "status": _text,
              "conclusion": _optional_text, "check_run_url": _text}
ANNOTATION_FIELDS = {"title": _optional_text, "message": _optional_text, "annotation_level": _text}


def _bad_row(row: Any, fields: dict[str, Any]) -> str | None:
    """Why a listing row is unreadable, or ``None``."""
    if not isinstance(row, dict):
        return "a row is not an object"
    for name, valid in fields.items():
        if name not in row or not valid(row[name]):
            return f"a row has no well-typed {name} ({row.get(name)!r:.40})"
    return None


def _listing(path: str, key: str, what: str, fields: dict[str, Any]) -> list[dict[str, Any]]:
    """Every row of a paginated ``{total_count, <key>: [...]}`` listing, each validated against
    ``fields`` before anything filters it, or ``GuardError``. The pages must agree on
    ``total_count``, the row ids must be unique, and the number of distinct ids must equal it: a
    repeated row cannot stand in for a missing one, which could be the one that decides."""
    value = run_real_gh(["api", "--paginate", "--slurp", path])
    pages = value if isinstance(value, list) else [value]
    rows: list[dict[str, Any]] = []
    totals = set()
    for page in pages:
        listed = page.get(key) if isinstance(page, dict) else None
        count = page.get("total_count") if isinstance(page, dict) else None
        if not isinstance(listed, list) or type(count) is not int or count < 0:
            raise GuardError(f"{what} are unreadable")
        for row in listed:
            bad = _bad_row(row, fields)
            if bad is not None:
                raise GuardError(f"{what} are unreadable: {bad}")
        rows.extend(listed)
        totals.add(count)
    if len(totals) != 1:
        raise GuardError(f"{what} are unreadable: the pages disagree on total_count {sorted(totals)}")
    total = totals.pop()
    ids = [row["id"] for row in rows]
    if len(set(ids)) != len(ids):
        raise GuardError(f"{what} are unreadable: a row id repeats")
    if len(ids) != total:
        raise GuardError(f"{what} are incomplete: {len(ids)} distinct rows for total_count {total}")
    return rows


def read_review_items(repo: str, head: str, items: dict[str, str]) -> tuple[str, Any]:
    """``("ok", [ids])``, ``("waiting", why)`` or ``("refused", why)`` for
    ``head``; ``GuardError`` when GitHub's answer cannot be read.

    The items come only from the newest ``pull_request_target`` run of the
    configured workflow file on the exact head, which runs the default
    branch's definition. Its job named ``check`` (from that run's own job
    listing, never a check run found by name: a check run another workflow
    creates through the API can carry any name and details URL) must have
    succeeded and carry exactly one ``review-items`` annotation. Annotations
    can only be added to a check run, never removed, so another workflow
    writing to it can only add items or a second list, which refuses."""
    key = (repo.lower(), head.lower(), items["check"], items["workflow"])
    if key in _REVIEW_ITEMS_CACHE:
        return _REVIEW_ITEMS_CACHE[key]
    check, workflow = items["check"], items["workflow"]
    runs = _listing(f"repos/{repo}/actions/runs?head_sha={head}&event={REVIEW_ITEMS_EVENT}"
                    "&per_page=100", "workflow_runs", f"the workflow runs on {head[:12]}", RUN_FIELDS)
    counting = []
    for run in runs:
        # A run of another file, event or head says nothing about this head's
        # items, whatever it is named.
        if (run["path"] == workflow and run["event"] == REVIEW_ITEMS_EVENT
                and run["head_sha"] == head.lower()):
            counting.append(run)
    if not counting:
        result: tuple[str, Any] = ("waiting", f"no {REVIEW_ITEMS_EVENT} run of {workflow} on "
                                              f"head {head[:12]} yet")
        # Cached too: the judgement is for one moment, and every pull request sharing the head
        # is judged in it.
        _REVIEW_ITEMS_CACHE[key] = result
        return result
    run = max(counting, key=lambda row: row["id"])
    run_id = run["id"]
    if run["status"] != "completed":
        result = ("waiting", f"{workflow} run {run_id} has not completed")
        _REVIEW_ITEMS_CACHE[key] = result
        return result
    if run["conclusion"] != "success":
        result = ("refused", f"{workflow} run {run_id} concluded {run['conclusion']}")
        _REVIEW_ITEMS_CACHE[key] = result
        return result
    jobs = _listing(f"repos/{repo}/actions/runs/{run_id}/jobs?per_page=100", "jobs",
                    f"the jobs of run {run_id}", JOB_FIELDS)
    named = [job for job in jobs if job["name"] == check]
    if len(named) != 1:
        result = ("refused", f"{workflow} run {run_id} has {len(named)} jobs named `{check}`, "
                             "not exactly one")
        _REVIEW_ITEMS_CACHE[key] = result
        return result
    job = named[0]
    url = _CHECK_RUN_URL.fullmatch(job["check_run_url"])
    if (job["run_id"] != run_id or job["head_sha"] != head.lower()
            or url is None or url.group(1).lower() != repo.lower()):
        raise GuardError(f"job `{check}` of run {run_id} is malformed")
    if job["status"] != "completed" or job["conclusion"] != "success":
        result = ("refused", f"job `{check}` of run {run_id} is {job['status']} "
                             f"{job['conclusion']}, not completed success")
        _REVIEW_ITEMS_CACHE[key] = result
        return result
    check_run_id = int(url.group(2))
    annotations = _rest_pages(f"repos/{repo}/check-runs/{check_run_id}/annotations?per_page=100")
    for row in annotations:
        bad = _bad_row(row, ANNOTATION_FIELDS)
        if bad is not None:
            raise GuardError(f"the annotations of job `{check}` are unreadable: {bad}")
    # Annotations carry no id, so their completeness is the check run's own count.
    check_run = run_real_gh(["api", f"repos/{repo}/check-runs/{check_run_id}"])
    output = check_run.get("output") if isinstance(check_run, dict) else None
    count = output.get("annotations_count") if isinstance(output, dict) else None
    if (not isinstance(check_run, dict) or check_run.get("id") != check_run_id
            or type(count) is not int or count != len(annotations)):
        raise GuardError(f"the annotations of job `{check}` are incomplete or unreadable: "
                         f"{len(annotations)} read for annotations_count {count!r}")
    lists = [row for row in annotations if row["title"] == REVIEW_ITEMS_TITLE]
    if len(lists) != 1:
        result = ("refused", f"job `{check}` of run {run_id} carries {len(lists)} "
                             f"`{REVIEW_ITEMS_TITLE}` annotations, not exactly one")
        _REVIEW_ITEMS_CACHE[key] = result
        return result
    parsed = parse_review_items(lists[0]["message"])
    result = (("refused", f"the `{REVIEW_ITEMS_TITLE}` annotation of job `{check}` (run "
                          f"{run_id}) is malformed: {parsed}")
              if isinstance(parsed, str) else ("ok", parsed))
    _REVIEW_ITEMS_CACHE[key] = result
    return result


def is_number_id(value: Any) -> bool:
    return type(value) is int and 0 < value < 2 ** 63


def accepted_review_items(body: str) -> set[str]:
    """Ids a verdict body accepts: only its machine-written trailer, the contiguous run of lines
    that are exactly ``accept-review-item: <id>`` ending on the line right before the body's last
    ``reviewer:`` line (which sits above the ``session:`` lines, the stamp and the final
    ``verdict: APPROVE head:<sha>``). An accept line anywhere else counts for nothing, whatever
    Markdown surrounds it, so no fence, quote, list or indentation can make text the reviewer
    quoted read as an acceptance. A body with no ``reviewer:`` line accepts nothing."""
    lines = body.splitlines()
    signer = [i for i, line in enumerate(lines) if _SIGNER_LINE.fullmatch(line)]
    found: set[str] = set()
    if not signer:
        return found
    for line in reversed(lines[:signer[-1]]):
        match = _ACCEPT_TRAILER_LINE.fullmatch(line)
        if match is None:
            break
        found.add(match.group(1))
    return found


def _accepting_body(classification: dict[str, Any], head: str) -> str | None:
    """The body of the counting exact-head APPROVE comment that allowed
    ``head``, or ``None``: a carried approval, a rollup, an admission, an
    APPROVED review and a ``reviewed:`` marker accept no item."""
    approval = classification.get("approval")
    if (not isinstance(approval, dict) or approval.get("verdict_comment_id") is None
            or str(approval.get("approved_head") or "").lower() != head.lower()):
        return None
    for comment in REVIEW_CONTEXT.get("comments") or []:
        body = comment.get("body")
        if comment.get("id") != approval["verdict_comment_id"] or not isinstance(body, str):
            continue
        lines = [line for line in body.splitlines() if line.strip()]
        match = _MARKER.match(lines[-1]) if lines else None
        if (match is None or match.group(2) != "APPROVE" or match.group(3) != head.lower()
                or comment_edited(comment)):
            return None
        return body
    return None


def _review_items_checked(classification: dict[str, Any], repo: str | None,
                          result: tuple[bool, str, dict[str, Any] | None]
                          ) -> tuple[bool, str, dict[str, Any] | None]:
    """``result``, refused unless every review item of the head is accepted
    by the exact-head APPROVE that allowed it. Off (``result`` unchanged, and
    nothing read) when the base sets no ``review_items_check``."""
    items_policy = REVIEW_CONTEXT.get("review_items")
    if not items_policy:
        return result
    if "comments" not in REVIEW_CONTEXT:
        # Every allowed path that judges items reads the verdicts first; an allowed result
        # that did not is a path this check cannot evaluate, so it refuses, never skips.
        why = ("review items are configured, but this path allowed the head before its "
               "verdicts were read, so the items cannot be judged")
        return False, f"PR #{classification.get('pr')} ({classification.get('repo') or repo}): {why}", None
    repo = classification.get("repo") or repo
    number = classification.get("pr")
    head = str(classification.get("head") or "").lower()
    label = f"PR #{number}"
    number_int = int(number) if isinstance(number, int) else 0
    if "error" in items_policy:
        return False, f"{label} ({repo}): {items_policy['error']}", review_fix(
            "review_items_refused", items_policy["error"], str(repo), number_int, head,
            f"fix [auto_merge] in the default branch's .shipyard/config.toml of {repo}", False)
    read = (f"ghapp api 'repos/{repo}/actions/runs?head_sha={head}&event={REVIEW_ITEMS_EVENT}' "
            f"(the {items_policy['workflow']} run's `{items_policy['check']}` job)")
    try:
        state, found = read_review_items(str(repo), head, items_policy)
    except GuardError as error:
        why = f"its review items cannot be read ({error})"
        return False, f"{label} ({repo}): {why}", review_fix(
            "review_items_unreadable", why, str(repo), number_int, head, read, True)
    if state == "waiting":
        return False, f"{label} ({repo}): awaiting review items: {found}", review_fix(
            "review_items_pending", found, str(repo), number_int, head, read, True)
    if state == "refused":
        return False, f"{label} ({repo}): review items refused: {found}", review_fix(
            "review_items_refused", found, str(repo), number_int, head, read, False)
    classification["review_items"] = list(found)
    if not found:
        return result
    body = _accepting_body(classification, head)
    accepted = accepted_review_items(body) if body is not None else set()
    missing = [item for item in found if item not in accepted]
    if not missing:
        return result[0], f"{result[1]}; it accepts all {len(found)} review items", result[2]
    why = (f"unaccepted review items: {', '.join(missing)}; the exact-head APPROVE must carry "
           "`accept-review-item: <id>` for each"
           + ("" if body is not None else
              " (an approval carried from another head, a rollup, an admission or an APPROVED "
              "review accepts none)"))
    return False, f"{label} ({repo}): {why}", review_fix(
        "review_items_unaccepted", why, str(repo), number_int, head,
        f"a reviewer reviews each item and posts a new comment on "
        f"https://github.com/{repo}/pull/{number} whose trailer, the lines right above its "
        f"`reviewer:` line, is one `accept-review-item: <id>` line per item, then the "
        f"`reviewer:` and `verdict: APPROVE head:{head}` lines", False)


def review_policy(config_text: str | None, repo: str, host_default: bool) -> dict[str, Any]:
    """``{required, reviewers, any_but_author}`` from the base's config text.

    ``config_text`` is ``None`` when the base has no config. A config that
    exists but cannot be parsed (invalid TOML, or no ``tomllib`` on this
    Python) raises GuardError: an unreadable policy never loosens the rule.
    """
    default = host_default and repo.lower() in {name.lower() for name in REVIEW_REQUIRED_REPOS}
    section: Any = None
    if config_text is not None:
        try:
            import tomllib
        except ImportError as error:
            raise GuardError(
                "the base's .shipyard/config.toml cannot be read on this Python "
                "(no tomllib; run the guard with Python 3.11 or later)"
            ) from error
        try:
            section = tomllib.loads(config_text).get("auto_merge")
        except ValueError as error:
            raise GuardError(f"the base's .shipyard/config.toml does not parse: {error}") from error
    section = section if isinstance(section, dict) else {}
    required = section.get("arm_requires_head_approval")
    fleet_required = section.get("fleet_review_required")
    if fleet_required is not None and not isinstance(fleet_required, bool):
        raise GuardError("the base's .shipyard/config.toml [auto_merge] fleet_review_required "
                         f"must be a boolean, not {fleet_required!r}")
    reviewers = section.get("reviewer_identities", section.get("reviewer_logins")) or []
    from_default = not isinstance(required, bool) and default
    strict = required is True
    if fleet_required is True:
        # The base's switch has the exact semantics of REVIEW_REQUIRED_REPOS
        # membership: review is required and fleet App approvals count, as
        # src/head_approval.rs reads it.
        required = True
        # An explicit arm_requires_head_approval=true selects the strict
        # reviewer_identities rule. Do not widen it when both keys are set.
        if not strict:
            from_default = True
    humans = section.get("human_reviewers") or []
    # The protected base may name its own signers; otherwise this host's
    # signers file decides (see reviewer_signers).
    from_base_only = os.environ.get(SIGNERS_FROM_BASE_ENV) == "1"
    configured = section.get("reviewer_signers")
    if configured is not None and not (
            isinstance(configured, list) and all(isinstance(name, str) for name in configured)):
        # Never fall back to the host's file on a malformed list.
        raise GuardError("the base's .shipyard/config.toml [auto_merge] reviewer_signers must "
                         f"be a list of reviewer names, not {configured!r}")
    configured_signers = ([name.lower() for name in configured]
                          if configured is not None else None)
    claim_receipt = section.get(CLAIM_RECEIPT_KEY)
    claim_app = section.get(CLAIM_APP_KEY)
    if claim_receipt is None and claim_app is None:
        claim_receipt = claim_app = None
    elif not (isinstance(claim_receipt, str) and claim_receipt.strip()):
        raise GuardError(f"the base's .shipyard/config.toml [auto_merge] {CLAIM_RECEIPT_KEY} "
                         "must be a non-empty check-run name when claim receipts are enabled")
    elif not ((isinstance(claim_app, str) and claim_app.strip())
              or (type(claim_app) is int and claim_app > 0)):
        raise GuardError(f"the base's .shipyard/config.toml [auto_merge] {CLAIM_APP_KEY} "
                         "must be a non-empty app slug or positive app id when claim receipts are enabled")
    if isinstance(claim_app, str) and claim_app.strip().lower() in {ACTIONS_APP, FLEET_AUTHOR}:
        raise GuardError(f"the base's .shipyard/config.toml [auto_merge] {CLAIM_APP_KEY} "
                         f"may not name the shared `{claim_app}` App")
    if type(claim_app) is int and claim_app == SHARED_CLAIM_APP_ID:
        raise GuardError(f"the base's .shipyard/config.toml [auto_merge] {CLAIM_APP_KEY} "
                         f"may not name shared GitHub Actions App id {SHARED_CLAIM_APP_ID}")
    identity_map = section.get("reviewer_signer_identities")
    if identity_map is not None:
        if not isinstance(identity_map, dict) or any(
                not isinstance(name, str) or not isinstance(values, list)
                or not values or not all(isinstance(value, str) and value.strip() for value in values)
                for name, values in identity_map.items()):
            raise GuardError("the base's .shipyard/config.toml [auto_merge] "
                             "reviewer_signer_identities must map reviewer names to non-empty "
                             "lists of host agent identities")
        identity_map = {
            name.lower(): [value.strip().lower() for value in values]
            for name, values in identity_map.items()
        }
    stamp_sessions = section.get(STAMP_SESSIONS_KEY)
    if stamp_sessions is not None:
        if not isinstance(stamp_sessions, list) or not stamp_sessions or any(
                not isinstance(pattern, str) or not pattern.strip() for pattern in stamp_sessions):
            # An empty list would admit no App APPROVE at all, which is never
            # what a base means; refuse it loudly, as src/head_approval.rs does.
            raise GuardError(f"the base's .shipyard/config.toml [auto_merge] {STAMP_SESSIONS_KEY} "
                             f"must be a non-empty list of session globs, not {stamp_sessions!r}")
        stamp_sessions = [pattern.strip().lower() for pattern in stamp_sessions]
    source = approval_source(section)
    try:
        excluded, carry_error = carry_paths(section), None
    except GuardError as error:
        # A refused configuration: no carry at all, as src/head_approval.rs reads it.
        excluded, carry_error = ["**"], str(error)
    return {
        # Paths whose change keeps an approval from carrying (see carry_excluded).
        "carry_excluded": (excluded if excluded is not None
                           else list(DEFAULT_CARRY_EXCLUDED_PATHS)),
        # Why the base's carry configuration was refused, or None.
        "carry_error": carry_error,
        # Guard mode always requires authorization (see approval_source).
        "required": (True if source["source"] != "comments"
                     else required if isinstance(required, bool) else default),
        # What authorizes a head: comments and reviews, or the fleet
        # admission check run. Same keys as src/head_approval/guard.rs.
        "source": source,
        "reviewers": [str(login).lower() for login in reviewers if isinstance(login, str)],
        # Required by REVIEW_REQUIRED_REPOS, not by the repository's own key.
        "any_but_author": from_default,
        # Human accounts whose approvals count under any_but_author; empty by
        # default, so only the fleet App approves.
        "humans": [_normalized_login(login) for login in humans if isinstance(login, str)],
        # Who may sign the fleet App's APPROVE on this host (see
        # reviewer_signers); None when the host has no signers file.
        "signers": (configured_signers if configured_signers is not None or from_base_only
                    else reviewer_signers(repo)),
        "signer_identities": identity_map or {},
        # Globs the stamped session of an App APPROVE must match (see
        # app_approval_refusal); None when the base sets none. Read by both
        # rules: it comes from the base, not a host.
        "stamp_sessions": stamp_sessions,
        # The `session:` lines this host accepts on an App APPROVE (see
        # reviewer_sessions); None when the host lists none. Host-local only, so
        # the repository-side rule never reads it.
        "sessions": None if from_base_only else reviewer_sessions(),
        # Which `ghapp` stamp hosts each short host name in a `session:` line
        # stands for (see reviewer_session_hosts). Host-local, like sessions.
        "session_hosts": {} if from_base_only else reviewer_session_hosts(),
        # The repository-side rule (review-verdict status): no host's file,
        # and a default-mode repository with no list admits no App APPROVE.
        "signers_required": from_base_only and from_default and not reviewers,
        # Optional and default-off: existing stamped reviewer rules remain the
        # authority until both protected-base fields are present.
        "claim_receipt": claim_receipt.strip() if isinstance(claim_receipt, str) else None,
        "claim_app": claim_app.strip() if isinstance(claim_app, str) else claim_app,
        # The base's review-items check (see read_review_items); None is off.
        "review_items": review_items_policy(section),
    }


# Guards-directory file naming who may sign the fleet App's APPROVE:
# {"default": ["pulp-review", ...], "repos": {"OWNER/REPO": [...]}}.
SIGNERS_FILE = "reviewer-signers.json"
# `1`: signers only from the base config (the server-side status pins it).
SIGNERS_FROM_BASE_ENV = "SHIPYARD_SIGNERS_FROM_BASE"
SIGNER_IDENTITIES_KEY = "reviewer_signer_identities"
# Base-config globs the `<session>` in an App APPROVE's ghapp stamp must
# match, e.g. ["fleet-pass-reviewer-*"]: only a reviewer run's own session
# approves, never an author lane's (pulp#11407, where the authoring session
# signed `reviewer: pulp-review` and the status counted it). Same key as
# src/head_approval.rs STAMP_SESSIONS_KEY.
STAMP_SESSIONS_KEY = "reviewer_stamp_sessions"
_SIGNER_LINE = re.compile(r"^[ \t]*reviewer:[ \t]*([A-Za-z0-9._-]+)[ \t]*$", re.MULTILINE)


def reviewer_signers(repo: str) -> list[str] | None:
    """The reviewer names this host's signers file allows for an App APPROVE
    in ``repo``, or None when the host has no signers file. A base config's
    ``[auto_merge] reviewer_signers`` takes precedence (see review_policy). A file that cannot
    be read admits nobody: an unreadable allowlist never loosens the rule."""
    path = _guards_dir() / SIGNERS_FILE
    if not path.exists():
        return None
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
        repos = data.get("repos") or {}
        names = next((value for key, value in repos.items() if key.lower() == repo.lower()),
                     data.get("default"))
        if not isinstance(names, list):
            return []
        return [str(name).lower() for name in names if isinstance(name, str)]
    except (OSError, ValueError, AttributeError):
        return []


# The `sessions` key of SIGNERS_FILE: the exact `session:` lines a reviewer
# writes on its verdicts, e.g. ["session: pulp-review (team-lead team, ...)"].
SESSIONS_KEY = "sessions"
# A `session:` line a reviewer writes itself. The `<!-- session: ... -->`
# stamp ghapp adds is not one: it starts with `<!--`.
_SESSION_LINE = re.compile(r"^[ \t]*session:[ \t]*(.*?)[ \t]*$", re.MULTILINE)
_SESSIONS_WARNED = False


def _session_value(line: str) -> str:
    """``line`` without a leading ``session:``, so an allowlist entry may be
    written either way."""
    text = line.strip()
    return text[len("session:"):].strip() if text.lower().startswith("session:") else text


def reviewer_sessions() -> list[str] | None:
    """The ``session:`` lines this host's signers file accepts on an App
    APPROVE, or None when the file is absent or has no ``sessions`` key (the
    rule is off, with a warning). A file that cannot be read, or a ``sessions``
    value that is not a list of strings, admits nobody."""
    path = _guards_dir() / SIGNERS_FILE
    if not path.exists():
        return None
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return []
    if not isinstance(data, dict) or SESSIONS_KEY not in data:
        return None if isinstance(data, dict) else []
    lines = data[SESSIONS_KEY]
    if not isinstance(lines, list) or not all(isinstance(line, str) for line in lines):
        return []
    return [value for value in (_session_value(line) for line in lines) if value]


# The `session_hosts` key of SIGNERS_FILE: for each short host name a
# `session:` line names (`host m3`), the hostnames `ghapp` stamps from that
# machine, e.g. {"m3": ["Daniels-Mac-Studio-m3"]}. A hostname is not
# predictable from the short name (macOS appends `-2`, `-4` on a clash), so the
# map is written out rather than derived.
SESSION_HOSTS_KEY = "session_hosts"
# The host a `session:` line names: its last `host <name>`, e.g.
# `pulp-review (team-lead team, agent pulp-review, host m3)`.
_SESSION_HOST = re.compile(r"\bhost[ \t]+([^\s,()]+)[ \t]*\)?[ \t]*$")


def reviewer_session_hosts() -> dict[str, list[str]]:
    """This host's ``session_hosts`` map, short host name to the stamp
    hostnames it stands for, both lowercased. A missing file or key, or a value
    that is not an object of string lists, maps nothing, so with a session
    allowlist no App APPROVE is admitted."""
    path = _guards_dir() / SIGNERS_FILE
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    hosts = data.get(SESSION_HOSTS_KEY) if isinstance(data, dict) else None
    if not isinstance(hosts, dict) or not all(
            isinstance(names, list) and all(isinstance(name, str) for name in names)
            for names in hosts.values()):
        return {}
    return {str(short).strip().lower(): [name.strip().lower() for name in names if name.strip()]
            for short, names in hosts.items()}


def stamp_refusal(text: str, found: list[str], hosts: dict[str, list[str]]) -> str | None:
    """Why ``text``'s ``ghapp`` stamp does not match the host its ``session:``
    lines ``found`` name, or None. There must be exactly one stamp, and every
    line must name a host that ``hosts`` maps to the stamp's hostname: a
    copied ``session:`` line keeps the reviewer's host, while the stamp names
    the machine that actually posted (tartci#623)."""
    stamps = _SESSION_STAMP.findall(text)
    if not stamps:
        return "it has no `ghapp` session stamp"
    if len(stamps) > 1:
        return f"it carries {len(stamps)} `ghapp` session stamps"
    stamp_host = stamps[0][0].lower()
    for line in found:
        named = _SESSION_HOST.search(line)
        if named is None:
            return f"its session line `session: {line}` names no host"
        short = named.group(1).lower()
        if short not in hosts:
            return f"host {short} has no `{SESSION_HOSTS_KEY}` entry on this host"
        if stamp_host not in hosts[short]:
            return (f"its stamp host {stamps[0][0]} is not host {short} "
                    f"({', '.join(hosts[short]) or 'no hostnames'})")
    return None


def _warn_no_session_allowlist() -> None:
    global _SESSIONS_WARNED
    if not _SESSIONS_WARNED:
        _SESSIONS_WARNED = True
        print(f"queue-arm-guard: WARNING: no `{SESSIONS_KEY}` list in "
              f"{_guards_dir() / SIGNERS_FILE}; an App APPROVE is judged without its "
              "`session:` line, so a copied `reviewer:` line passes", file=sys.stderr)


def session_refusal(text: str, sessions: list[str] | None,
                    hosts: dict[str, list[str]] | None = None) -> str | None:
    """Why ``text``'s ``session:`` lines do not admit an App APPROVE, or None.
    Every such line must be listed, there must be at least one, and the
    ``ghapp`` stamp must come from the host they name (see stamp_refusal)."""
    if sessions is None:
        _warn_no_session_allowlist()
        return None
    found = [_session_value(line) for line in _SESSION_LINE.findall(text)]
    if not found:
        return "it has no `session:` line"
    unlisted = [line for line in found if line not in sessions]
    if unlisted:
        return f"its session line `session: {unlisted[0]}` is not on this host's allowlist"
    return stamp_refusal(text, found, reviewer_session_hosts() if hosts is None else hosts)


def app_approval_refusal(body: Any, policy: dict[str, Any]) -> str | None:
    """Why the fleet App's APPROVE in ``body`` does not count, or None.

    Every agent posts as the same App, so the App's identity says nothing
    about who reviewed. An APPROVE with stamp-like text that is not an exact
    stamp never counts, and one stamped by ``ghapp`` with an
    ``unattributed`` session never counts, nor, under the repository-side rule
    (``review-verdict``), one with no stamp at all; where the base lists
    ``reviewer_stamp_sessions`` the stamped session must match one of its
    globs (a ``reviewer:`` line or an agent id is text any lane can write; a
    reviewer run's session id is minted for that run, pulp#11407); on a host
    with a session
    allowlist every ``session:`` line must be listed (and one must be present)
    and the single ``ghapp`` stamp must come from the host those lines name,
    and on a
    host with a signers file the body must carry a ``reviewer: <name>`` line
    naming an allowed signer.
    """
    text = body if isinstance(body, str) else ""
    if noncanonical_stamp(text):
        return "it carries a non-canonical session stamp"
    stamp = _SESSION_STAMP.findall(text)
    if stamp and stamp[-1][1] == UNATTRIBUTED:
        return "its session stamp is unattributed"
    if os.environ.get(SIGNERS_FROM_BASE_ENV) == "1" and not stamp:
        # The repository-side rule: an APPROVE posted around ghapp's stamper
        # (stdin, a raw API call) names no session at all (tartci#623's copy,
        # stamp removed, still passed this status).
        return "it has no `ghapp` session stamp"
    patterns = policy.get("stamp_sessions")
    if patterns is not None:
        if not stamp:
            return "it has no `ghapp` session stamp"
        session = stamp[-1][1]
        if not any(glob_match(pattern, session.lower()) for pattern in patterns):
            return (f"its stamp session {session} is not one of the base's "
                    f"`{STAMP_SESSIONS_KEY}` ({', '.join(patterns)})")
    if os.environ.get(SIGNERS_FROM_BASE_ENV) != "1":
        # Host-local: the repository-side rule has no host to read.
        refusal = session_refusal(
            text, policy["sessions"] if "sessions" in policy else reviewer_sessions(),
            policy.get("session_hosts"))
        if refusal is not None:
            return refusal
    signers = policy.get("signers")
    if signers is None and policy.get("signers_required"):
        return ("no signer list is configured on the base branch "
                "(`[auto_merge] reviewer_signers`)")
    if signers is None:
        return None
    signed = [name.lower() for name in _SIGNER_LINE.findall(text)]
    if not signed:
        return "it has no `reviewer: <name>` line"
    matching = [name for name in signed if name in signers]
    if not matching:
        return f"its signer {signed[-1]} is not one of {', '.join(signers) or 'nobody'}"
    identities = policy.get("signer_identities") or {}
    if identities:
        stamp_identity = stamped_identity(text)
        if stamp_identity is None:
            return "its ghapp stamp has no reviewer agent identity"
        bound = next((name for name in matching
                      if name in identities and stamp_identity in identities[name]), None)
        if bound is None:
            name = matching[-1]
            if name not in identities:
                return f"its signer {name} has no base identity binding"
            return (f"its signer {name} is not bound to stamped identity "
                    f"{stamp_identity}")
    return None


# Human approvals the default rule refused this run, for the warning and the
# arms ledger (see review_gate).
EXCLUDED_APPROVALS: list[str] = []
# APPROVEs ignored this run because a HOLD names the same head, as
# ``excluded_approval:head held by <signer> at <comment|review> <id>`` (see
# review_verdict and review_gate).
HELD_EXCLUSIONS: list[str] = []


def _reviewer_counts(
    login: str, association: Any, policy: dict[str, Any], author: str | None,
    verdict: str, bot: bool = False, body: Any = None,
) -> bool:
    reviewer = _normalized_login(login)
    if reviewer == FLEET_AUTHOR and not bot:
        # Only the App itself is a Bot; a user account named like it is
        # anyone at all.
        EXCLUDED_APPROVALS.append(f"{login} (not the App: a user account)")
        return False
    if reviewer == FLEET_AUTHOR and verdict == "APPROVE":
        refusal = app_approval_refusal(body, policy)
        if refusal is not None:
            EXCLUDED_APPROVALS.append(f"{login} ({refusal})")
            return False
    if policy.get("any_but_author") and not policy["reviewers"]:
        # The repositories are public: only the fleet App and accounts the
        # repository trusts count. Every fleet agent posts as the same App, so
        # that App's verdict on that App's pull request counts.
        trusted = reviewer == FLEET_AUTHOR or association in TRUSTED_ASSOCIATIONS
        counts = trusted and (
            author is None or _normalized_login(author) != reviewer or reviewer == FLEET_AUTHOR
        )
        # An approval comes only from the fleet App or a human the base lists
        # in human_reviewers: any agent holding the owner's own gh login could
        # post a human one. A HOLD from a trusted human still counts.
        if (counts and verdict == "APPROVE" and reviewer != FLEET_AUTHOR
                and reviewer not in policy.get("humans", [])):
            EXCLUDED_APPROVALS.append(login)
            return False
        return counts
    # A repository's own setting: only its listed reviewers, never the fleet
    # App or the author (an empty list admits nobody).
    return (
        reviewer != FLEET_AUTHOR
        and any(_normalized_login(name) == reviewer for name in policy["reviewers"])
        and (author is None or _normalized_login(author) != reviewer)
    )


EDITED_REFUSAL = "it was edited after it was posted"


def comment_edited(comment: dict[str, Any]) -> bool:
    """Whether a comment's text changed after it was posted.

    Any token with ``pull-requests: write`` (a pull request's own workflow
    included) can edit any comment in the repository, and the author stays
    who posted it (merge-queue-rehearsal#47 proved it on an App comment). So
    an edited body says nothing about what its author wrote. GitHub moves
    ``updated_at`` on an edit and not on a reaction. Anything but two valid,
    comparable, equal times (a missing, null or malformed one) counts as
    edited."""
    created = _timestamp(comment.get("created_at"))
    updated = _timestamp(comment.get("updated_at"))
    # Only two valid, comparable RFC 3339 times that are equal read as never
    # edited; a missing, null or malformed one counts as edited.
    if (created is None or updated is None
            or created.tzinfo is None or updated.tzinfo is None):
        return True
    return updated != created


def counting_verdicts(
    author: str | None,
    comments: list[dict[str, Any]],
    reviews: list[dict[str, Any]],
    policy: dict[str, Any],
) -> list[tuple[datetime | None, str, str, str]]:
    """``(time, APPROVE|HOLD, head named, description)`` for every counting verdict.

    A HOLD's description is ``held by <signer> at <comment|review> <id>``:
    the ``reviewer:`` signer line when the body has one, else the login."""
    verdicts: list[tuple[datetime | None, str, str, str]] = []
    for review in reviews:
        login = (review.get("user") or {}).get("login")
        state = str(review.get("state") or "").upper()
        verdict = {"APPROVED": "APPROVE", "CHANGES_REQUESTED": "HOLD"}.get(state)
        if not isinstance(login, str) or verdict is None:
            continue
        if _reviewer_counts(login, review.get("author_association"), policy, author, verdict,
                            (review.get("user") or {}).get("type") == "Bot", review.get("body")):
            named = str(review.get("commit_id") or "").lower()
            what = (_held_by(login, review.get("body"), "review", review.get("id"))
                    if verdict == "HOLD" else
                    f"a {state} review by {login} at {review.get('submitted_at')}")
            verdicts.append((_timestamp(review.get("submitted_at")), verdict, named, what))
    for comment in comments:
        login = (comment.get("user") or {}).get("login")
        body = comment.get("body")
        found = marker_verdict(body) if isinstance(body, str) else None
        if not isinstance(login, str) or found is None:
            continue
        if found[0] == "APPROVE" and comment_edited(comment):
            # An edited APPROVE never counts. An edited HOLD still holds: it
            # can only refuse more.
            EXCLUDED_APPROVALS.append(f"{login} ({EDITED_REFUSAL})")
            continue
        if _reviewer_counts(login, comment.get("author_association"), policy, author, found[0],
                            (comment.get("user") or {}).get("type") == "Bot", body):
            verdict, named = found
            what = (_held_by(login, body, "comment", comment.get("id"))
                    if verdict == "HOLD" else
                    f"`{verdict} head:{named[:12]}` by {login} at {comment.get('created_at')}")
            verdicts.append((_timestamp(comment.get("created_at")), verdict, named, what))
    return verdicts


def _held_by(login: str, body: Any, kind: str, record_id: Any) -> str:
    """``held by <signer> at <kind> <id>`` for one counting HOLD."""
    signed = _SIGNER_LINE.findall(body) if isinstance(body, str) else []
    signer = signed[-1].lower() if signed else login
    return f"held by {signer} at {kind} {record_id if record_id is not None else '(no id)'}"


# The verdict hold hook's own record of every HOLD this host posted
# (scripts/ghapp_verdict_hold_hook.py), in the guards directory.
HOLDS_LOG = "holds.jsonl"


def recorded_hold(repo: str, number: int, head: str) -> str | None:
    """When this host's hold hook recorded a HOLD of ``head`` on ``repo#number``.

    A pull request's own workflow can delete or edit the HOLD comment
    (merge-queue-rehearsal#47); this record lives on the host, where no pull
    request's code reaches. It knows only HOLDs posted through ``ghapp`` on
    this host. No file is no record; a file that exists but cannot be read
    raises, so the landing is refused rather than judged without it."""
    path = _guards_dir() / HOLDS_LOG
    try:
        text = path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return None
    except OSError as error:
        raise GuardError(f"the hold record {path} is unreadable: {error}") from error
    for number_line, line in enumerate(text.splitlines(), start=1):
        if not line.strip():
            continue
        try:
            row = json.loads(line)
        except ValueError as error:
            raise GuardError(f"the hold record {path} line {number_line} is malformed: "
                             f"{error}") from error
        if not isinstance(row, dict):
            raise GuardError(f"the hold record {path} line {number_line} is not an object")
        # Every row the hold hook writes carries all four; a row missing one
        # could be the HOLD of this head, so it refuses rather than being
        # skipped as "no record".
        # The hold hook writes hold_head from the verdict marker (40
        # lowercase hex): a padded, short or upper-case one matches no head,
        # so it refuses rather than being skipped.
        if (not isinstance(row.get("repo"), str)
                or re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", row["repo"]) is None
                or not isinstance(row.get("pr"), int) or isinstance(row.get("pr"), bool)
                or not 0 < row["pr"] < 2 ** 63
                or not is_api_sha(row.get("hold_head"))
                or _timestamp(row.get("at")) is None):
            raise GuardError(f"the hold record {path} line {number_line} is malformed: it "
                             "needs an owner/name repo, a 40-hex hold_head, an ISO 8601 at and "
                             "a positive integer pr")
        if (row["repo"].lower() == repo.lower()
                and row["pr"] == number
                and row["hold_head"].lower() == head.lower()):
            return row["at"]
    return None


def _latest_on(
    verdicts: list[tuple[datetime | None, str, str, str]], head: str
) -> tuple[datetime | None, str, str, str] | None:
    """The deciding verdict on ``head``: any HOLD, else the newest APPROVE.

    A HOLD is final for its head, so no APPROVE naming the same head, earlier
    or later, from any reviewer, outranks it. Same as src/head_approval.rs
    ``latest_verdict``."""
    on_head = [entry for entry in verdicts if entry[2] == head]
    holds = [entry for entry in on_head if entry[1] == "HOLD"]
    if holds:
        return holds[0]
    dated = [entry for entry in on_head if entry[0] is not None]
    return max(dated, key=lambda entry: entry[0]) if dated else None


def wanted_verdict(head: str, author: str | None, policy: dict[str, Any]) -> str:
    wanted = (
        f"a comment whose last line is `verdict: APPROVE head:{head}` or `reviewed: {head}`, "
        "or an APPROVED review on that commit"
    )
    if policy["reviewers"]:
        wanted += f", from one of {', '.join(policy['reviewers'])}"
    elif not policy.get("any_but_author"):
        wanted += ", from a reviewer the base config lists (it lists none)"
    else:
        wanted += (", from the fleet App (a `ghapp` verdict comment), or a human the base "
                   "lists in `[auto_merge] human_reviewers`")
        if policy.get("humans"):
            wanted += f" ({', '.join(policy['humans'])})"
        if author and _normalized_login(author) != FLEET_AUTHOR:
            wanted += f" other than the PR author {author}"
    return wanted


def review_verdict(
    head: str,
    author: str | None,
    comments: list[dict[str, Any]],
    reviews: list[dict[str, Any]],
    policy: dict[str, Any],
) -> tuple[bool, str]:
    """Whether the latest counting verdict naming ``head`` approves it.

    Returns ``(allowed, why)``; a refusal says exactly what is missing.
    """
    head = head.lower()
    verdicts = counting_verdicts(author, comments, reviews, policy)
    wanted = wanted_verdict(head, author, policy)
    latest = _latest_on(verdicts, head)
    if latest is not None:
        at, verdict, _, what = latest
        if verdict == "APPROVE":
            return True, f"head {head[:12]} carries {what}"
        posted = (at.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
                  if at is not None and at.tzinfo is not None else "with no readable time")
        excluded = [entry for entry in verdicts if entry[2] == head and entry[1] == "APPROVE"]
        if excluded:
            HELD_EXCLUSIONS.append(f"excluded_approval:head {what}")
        return False, (
            f"a HOLD naming head {head[:12]} makes it un-approvable ({what}, posted {posted})"
            + (f"; ignored {len(excluded)} APPROVE(s) of the same head" if excluded else "")
            + "; push a new head that addresses the HOLD and have it reviewed")
    older = [entry for entry in verdicts if entry[0] is not None]
    stale = ""
    if older:
        _, _, _, what = max(older, key=lambda entry: entry[0])
        stale = f" The latest verdict names another head: {what}."
    return False, f"no reviewer verdict names head {head[:12]}; it needs {wanted}.{stale}"


def _deciding_approval_comment(
    head: str,
    author: str | None,
    comments: list[dict[str, Any]],
    reviews: list[dict[str, Any]],
    policy: dict[str, Any],
) -> dict[str, Any] | None:
    """The APPROVE comment deciding ``head``, when one does."""
    head = head.lower()
    latest = _latest_on(counting_verdicts(author, comments, reviews, policy), head)
    if latest is None or latest[1] != "APPROVE" or latest[0] is None:
        return None
    for comment in comments:
        login = (comment.get("user") or {}).get("login")
        body = comment.get("body")
        if (isinstance(login, str) and isinstance(body, str)
                and marker_verdict(body) == ("APPROVE", head)
                and not comment_edited(comment)
                and _timestamp(comment.get("created_at")) == latest[0]
                and _reviewer_counts(login, comment.get("author_association"), policy, author,
                                     "APPROVE", (comment.get("user") or {}).get("type") == "Bot",
                                     body)):
            return comment
    return None


def _deciding_approval_body(
    head: str,
    author: str | None,
    comments: list[dict[str, Any]],
    reviews: list[dict[str, Any]],
    policy: dict[str, Any],
) -> str | None:
    """The body of the APPROVE comment deciding ``head``, when one does."""
    comment = _deciding_approval_comment(head, author, comments, reviews, policy)
    return comment.get("body") if comment is not None else None


def _comment_effective_time(comment: dict[str, Any]) -> str | None:
    """When a comment last said what it says now: the later of ``created_at``
    and ``updated_at``, so a verdict edited in after a claim window is judged
    at its edit time. ``None`` (no readable time) when either timestamp is
    present but unreadable or lacks a UTC offset."""
    created_raw = comment.get("created_at")
    updated_raw = comment.get("updated_at")
    created = _timestamp(created_raw)
    if created is None or created.tzinfo is None:
        return None
    if updated_raw is None:
        return created_raw
    updated = _timestamp(updated_raw)
    if updated is None or updated.tzinfo is None:
        return None
    return updated_raw if updated > created else created_raw


# The base commit the reviewer's comparison was taken against, recorded with
# the verdict: a ``review-base: <40 lowercase hex>`` line in the deciding
# approval comment's signature block, below its last ``reviewer:`` line. A
# merge-only carry needs it on every base (carry_merge_base_refusal).
_REVIEW_BASE_TRAILER_LINE = re.compile(r"review-base: ([0-9a-f]{40})")
# The other lines a signature block holds below ``reviewer:``.
_SIGNATURE_BLOCK_LINE = re.compile(
    r"(?:session: [^\n]*|verdict: [^\n]*|accept-review-item: \S+|<!--[^\n]*-->|)")


def review_base(head: str, author: str | None, comments: list[dict[str, Any]],
                reviews: list[dict[str, Any]], policy: dict[str, Any]) -> str | None:
    """The review base the deciding approval of ``head`` recorded, or None:
    a review object, or a comment whose trailer (``trailer_review_base``)
    holds none, records none."""
    comment = _deciding_approval_comment(head.lower(), author, comments, reviews, policy)
    if comment is None or not isinstance(comment.get("body"), str):
        return None
    return trailer_review_base(comment["body"])


def trailer_review_base(body: str) -> str | None:
    """The review base in ``body``'s signature block, or None. The block is
    every line below the body's last ``reviewer:`` line; each must be exactly
    ``review-base: <sha>``, a ``session:``, ``verdict:`` or
    ``accept-review-item:`` line, a one-line ``<!-- ... -->`` stamp or empty,
    and exactly one must be a review-base line. Text the reviewer quotes sits
    above its own signature, so no quoted line, stamp or ``reviewer:`` line,
    however it is wrapped, reads as a review base or cancels one: a quoted
    ``reviewer:`` line is never the last one. Lines split on newlines only, so
    a Unicode line separator never starts one."""
    lines = [line[:-1] if line.endswith("\r") else line for line in body.split("\n")]
    signer = [i for i, line in enumerate(lines) if _SIGNER_LINE.fullmatch(line)]
    if not signer:
        return None
    found: list[str] = []
    for line in lines[signer[-1] + 1:]:
        match = _REVIEW_BASE_TRAILER_LINE.fullmatch(line)
        if match is not None:
            found.append(match.group(1))
        elif not _SIGNATURE_BLOCK_LINE.fullmatch(line):
            return None
    return found[0] if len(found) == 1 else None


def deciding_approval(
    head: str,
    author: str | None,
    comments: list[dict[str, Any]],
    reviews: list[dict[str, Any]],
    policy: dict[str, Any],
) -> dict[str, Any]:
    """Which verdict approved ``head``, for the arms ledger: the comment id
    and its ``reviewer:`` signer, or the APPROVED review's id."""
    head = head.lower()
    comment = _deciding_approval_comment(head, author, comments, reviews, policy)
    if comment is not None:
        signed = _SIGNER_LINE.findall(comment.get("body") or "")
        return {"verdict_comment_id": comment.get("id"),
                "verdict_node_id": comment.get("node_id"),
                # Only a comment read from the API carries updated_at (as
                # src/head_approval.rs `edit_checked`); only that is checked.
                "verdict_from_api": "updated_at" in comment,
                "signer": signed[-1].lower() if signed else None, "approved_head": head,
                "approved_at": _comment_effective_time(comment)}
    for review in reviews:
        if (str(review.get("state") or "").upper() == "APPROVED"
                and str(review.get("commit_id") or "").lower() == head):
            return {"verdict_review_id": review.get("id"),
                    "signer": (review.get("user") or {}).get("login"), "approved_head": head,
                    "approved_at": review.get("submitted_at")}
    return {"approved_head": head}


def self_approval(
    head: str,
    author: str | None,
    comments: list[dict[str, Any]],
    reviews: list[dict[str, Any]],
    policy: dict[str, Any],
) -> str | None:
    """Why the approval deciding ``head`` cannot land it from this agent.

    Refused only when the deciding APPROVE comment is stamped with an agent id
    and this process carries the same ``SHIPYARD_AGENT_ID``. A shared session
    never refuses (see ``same_session_note``).
    """
    mine = agent_id()
    if mine is None:
        return None
    body = _deciding_approval_body(head, author, comments, reviews, policy)
    if body is not None and stamped_agent(body) == mine:
        return (f"the approval of head {head.lower()[:12]} was posted by this same agent "
                f"({host_name()}/{mine}); an agent cannot approve its own landing")
    return None


def same_session_note(
    head: str,
    author: str | None,
    comments: list[dict[str, Any]],
    reviews: list[dict[str, Any]],
    policy: dict[str, Any],
) -> str | None:
    """A warning when the deciding approval carries this process's session.

    Every agent of one Claude Code team shares the session, so this cannot
    tell the reviewer from the agent arming: it warns and flags the ledger,
    never refuses.
    """
    mine = session_id()
    if mine == UNATTRIBUTED:
        return None
    body = _deciding_approval_body(head, author, comments, reviews, policy)
    if body is None or stamped_session(body) != mine:
        return None
    return (f"the approval of head {head.lower()[:12]} carries this process's session "
            f"({mine}); allowed, because a session is shared by every agent of a team. "
            f"Set {AGENT_ENV} per agent to have the same agent refused")


def approved_earlier_head(
    head: str,
    author: str | None,
    comments: list[dict[str, Any]],
    reviews: list[dict[str, Any]],
    policy: dict[str, Any],
) -> str | None:
    """The newest other head whose deciding verdict is an approval, if no verdict names ``head``."""
    head = head.lower()
    verdicts = counting_verdicts(author, comments, reviews, policy)
    if _latest_on(verdicts, head) is not None:
        return None
    floor = datetime.min.replace(tzinfo=timezone.utc)
    for _, _, named, _ in sorted(verdicts, key=lambda entry: entry[0] or floor, reverse=True):
        if named == head:
            continue
        latest = _latest_on(verdicts, named)
        return named if latest is not None and latest[1] == "APPROVE" else None
    return None


# GitHub's compare lists at most this many files; a longer list is partial.
COMPARE_FILE_CAP = 300


def _pr_files(compare: dict[str, Any], what: str) -> dict[str, tuple[str, str, bool]]:
    """``filename -> (status, blob sha, has a text patch)`` of a comparison."""
    files = compare.get("files")
    if not isinstance(files, list):
        raise GuardError(f"{what} lists no files")
    if len(files) >= COMPARE_FILE_CAP:
        raise GuardError(f"{what} lists {len(files)} files, GitHub's cap; it may be partial")
    out: dict[str, tuple[str, str, bool]] = {}
    for item in files:
        name = item.get("filename") if isinstance(item, dict) else None
        if not isinstance(name, str):
            raise GuardError(f"{what} lists a file with no name")
        out[name] = (str(item.get("status")), str(item.get("sha")), isinstance(item.get("patch"), str))
    return out


def glob_match(pattern: str, path: str) -> bool:
    """Whether ``path`` matches ``pattern``: ``**`` is any number of whole path
    segments, ``*`` any run of characters within one segment, ``?`` one.
    Same as src/head_approval.rs ``glob_match``."""
    def segments(pats: list[str], parts: list[str]) -> bool:
        if not pats:
            return not parts
        if pats[0] == "**":
            return any(segments(pats[1:], parts[index:]) for index in range(len(parts) + 1))
        return bool(parts) and _segment_match(pats[0], parts[0]) and segments(pats[1:], parts[1:])

    return segments(pattern.split("/"), path.split("/"))


def _segment_match(pattern: str, text: str) -> bool:
    if not pattern:
        return not text
    if pattern[0] == "*":
        return any(_segment_match(pattern[1:], text[index:]) for index in range(len(text) + 1))
    return bool(text) and (pattern[0] in ("?", text[0])) and _segment_match(pattern[1:], text[1:])


def carry_excluded(paths: set[str] | list[str], excluded: list[str]) -> str | None:
    """Why a pull request changing ``paths`` never carries an approval, or None.

    An ``excluded`` entry starting with ``!`` is an allow (see carry_paths): a
    path it matches carries unless a PROTECTED_CARRY_PATHS glob matches it."""
    allowed = [pattern[1:] for pattern in excluded if pattern.startswith("!")]
    blocked = [pattern for pattern in excluded if not pattern.startswith("!")]
    for path in sorted(paths):
        pattern = next((pattern for pattern in blocked if glob_match(pattern, path)), None)
        if pattern is None:
            continue
        protected = any(glob_match(glob, path) for glob in PROTECTED_CARRY_PATHS)
        if not protected and any(glob_match(allow, path) for allow in allowed):
            continue
        return (f"it changes {path} ({pattern}), and a change there always needs a "
                "verdict naming its exact head")
    return None


def carry_paths(section: dict[str, Any]) -> list[str] | None:
    """The carry exclusions an ``[auto_merge]`` table sets: None when it sets
    none of carry_excluded_paths, carry_excluded_paths_extra and
    carry_excluded_paths_allow. The list is carry_excluded_paths (which
    replaces the defaults) or DEFAULT_CARRY_EXCLUDED_PATHS, then the extra
    globs, then each allow as a ``!`` entry (see carry_excluded). Raises
    GuardError for a value that is not a list of strings, a ``!`` outside the
    allow list, or an allow carry_allow_error refuses. Same as
    src/head_approval.rs ``carry_paths``."""
    def globs(key: str) -> list[str] | None:
        value = section.get(key)
        if value is None:
            return None
        if not (isinstance(value, list) and all(isinstance(path, str) for path in value)):
            raise GuardError(f"[auto_merge] {key} must be a list of globs")
        return list(value)

    replace = globs("carry_excluded_paths")
    extra = globs("carry_excluded_paths_extra")
    allow = globs("carry_excluded_paths_allow")
    if replace is None and extra is None and allow is None:
        return None
    for key, paths in (("carry_excluded_paths", replace), ("carry_excluded_paths_extra", extra)):
        bang = next((path for path in paths or [] if path.startswith("!")), None)
        if bang is not None:
            raise GuardError(f"[auto_merge] {key} entry {bang} may not start with !")
    out = (replace if replace is not None else list(DEFAULT_CARRY_EXCLUDED_PATHS)) + (extra or [])
    for entry in allow or []:
        why = carry_allow_error(entry)
        if why is not None:
            raise GuardError(f"[auto_merge] carry_excluded_paths_allow entry {entry} {why}")
        out.append(f"!{entry}")
    return out


def carry_allow_error(entry: str) -> str | None:
    """Why ``entry`` may not be a carry_excluded_paths_allow entry, or None. An
    entry is a repository path or ``<directory>/**``, under a
    DEFAULT_CARRY_EXCLUDED_PATHS glob, and overlapping no PROTECTED_CARRY_PATHS
    glob. A directory is not checked against a ``**/`` name glob, which
    carry_excluded enforces under it. Same as src/head_approval.rs
    ``carry_allow_error``."""
    tree = entry.endswith("/**")
    path = entry[:-3] if tree else entry
    segments = path.split("/")
    if any(segment in ("", ".", "..") for segment in segments) or any(
            char in path for char in "*?[\\!"):
        return "is not a repository path or <directory>/**"
    ancestors = ["/".join(segments[:count]) for count in range(1, len(segments) + 1)]
    if tree:
        covered = any(default.endswith("/**") and any(
            glob_match(default[:-3], ancestor) for ancestor in ancestors)
            for default in DEFAULT_CARRY_EXCLUDED_PATHS)
    else:
        covered = any(glob_match(default, path) for default in DEFAULT_CARRY_EXCLUDED_PATHS)
    if not covered:
        return "is not under a default carry exclusion; the allow list only re-includes defaults"
    for protected in PROTECTED_CARRY_PATHS:
        if tree and protected.startswith("**/"):
            continue
        parts = protected.split("/")
        head = parts[:len(segments)]
        if any(glob_match(protected, ancestor) for ancestor in ancestors) or (
                tree and len(parts) > len(segments) and "**" not in head
                and glob_match("/".join(head), path)):
            return f"overlaps {protected}, which always needs a verdict naming its exact head"
    return None


def carry_limits(approved: str, author: str | None, comments: list[dict[str, Any]],
                 reviews: list[dict[str, Any]], policy: dict[str, Any],
                 now: datetime | None = None) -> str | None:
    """Why the approval of ``approved`` may not carry at all, or None: its
    verdict has a ``carry: no`` line, or it is older than MAX_CARRY_AGE."""
    latest = _latest_on(counting_verdicts(author, comments, reviews, policy), approved.lower())
    at = latest[0] if latest is not None else None
    if at is None:
        return "the time of its verdict is unknown"
    if (now or datetime.now(timezone.utc)) - at > MAX_CARRY_AGE:
        return (f"its verdict is older than {int(MAX_CARRY_AGE.total_seconds() // 3600)}h "
                f"({at.strftime('%Y-%m-%dT%H:%M:%SZ')})")
    record = _deciding_approval_comment(approved, author, comments, reviews, policy)
    if record is None:
        record = next((review for review in reviews
                       if str(review.get("state") or "").upper() == "APPROVED"
                       and str(review.get("commit_id") or "").lower() == approved.lower()
                       and _timestamp(review.get("submitted_at")) == at), None)
    if record is not None and _NO_CARRY_LINE.search(str(record.get("body") or "")):
        return "its verdict says `carry: no`"
    return None


# The carry's git check (carry_merge_base_refusal): every merged parent on the
# carried chain, and every merge base of the approved head and the newest
# merged parent, must lie on the base branch's first-parent history, read
# from the base branch's tip. It reads commits from a
# bare blob-less partial clone per repository under CARRY_MIRROR_DIR_ENV
# (default ~/.cache/shipyard/carry-mirror), fetched from
# CARRY_MIRROR_REMOTE_ENV (a URL or path, ``{repo}`` replaced; default
# CARRY_MIRROR_REMOTE_DEFAULT). A check that cannot run refuses the carry, so
# ``off`` in either place stops every merge-only carry on this host. Same as
# src/head_approval/mirror.rs.
CARRY_MIRROR_DIR_ENV = "SHIPYARD_CARRY_MIRROR_DIR"
CARRY_MIRROR_REMOTE_ENV = "SHIPYARD_CARRY_MIRROR_REMOTE"
CARRY_MIRROR_REMOTE_DEFAULT = "https://github.com/{repo}.git"
CARRY_MIRROR_FETCH_TIMEOUT_SECONDS = 600
CARRY_MIRROR_QUICK_TIMEOUT_SECONDS = 60
# Longer than a fetch another check may be running under the lock.
CARRY_MIRROR_LOCK_WAIT_SECONDS = CARRY_MIRROR_FETCH_TIMEOUT_SECONDS + 60
# The gh the mirror's credential helper runs when GHAPP_REAL_GH is unset and
# this one is not installed: the first ``gh`` on PATH. Same as
# src/head_approval/mirror.rs ``DEFAULT_GH``.
CARRY_MIRROR_DEFAULT_GH = "/opt/homebrew/bin/gh"
EMPTY_TREE = "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
_REPO_NAME = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_.-]*/[A-Za-z0-9_][A-Za-z0-9_.-]*")
_FULL_SHA = re.compile(r"[0-9a-f]{40}")
# A base branch the fetch refspec may name: letters, digits and ``._/-``,
# starting with a letter or digit, with no ``..`` or ``//``, and not ending in
# ``/`` or ``.lock`` (in any case). Same as mirror.rs ``branch_name_ok``.
_BRANCH_NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9._/-]*")
# The credential helper is a shell command, so the gh it names is limited to
# an absolute path of characters a shell never interprets.
_SAFE_GH_PATH = re.compile(r"/[A-Za-z0-9_./+-]+")
# Configuration pinned on every git command the check runs, so nothing but
# the commits themselves decides what it reads: the empty tree as the only
# attribute source, no replace refs, no commit-graph read or written, and no
# hooks.
_MIRROR_PINS = (
    "-c", f"attr.tree={EMPTY_TREE}",
    "-c", "core.attributesFile=/dev/null",
    "-c", "core.useReplaceRefs=false",
    "-c", "core.commitGraph=false",
    "-c", "fetch.writeCommitGraph=false",
    "-c", "gc.writeCommitGraph=false",
    "-c", "core.hooksPath=/dev/null",
)
# The only local config keys a mirror may hold: what ``git init --bare`` and
# this guard write. Anything else (an include, a filter, a hook path) was put
# there by someone else, and the check does not run on it.
_MIRROR_CONFIG_KEYS = frozenset({
    "core.repositoryformatversion", "core.filemode", "core.bare", "core.ignorecase",
    "core.precomposeunicode", "core.symlinks", "core.logallrefupdates", "gc.auto",
    "remote.origin.url", "remote.origin.promisor", "remote.origin.partialclonefilter",
    "remote.origin.fetch", "credential.helper", "extensions.partialclone",
})
# Files that would change what the mirror's history means: attributes,
# grafts, a shallow boundary, objects borrowed from another store, a
# commit-graph standing in for the commits, or a ``commondir`` pointing the
# repository elsewhere. Any of them, in any form, refuses the check.
_MIRROR_STEERING_FILES = ("info/attributes", "info/grafts", "shallow",
                          "objects/info/alternates", "objects/info/http-alternates",
                          "objects/info/commit-graph", "objects/info/commit-graphs",
                          "commondir")


class _MirrorUnavailable(Exception):
    """The mirror cannot answer; the carry refuses."""


def _mirror_gh() -> str:
    """The gh the mirror's credential helper runs: GHAPP_REAL_GH, else
    CARRY_MIRROR_DEFAULT_GH when installed, else the first ``gh`` on PATH. It
    must be an absolute path of shell-inert characters."""
    import shutil
    named = os.environ.get("GHAPP_REAL_GH")
    if named:
        found = named
    elif os.access(CARRY_MIRROR_DEFAULT_GH, os.X_OK):
        found = CARRY_MIRROR_DEFAULT_GH
    else:
        found = shutil.which("gh") or ""
    if not _SAFE_GH_PATH.fullmatch(found):
        raise _MirrorUnavailable(
            f"the credential helper's gh {found!r} is not an absolute path of letters, "
            "digits and ./_+-")
    return found


def _mirror_app_token(gh: str) -> None:
    """Refuse unless ``gh`` would fetch with a GitHub App installation token
    (``ghs_``): under ghapp its config holds the App's token, and anywhere
    else it could fall back to a personal login. The token is never printed."""
    env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    try:
        done = subprocess.run([gh, "auth", "token", "--hostname", "github.com"], env=env,
                              stdin=subprocess.DEVNULL, capture_output=True, text=True,
                              timeout=CARRY_MIRROR_QUICK_TIMEOUT_SECONDS)
    except (OSError, subprocess.SubprocessError) as error:
        raise _MirrorUnavailable(f"cannot read gh's token: {type(error).__name__}") from None
    token = done.stdout.strip()
    if done.returncode != 0 or not token:
        raise _MirrorUnavailable("gh holds no token for github.com")
    if not token.startswith("ghs_"):
        raise _MirrorUnavailable(
            "gh would fetch as a personal account, not the GitHub App: the mirror fetches "
            "only with an App installation token (run it under ghapp)")


def _mirror_git(mirror: pathlib.Path | None, args: list[str], timeout: int,
                local_only: bool = False) -> subprocess.CompletedProcess:
    """``git`` with no system or global configuration, no replace refs and no
    attributes: only the mirror's own config, which this guard writes,
    applies. ``local_only`` refuses the partial clone's lazy fetch of a
    missing object: a presence check must not fetch one commit without its
    history. On a timeout the whole process group (git and the helpers it
    started) is killed, and ``_MirrorUnavailable`` raised."""
    env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL="/dev/null", GIT_ATTR_NOSYSTEM="1",
               GIT_TERMINAL_PROMPT="0", GIT_ASKPASS="/usr/bin/false",
               GIT_SSH_COMMAND="ssh -o BatchMode=yes", GIT_NO_REPLACE_OBJECTS="1")
    if local_only:
        env["GIT_NO_LAZY_FETCH"] = "1"
    where = ["-C", str(mirror)] if mirror is not None else []
    unix = os.name == "posix"
    # A path git prints need not be UTF-8; a decoding error must not escape.
    with subprocess.Popen(["git", *where, *_MIRROR_PINS, *args], env=env,
                          stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, text=True, encoding="utf-8",
                          errors="replace", start_new_session=unix) as child:
        try:
            stdout, stderr = child.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            if unix:
                import signal
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            else:
                child.kill()
            child.communicate()
            command = next((arg for arg in args if not arg.startswith("-") and "=" not in arg),
                           args[0])
            raise _MirrorUnavailable(f"git {command} timed out") from None
    return subprocess.CompletedProcess(child.args, child.returncode, stdout, stderr)


def _branch_name_ok(base: str) -> bool:
    return (_BRANCH_NAME.fullmatch(base) is not None and ".." not in base and "//" not in base
            and not base.endswith("/") and not base.lower().endswith(".lock"))


def _private_dir(path: pathlib.Path) -> str | None:
    """Why ``path`` is not a directory this user alone can write, or None."""
    try:
        info = path.lstat()
    except OSError as error:
        return f"cannot read {path}: {error}"
    if stat.S_ISLNK(info.st_mode):
        return f"{path} is a symlink"
    if not stat.S_ISDIR(info.st_mode):
        return f"{path} is not a directory"
    if info.st_uid != os.geteuid() or info.st_mode & 0o022:
        return f"{path} is writable by another user"
    return None


def _mirror_tampered(mirror: pathlib.Path) -> str | None:
    """Why ``mirror`` may not be trusted, or None. The check trusts the
    mirror's history, so a mirror another user can write, or one holding
    state this guard never writes, is refused."""
    for path in (mirror.parent, mirror):
        why = _private_dir(path)
        if why is not None:
            return why
    for name in _MIRROR_STEERING_FILES:
        path = mirror / name
        try:
            info = path.lstat()
        except FileNotFoundError:
            continue
        if not stat.S_ISREG(info.st_mode) or info.st_size:
            return f"the mirror holds {name}"
    keys = _mirror_git(mirror, ["config", "--local", "--name-only", "--list", "-z"],
                       CARRY_MIRROR_QUICK_TIMEOUT_SECONDS, local_only=True)
    if keys.returncode != 0:
        return "the mirror's config is unreadable"
    # Whole keys, split on NUL: a subsection may hold whitespace.
    foreign = sorted(key for key in keys.stdout.split("\0")
                     if key and key not in _MIRROR_CONFIG_KEYS)
    if foreign:
        return (f"the mirror's config holds {json.dumps(foreign[0])}, which the carry check "
                "never writes")
    replaced = _mirror_git(mirror, ["for-each-ref", "--count=1", "refs/replace/"],
                           CARRY_MIRROR_QUICK_TIMEOUT_SECONDS, local_only=True)
    if replaced.returncode != 0 or replaced.stdout.strip():
        return "the mirror holds replace refs"
    return None


def _on_first_parent(mirror: pathlib.Path, tip: str, commit: str) -> bool:
    """Whether ``commit`` is on ``tip``'s first-parent history: ``tip~n`` is
    ``commit`` for the ``n`` first-parent commits of ``tip`` it does not
    reach."""
    quick = CARRY_MIRROR_QUICK_TIMEOUT_SECONDS
    count = _mirror_git(mirror, ["rev-list", "--first-parent", "--count", tip, f"^{commit}"],
                        quick, local_only=True)
    steps = count.stdout.strip()
    if count.returncode != 0 or not (steps.isascii() and steps.isdigit()):
        raise _MirrorUnavailable(f"cannot read {commit[:12]}'s history")
    # Past the root there is no ``tip~n``, and ``commit`` is not on the history.
    at = _mirror_git(mirror, ["rev-parse", "--verify", "--quiet", f"{tip}~{steps}"], quick,
                     local_only=True)
    return at.returncode == 0 and at.stdout.strip() == commit


def _first_parent_refusal(mirror: pathlib.Path, base: str, approved: str,
                          merged: list[str], newest: str, reviewed_base: str | None,
                          api_tip: str) -> str | None:
    """Why the carry is off ``base``'s first-parent history, or None. The
    history is read from the fetched base tip, never from a merged parent:
    the head's author picks the merged parents, and a sibling's own tip
    carries its own first-parent history."""
    quick = CARRY_MIRROR_QUICK_TIMEOUT_SECONDS
    read = _mirror_git(mirror, ["rev-parse", "--verify", "refs/carry/tip^{commit}"], quick,
                       local_only=True)
    tip = read.stdout.strip()
    if read.returncode != 0 or not _FULL_SHA.fullmatch(tip):
        raise _MirrorUnavailable(f"cannot read the tip of {base}")
    if tip != api_tip:
        raise _MirrorUnavailable(
            f"the fetched tip of {base}, {tip[:12]}, is not the {api_tip[:12]} GitHub reports")
    for parent in merged:
        if not _on_first_parent(mirror, tip, parent):
            return (f"merged parent {parent[:12]} is not on {base}'s first-parent history: the "
                    f"merge brought in a commit that did not reach {base} as one of its own "
                    "updates")
    bases = _mirror_git(mirror, ["merge-base", "--all", approved, newest], quick,
                        local_only=True)
    found = bases.stdout.split()
    if bases.returncode != 0 or not found or not all(_FULL_SHA.fullmatch(sha) for sha in found):
        return f"{approved[:12]} and {newest[:12]} have no merge base"
    for found_base in found:
        if not _on_first_parent(mirror, tip, found_base):
            return (f"the merge base {found_base[:12]} of {approved[:12]} and {newest[:12]} is "
                    f"not on {base}'s first-parent history: the base absorbed a commit the "
                    "approved head carried, so the comparison the approval was given against "
                    "no longer shows what the head changes")
    if reviewed_base is None:
        return ("the approval records no review base (a `review-base: <sha>` line in its "
                "verdict trailer), so the carry cannot tell what the review was shown")
    if not _on_first_parent(mirror, tip, reviewed_base):
        return (f"the review base {reviewed_base[:12]} the approval recorded is not on "
                f"{base}'s first-parent history")
    if not _is_ancestor(mirror, reviewed_base, approved):
        return (f"the review base {reviewed_base[:12]} the approval recorded is not an "
                f"ancestor of the approved head {approved[:12]}: the merge base of a "
                "comparison against the head always is, so the line does not name the "
                "comparison the reviewer read")
    for found_base in found:
        if not _is_ancestor(mirror, found_base, reviewed_base):
            return (f"the merge base {found_base[:12]} of {approved[:12]} and {newest[:12]} is "
                    f"newer than the review base {reviewed_base[:12]} the approval recorded: "
                    f"{base} took in a commit the approved head carried after the review (a "
                    "merge-queue commit it was built on), so the comparison the reviewer read "
                    "no longer shows what the head changes")
    return None


def _is_ancestor(mirror: pathlib.Path, commit: str, descendant: str) -> bool:
    done = _mirror_git(mirror, ["merge-base", "--is-ancestor", commit, descendant],
                       CARRY_MIRROR_QUICK_TIMEOUT_SECONDS, local_only=True)
    if done.returncode not in (0, 1):
        raise _MirrorUnavailable(f"cannot read {commit[:12]}'s history")
    return done.returncode == 0


# The merge-tree proof's own pins, on its ``merge-tree`` command only: git's
# default rename detection, a directory rename reported as a conflict rather
# than applied, and no renormalization. Attributes are already pinned to the
# empty tree (_MIRROR_PINS), so no ``merge=union`` or driver resolves a
# conflict silently.
_MERGE_TREE_PINS = (
    "-c", "merge.renames=true",
    "-c", "merge.directoryRenames=conflict",
    "-c", "merge.renormalize=false",
)
CARRY_MERGE_TREE_TIMEOUT_SECONDS = 300


def _merge_tree_refusal(mirror: pathlib.Path, approved: str, newest: str, head: str,
                        record: dict[str, Any] | None) -> str | None:
    """Why ``head`` is not exactly git's clean merge of ``approved`` and
    ``newest``, or None (and ``record["tree"]`` set to the tree it wrote).

    Run only after _first_parent_refusal passed, on the same mirror. The two
    commits must have exactly one merge base: a criss-cross merges a virtual
    base no comparison shows. ``merge-tree --write-tree`` must exit clean and
    write ``head``'s own tree, so every line at ``head`` is reviewed content
    or base content combined by git's deterministic merge. A conflict, a hand
    edit or a different tree refuses; a merge that cannot run raises
    _MirrorUnavailable. The blob-less mirror fetches the blobs the merge
    reads on demand."""
    quick = CARRY_MIRROR_QUICK_TIMEOUT_SECONDS
    bases = _mirror_git(mirror, ["merge-base", "--all", approved, newest], quick,
                        local_only=True)
    found = bases.stdout.split()
    if bases.returncode != 0:
        raise _MirrorUnavailable(f"cannot read the merge bases of {approved[:12]}")
    if len(found) != 1:
        return (f"{approved[:12]} and {newest[:12]} have {len(found) or 'no'} merge bases, "
                "not one, so git's merge is not one the review can stand for")
    read = _mirror_git(mirror, ["rev-parse", "--verify", f"{head}^{{tree}}"], quick,
                       local_only=True)
    tree = read.stdout.strip()
    if read.returncode != 0 or not _FULL_SHA.fullmatch(tree):
        raise _MirrorUnavailable(f"cannot read {head[:12]}'s tree")
    merge = _mirror_git(mirror, [*_MERGE_TREE_PINS, "merge-tree", "--write-tree",
                                 "--no-messages", approved, newest],
                        CARRY_MERGE_TREE_TIMEOUT_SECONDS)
    written = merge.stdout.split("\n", 1)[0].strip()
    if merge.returncode == 1:
        return (f"merging {newest[:12]} into {approved[:12]} conflicts, so the head "
                "resolved a conflict no reviewer was shown")
    if merge.returncode != 0 or not _FULL_SHA.fullmatch(written):
        raise _MirrorUnavailable(f"git merge-tree failed: {merge.stderr.strip()[-200:]}")
    if written != tree:
        return (f"{head[:12]}'s tree is not git's merge of {approved[:12]} and "
                f"{newest[:12]} ({written[:12]}): the merge was edited")
    if record is not None:
        record["tree"] = written
    return None


def _open_lock(path: pathlib.Path) -> int:
    """The lock file, opened without following a symlink or blocking (a FIFO
    planted at the path would otherwise hang the open), created readable only
    by this user, never truncated, and refused unless it is a regular file."""
    lock = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_NONBLOCK
                   | getattr(os, "O_NOFOLLOW", 0), 0o600)
    if not stat.S_ISREG(os.fstat(lock).st_mode):
        os.close(lock)
        raise OSError(f"{path} is not a regular file")
    return lock


def carry_merge_base_refusal(repo: str, base: str, approved: str, merged: list[str],
                             newest: str, reviewed_base: str | None = None,
                             merge_tree_head: str | None = None,
                             record: dict[str, Any] | None = None) -> str | None:
    """Why the merge-only carry from ``approved`` across merges of ``merged``
    (newest first, ``newest`` among them) is refused, or None.

    Every merged parent, and every merge base of ``approved`` and ``newest``,
    must lie on ``base``'s first-parent history, read from its tip. A merge
    base reached through a merge's second parent is a commit the approved
    head carried that reached the base by another route (a sibling or
    stacked pull request landing by a merge commit). The comparison against
    the base then starts at that commit, and anything the pull request did to
    it, such as reverting it, drops out of every listing the carry reads: the
    head would land a change no reviewer was shown. A merged parent off that
    history (a sibling's own commit) would move the merge base the same way.
    No merge base of ``approved`` and ``newest`` may be newer than
    ``reviewed_base``, the base commit the review's comparison was taken
    against (``review_base``), which must itself be on that history and an
    ancestor of ``approved``; an approval that recorded none refuses on every
    base. A merge-queue commit the approved head was built on lands by a
    fast-forward, so it reaches the first-parent history, but only after the
    review, and a queue turned off later leaves no sign it ever did. The
    tip fetched must be the one the API reports. A check that cannot run (no git,
    a fetch that fails, a timeout, a mirror it does not trust, no App token)
    refuses too. Same as src/head_approval/mirror.rs ``merge_base_refusal``.

    With ``merge_tree_head``, once every condition above holds, that head
    must also be exactly git's clean merge of ``approved`` and ``newest``
    (_merge_tree_refusal), read from the same fetch under the same lock."""
    template = os.environ.get(CARRY_MIRROR_REMOTE_ENV) or CARRY_MIRROR_REMOTE_DEFAULT
    root_text = os.environ.get(CARRY_MIRROR_DIR_ENV) or ""
    if template.strip().lower() == "off" or root_text.strip().lower() == "off":
        return (f"its merge base cannot be checked ({CARRY_MIRROR_REMOTE_ENV} or "
                f"{CARRY_MIRROR_DIR_ENV} is off)")
    home = os.environ.get("HOME") or ""
    if not root_text and not home:
        return ("its merge base cannot be checked (the mirror directory is unknown: neither "
                f"{CARRY_MIRROR_DIR_ENV} nor HOME is set)")
    if not _REPO_NAME.fullmatch(repo) or ".." in repo:
        return f"its merge base cannot be checked ({repo!r} is not a repository name)"
    if not _branch_name_ok(base):
        return f"its merge base cannot be checked ({json.dumps(base)} is not a branch name)"
    approved, newest = approved.lower(), newest.lower()
    reviewed_base = reviewed_base.lower() if reviewed_base is not None else None
    merge_tree_head = merge_tree_head.lower() if merge_tree_head is not None else None
    merged = [sha.lower() for sha in merged]
    optional = [sha for sha in (reviewed_base, merge_tree_head) if sha is not None]
    if not all(_FULL_SHA.fullmatch(sha) for sha in (approved, newest, *merged, *optional)):
        return "its merge base cannot be checked (a commit is not a full SHA)"
    root = (pathlib.Path(root_text) if root_text
            else pathlib.Path(home) / ".cache" / "shipyard" / "carry-mirror")
    owner, name = repo.lower().split("/")
    mirror = root / owner / f"{name}.git"
    remote = template.replace("{repo}", repo)
    try:
        try:
            import fcntl
        except ImportError:
            raise _MirrorUnavailable("this host cannot lock the mirror") from None
        helper = ""
        if remote.startswith("https://"):
            gh = _mirror_gh()
            _mirror_app_token(gh)
            helper = f"!{gh} auth git-credential"
        try:
            ref = run_real_gh(["api", f"repos/{repo}/git/ref/heads/{base}"])
        except GuardError as error:
            raise _MirrorUnavailable(f"cannot read the tip of {base}: {error}") from None
        api_tip = (str(((ref or {}).get("object") or {}).get("sha") or "").lower()
                   if isinstance(ref, dict) else "")
        if not _FULL_SHA.fullmatch(api_tip):
            raise _MirrorUnavailable(f"cannot read the tip of {base}")
        # Every base needs the review base: a merge queue lands a commit the
        # approved head was built on by a fast-forward, and a queue turned off
        # (or reading as off) after such a commit landed leaves no trace of it.
        if reviewed_base is None:
            return ("the approval records no review base (a `review-base: <sha>` line in its "
                    "verdict trailer), so the carry cannot tell what the review was shown")
        # Nothing is written until the root, the owner directory and any
        # existing mirror are known to be this user's alone.
        for directory in (root, mirror.parent):
            if not os.path.lexists(directory):
                try:
                    os.makedirs(directory, mode=0o700, exist_ok=True)
                    directory.chmod(0o700)
                except OSError as error:
                    raise _MirrorUnavailable(f"cannot create the mirror: {error}") from None
            why = _private_dir(directory)
            if why is not None:
                raise _MirrorUnavailable(why)
        if os.path.lexists(mirror):
            why = _private_dir(mirror)
            if why is not None:
                raise _MirrorUnavailable(why)
        try:
            lock = _open_lock(mirror.parent / f"{name}.lock")
        except OSError as error:
            raise _MirrorUnavailable(f"cannot lock the mirror: {error}") from None
        try:
            waited = time.monotonic()
            while True:
                try:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError:
                    if time.monotonic() - waited > CARRY_MIRROR_LOCK_WAIT_SECONDS:
                        raise _MirrorUnavailable("another check holds the mirror") from None
                    time.sleep(0.25)
            if not (mirror / "HEAD").is_file():
                made = _mirror_git(None, ["init", "-q", "--bare", str(mirror)],
                                   CARRY_MIRROR_QUICK_TIMEOUT_SECONDS)
                if made.returncode != 0:
                    raise _MirrorUnavailable(
                        f"cannot create the mirror: {made.stderr.strip()[-200:]}")
                mirror.chmod(0o700)
                why = _private_dir(mirror)
                if why is not None:
                    raise _MirrorUnavailable(why)
            for key, value in (("gc.auto", "0"), ("remote.origin.url", remote),
                               ("remote.origin.promisor", "true"),
                               ("remote.origin.partialclonefilter", "blob:none"),
                               ("credential.helper", helper)):
                done = _mirror_git(mirror, ["config", key, value],
                                   CARRY_MIRROR_QUICK_TIMEOUT_SECONDS)
                if done.returncode != 0:
                    raise _MirrorUnavailable(
                        f"cannot configure the mirror: {done.stderr.strip()[-200:]}")
            tampered = _mirror_tampered(mirror)
            if tampered is not None:
                raise _MirrorUnavailable(tampered)
            # The base tip is fetched every time: it is what the check reads
            # first-parent history from.
            wanted = [f"+refs/heads/{base}:refs/carry/tip"]
            for sha in dict.fromkeys((approved, newest, *merged, *optional)):
                held = _mirror_git(mirror, ["cat-file", "-e", f"{sha}^{{commit}}"],
                                   CARRY_MIRROR_QUICK_TIMEOUT_SECONDS, local_only=True)
                if held.returncode != 0:
                    wanted.append(sha)
            fetched = _mirror_git(
                mirror, ["fetch", "-q", "--filter=blob:none", "--no-tags",
                         "--no-write-fetch-head", "origin", *wanted],
                CARRY_MIRROR_FETCH_TIMEOUT_SECONDS)
            if fetched.returncode != 0:
                raise _MirrorUnavailable(
                    f"cannot fetch the commits: {fetched.stderr.strip()[-200:]}")
            refusal = _first_parent_refusal(mirror, base, approved, merged, newest,
                                            reviewed_base, api_tip)
            if refusal is not None or merge_tree_head is None:
                return refusal
            return _merge_tree_refusal(mirror, approved, newest, merge_tree_head, record)
        finally:
            os.close(lock)
    except _MirrorUnavailable as error:
        return f"its merge base cannot be checked ({error})"
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        return f"its merge base cannot be checked ({error})"


def _blob_rule_refusal(repo: str, approved: str, head: str,
                       before: dict[str, tuple[str, str, bool]],
                       after: dict[str, tuple[str, str, bool]],
                       before_compare: dict[str, Any], after_compare: dict[str, Any],
                       base_before: str, base_after: str) -> str | None:
    """Why the blob rule refuses, or None: every file the pull request
    changes keeps, at ``head``, the blob, mode and rename source it had at
    ``approved``, and the base changed none of them between the two merge
    bases."""
    if sorted(before) != sorted(after):
        changed = sorted(set(before) ^ set(after))
        return f"the set of files the pull request changes moved ({changed[0]})"
    for name, (status, sha, _) in sorted(before.items()):
        if after[name][:2] != (status, sha):
            return f"{name} at {head[:12]} is not the blob approved at {approved[:12]}"
    before_sources = _rename_sources(before_compare)
    after_sources = _rename_sources(after_compare)
    for name in sorted(before):
        if before_sources.get(name) != after_sources.get(name):
            return (f"{name} is renamed from {after_sources.get(name) or 'nothing'} at "
                    f"{head[:12]}, from {before_sources.get(name) or 'nothing'} when approved")
    # The comparison carries no file mode, so a merge that only flips a
    # file's executable bit keeps its blob: read the modes themselves.
    present = sorted(name for name, (status, _, _) in before.items() if status != "removed")
    if present:
        approved_modes = tree_modes(repo, approved, present)
        head_modes = tree_modes(repo, head, present)
        for name in present:
            if approved_modes.get(name) != head_modes.get(name):
                return (f"{name} at {head[:12]} does not keep the mode approved at "
                        f"{approved[:12]}")
    if base_before != base_after:
        moved = run_real_gh(["api", f"repos/{repo}/compare/{base_before}...{base_after}"])
        if not isinstance(moved, dict):
            return "what the base changed is unreadable"
        # A rename counts under both names, on either side: a base edit to
        # a file the pull request renames from would be dropped by a merge
        # that keeps the approved destination.
        pr_paths = set(before) | set(before_sources.values()) | set(after_sources.values())
        both = sorted(pr_paths & _base_touched(moved))
        if both:
            return f"{both[0]} was changed by both the pull request and the base"
    return None


def _merge_tree_paths_moved(before: dict[str, tuple[str, str, bool]],
                            after: dict[str, tuple[str, str, bool]],
                            before_compare: dict[str, Any],
                            after_compare: dict[str, Any]) -> str | None:
    """Why the head changes other files than the approved head did, or
    None: the same paths, with the same status and rename sources."""
    if sorted(before) != sorted(after):
        changed = sorted(set(before) ^ set(after))
        return (f"the head changes other files than the approved head did ({changed[0]}), so "
                "a reviewed change would land in a file the review did not show")
    for name in sorted(before):
        if before[name][0] != after[name][0]:
            return f"{name} is {after[name][0]} at the head, {before[name][0]} when approved"
    if _rename_sources(before_compare) != _rename_sources(after_compare):
        return "the head's renames are not the approved head's"
    return None


def merge_only_carry(repo: str, base: str, approved: str, head: str,
                     excluded: list[str] | tuple[str, ...] = DEFAULT_CARRY_EXCLUDED_PATHS,
                     record: dict[str, Any] | None = None,
                     reviewed_base: str | None = None) -> str | None:
    """``None`` when the approval of ``approved`` carries to ``head``; else why not.

    It carries only when every commit on the first-parent chain from ``head``
    back to ``approved`` is a two-parent merge whose merged parent is on
    ``base`` and inside the newest merged parent, the pull request changes no
    excluded path and no binary file, and one of two rules holds:

    - the blob rule (_blob_rule_refusal): every file the pull request
      changes has, at ``head``, the same blob and mode it had at
      ``approved``, and the base changed none of them since;
    - the merge-tree rule, tried only when the blob rule refuses
      (_merge_tree_refusal): ``head``'s tree is exactly git's clean merge of
      ``approved`` and the newest merged parent, which have one merge base.
      A base edit to a file the pull request changes then carries when git
      merges it cleanly; a hand edit or a conflict resolution does not.

    Under either rule every merge base of ``approved`` and the
    newest merged parent, and every merged parent, must also lie on the base
    branch's first-parent history read from its tip, and no merge base may be
    newer than ``reviewed_base``, the base the approval's review was shown
    (carry_merge_base_refusal), from a local git mirror; a check that cannot
    run, or an approval that recorded no review base, refuses.
    """
    try:
        compare = run_real_gh(["api", f"repos/{repo}/compare/{approved}...{head}"])
        if not isinstance(compare, dict):
            return "the comparison is unreadable"
        if compare.get("status") != "ahead" or compare.get("behind_by") != 0:
            return f"{head[:12]} does not descend from {approved[:12]}"
        commits = compare.get("commits") or []
        if len(commits) != compare.get("total_commits"):
            return "the comparison lists only some of its commits"
        parents_of = {
            str(commit.get("sha")).lower(): [str(parent.get("sha")).lower()
                                             for parent in commit.get("parents") or []]
            for commit in commits
        }
        # The update's own commits are the first-parent chain from the new head
        # back to the approved one; the rest arrived through merged parents.
        sha = head.lower()
        merges = 0
        newest_merged = None
        merged_parents: list[str] = []
        while sha != approved.lower():
            merges += 1
            if merges > MAX_CARRY_MERGES:
                return (f"it would carry across more than {MAX_CARRY_MERGES} base merges; "
                        "the head needs a new verdict")
            parents = parents_of.get(sha)
            if parents is None:
                return f"commit {sha[:12]} is outside the comparison"
            if len(parents) != 2:
                return f"commit {sha[:12]} is not a merge"
            on_base = run_real_gh(["api", f"repos/{repo}/compare/{parents[1]}...{base}"])
            if not isinstance(on_base, dict) or on_base.get("status") not in ("ahead", "identical"):
                return f"merged parent {parents[1][:12]} is not on {base}"
            merged_parents.append(parents[1])
            if newest_merged is None:
                newest_merged = parents[1]
            else:
                # The listings below are pinned to the newest merged parent, so
                # every older one must already be inside it. A newest merge of
                # an older base commit would otherwise pin both listings to that
                # old commit, and a head that dropped newer base content would
                # list the same files as the approved one.
                covered = run_real_gh(
                    ["api", f"repos/{repo}/compare/{parents[1]}...{newest_merged}"])
                if not isinstance(covered, dict) or covered.get("status") not in (
                        "ahead", "identical"):
                    return (f"merged parent {parents[1][:12]} is not an ancestor of "
                            f"{newest_merged[:12]}, the base commit the newest merge brought "
                            "in; the head needs a new verdict")
            sha = parents[0]
        # Both listings are taken against the base commit the newest update
        # merged, not the live base branch: the carry is a fact about the two
        # heads and must not change while they do not. Once the base absorbs a
        # commit the pull request also carries (a stacked or sibling pull
        # request landing), the live branch has two merge bases with the head,
        # the three-dot listing can pick the other one, and a carried approval
        # stops carrying with no new push (pulp 13540). Same as
        # src/head_approval.rs ``merge_only_carry_record``.
        pin = newest_merged or base
        before_compare = run_real_gh(["api", f"repos/{repo}/compare/{pin}...{approved}"])
        after_compare = run_real_gh(["api", f"repos/{repo}/compare/{pin}...{head}"])
        if not isinstance(before_compare, dict) or not isinstance(after_compare, dict):
            return "the pull request's files are unreadable"
        before = _pr_files(before_compare, f"compare/{pin[:12]}...{approved[:12]}")
        after = _pr_files(after_compare, f"compare/{pin[:12]}...{head[:12]}")
        excluded_path = carry_excluded(
            set(before) | set(after) | set(_rename_sources(before_compare).values())
            | set(_rename_sources(after_compare).values()), list(excluded))
        if excluded_path is not None:
            return excluded_path
        binary = binary_files(repo, before, approved)
        if not binary:
            # A file the head changes otherwise than the approved head did
            # (git's merge followed a base rename, or edited it) is read at
            # the head.
            differs = {name: entry for name, entry in after.items()
                       if before.get(name, ("", "", False))[:2] != entry[:2]}
            binary = binary_files(repo, differs, head) if differs else []
        if binary:
            return f"the pull request changes a binary file ({binary[0]})"
        base_before = (before_compare.get("merge_base_commit") or {}).get("sha")
        base_after = (after_compare.get("merge_base_commit") or {}).get("sha")
        if not isinstance(base_before, str) or not isinstance(base_after, str):
            return "the merge bases are unreadable"
        blob_refusal = _blob_rule_refusal(repo, approved, head, before, after, before_compare,
                                          after_compare, base_before, base_after)
        if blob_refusal is not None and newest_merged is None:
            return blob_refusal
        if blob_refusal is not None:
            # The merge-tree rule keeps the files the review was shown: git's
            # merge follows a base rename, and would move a reviewed hunk into
            # a file no reviewer saw it in.
            moved = _merge_tree_paths_moved(before, after, before_compare, after_compare)
            if moved is not None:
                return f"{blob_refusal}; the merge-tree rule: {moved}"
        # Last, since it may fetch: every merged parent and every merge base
        # must be on the base's own first-parent history, read from the base
        # tip, with the review base (carry_merge_base_refusal). Where the blob
        # rule refused, the head must also be git's clean merge of the
        # approved head and the newest merged parent (the merge-tree rule);
        # any refusal or a proof that cannot run keeps the carry refused.
        proof: dict[str, Any] = {}
        if newest_merged is not None:
            foreign = carry_merge_base_refusal(
                repo, base, approved, merged_parents, newest_merged, reviewed_base,
                merge_tree_head=head if blob_refusal is not None else None, record=proof)
            if foreign is not None:
                return (foreign if blob_refusal is None
                        else f"{blob_refusal}; the merge-tree rule: {foreign}")
            if blob_refusal is not None and not proof.get("tree"):
                return f"{blob_refusal}; the merge-tree rule: no tree was proved"
        if record is not None:
            record.update(kind="merge", approved=approved, head=head, old_base=base_before,
                          new_base=base_after, merges=merges, files=len(before),
                          rule="blob" if blob_refusal is None else "merge-tree")
            if blob_refusal is not None:
                record.update(tree=proof["tree"], blob_refusal=blob_refusal)
    except GuardError as error:
        return f"the carry cannot be checked ({error})"
    return None


# Rollups: same rule as src/rollup.rs ``accept``. A rollup head has no verdict
# of its own; it lands only when every merge on its first-parent chain merges a
# member's exact approved head and nothing else changed.
ROLLUP_BRANCH_PREFIX = "shipyard-train/rollup-"
ROLLUP_MEMBER_CAP = 4
TRAIN_KILL_ENV = "SHIPYARD_TRAIN"
TRAIN_PAUSE_FILE = "train.pause"


def train_config(config_text: str | None) -> dict[str, Any]:
    """The base's ``[train]`` table with its defaults (off). A value of the wrong
    type or out of range raises GuardError: it never turns rollups on."""
    config: dict[str, Any] = {"enabled": False, "mode": "off", "landing": "merge-queue",
                              "max_members": ROLLUP_MEMBER_CAP, "exclude_paths": [],
                              "hot_files": [], "require_counted_approval": True}
    if config_text is None:
        return config
    try:
        import tomllib
        section = tomllib.loads(config_text).get("train")
    except (ImportError, ValueError) as error:
        raise GuardError(f"the base's [train] cannot be read: {error}") from error
    if section is None:
        return config
    if not isinstance(section, dict):
        raise GuardError("the base's [train] is not a table")
    for key in ("enabled", "require_counted_approval"):
        if key in section:
            if not isinstance(section[key], bool):
                raise GuardError(f"[train] {key} is not true or false")
            config[key] = section[key]
    for key, allowed in (("mode", ("off", "burst", "rollup")),
                         ("landing", ("merge-queue", "direct"))):
        if key in section:
            if section[key] not in allowed:
                raise GuardError(f"[train] {key} {section[key]!r} is not one of {allowed}")
            config[key] = section[key]
    if "max_members" in section:
        members = section["max_members"]
        if (not isinstance(members, int) or isinstance(members, bool)
                or not 1 <= members <= ROLLUP_MEMBER_CAP):
            raise GuardError(f"[train] max_members must be a whole number from 1 to "
                             f"{ROLLUP_MEMBER_CAP}")
        config["max_members"] = members
    for key in ("exclude_paths", "hot_files"):
        if key in section:
            value = section[key]
            if not isinstance(value, list) or not all(isinstance(item, str) for item in value):
                raise GuardError(f"[train] {key} is not a list of strings")
            config[key] = value
    return config


def train_stopped(repo: str, kill: str | None, guards_dir: pathlib.Path | None) -> str | None:
    """Why this host's train is stopped for ``repo``: ``SHIPYARD_TRAIN`` is
    ``off``, ``0`` or ``false``, or ``off:<owner/repo>``, or a ``train.pause``
    file is in the guards directory. Same as src/merge_train.rs
    ``kill_switch``."""
    value = (kill or "").strip()
    if value:
        word, _, target = value.partition(":")
        if value.lower() in ("off", "0", "false") or (
                target and word.lower() == "off" and target.strip().lower() == repo.lower()):
            return f"{TRAIN_KILL_ENV}={value} stops the train on this host"
    if guards_dir is not None and (guards_dir / TRAIN_PAUSE_FILE).exists():
        return f"the train is paused ({guards_dir / TRAIN_PAUSE_FILE})"
    return None


def _compare_files(repo: str, range_: str) -> tuple[dict[str, tuple[str, str, bool]], str,
                                                       dict[str, str]]:
    compare = run_real_gh(["api", f"repos/{repo}/compare/{range_}"])
    if not isinstance(compare, dict):
        raise GuardError(f"compare/{range_} is unreadable")
    merge_base = (compare.get("merge_base_commit") or {}).get("sha")
    if not isinstance(merge_base, str):
        raise GuardError(f"compare/{range_}: no merge base")
    return _pr_files(compare, f"compare/{range_}"), merge_base.lower(), _rename_sources(compare)


def _touched(files: dict[str, Any], sources: dict[str, str]) -> set[str]:
    return set(files) | set(sources.values())


def _same_change(what: str, expected: dict[str, tuple[str, str, bool]],
                 expected_sources: dict[str, str], found: dict[str, tuple[str, str, bool]],
                 found_sources: dict[str, str]) -> str | None:
    differ = sorted(set(expected) ^ set(found))
    if differ:
        return f"{what} changes {differ[0]}, which the member does not, or misses it"
    for name, (status, sha, _) in sorted(expected.items()):
        found_status, found_sha, _ = found[name]
        if status != found_status or sha.lower() != found_sha.lower():
            return (f"{what} leaves {name} {found_status} at blob {found_sha[:12]}, not the "
                    f"member's approved {status} at {sha[:12]}")
        if expected_sources.get(name) != found_sources.get(name):
            return f"{what} renames {name} from somewhere else"
    return None


def member_review(repo: str, number: int, head: str, policy: dict[str, Any],
                  counted: bool) -> str | None:
    """Why rollup member ``#number`` at ``head`` does not count, or None: the
    same review rule as any landing, at its own exact head; a carried approval
    counts only when ``counted`` (``require_counted_approval``) is off."""
    pull = run_real_gh(["api", f"repos/{repo}/pulls/{number}"])
    if not isinstance(pull, dict):
        raise GuardError(f"member #{number} is unreadable")
    author = (pull.get("user") or {}).get("login")
    # No author is never "nobody to exclude": the self-approval rule needs it.
    if not is_login(author):
        raise GuardError(f"member #{number} names no canonical author login")
    comments, reviews = verdict_listing(repo, number)
    # The same base-change rule as any landing (`without_voided_approvals`).
    comments, reviews, _ = without_voided_approvals(
        repo, number, head, author, comments, reviews, policy,
        (pull.get("base") or {}).get("ref"))
    allowed, why = review_verdict(head, author, comments, reviews, policy)
    approved = head
    if not allowed:
        approved = approved_earlier_head(head, author, comments, reviews, policy)
        base = ((pull.get("base") or {}).get("ref"))
        if counted or approved is None or not isinstance(base, str):
            return f"member #{number}: {why}"
        refusal = (carry_limits(approved, author, comments, reviews, policy)
                   or merge_only_carry(repo, base, approved, head,
                                       policy.get("carry_excluded",
                                                  list(DEFAULT_CARRY_EXCLUDED_PATHS)),
                                       reviewed_base=review_base(approved, author, comments,
                                                                 reviews, policy)))
        if refusal is not None:
            return f"member #{number}: {why} The approval of {approved[:12]} does not carry: {refusal}"
    own = self_approval(approved, author, comments, reviews, policy)
    if own is not None:
        return f"member #{number}: {own}"
    # The same GraphQL edit rule as any landing (`_edit_checked`).
    deciding = deciding_approval(approved, author, comments, reviews, policy)
    if deciding.get("verdict_comment_id") is not None and deciding.get("verdict_from_api"):
        node_id = deciding.get("verdict_node_id")
        if not isinstance(node_id, str) or not node_id:
            raise GuardError(f"member #{number}'s approval comment carries no node id")
        edited = comment_last_edited(node_id)
        if edited is not None:
            return (f"member #{number}: its approval comment {deciding['verdict_comment_id']} "
                    f"was edited at {edited}, so it does not count")
    return None


def rollup_acceptance(repo: str, number: int, head: str, pull: dict[str, Any],
                      config: dict[str, Any], policy: dict[str, Any],
                      review: Any = member_review) -> tuple[str | None, list[dict[str, Any]]]:
    """``(refusal, members)``: whether rollup ``#number`` at ``head`` lands.

    Same rule as src/rollup.rs ``accept``: (a) each member head is the current
    head of an open pull request on the base whose own review counts at that
    head; (b) the first-parent chain back to the base commit is only merges
    whose second parents are those heads, each changing exactly its member's
    files to the member's blobs; (c) members change disjoint files, the head
    keeps every member blob and mode, and the base touched no member file
    since the member's merge base nor since the rollup was formed; (d) no
    member changes an excluded path, and no two a hot one."""
    members: list[dict[str, Any]] = []
    if not (config["enabled"] and config["mode"] == "rollup"):
        return ('the base does not take rollups ([train] enabled = true, mode = "rollup")',
                members)
    stopped = train_stopped(repo, os.environ.get(TRAIN_KILL_ENV), _guards_dir())
    if stopped is not None:
        return stopped, members
    head = head.lower()
    if not str((pull.get("head") or {}).get("ref") or "").startswith(ROLLUP_BRANCH_PREFIX):
        return f"PR #{number}'s branch is not a {ROLLUP_BRANCH_PREFIX}* rollup", members
    head_repo = (((pull.get("head") or {}).get("repo") or {}).get("full_name") or "")
    if str(head_repo).lower() != repo.lower():
        return f"PR #{number}'s rollup branch is not in {repo}", members
    base = str((pull.get("base") or {}).get("ref") or "")
    union, base_sha, union_sources = _compare_files(repo, f"{base}...{head}")
    ref = run_real_gh(["api", f"repos/{repo}/git/ref/heads/{base}"])
    tip = str(((ref or {}).get("object") or {}).get("sha") or "").lower() \
        if isinstance(ref, dict) else ""
    if len(tip) not in (40, 64):
        raise GuardError(f"the tip of {base} is unreadable")
    links: list[tuple[str, str]] = []
    sha = head
    while sha != base_sha:
        if len(links) == config["max_members"]:
            return (f"the first-parent chain from {head[:12]} does not reach the base commit "
                    f"{base_sha[:12]} within {config['max_members']} merges"), members
        commit = run_real_gh(["api", f"repos/{repo}/commits/{sha}"])
        parents = [str(parent.get("sha")).lower() for parent in
                   (commit.get("parents") if isinstance(commit, dict) else None) or []]
        if len(parents) != 2:
            return (f"commit {sha[:12]} on the rollup's first-parent chain is not a two-parent "
                    "merge: a rollup is only merges of member heads"), members
        links.append((sha, parents[1]))
        sha = parents[0]
    if not links:
        return "the rollup merges no member", members
    links.reverse()
    seen: dict[str, int] = {}
    expected: dict[str, tuple[str, str, bool]] = {}
    expected_sources: dict[str, str] = {}
    previous = base_sha
    for merge, member_head in links:
        pulls = run_real_gh(["api", f"repos/{repo}/commits/{member_head}/pulls"])
        drafts = [item.get("number") for item in pulls or [] if isinstance(item, dict)
                  and item.get("state") == "open" and item.get("draft") is True
                  and str((item.get("head") or {}).get("sha") or "").lower() == member_head
                  ] if isinstance(pulls, list) else []
        if drafts:
            return f"member #{drafts[0]} is a draft; a draft never joins a rollup", members
        open_heads = [item.get("number") for item in pulls or [] if isinstance(item, dict)
                      and item.get("state") == "open"
                      and str((item.get("head") or {}).get("sha") or "").lower() == member_head
                      and (item.get("base") or {}).get("ref") == base
                      and item.get("number") != number] if isinstance(pulls, list) else []
        if len(open_heads) != 1 or not isinstance(open_heads[0], int):
            return (f"{member_head[:12]} is not the current head of exactly one open pull "
                    f"request on {base}"), members
        member = open_heads[0]
        if any(entry["pr"] == member for entry in members):
            return f"member #{member} is merged more than once", members
        refusal = review(repo, member, member_head, policy, config["require_counted_approval"])
        if refusal is not None:
            return refusal, members
        own, own_base, own_sources = _compare_files(repo, f"{base_sha}...{member_head}")
        files = _touched(own, own_sources)
        for name in sorted(files):
            if name in seen:
                return (f"members #{seen[name]} and #{member} both change {name}; rollup "
                        "members change disjoint files"), members
            seen[name] = member
        if own_base != base_sha:
            moved, _, moved_sources = _compare_files(repo, f"{own_base}...{base_sha}")
            both = sorted(_touched(moved, moved_sources) & files)
            if both:
                return (f"the base changed {both[0]} after member #{member}'s merge base "
                        f"{own_base[:12]}; the member must be updated and approved again before "
                        "it joins a rollup"), members
        step, _, step_sources = _compare_files(repo, f"{previous}...{merge}")
        refusal = _same_change(f"the rollup's merge {merge[:12]} of #{member}", own, own_sources,
                               step, step_sources)
        if refusal is not None:
            return refusal, members
        expected.update(own)
        expected_sources.update(own_sources)
        members.append({"pr": member, "head": member_head, "merge": merge,
                        "files": sorted(files)})
        previous = merge
    refusal = _same_change(f"the rollup head {head[:12]}", expected, expected_sources, union,
                           union_sources)
    if refusal is not None:
        return refusal, members
    # Checked apart, so a carry allow never re-includes a rollup exclusion.
    excluded_path = carry_excluded(set(seen), list(config["exclude_paths"])) or carry_excluded(
        set(seen), list(policy.get("carry_excluded", list(DEFAULT_CARRY_EXCLUDED_PATHS))))
    if excluded_path is not None:
        return f"a rollup member cannot land this way: {excluded_path}", members
    for pattern in config["hot_files"]:
        hot = sorted({owner for name, owner in seen.items() if glob_match(pattern, name)})
        if len(hot) > 1:
            return (f"members {hot} each change a hot file ({pattern}); at most one member of a "
                    "rollup may"), members
    present = sorted(name for name, (status, _, _) in union.items() if status != "removed")
    head_modes = tree_modes(repo, head, present) if present else {}
    for entry in members:
        names = [name for name in entry["files"] if name in present]
        modes = tree_modes(repo, entry["head"], names) if names else {}
        for name in names:
            if head_modes.get(name) != modes.get(name):
                return (f"{name} has mode {head_modes.get(name)} at the rollup head and "
                        f"{modes.get(name)} at member #{entry['pr']}'s approved head"), members
    if tip != base_sha:
        moved, _, moved_sources = _compare_files(repo, f"{base_sha}...{tip}")
        both = sorted(_touched(moved, moved_sources) & set(seen))
        if both:
            return (f"the base changed {both[0]}, which a member changes, after the rollup was "
                    f"formed on {base_sha[:12]}; form it again"), members
    return None, members


def rebase_carry_enabled() -> bool:
    """Whether this host carries approvals across a rebase (off unless turned on)."""
    switch = os.environ.get(REBASE_CARRY_ENV)
    if switch == "1":
        return True
    if switch == "0":
        return False
    return (_guards_dir() / REBASE_CARRY_FILE).is_file()


def patch_id(diff: str) -> str | None:
    """``git patch-id --stable`` of a diff (no repository needed); ``None`` when empty."""
    try:
        completed = subprocess.run(["git", "patch-id", "--stable"], input=diff,
                                   capture_output=True, text=True, check=False, timeout=60)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise GuardError(f"cannot run git patch-id: {error}") from error
    if completed.returncode != 0:
        raise GuardError(f"git patch-id failed: {completed.stderr.strip()[-200:]}")
    ids = [line.split()[0] for line in completed.stdout.splitlines() if line.strip()]
    if len(ids) > 1:
        raise GuardError("the diff read as more than one patch")
    return ids[0] if ids else None


def required_not_run_in_full(repo: str, base: str, head: str) -> str | None:
    """Why a required check on ``head`` did not run in full, or ``None``."""
    required = _required_contexts(run_real_gh, repo, base)
    if not required:
        return None
    runs = run_real_gh(["api", f"repos/{repo}/commits/{head}/check-runs?per_page=100"])
    listed = runs.get("check_runs") if isinstance(runs, dict) else None
    if not isinstance(listed, list) or runs.get("total_count") != len(listed):
        raise GuardError(f"the check runs of {head[:12]} are unreadable or partial")
    for context in required:
        named = [run for run in listed if isinstance(run, dict) and run.get("name") == context]
        if not named:
            continue
        latest = max(named, key=lambda run: run.get("id") if isinstance(run.get("id"), int) else 0)
        if latest.get("status") == "completed" and latest.get("conclusion") in NOT_RUN_IN_FULL:
            return f"required check `{context}` on {head[:12]} concluded `{latest['conclusion']}`"
        reused = _reused_receipt(repo, latest)
        if reused is not None:
            return f"required check `{context}` on {head[:12]} reused a receipt ({reused})"
    return None


def _reused_receipt(repo: str, run: dict[str, Any]) -> str | None:
    """The reason of a ``shipyard-receipt-decision`` annotation with verdict
    ``reuse`` on ``run`` (see docs/validation-signals.md), else ``None``."""
    run_id = run.get("id")
    output = run.get("output") if isinstance(run.get("output"), dict) else {}
    if not isinstance(run_id, int) or not output.get("annotations_count"):
        return None
    annotations = run_real_gh(["api", f"repos/{repo}/check-runs/{run_id}/annotations?per_page=100"])
    if not isinstance(annotations, list):
        raise GuardError(f"the annotations of check run {run_id} are unreadable")
    for annotation in annotations:
        if not isinstance(annotation, dict) or annotation.get("title") != RECEIPT_DECISION_TITLE:
            continue
        try:
            decision = json.loads(str(annotation.get("message") or ""))
        except json.JSONDecodeError as error:
            raise GuardError(f"check run {run_id} has an unparseable receipt decision") from error
        if isinstance(decision, dict) and decision.get("verdict") == "reuse":
            return str(decision.get("reason") or "no reason given")
    return None


# ---------------------------------------------------------------------------
# Tiered required checks: the twin of src/deferred_tier.rs.
# ---------------------------------------------------------------------------


def tier_policy(config_text: str | None) -> tuple[list[str], str | None]:
    """``(tiered_required_checks, tier_record_app)`` from the base's config;
    ``([], None)`` when no check is tiered."""
    if not config_text or "tiered_required_checks" not in config_text:
        return [], None
    try:
        import tomllib
    except ImportError as error:
        raise GuardError("the base config names tiered checks, and reading it needs "
                         "Python 3.11 or later (tomllib)") from error
    try:
        queue = tomllib.loads(config_text).get("queue")
    except tomllib.TOMLDecodeError as error:
        raise GuardError(f"the base config does not parse: {error}") from error
    names = queue.get("tiered_required_checks") if isinstance(queue, dict) else None
    if names is None:
        return [], None
    if (not isinstance(names, list)
            or not all(isinstance(name, str) and name.strip() for name in names)):
        raise GuardError("`queue.tiered_required_checks` is not a list of check names")
    if not names:
        return [], None
    app = queue.get("tier_record_app")
    app = app.strip() if isinstance(app, str) else ""
    if not app:
        raise GuardError("`queue.tiered_required_checks` is set but `queue.tier_record_app` "
                         "names no app")
    if app.lower() == ACTIONS_APP:
        raise GuardError(f"`queue.tier_record_app` may not be `{ACTIONS_APP}`: pull request "
                         "jobs act as that app and could rewrite its records")
    if app.lower() == FLEET_AUTHOR:
        raise GuardError(f"`queue.tier_record_app` may not be `{FLEET_AUTHOR}`: every agent "
                         "posts as the fleet App, so it could write a record")
    return names, app


def _check_runs(repo: str, head: str, api_json: Any) -> list[dict[str, Any]]:
    pages = api_json(["api", "--paginate", "--slurp",
                      f"repos/{repo}/commits/{head}/check-runs?per_page=100"])
    pages = pages if isinstance(pages, list) else [pages]
    listed: list[dict[str, Any]] = []
    total = None
    for page in pages:
        runs = page.get("check_runs") if isinstance(page, dict) else None
        if not isinstance(runs, list):
            raise GuardError(f"the check runs of {head[:12]} are unreadable")
        total = page.get("total_count")
        listed.extend(run for run in runs if isinstance(run, dict))
    if total != len(listed):
        raise GuardError(f"the check runs of {head[:12]} are partial")
    return listed


def _claim_receipt_app_matches(run: dict[str, Any], configured: str | int) -> bool:
    """Match the check-run's immutable GitHub App identity to the base policy."""
    app = run.get("app")
    if not isinstance(app, dict):
        return False
    if isinstance(configured, int):
        return app.get("id") == configured
    return app.get("slug") == configured


def parse_claim_receipt(
    run: dict[str, Any], repo: str, pr: int, head: str,
    context: str, app: str | int,
) -> dict[str, Any] | None:
    """Return a strict, head-bound durable reviewer-claim receipt.

    A receipt is a completed successful check run with the protected context
    and App identity. Its summary is a closed JSON object; unknown fields,
    malformed timestamps/epoch, or a mismatched repository/PR/head are all
    rejected. ``None`` means this run is not the configured receipt, while a
    malformed matching run raises ``GuardError`` so callers fail closed.
    """
    if run.get("name") != context:
        return None
    if not _claim_receipt_app_matches(run, app):
        raise GuardError(f"claim receipt `{context}` was produced by an unexpected GitHub App")
    # Failed, cancelled, queued and in-progress rows are historical or
    # revoked receipts. They do not certify the head; a current success is
    # selected below, while malformed successful rows still fail closed.
    if run.get("status") != "completed" or run.get("conclusion") != "success":
        return None
    output = run.get("output")
    summary = output.get("summary") if isinstance(output, dict) else None
    if not isinstance(summary, str) or not summary.strip():
        raise GuardError(f"claim receipt `{context}` has no JSON summary")
    try:
        value = json.loads(summary)
    except json.JSONDecodeError as error:
        raise GuardError(f"claim receipt `{context}` summary is not JSON") from error
    if not isinstance(value, dict):
        raise GuardError(f"claim receipt `{context}` summary is not an object")
    required = {"schema", "repo", "pr", "head_sha", "epoch", "reviewer",
                "claimed_at", "deadline_at"}
    if set(value) != required or value.get("schema") != CLAIM_RECEIPT_SCHEMA:
        raise GuardError(f"claim receipt `{context}` has an unexpected schema")
    # The producer writes the canonical (lower-cased) slug; GitHub slugs are
    # case-insensitive, so the binding is too.
    receipt_repo = value.get("repo")
    if (not isinstance(receipt_repo, str) or receipt_repo.lower() != repo.lower()
            or value.get("pr") != pr):
        raise GuardError(f"claim receipt `{context}` is bound to another pull request")
    receipt_head = value.get("head_sha")
    if not isinstance(receipt_head, str) or not re.fullmatch(r"(?:[0-9a-f]{64}|[0-9a-f]{40})", receipt_head):
        raise GuardError(f"claim receipt `{context}` has an invalid head")
    if receipt_head.lower() != head.lower():
        raise GuardError(f"claim receipt `{context}` names another head")
    if type(value.get("epoch")) is not int or value["epoch"] <= 0:
        raise GuardError(f"claim receipt `{context}` has an invalid epoch")
    reviewer = value.get("reviewer")
    if not isinstance(reviewer, str) or not reviewer.strip():
        raise GuardError(f"claim receipt `{context}` has no reviewer identity")
    for key in ("claimed_at", "deadline_at"):
        parsed = _timestamp(value.get(key))
        if parsed is None:
            raise GuardError(f"claim receipt `{context}` has an invalid {key} timestamp")
    deadline = _timestamp(value["deadline_at"])
    claimed = _timestamp(value["claimed_at"])
    now = datetime.now(timezone.utc)
    if claimed > now:
        raise GuardError(f"claim receipt `{context}` is future-dated")
    if deadline <= claimed:
        raise GuardError(f"claim receipt `{context}` has a non-forward deadline")
    # Expired receipts are normal history after a reviewer handoff. They do
    # not certify the head, but they must not poison a later valid receipt for
    # the same check name; malformed, future-dated and wrong-identity rows
    # still fail closed above.
    if deadline <= now:
        return None
    return value


def reviewer_claim_receipt(
    repo: str, pr: int, head: str, policy: dict[str, Any], approval: dict[str, Any],
) -> str | None:
    """Validate the optional configured claim receipt for a deciding approval."""
    context = policy.get("claim_receipt")
    app = policy.get("claim_app")
    if context is None and app is None:
        return None
    if not isinstance(context, str) or not context or app is None:
        raise GuardError("reviewer claim receipt policy is incomplete")
    listed = _check_runs(repo, head, run_real_gh)
    candidates = [run for run in listed if run.get("name") == context]
    # A newer check-run with the same protected name is the revocation or
    # replacement record for its older success. Real GitHub rows always carry
    # numeric ids; fixtures and older API shims may not, so retain the strict
    # exactly-one behavior when no ids are available.
    run_ids = [run.get("id") for run in candidates]
    if candidates and all(isinstance(run_id, int) for run_id in run_ids):
        latest = max(candidates, key=lambda run: run["id"])
        matches = [parse_claim_receipt(latest, repo, pr, head, context, app)]
    else:
        matches = [parse_claim_receipt(run, repo, pr, head, context, app)
                   for run in candidates]
    receipts = [receipt for receipt in matches if receipt is not None]
    if len(receipts) != 1:
        raise GuardError(f"expected exactly one valid reviewer claim receipt `{context}` on {head[:12]}")
    signer = approval.get("signer") if isinstance(approval, dict) else None
    if not isinstance(signer, str) or not signer.strip():
        raise GuardError("the deciding approval has no signer identity")
    if receipts[0]["reviewer"].lower() != signer.lower():
        raise GuardError("reviewer claim receipt identity does not match the deciding approval")
    approved_at = _timestamp(approval.get("approved_at")) if isinstance(approval, dict) else None
    if approved_at is None:
        raise GuardError("the deciding approval has no readable timestamp")
    claimed_at = _timestamp(receipts[0]["claimed_at"])
    deadline_at = _timestamp(receipts[0]["deadline_at"])
    if claimed_at is None or deadline_at is None or not (claimed_at <= approved_at < deadline_at):
        raise GuardError("the deciding approval was outside the reviewer claim window")
    return (f"reviewer claim epoch {receipts[0]['epoch']} by {receipts[0]['reviewer']} "
            f"consumed for head {head[:12]}")


def _app_slug(run: dict[str, Any]) -> Any:
    return (run.get("app") or {}).get("slug") if isinstance(run.get("app"), dict) else None


def _tier_records(listed: list[dict[str, Any]], check: str, run_id: int,
                  run_attempt: int, record_app: str) -> list[dict[str, Any]]:
    """The tier records bound to one run attempt of ``check``."""
    records = []
    for record in listed:
        if (record.get("name") != TIER_RECORD_PREFIX + check
                or _app_slug(record) != record_app or record.get("status") != "completed"):
            continue
        output = record.get("output") if isinstance(record.get("output"), dict) else {}
        try:
            summary = json.loads(str(output.get("summary") or ""))
        except json.JSONDecodeError:
            continue
        if (isinstance(summary, dict) and summary.get("schema") == TIER_RECORD_SCHEMA
                and summary.get("check") == check and summary.get("run_id") == run_id
                and summary.get("run_attempt") == run_attempt
                and isinstance(summary.get("tier"), str) and summary["tier"].strip()):
            records.append(summary)
    return records


def checks_scope(log: str) -> str:
    """The ``Checks`` scope of a job's token, from the TOKEN_PERMISSIONS_HEADER
    group of its log; ``none`` when the group does not list it. Raises
    :class:`GuardError` when the group is missing, never closes, or holds a
    line that is not ``<Scope>: read|write|none``. Same as src/deferred_tier.rs."""
    def text(line: str) -> str:
        line = line.rstrip("\r")
        stamp, _, rest = line.partition(" ")
        return rest if rest and stamp.endswith("Z") and "T" in stamp else line

    lines = iter(text(line) for line in log.splitlines())
    if not any(line.removeprefix("##[group]").strip() == TOKEN_PERMISSIONS_HEADER
               for line in lines):
        raise GuardError(f"its log has no `{TOKEN_PERMISSIONS_HEADER}` group")
    checks = None
    for line in lines:
        line = line.strip()
        if line == "##[endgroup]":
            return checks or "none"
        scope, colon, level = line.partition(":")
        scope, level = scope.strip(), level.strip().lower()
        if not colon or not scope or level not in ("read", "write", "none"):
            raise GuardError(f"its `{TOKEN_PERMISSIONS_HEADER}` group has an unparseable "
                             f"line `{line}`")
        if scope.lower() == "checks":
            if checks is not None:
                raise GuardError(f"its `{TOKEN_PERMISSIONS_HEADER}` group lists `Checks` twice")
            checks = level
    raise GuardError(f"its `{TOKEN_PERMISSIONS_HEADER}` group never closes")


def _tested_merge(repo: str, pr: int, base: str, head: str, record: dict[str, Any],
                  api_json: Any) -> str | None:
    """Why a full-lane record does not prove it tested this pull request's
    merge ref at the current head, or ``None`` when it does.

    All of these must hold: ``tested_ref`` is ``refs/pull/<n>/merge`` for this
    pull request; ``tested_sha``'s parents are exactly ``[merged_base, head]``,
    in GitHub's order (base first, head second); and ``merged_base`` is on the
    base branch. A bare branch, a merge of an older head, the reversed order,
    another ref, or a record missing any of the three fields is not. Same as
    src/deferred_tier.rs ``tested_merge``.
    """
    def is_sha(value: Any) -> bool:
        return isinstance(value, str) and re.fullmatch(r"(?:[0-9a-f]{64}|[0-9a-f]{40})", value) is not None

    tested = record.get("tested_sha")
    if not is_sha(tested):
        return "its record names no `tested_sha`"
    if tested.lower() == head.lower():
        return f"it tested the bare branch at {head[:12]}, not a merge with the base"
    merge_ref = f"refs/pull/{pr}/merge"
    tested_ref = record.get("tested_ref")
    if not isinstance(tested_ref, str):
        return f"its record names no `tested_ref` ({merge_ref})"
    if tested_ref != merge_ref:
        return f"it tested `{tested_ref}`, not this pull request's `{merge_ref}`"
    merged_base = record.get("merged_base")
    if not is_sha(merged_base):
        return "its record names no `merged_base`"
    try:
        commit = api_json(["api", f"repos/{repo}/commits/{tested}"])
    except GuardError as error:
        return f"tested commit {tested[:12]} is unreadable: {error}"
    parents = [parent.get("sha") for parent in (commit.get("parents") or [])
               if isinstance(parent, dict) and isinstance(parent.get("sha"), str)
               ] if isinstance(commit, dict) else []
    if len(parents) != 2:
        return (f"tested commit {tested[:12]} has {len(parents)} parent(s), so it is not "
                "a merge")
    first, second = parents
    # GitHub's refs/pull/<n>/merge puts the base first and the head second.
    if second.lower() != head.lower():
        if first.lower() == head.lower():
            return (f"tested commit {tested[:12]} has the head as its first parent, the "
                    f"reverse of GitHub's merge ref, so it is not {merge_ref}")
        return (f"tested commit {tested[:12]} is not a merge of the current head {head[:12]} "
                f"(its parents are {first[:12]} and {second[:12]}): a stale merge")
    if first.lower() != merged_base.lower():
        return (f"its record names `merged_base` {merged_base[:12]} but tested commit "
                f"{tested[:12]} merged {first[:12]}")
    try:
        compare = api_json(["api", f"repos/{repo}/compare/{merged_base}...{base}"])
    except GuardError as error:
        return f"whether {merged_base[:12]} is on `{base}` is unreadable: {error}"
    if isinstance(compare, dict) and compare.get("status") in ("identical", "ahead"):
        return None
    return f"tested commit {tested[:12]} merged {merged_base[:12]}, which is not on `{base}`"


def tier_blockers(repo: str, head: str, tiered: list[str], record_app: str,
                  pr: int, base: str,
                  api_json: Any = None, api_text: Any = None) -> list[dict[str, Any]]:
    """What holds ``head`` back for each tiered check, as ``{check, blocker, ...}``.

    The tier is never read from annotations, which the code under test can
    print. Per tiered check, its latest check run on the head must be a
    completed GitHub Actions job, and the tier records bound to that job's run
    attempt, created by ``record_app`` (never the Actions app, whose records a
    pull request job could PATCH), must exist and none may say ``deferred``. Each
    must show it tested this pull request's merge at the current head
    (:func:`_tested_merge`). Then, as defence in depth, the job's own token may
    not have been able to write check runs. Raises
    :class:`GuardError` when the check runs cannot be read in full.
    """
    api_json = api_json or run_real_gh
    api_text = api_text or run_real_gh_text
    listed = _check_runs(repo, head, api_json)
    latest: dict[str, dict[str, Any]] = {}
    for run in listed:
        name, run_id = run.get("name"), run.get("id")
        if isinstance(name, str) and isinstance(run_id, int):
            if name not in latest or run_id > latest[name]["id"]:
                latest[name] = run
    blockers = []
    for check in tiered:
        found = {"check": check, "head": head, "pr": pr}
        run = latest.get(check)
        if run is None:
            blockers.append({**found, "blocker": "pending", "status": "missing"})
            continue
        if run.get("status") != "completed":
            blockers.append({**found, "blocker": "pending",
                             "status": run.get("status") or "unknown"})
            continue
        if _app_slug(run) != ACTIONS_APP:
            blockers.append({**found, "blocker": "unreadable", "reason": (
                "it is not a GitHub Actions job, so no tier record can be bound to it")})
            continue
        try:
            job = api_json(["api", f"repos/{repo}/actions/jobs/{run['id']}"])
        except GuardError as error:
            blockers.append({**found, "blocker": "unreadable",
                             "reason": f"job {run['id']} unreadable: {error}"})
            continue
        run_id = job.get("run_id") if isinstance(job, dict) else None
        attempt = job.get("run_attempt") if isinstance(job, dict) else None
        if not isinstance(run_id, int) or not isinstance(attempt, int):
            blockers.append({**found, "blocker": "unreadable",
                             "reason": f"job {run['id']} names no run_id and run_attempt"})
            continue
        records = _tier_records(listed, check, run_id, attempt, record_app)
        if not records:
            blockers.append({**found, "blocker": "missing_record", "run_id": run_id,
                             "run_attempt": attempt})
            continue
        deferred = next((record for record in records
                         if record["tier"].strip().lower() == DEFERRED_TIER), None)
        if deferred is not None:
            blockers.append({**found, "blocker": "deferred", "record": deferred})
            continue
        untested = next(((record, why) for record in records
                         if (why := _tested_merge(repo, pr, base, head, record, api_json))),
                        None)
        if untested is not None:
            blockers.append({**found, "blocker": "untested_merge", "record": untested[0],
                             "reason": untested[1]})
            continue
        # Read only when the records would allow: a refusal needs no log.
        try:
            level = checks_scope(api_text(["api", f"repos/{repo}/actions/jobs/{run['id']}/logs"]))
        except GuardError as error:
            blockers.append({**found, "blocker": "unreadable",
                             "reason": f"job {run['id']}: {error}"})
            continue
        if level not in ("read", "none"):
            blockers.append({**found, "blocker": "checks_writable", "level": level})
    return blockers


def _explain_blocker(blocker: dict[str, Any]) -> tuple[str, str]:
    """``(why, fix)`` for one tier blocker; same text as src/deferred_tier.rs."""
    check, head = blocker["check"], blocker["head"][:12]
    kind = blocker["blocker"]
    if kind == "pending" and blocker["status"] == "missing":
        why = f"tiered required check `{check}` has not run on {head}"
    elif kind == "pending":
        why = f"tiered required check `{check}` on {head} is {blocker['status']}, not completed"
    elif kind == "deferred":
        record = blocker["record"]
        runs_in = record.get("full_suite_runs_in")
        why = (f"required check `{check}` on {head} ran only the deferred tier (selector "
               f"{record.get('selector') or 'unknown'}"
               + (f"; full suite runs in {runs_in}" if runs_in else "")
               + "); its success is not a full-suite result")
    elif kind == "untested_merge":
        why = (f"the full lane of tiered required check `{check}` on {head} did not test this "
               f"pull request's merge with its base ({blocker['reason']})")
    elif kind == "checks_writable":
        why = (f"the job of tiered required check `{check}` on {head} ran with "
               f"`checks: {blocker['level']}`, so it could have rewritten its own tier record")
    elif kind == "missing_record":
        why = (f"tiered required check `{check}` on {head} has no `{TIER_RECORD_PREFIX}{check}` "
               f"record for run {blocker['run_id']} attempt {blocker['run_attempt']}, so its "
               "tier is unproven")
    else:
        why = f"the tier of required check `{check}` on {head} cannot be read ({blocker['reason']})"
    if kind == "pending":
        fix = (f"wait for `{check}` to complete; the steward's native-arm backstop arms the "
               "head once it is green and its tier is full")
    elif kind in ("deferred", "untested_merge"):
        record, pr = blocker["record"], blocker["pr"]
        workflow = record.get("full_lane_workflow")
        what = (f"`{workflow}`" if isinstance(workflow, str) and workflow.strip()
                else f"the workflow of `{check}`")
        fix = (f"dispatch {what} with `{FULL_LANE_PR_INPUT}={pr}` as the fleet App and wait "
               "for the full lane")
    elif kind == "checks_writable":
        fix = (f"give the `{check}` job `checks: read` or `checks: none` in its workflow "
               "permissions and rerun it")
    elif kind == "missing_record":
        fix = (f"the workflow publishes a `{TIER_RECORD_PREFIX}{check}` check run for this run "
               "attempt (docs/ghapp-guards.md)")
    else:
        fix = "read it again once GitHub answers"
    return why, fix


def deferred_tier_refusal(targets: list[dict[str, Any]], repo: str | None) -> bool:
    """Print and return whether a tiered required check holds a target back.

    No override exists: the correct path (have the full lane run) is always
    available, and a deferred head is never ready to land.
    """
    refused: list[tuple[str, dict[str, Any] | None]] = []
    for target in targets:
        target_repo = target.get("repo") or repo
        number, head, base = target.get("pr"), target.get("head"), target.get("base")
        label = f"PR #{number}"
        if (not target_repo or not isinstance(head, str) or not head or not base
                or not isinstance(number, int)):
            refused.append((f"{label}: cannot tell which head and base would land, so its "
                            "test tier cannot be checked", None))
            continue
        try:
            tiered, record_app = tier_policy(base_config_text(target_repo, base))
            found = (tier_blockers(target_repo, head, tiered, record_app, number, base)
                     if tiered and record_app else [])
        except GuardError as error:
            refused.append((f"{label}: cannot read the test tier of its tiered required checks "
                            f"({error}); refusing to land a head that may be untested", None))
            continue
        for blocker in found:
            why, fix = _explain_blocker(blocker)
            refused.append((f"{label}: {why}", {
                "what": why, "cause": f"tier_{blocker['blocker']}",
                "evidence": f"https://github.com/{target_repo}/pull/{number}",
                "command": fix, "safe_to_auto_apply": False,
                "verify": (f"the latest `{blocker['check']}` run on {head[:12]} is completed and "
                           f"its `{TIER_RECORD_PREFIX}{blocker['check']}` record is not "
                           f"`{DEFERRED_TIER}`, and the same landing command passes this guard"),
            }))
    if not refused:
        return False
    print(
        f"queue-arm-guard: refusing to arm or merge a head whose tiered required checks have "
        f"not proven their full lane: {' | '.join(message for message, _ in refused)} "
        "Each `queue-arm-guard: fix:` line below says what to do next.",
        file=sys.stderr,
    )
    for _, fix in refused:
        if fix is not None:
            print(f"queue-arm-guard: fix: {json.dumps(fix, sort_keys=True)}", file=sys.stderr)
    return True


def _same_patch(old_diff: str, new_diff: str, record: dict[str, Any]) -> str | None:
    """Condition 1: the diff's ``git patch-id --stable`` did not change."""
    old_id, new_id = patch_id(old_diff), patch_id(new_diff)
    record["patch_id"] = old_id
    if old_id is None or old_id != new_id:
        return f"the diff's patch-id changed ({(old_id or 'none')[:12]} -> {(new_id or 'none')[:12]})"
    return None


# Git calls a file binary when a NUL byte appears in its first 8000 bytes.
BINARY_PROBE_BYTES = 8000


def _raw_head(repo: str, commit: str, path: str) -> bytes | None:
    """The first ``BINARY_PROBE_BYTES`` of ``path`` at ``commit``, by a ranged
    read of its raw URL, or ``None`` when the raw URL cannot be read (the API
    ignores ``Range``, the contents endpoint included; raw.githubusercontent.com
    honours it).

    This helps public repositories only: gh sends no ``Authorization`` header
    to raw.githubusercontent.com, so for a private repository the read fails
    and the caller falls back to the full blob read with its size check. That
    fallback is correct; it just saves nothing there.

    Raises GuardError when the read answers but returns other than exactly
    ``min(BINARY_PROBE_BYTES, size)`` bytes: a short read is never text.
    """
    from urllib.parse import quote
    real_gh = os.environ.get("GHAPP_REAL_GH", "/opt/homebrew/bin/gh")
    url = f"https://raw.githubusercontent.com/{repo}/{commit}/{quote(path)}"
    try:
        completed = subprocess.run(
            [real_gh, "api", "-i", "-H", f"Range: bytes=0-{BINARY_PROBE_BYTES - 1}", url],
            check=False, capture_output=True, timeout=60,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    if completed.returncode != 0:
        return None
    raw = completed.stdout
    split = raw.find(b"\r\n\r\n")
    head, body = ((raw[:split], raw[split + 4:]) if split >= 0
                  else raw.partition(b"\n\n")[::2])
    lines = head.decode("latin-1").splitlines()
    status = lines[0].split()[1] if lines and len(lines[0].split()) > 1 else ""
    headers = {key.strip().lower(): value.strip()
               for key, _, value in (line.partition(":") for line in lines[1:])}
    if status == "206":
        match = re.fullmatch(r"bytes \d+-\d+/(\d+)", headers.get("content-range", ""))
        if match is None:
            raise GuardError(f"cannot tell whether {path} is binary: the ranged read has no size")
        size = int(match.group(1))
    elif status == "200":
        size = int(headers.get("content-length", -1))
    else:
        return None
    if len(body) != min(BINARY_PROBE_BYTES, size) and not (status == "200" and len(body) == size):
        raise GuardError(f"cannot tell whether {path} is binary: the read returned {len(body)} "
                         f"of {min(BINARY_PROBE_BYTES, size)} bytes")
    return body[:BINARY_PROBE_BYTES]


def blob_is_binary(repo: str, sha: str, commit: str | None = None, path: str | None = None) -> bool:
    """Whether blob ``sha`` is binary by git's rule (a NUL byte early on).

    GitHub omits a comparison's ``patch`` for a binary file, but also for a
    text file too large to show (a one-line JSON fixture of hundreds of KB),
    so a missing patch alone does not say binary. With ``commit`` and
    ``path`` only the first 8000 bytes are read, which works for public
    repositories; otherwise, or when that read is unavailable (any private
    repository), the whole blob is read and its length must equal its
    reported size. Raises GuardError when the blob cannot be read whole:
    unknown is a refusal, never "binary" and never text.
    """
    import base64
    if commit and path:
        head = _raw_head(repo, commit, path)
        if head is not None:
            return b"\0" in head
    try:
        blob = run_real_gh(["api", f"repos/{repo}/git/blobs/{sha}"])
    except GuardError as error:
        raise GuardError(f"cannot tell whether blob {sha[:12]} is binary: {error}") from error
    if not isinstance(blob, dict) or blob.get("encoding") != "base64":
        raise GuardError(f"cannot tell whether blob {sha[:12]} is binary: it is unreadable")
    try:
        data = base64.b64decode(str(blob.get("content") or ""))
    except ValueError as error:
        raise GuardError(f"cannot tell whether blob {sha[:12]} is binary: {error}") from error
    if not isinstance(blob.get("size"), int) or len(data) != blob["size"]:
        raise GuardError(f"cannot tell whether blob {sha[:12]} is binary: {len(data)} bytes "
                         f"read of {blob.get('size')}")
    return b"\0" in data[:BINARY_PROBE_BYTES]


def binary_files(repo: str, files: dict[str, tuple[str, str, bool]],
                 commit: str | None = None) -> list[str]:
    """The files a comparison lists that are binary: those with no text patch
    whose blob is binary. A file with a patch is text. ``commit`` is where
    the listed files that were not removed can be read by path."""
    return sorted(
        name for name, (status, sha, has_patch) in files.items()
        if not has_patch and blob_is_binary(
            repo, sha, commit if status != "removed" else None, name)
    )


def _rename_sources(compare: dict[str, Any]) -> dict[str, str]:
    """``filename -> previous_filename`` for every rename a comparison lists."""
    return {
        item["filename"]: item["previous_filename"]
        for item in compare.get("files") or []
        if isinstance(item, dict) and isinstance(item.get("filename"), str)
        and isinstance(item.get("previous_filename"), str)
    }


def _same_files(before: dict[str, tuple[str, str, bool]], after: dict[str, tuple[str, str, bool]],
                head: str, before_sources: dict[str, str] | None = None,
                after_sources: dict[str, str] | None = None) -> str | None:
    """Condition 2: the same files, with the same status and, for a rename,
    the same source."""
    if sorted(before) != sorted(after):
        changed = sorted(set(before) ^ set(after))
        return f"the set of files the pull request changes moved ({changed[0]})"
    for name in sorted(before):
        if before[name][0] != after[name][0]:
            return f"{name} is {after[name][0]} at {head[:12]}, {before[name][0]} when approved"
    before_sources, after_sources = before_sources or {}, after_sources or {}
    for name in sorted(before):
        if before_sources.get(name) != after_sources.get(name):
            return (f"{name} is renamed from {after_sources.get(name) or 'nothing'} at {head[:12]}, "
                    f"from {before_sources.get(name) or 'nothing'} when approved")
    return None


def _base_touched(moved: dict[str, Any]) -> set[str]:
    """Every path the base changed between the two merge bases, counting both
    names of a rename, so a file it renamed or deleted is visible."""
    files = moved.get("files")
    if not isinstance(files, list):
        raise GuardError("the base's changes list no files")
    if len(files) >= COMPARE_FILE_CAP:
        raise GuardError(f"the base's changes list {len(files)} files, GitHub's cap; it may be partial")
    touched: set[str] = set()
    for item in files:
        if not isinstance(item, dict) or not isinstance(item.get("filename"), str):
            raise GuardError("the base's changes list a file with no name")
        touched.add(item["filename"])
        if isinstance(item.get("previous_filename"), str):
            touched.add(item["previous_filename"])
    return touched


def _reapplies_exactly(repo: str, approved: str, head: str,
                       before: dict[str, tuple[str, str, bool]],
                       after: dict[str, tuple[str, str, bool]],
                       base_touched: set[str], rename_sources: set[str] | None = None) -> str | None:
    """Condition 3: re-applying the approved diff onto the new merge base gives
    exactly the new head's tree. That is proved, not computed: the base touched
    (changed, renamed or deleted) none of the pull request's files between the
    merge bases, and every one of them has, at the new head, the blob and mode
    it was approved with. No binary change is accepted."""
    binary = binary_files(repo, before, approved)
    if binary:
        return f"the pull request changes a binary file ({binary[0]})"
    # A rename's source is the pull request's file too: a base edit to it
    # would be dropped by a rebase that keeps the approved destination.
    both = sorted((set(before) | set(after) | (rename_sources or set())) & base_touched)
    if both:
        return f"{both[0]} was changed, renamed or deleted by the base between the merge bases"
    for name, (status, approved_blob, _) in sorted(before.items()):
        if name not in after:
            continue  # condition 2's finding
        if status != "removed" and after[name][1] != approved_blob:
            return f"{name} at {head[:12]} is not the blob approved at {approved[:12]}"
    present = sorted(name for name, (status, _, _) in before.items()
                     if status != "removed" and name in after)
    if present:
        approved_modes = tree_modes(repo, approved, present)
        head_modes = tree_modes(repo, head, present)
        for name in present:
            if approved_modes.get(name) != head_modes.get(name):
                return f"{name} at {head[:12]} does not keep the mode approved at {approved[:12]}"
    return None


def rebase_carry(repo: str, base: str, approved: str, head: str,
                 excluded: list[str] | tuple[str, ...] = DEFAULT_CARRY_EXCLUDED_PATHS,
                 reviewed_base: str | None = None) -> tuple[str | None, dict[str, Any]]:
    """``(None, record)`` when the approval of ``approved`` carries across a
    rebase to ``head``; else ``(why not, record)``.

    Four conditions, each checked on its own and every failing one named:

    1. the pull request's diff has the same ``git patch-id --stable`` at both
       heads (each against its own merge base);
    2. it changes the same files, with the same status;
    3. re-applying the approved diff onto the new merge base gives exactly the
       new head's tree: the base touched (changed, renamed or deleted) none of
       the pull request's files between the merge bases, the new merge base
       descends from the old one, and every file keeps its approved blob and
       mode, so no conflict was resolved by hand;
    4. no required check on the new head concluded ``skipped`` or ``neutral``
       or reused a receipt: the carry covers the review, never the checks.

    First, every merge base of ``approved`` and the new merge base must be on
    the base branch's first-parent history and no newer than
    ``reviewed_base``, which is required (carry_merge_base_refusal): a head built on a
    sibling's commit, or on a queued merge commit, that reverts it would
    otherwise carry once that commit lands.

    Conditions 1 and 3 must agree: a patch-id that changed refuses even when
    condition 3 holds.
    Any binary change, or anything unreadable, refuses.
    """
    record: dict[str, Any] = {"repo": repo, "approved": approved, "head": head}
    try:
        before_compare = run_real_gh(["api", f"repos/{repo}/compare/{base}...{approved}"])
        after_compare = run_real_gh(["api", f"repos/{repo}/compare/{base}...{head}"])
        if not isinstance(before_compare, dict) or not isinstance(after_compare, dict):
            return "the pull request's files are unreadable", record
        old_base = (before_compare.get("merge_base_commit") or {}).get("sha")
        new_base = (after_compare.get("merge_base_commit") or {}).get("sha")
        if not isinstance(old_base, str) or not isinstance(new_base, str):
            return "the merge bases are unreadable", record
        record.update(old_base=old_base, new_base=new_base)
        moved = run_real_gh(["api", f"repos/{repo}/compare/{old_base}...{new_base}"])
        if not isinstance(moved, dict) or moved.get("status") not in ("ahead", "identical"):
            return f"the new merge base {new_base[:12]} does not descend from {old_base[:12]}", record
        foreign = carry_merge_base_refusal(repo, base, approved, [], new_base, reviewed_base)
        if foreign is not None:
            return foreign, record
        before = _pr_files(before_compare, f"compare/{base}...{approved[:12]}")
        after = _pr_files(after_compare, f"compare/{base}...{head[:12]}")
        before_sources = _rename_sources(before_compare)
        after_sources = _rename_sources(after_compare)
        base_touched = _base_touched(moved) if moved.get("status") == "ahead" else set()
        record["files"] = len(before)
        excluded_path = carry_excluded(
            set(before) | set(after) | set(before_sources.values()) | set(after_sources.values()),
            list(excluded))
        if excluded_path is not None:
            return excluded_path, record
        diff_header = ["-H", "Accept: application/vnd.github.diff"]
        old_diff = run_real_gh_text(["api", *diff_header, f"repos/{repo}/compare/{old_base}...{approved}"])
        new_diff = run_real_gh_text(["api", *diff_header, f"repos/{repo}/compare/{new_base}...{head}"])
        reasons = [reason for reason in (
            _same_patch(old_diff, new_diff, record),
            _same_files(before, after, head, before_sources, after_sources),
            _reapplies_exactly(repo, approved, head, before, after, base_touched,
                               set(before_sources.values()) | set(after_sources.values())),
            required_not_run_in_full(repo, base, head),
        ) if reason is not None]
    except GuardError as error:
        return f"the rebase carry cannot be checked ({error})", record
    return ("; ".join(reasons) if reasons else None), record


def log_carry(record: dict[str, Any]) -> None:
    """Append one carry to the guards directory's carry log. Never raises."""
    entry = dict(record, at=datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
                 argv=sys.argv[1:], **writer_identity())
    entry.setdefault("kind", "rebase")
    try:
        directory = _guards_dir()
        directory.mkdir(parents=True, exist_ok=True)
        with (directory / REBASE_CARRY_LOG).open("a", encoding="utf-8") as handle:
            handle.write(json.dumps(entry, sort_keys=True) + "\n")
    except OSError:
        pass


TREE_BATCH = 50


def tree_modes(repo: str, commit: str, names: list[str]) -> dict[str, int | None]:
    """Each file's git mode at ``commit`` (``None`` when absent), from its directory's tree."""
    owner, _, name = repo.partition("/")
    by_dir: dict[str, list[str]] = {}
    for path in names:
        by_dir.setdefault(posixpath.dirname(path), []).append(path)
    directories = sorted(by_dir)
    modes: dict[str, int | None] = {}
    for start in range(0, len(directories), TREE_BATCH):
        batch = directories[start:start + TREE_BATCH]
        fields = "".join(
            f"d{index}:object(expression:{json.dumps(commit + ':' + directory)})"
            "{...on Tree{entries{name mode}}}"
            for index, directory in enumerate(batch)
        )
        query = f"query{{repository(owner:{json.dumps(owner)},name:{json.dumps(name)}){{{fields}}}}}"
        value = run_real_gh(["api", "graphql", "-f", f"query={query}"])
        if not isinstance(value, dict) or value.get("errors") or not isinstance(
                (value.get("data") or {}).get("repository"), dict):
            raise GuardError(f"the trees at {commit[:12]} are unreadable")
        repository = value["data"]["repository"]
        for index, directory in enumerate(batch):
            tree = repository.get(f"d{index}") or {}
            entries = {entry.get("name"): entry.get("mode")
                       for entry in tree.get("entries") or [] if isinstance(entry, dict)}
            for path in by_dir[directory]:
                mode = entries.get(posixpath.basename(path))
                modes[path] = mode if isinstance(mode, int) else None
    return modes


def _rest_pages(path: str) -> list[dict[str, Any]]:
    value = run_real_gh(["api", "--paginate", "--slurp", path])
    pages = value if isinstance(value, list) else [value]
    records: list[dict[str, Any]] = []
    for page in pages:
        if not isinstance(page, list):
            raise GuardError(f"{path} did not answer a list")
        # A row that is not an object could be the verdict that decides, so
        # it refuses the listing rather than being dropped from it.
        if not all(isinstance(item, dict) for item in page):
            raise GuardError(f"{path} answered a row that is not an object")
        records.extend(page)
    return records


def verdict_records_refusal(comments: list[dict[str, Any]],
                            reviews: list[dict[str, Any]]) -> str | None:
    """Why a comment or review that carries a verdict cannot be read, or None.

    ``counting_verdicts`` judges a verdict by who posted it, so every field
    that judgment reads must be canonical on any record that carries one:
    a login that is empty or malformed, an association or user type outside
    GitHub's enums, an unknown review state, or a review sha that is not 40
    lowercase hex would otherwise drop a HOLD as untrusted or naming nothing.
    A record with no verdict is never judged, so it is not checked."""
    def identity(record: dict[str, Any], what: str) -> str | None:
        user = record.get("user")
        if not isinstance(user, dict) or not is_login(user.get("login")):
            return f"{what} carries no canonical author login"
        if not in_enum(user.get("type"), USER_TYPES):
            return f"{what} carries an unknown user type {user.get('type')!r}"
        if not in_enum(record.get("author_association"), AUTHOR_ASSOCIATIONS):
            return (f"{what} carries an unknown author association "
                    f"{record.get('author_association')!r}")
        return None

    for comment in comments:
        body = comment.get("body")
        what = f"comment {comment.get('id')}"
        if not isinstance(body, str):
            return f"{what} carries no readable body"
        if marker_verdict(body) is not None:
            refusal = identity(comment, what)
            if refusal is not None:
                return refusal
    for review in reviews:
        state = review.get("state")
        what = f"review {review.get('id')}"
        if not in_enum(state, REVIEW_STATES):
            return f"{what} carries an unknown state {state!r}"
        if state in ("APPROVED", "CHANGES_REQUESTED"):
            refusal = identity(review, what)
            if refusal is not None:
                return refusal
            if not is_api_sha(review.get("commit_id")):
                return f"{what} names no canonical commit sha"
    return None


def verdict_listing(repo: str, number: int) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Every comment and review of ``repo#number``, each verdict-carrying
    record canonical (``verdict_records_refusal``), or ``GuardError``."""
    comments = _rest_pages(f"repos/{repo}/issues/{number}/comments?per_page=100")
    reviews = _rest_pages(f"repos/{repo}/pulls/{number}/reviews?per_page=100")
    refusal = verdict_records_refusal(comments, reviews)
    if refusal is not None:
        raise GuardError(f"PR #{number}'s verdicts are unreadable: {refusal}")
    return comments, reviews


def default_branch(pull: Any) -> str:
    """The repository's default branch, as the pull request's own answer
    names it (``base.repo.default_branch``). Raises when it is missing: the
    policy is never read from a branch the pull request chose."""
    branch: Any = pull
    for key in ("base", "repo", "default_branch"):
        branch = branch.get(key) if isinstance(branch, dict) else None
    if not isinstance(branch, str) or not branch:
        raise GuardError("the pull request does not name its repository's default branch")
    return branch


def base_config_text(repo: str, base: str) -> str | None:
    """The base branch's ``.shipyard/config.toml``, or ``None`` when it has none."""
    real_gh = os.environ.get("GHAPP_REAL_GH", "/opt/homebrew/bin/gh")
    try:
        completed = subprocess.run(
            [real_gh, "api", "-H", "Accept: application/vnd.github.raw+json",
             f"repos/{repo}/contents/.shipyard/config.toml?ref={base}"],
            check=False, capture_output=True, text=True, timeout=30,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        raise GuardError(f"cannot read the base config: {error}") from error
    if completed.returncode != 0:
        if "404" in completed.stderr or "Not Found" in completed.stderr:
            return None
        raise GuardError(f"cannot read the base config: {completed.stderr.strip()[-200:]}")
    return completed.stdout


def _binding_refusal(target: dict[str, Any], head: str) -> str | None:
    bound = target.get("bound_head")
    hint = (
        "`--match-head-commit <sha>` on `gh pr merge`, `expectedHeadOid` in the mutation, "
        "or `sha=` on the REST merge."
    )
    if not isinstance(bound, str) or not bound:
        return f"the request does not bind the head it lands; bind it to {head} with {hint}"
    if bound.lower() != head.lower():
        return f"the request binds {bound[:12]}, but the head is {head[:12]}"
    return None


def review_fix(cause: str, what: str, repo: str, number: int, head: str,
               command: str, safe: bool) -> dict[str, Any]:
    """The actionable fields a review refusal carries (printed as one JSON line)."""
    return {
        "what": what,
        "evidence": f"https://github.com/{repo}/pull/{number}",
        "cause": cause,
        "command": command,
        "safe_to_auto_apply": safe,
        "verify": (f"`ghapp api repos/{repo}/pulls/{number} --jq .head.sha` prints {head}, and "
                   "the same landing command passes this guard"),
    }


def _note_same_session(classification: dict[str, Any], label: str, repo: str,
                       note: str | None) -> None:
    """Print a same-session warning and flag the target for the arms ledger."""
    if note is None:
        return
    classification["same_session_approval"] = True
    print(f"queue-arm-guard: warning: {label} ({repo}): {note}", file=sys.stderr)


def review_gate(classification: dict[str, Any], repo: str | None, dry_run: bool = False
                ) -> tuple[bool, str, dict[str, Any] | None]:
    """``(allowed, message, fix)``: the review-before-arm rule for one target,
    with every human approval it excluded printed and kept on the target for
    the arms ledger. ``dry_run`` judges a carry without appending it to the
    carry log: read-only callers (the review-verdict status) pass it, so only
    a landing ever logs a carry. Same as src/head_approval.rs ``dry_run``."""
    EXCLUDED_APPROVALS.clear()
    HELD_EXCLUSIONS.clear()
    REVIEW_CONTEXT.clear()
    classification.pop("base_change_void", None)
    result = _review_gate(classification, repo, dry_run)
    void = classification.pop("base_change_void", None)
    if result[0]:
        result = _edit_checked(classification, repo, result)
    elif void is not None and isinstance(result[2], dict) and result[2].get("cause") in (
            "unreviewed", "approval_does_not_carry"):
        result = _void_refusal(classification, repo, void)
    if result[0]:
        # Last, so the APPROVE whose acceptances count is the one that
        # survived every other rule, the edit check included.
        result = _review_items_checked(classification, repo, result)
    if HELD_EXCLUSIONS:
        classification["held_exclusions"] = sorted(set(HELD_EXCLUSIONS))
        print(f"queue-arm-guard: note: PR #{classification.get('pr')}: "
              f"{'; '.join(classification['held_exclusions'])}: a HOLD makes its head "
              "un-approvable, so only a new head can be approved", file=sys.stderr)
    excluded = sorted(set(EXCLUDED_APPROVALS))
    if excluded:
        classification["excluded_approvals"] = excluded
        print(f"queue-arm-guard: note: PR #{classification.get('pr')}: ignored the approval "
              f"of {', '.join(excluded)}: only the fleet App's verdict (signed by an allowed "
              "reviewer where the host lists signers), or a login the base lists in "
              "`[auto_merge] human_reviewers`, approves", file=sys.stderr)
    return result


# An approval counts only for the base it was given against. Kept byte-equal
# to BASE_CHANGE_QUERY in src/head_approval/base_change.rs (a test reads both).
BASE_CHANGE_QUERY = (
    "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name)"
    "{pullRequest(number:$number){baseRefName timelineItems(itemTypes:[BASE_REF_CHANGED_EVENT,"
    "AUTOMATIC_BASE_CHANGE_SUCCEEDED_EVENT],first:100){filteredCount pageInfo{hasNextPage} "
    "nodes{__typename ... on BaseRefChangedEvent{createdAt previousRefName currentRefName} "
    "... on AutomaticBaseChangeSucceededEvent{createdAt oldBase newBase}}}}}}"
)


def _aware(value: Any) -> datetime | None:
    """A timestamp with a UTC offset, else ``None``."""
    when = _timestamp(value)
    return when if when is not None and when.tzinfo is not None else None


def base_changes(answer: Any) -> list[dict[str, Any]]:
    """Every base change in a ``BASE_CHANGE_QUERY`` answer, oldest first, as
    ``{at, from, to, automatic}``. Raises ``GuardError`` unless the answer
    proves it is the whole timeline: no errors, no further page, a
    ``filteredCount`` equal to the nodes, only known events with readable
    times and refs, and a latest change whose new base is the current base.
    Same as src/head_approval/base_change.rs ``base_changes``."""
    if not isinstance(answer, dict):
        raise GuardError("the timeline read is not an object")
    if answer.get("errors") is not None:
        raise GuardError(f"the timeline read failed: {answer.get('errors')}")
    data = answer.get("data")
    repository = data.get("repository") if isinstance(data, dict) else None
    pull = repository.get("pullRequest") if isinstance(repository, dict) else None
    if not isinstance(pull, dict):
        raise GuardError("the timeline read names no pull request")
    base = pull.get("baseRefName")
    if not isinstance(base, str) or not base:
        raise GuardError("the timeline read names no current base")
    items = pull.get("timelineItems")
    if not isinstance(items, dict):
        raise GuardError("the timeline read carries no timeline")
    page = items.get("pageInfo")
    if not isinstance(page, dict) or page.get("hasNextPage") is not False:
        raise GuardError("the base-change timeline has a further page")
    nodes = items.get("nodes")
    if not isinstance(nodes, list):
        raise GuardError("the base-change timeline carries no nodes")
    count = items.get("filteredCount")
    if not isinstance(count, int) or isinstance(count, bool) or count != len(nodes):
        raise GuardError("the base-change timeline count does not match its nodes")
    changes: list[tuple[datetime, dict[str, Any]]] = []
    for node in nodes:
        kind = node.get("__typename") if isinstance(node, dict) else None
        if kind == "BaseRefChangedEvent":
            keys, automatic = ("previousRefName", "currentRefName"), False
        elif kind == "AutomaticBaseChangeSucceededEvent":
            keys, automatic = ("oldBase", "newBase"), True
        else:
            raise GuardError(f"the base-change timeline carries a {kind!r} node")
        values = [node.get(key) for key in (*keys, "createdAt")]
        if not all(isinstance(value, str) and value for value in values):
            raise GuardError("a base change carries no refs or time")
        when = _aware(values[2])
        if when is None:
            raise GuardError("a base change time is unreadable")
        changes.append((when, {"at": values[2], "from": values[0], "to": values[1],
                               "automatic": automatic}))
    changes.sort(key=lambda entry: entry[0])
    if changes and changes[-1][1]["to"] != base:
        raise GuardError(f"the latest base change moved it to {changes[-1][1]['to']} but its "
                         f"base is {base}")
    return [change for _, change in changes]


def read_base_changes(repo: str, number: int, base: str | None = None) -> list[dict[str, Any]]:
    """``repo#number``'s base changes (``base_changes``), or ``GuardError``.

    ``base`` is the base the caller already checked: a timeline whose current
    base (and so its latest change's new base) is another one means the pull
    request was retargeted while the guard read it, and is refused."""
    owner, name = split_repo(repo)
    answer = graphql(BASE_CHANGE_QUERY, {"owner": owner, "name": name, "number": str(number)})
    changes = base_changes(answer)
    current = answer["data"]["repository"]["pullRequest"]["baseRefName"]
    if base is not None and current != base:
        raise GuardError(f"its base moved while the guard read it ({base} -> {current}); "
                         "read it again")
    return changes


def describe_base_change(change: dict[str, Any]) -> str:
    return (f"its base changed from {change['from']} to {change['to']} at {change['at']}"
            + (" (GitHub retargeted it after the old base merged)" if change["automatic"]
               else ""))


def _is_approval(record: dict[str, Any], review: bool) -> bool:
    if review:
        return str(record.get("state") or "").upper() == "APPROVED"
    body = record.get("body")
    found = marker_verdict(body) if isinstance(body, str) else None
    return found is not None and found[0] == "APPROVE"


def _approvals_through(records: list[dict[str, Any]], review: bool,
                       floor: datetime) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """``(kept, dropped)``: the approvals posted at or before ``floor``, or with
    no readable time, are dropped."""
    field = "submitted_at" if review else "created_at"
    kept: list[dict[str, Any]] = []
    dropped: list[dict[str, Any]] = []
    for record in records:
        when = _aware(record.get(field))
        void = _is_approval(record, review) and (when is None or when <= floor)
        (dropped if void else kept).append(record)
    return kept, dropped


def without_voided_approvals(
    repo: str, number: int, head: str, author: str | None, comments: list[dict[str, Any]],
    reviews: list[dict[str, Any]], policy: dict[str, Any], base: str | None = None,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]], dict[str, Any] | None]:
    """``(comments, reviews, void)``: the records without every APPROVE posted
    at or before the pull request's latest base change, and that change when
    a counting APPROVE of ``head`` was dropped. The timeline is read only when some
    APPROVE exists; ``GuardError`` when it cannot be read in full, or when its
    current base is not ``base``, the base the caller checked. Same as
    src/head_approval.rs ``evaluate_events_by_source``."""
    if not (any(_is_approval(c, False) for c in comments)
            or any(_is_approval(r, True) for r in reviews)):
        return comments, reviews, None
    changes = read_base_changes(repo, number, base)
    if not changes:
        return comments, reviews, None
    change = changes[-1]
    floor = _aware(change["at"])
    assert floor is not None  # base_changes refuses an unreadable time
    comments, dropped_comments = _approvals_through(comments, False, floor)
    reviews, dropped_reviews = _approvals_through(reviews, True, floor)
    # Judging what was dropped must not report its exclusions a second time.
    mark = len(EXCLUDED_APPROVALS)
    # Only a dropped APPROVE of this head is reported as void; an earlier
    # head's leaves the normal refusal.
    voided = any(entry[1] == "APPROVE" and entry[2] == head.lower() for entry in
                 counting_verdicts(author, dropped_comments, dropped_reviews, policy))
    del EXCLUDED_APPROVALS[mark:]
    return comments, reviews, (change if voided else None)


COMMENT_EDIT_QUERY = "query($id: ID!) { node(id: $id) { ... on IssueComment { lastEditedAt } } }"


def comment_last_edited(node_id: str) -> str | None:
    """The comment's GraphQL ``lastEditedAt``: ``None`` when it was never
    edited. REST ``updated_at`` has one-second resolution, so an edit made in
    the second the comment was posted leaves it equal to ``created_at``;
    ``lastEditedAt`` is set by any edit. Raises when it cannot be read."""
    answer = graphql(COMMENT_EDIT_QUERY, {"id": node_id})
    # Partial data next to errors is not an answer: any non-null ``errors``,
    # an empty or malformed one included, refuses (as src/head_approval.rs).
    if not isinstance(answer, dict) or answer.get("errors") is not None:
        raise GuardError(f"comment {node_id} edit history is unreadable "
                         f"({answer.get('errors') if isinstance(answer, dict) else answer})")
    data = answer.get("data")
    node = data.get("node") if isinstance(data, dict) else None
    if not isinstance(node, dict) or "lastEditedAt" not in node:
        raise GuardError(f"comment {node_id} edit history is unreadable")
    edited = node["lastEditedAt"]
    if edited is not None and not isinstance(edited, str):
        raise GuardError(f"comment {node_id} edit history is malformed")
    return edited


def _edit_checked(classification: dict[str, Any], repo: str | None,
                  result: tuple[bool, str, dict[str, Any] | None]
                  ) -> tuple[bool, str, dict[str, Any] | None]:
    """``result``, refused when the APPROVE comment deciding it was ever
    edited (GraphQL ``lastEditedAt``), or when that cannot be read."""
    approval = classification.get("approval")
    if (not isinstance(approval, dict) or approval.get("verdict_comment_id") is None
            or not approval.get("verdict_from_api")):
        return result
    repo = classification.get("repo") or repo
    number = classification.get("pr")
    head = str(classification.get("head") or "")
    label = f"PR #{number}"
    node_id = approval.get("verdict_node_id")
    read_pull = f"ghapp api repos/{repo}/pulls/{number} --jq .head.sha"
    try:
        if not isinstance(node_id, str) or not node_id:
            raise GuardError(f"comment {approval['verdict_comment_id']} carries no node id")
        edited = comment_last_edited(node_id)
    except GuardError as error:
        return False, (f"{label} ({repo}): cannot read whether its approval comment was "
                       f"edited ({error}); refusing to land it"), review_fix(
            "unreadable", f"the approval comment of {label} could not be checked: {error}",
            str(repo), int(number) if isinstance(number, int) else 0, head, read_pull, True)
    if edited is None:
        return result
    EXCLUDED_APPROVALS.append(f"comment {approval['verdict_comment_id']} ({EDITED_REFUSAL})")
    classification.pop("approval", None)
    return False, (f"{label} ({repo}): no reviewer verdict names head {head[:12]}: its "
                   f"approval comment {approval['verdict_comment_id']} was edited at {edited}, "
                   "so it does not count"), review_fix(
        "unreviewed", f"the approval of {label} was edited after it was posted",
        str(repo), int(number) if isinstance(number, int) else 0, head,
        f"a reviewer posts a new `verdict: APPROVE head:{head}` comment on "
        f"https://github.com/{repo}/pull/{number}", False)


def _void_refusal(classification: dict[str, Any], repo: str | None,
                  change: dict[str, Any]) -> tuple[bool, str, dict[str, Any] | None]:
    """The refusal for a head whose every APPROVE predates its latest base
    change: ``approval_void:base_changed``, re-review against the new base."""
    repo = classification.get("repo") or repo
    number = classification.get("pr")
    head = str(classification.get("head") or "")
    label = f"PR #{number}"
    what = describe_base_change(change)
    return False, (
        f"{label} ({repo}): approval_void:base_changed: every APPROVE of head {head[:12]} "
        f"was posted at or before the latest base change ({what}), and an approval counts only for the base it was given "
        "against; re-review against the new base"), review_fix(
        "approval_void", f"the approval of {label} is void: {what}", str(repo),
        number if isinstance(number, int) else 0, head,
        f"a reviewer re-reviews head {head} against the new base {change['to']} and posts a "
        f"new `verdict: APPROVE head:{head}` (or HOLD) on "
        f"https://github.com/{repo}/pull/{number}", False)


def _review_gate(classification: dict[str, Any], repo: str | None, dry_run: bool = False
                 ) -> tuple[bool, str, dict[str, Any] | None]:
    """``(allowed, message, fix)``: the review-before-arm rule for one target.

    ``fix`` says, for a refusal it can name, what to do next.
    """
    repo = classification.get("repo") or repo
    number = classification.get("pr")
    head = classification.get("head")
    label = f"PR #{number}"
    if not repo or not isinstance(number, int) or not isinstance(head, str):
        return False, f"{label}: cannot tell which head would land, so its review cannot be checked", None
    if not host_review_default() and not host_requires_guard():
        # Off is inert: nothing is read, so no config, Python version or
        # GitHub answer can change what an arm does on a host that opted out.
        return True, (f"review before arm is OFF on this host ({HOST_OPT_OUT_FILE}: "
                      f"{opt_out_reason()})"), None
    read_pull = f"ghapp api repos/{repo}/pulls/{number} --jq .head.sha"
    try:
        pull = run_real_gh(["api", f"repos/{repo}/pulls/{number}"])
        base = ((pull.get("base") or {}).get("ref")) if isinstance(pull, dict) else None
        if not isinstance(base, str) or not base:
            raise GuardError("the pull request carries no base branch")
        # The policy comes from the default branch, never the pull request's
        # base: a pull request chooses its base, and a branch no ruleset
        # protects can carry a config that turns review off or names any
        # reviewer (verdict-App review N4).
        default = default_branch(pull)
        if base != default:
            # The same refusal as the status and `shipyard review-verdict`: a
            # pull request chooses its base, and only the default branch is
            # protected, so a review is judged only for a pull request into it.
            # It comes before the policy's opt-out below, so a policy that
            # turns review off never lets a pull request into another base land.
            what = (f"its base {base} is not the default branch {default}; only a pull "
                    f"request into {default} is judged")
            return False, f"{label} ({repo}): {what}", review_fix(
                "wrong_base", f"{label}: {what}", repo, number, head,
                f"retarget https://github.com/{repo}/pull/{number} to {default}", False)
        config_text = base_config_text(repo, default)
        policy = review_policy(config_text, repo, True)
        REVIEW_CONTEXT["review_items"] = policy.get("review_items")
        if not policy["required"] and not host_requires_guard():
            # A host that requires guard admission never takes this early
            # return: a base cannot opt out of review to dodge the host rule
            # (src/head_approval/guard.rs checks the host rule first too).
            if policy.get("review_items"):
                # Review items are accepted only by a counted exact-head APPROVE, which a base
                # that requires no review never reads: refuse rather than skip the items.
                why = ("a base with review items must require review: only a counted "
                       "exact-head APPROVE accepts them, and this base requires none")
                return False, f"{label} ({repo}): {why}", review_fix(
                    "review_items_refused", why, repo, number, head,
                    f"set [auto_merge] arm_requires_head_approval = true (or remove the review-items "
                    f"keys) in the default branch's .shipyard/config.toml of {repo}", False)
            return True, f"{repo} does not require a review before arming", None
        live_head = ((pull.get("head") or {}).get("sha") or "").lower()
        if live_head != head.lower():
            return False, (
                f"{label}: the head moved while the guard read it ({head[:12]} -> "
                f"{live_head[:12]}); read it again"
            ), review_fix("head_moved", f"{label} moved from {head[:12]} to {live_head[:12]}",
                          repo, number, live_head, read_pull, True)
        author = (pull.get("user") or {}).get("login")
        # No author is never "nobody to exclude": the self-approval rule needs it.
        if not is_login(author):
            raise GuardError("the pull request names no canonical author login")
        comments, reviews = verdict_listing(repo, number)
        REVIEW_CONTEXT["comments"] = comments
    except GuardError as error:
        return False, (
            f"{label}: cannot read what its review requires ({error}); refusing to land it unreviewed"
        ), review_fix("unreadable", f"{label}'s review state could not be read: {error}",
                      repo, number, head, read_pull, True)
    unbound = _binding_refusal(classification, head)
    if unbound is not None:
        return False, f"{label} ({repo}): {unbound}", review_fix(
            "unbound", f"the landing request for {label} does not bind head {head}",
            repo, number, head,
            f"repeat the same command with `--match-head-commit {head}` (gh pr merge), "
            f"`expectedHeadOid: \"{head}\"` (GraphQL) or `sha={head}` (REST)", False)
    admitted = admission_gate(repo, number, head, policy["source"], classification)
    if admitted is not None:
        return admitted
    try:
        comments, reviews, void = without_voided_approvals(
            repo, number, head, author, comments, reviews, policy, base)
    except GuardError as error:
        return False, (
            f"{label}: cannot read its base changes ({error}); refusing to land it unreviewed"
        ), review_fix("unreadable", f"{label}'s base changes could not be read: {error}",
                      repo, number, head, read_pull, True)
    if void is not None:
        classification["base_change_void"] = void
    allowed, why = review_verdict(head, author, comments, reviews, policy)
    if allowed:
        try:
            held_at = recorded_hold(repo, number, head)
        except GuardError as error:
            return False, f"{label} ({repo}): {error}", review_fix(
                "unreadable", f"the hold record for {label} could not be read: {error}",
                repo, number, head, read_pull, True)
        if held_at is not None:
            allowed = False
            why = (f"a HOLD naming head {head[:12]} makes it un-approvable (held by this "
                   f"host's hold record at {held_at}; its comment is gone or no longer "
                   "reads as a HOLD); push a new head that addresses the HOLD and have it "
                   "reviewed")
    if allowed:
        own = self_approval(head, author, comments, reviews, policy)
        if own is not None:
            return False, f"{label} ({repo}): {own}", review_fix(
                "self_approval", own, repo, number, head,
                f"another agent reviews head {head} and posts "
                f"`verdict: APPROVE head:{head}` on https://github.com/{repo}/pull/{number}", False)
        try:
            receipt_note = reviewer_claim_receipt(
                repo, number, head, policy,
                deciding_approval(head, author, comments, reviews, policy),
            )
        except GuardError as error:
            return False, f"{label} ({repo}): reviewer claim receipt refused ({error})", review_fix(
                "unreviewed", f"the reviewer claim receipt for {label} could not be proved: {error}",
                repo, number, head, read_pull, True)
        if receipt_note is not None:
            why = f"{why}; {receipt_note}"
        _note_same_session(classification, label, repo,
                           same_session_note(head, author, comments, reviews, policy))
        classification["approval"] = deciding_approval(head, author, comments, reviews, policy)
        return True, f"{label} ({repo}): {why}", None
    cause = "hold" if "is HOLD" in why or "HOLD naming" in why else "unreviewed"
    head_ref = str((pull.get("head") or {}).get("ref") or "")
    if cause == "unreviewed" and head_ref.startswith(ROLLUP_BRANCH_PREFIX) and _latest_on(
            counting_verdicts(author, comments, reviews, policy), head.lower()) is None:
        try:
            config = train_config(config_text)
            refusal, members = (rollup_acceptance(repo, number, head, pull, config, policy)
                                if config["enabled"] and config["mode"] == "rollup"
                                else (None, None))
        except GuardError as error:
            refusal, members = f"it cannot be checked ({error})", []
        if refusal is None and members:
            classification["approval"] = {"approved_head": head.lower(), "rollup": [
                {"pr": entry["pr"], "head": entry["head"]} for entry in members]}
            named = ", ".join("#{}@{}".format(entry["pr"], entry["head"][:12]) for entry in members)
            return True, (
                f"{label} ({repo}): a rollup of {named}: "
                "every merge on its first-parent chain merges a member's exact approved head, "
                "and every file keeps that member's blob and mode"
            ), None
        if refusal is not None:
            why += f" As a rollup it does not land: {refusal}."
    approved = approved_earlier_head(head, author, comments, reviews, policy)
    if approved is not None:
        excluded = policy.get("carry_excluded", list(DEFAULT_CARRY_EXCLUDED_PATHS))
        limited = (f"the base's carry configuration is refused ({policy['carry_error']})"
                   if policy.get("carry_error")
                   else carry_limits(approved, author, comments, reviews, policy))
        if limited is None:
            # A head this host's hold record holds passes no approval on: with
            # the HOLD comment deleted, a merge of the base would otherwise
            # carry the held head's approval to the new head.
            try:
                carried_hold = recorded_hold(repo, number, approved)
            except GuardError as error:
                limited = f"its hold record cannot be read ({error})"
            else:
                if carried_hold is not None:
                    limited = (f"head {approved[:12]} was held (this host's hold record at "
                               f"{carried_hold}), and a held head's approval never carries")
        merge_record: dict[str, Any] = {}
        refusal = limited or merge_only_carry(
            repo, base, approved, head, excluded, merge_record,
            reviewed_base=review_base(approved, author, comments, reviews, policy))
        own = self_approval(approved, author, comments, reviews, policy)
        if own is not None:
            return False, f"{label} ({repo}): {own}", review_fix(
                "self_approval", own, repo, number, head,
                f"another agent reviews head {head} and posts "
                f"`verdict: APPROVE head:{head}` on https://github.com/{repo}/pull/{number}", False)
        carry_note = same_session_note(approved, author, comments, reviews, policy)
        if refusal is None:
            _note_same_session(classification, label, repo, carry_note)
            classification["approval"] = deciding_approval(approved, author, comments, reviews,
                                                           policy)
            if not dry_run:
                log_carry(dict(merge_record, repo=repo, pr=number, **{
                    key: value for key, value in classification["approval"].items()
                    if key in ("verdict_comment_id", "verdict_review_id", "signer")}))
            return True, (
                f"{label} ({repo}): the approval of {approved[:12]} carries to {head[:12]}: "
                "every commit since is a merge of the base and every file the pull request "
                "changes keeps its approved blob and mode"
            ), None
        if limited is None and cause == "unreviewed" and rebase_carry_enabled():
            rebase_refusal, record = rebase_carry(
                repo, base, approved, head, excluded,
                review_base(approved, author, comments, reviews, policy))
            if rebase_refusal is None:
                record["pr"] = number
                if not dry_run:
                    log_carry(record)
                print(f"ghapp: {label} ({repo}): approval of {approved[:12]} carried across a "
                      f"rebase to {head[:12]} (logged to {REBASE_CARRY_LOG})", file=sys.stderr)
                _note_same_session(classification, label, repo, carry_note)
                classification["approval"] = deciding_approval(approved, author, comments,
                                                               reviews, policy)
                return True, (
                    f"{label} ({repo}): the approval of {approved[:12]} carries across the rebase "
                    f"to {head[:12]}: same patch-id, same files, the base touched none of them "
                    "and each keeps its approved blob and mode, and no required check was skipped "
                    "or reused a receipt. The carry "
                    "covers the review only; required checks still run on the new head"
                ), None
            refusal += f"; across a rebase: {rebase_refusal}"
        why += f" The approval of {approved[:12]} does not carry: {refusal}."
        cause = "approval_does_not_carry" if cause == "unreviewed" else cause
    what = {
        "hold": f"a trusted HOLD names {label}'s head {head[:12]}, so it is un-approvable",
        "approval_does_not_carry": (f"{label}'s approval of {approved[:12] if approved else ''} "
                                    f"does not carry to head {head[:12]}"),
        "unreviewed": f"no trusted verdict names {label}'s head {head[:12]}",
    }[cause]
    if cause == "hold":
        return False, f"{label} ({repo}): {why}", review_fix(
            cause, what, repo, number, head,
            f"the author pushes a new head to https://github.com/{repo}/pull/{number} that "
            "addresses the HOLD; a reviewer then reviews that new head. No APPROVE of the "
            f"held head {head} counts", False)
    command = (f"a reviewer agent reviews head {head} and posts, through `ghapp` (the fleet "
               f"App), a comment ending `verdict: APPROVE head:{head}` on "
               f"https://github.com/{repo}/pull/{number}; a human approval counts only for a "
               "login the base lists in `[auto_merge] human_reviewers`")
    # Approving is the reviewer's act; an agent landing its own head must not do it.
    return False, f"{label} ({repo}): {why}", review_fix(
        cause, what, repo, number, head, command, False)


def audit_override(message: str, **fields: Any) -> None:
    """Append one line to the guards' override audit log. Never raises."""
    directory = _guards_dir()
    record = {
        "at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "override": REVIEW_OVERRIDE_ENV,
        "refusal": message,
        "argv": sys.argv[1:],
        "cwd": os.getcwd(),
        **writer_identity(),
        **fields,
    }
    try:
        directory.mkdir(parents=True, exist_ok=True)
        with (directory / OVERRIDES_LOG).open("a", encoding="utf-8") as handle:
            handle.write(json.dumps(record, sort_keys=True) + "\n")
    except OSError:
        pass


# ---------------------------------------------------------------------------
# Live reads through the real gh binary and the App token ghapp exported.
# ---------------------------------------------------------------------------


READ_TIMEOUT_SECONDS = 30
# A read that failed on the network or on GitHub's side is retried exactly
# once, this long after. One HTTP 503 a pass apart made the guard refuse
# pulp#12121 and #12123 as if their heads were unreviewed (Shipyard#1309); a
# second failure is final, so the guard still fails closed.
READ_RETRY_DELAY_SECONDS = 2.0
# What gh prints for a failure that may not recur: a 502/503/504 from GitHub,
# a dropped or reset connection, or a timeout. A 4xx is an answer, not a blip.
_TRANSIENT_READ = re.compile(
    r"HTTP 50[234]\b|RemoteDisconnected|Remote end closed|connection reset|ECONNRESET"
    r"|unexpected EOF|EOF occurred|timed out|timeout|Timeout",
)
_MUTATION_WORD = re.compile(r"\bmutation\b", re.IGNORECASE)
# `gh api` options that take a value in the next argument.
_GH_API_VALUE_OPTIONS = frozenset((
    "-X", "--method", "-f", "--raw-field", "-F", "--field", "-H", "--header", "--input",
    "-q", "--jq", "-t", "--template", "--hostname", "--cache", "-p", "--preview",
))


def _is_method_override_header(value: str) -> bool:
    """Treat GitHub method-override headers as writes even when the verb is GET."""
    return value.partition(":")[0].strip().casefold() == "x-http-method-override"


def read_only_gh_arguments(arguments: list[str]) -> bool:
    """Whether ``arguments`` can only read GitHub, so repeating them is safe:
    ``api``, no method other than GET, no ``--input`` body, and either no
    fields at all or a ``graphql`` document that is a query, never a mutation
    (``gh api`` sends fields with POST). A field value that starts with ``@`` is
    read from a file the check cannot see, so it is never retried. Anything else is never retried."""
    if not arguments or arguments[0] != "api":
        return False
    method: str | None = None
    endpoint: str | None = None
    fields: list[str] = []
    headers: list[str] = []
    previous = ""
    for argument in arguments[1:]:
        if previous in ("-X", "--method"):
            method = argument.upper()
        elif previous in ("-f", "--raw-field", "-F", "--field"):
            fields.append(argument)
        elif previous == "--input":
            return False
        elif previous in ("-H", "--header"):
            headers.append(argument)
        elif previous in _GH_API_VALUE_OPTIONS:
            pass
        elif argument.startswith("--method="):
            method = argument.partition("=")[2].upper()
        elif argument.startswith("-X") and argument != "-X":
            method = argument[2:].upper()
        elif argument.startswith(("--input=",)) or argument == "--input":
            return False
        elif argument.startswith("--header="):
            headers.append(argument.partition("=")[2])
        elif argument.startswith("-H") and argument != "-H":
            headers.append(argument[2:])
        elif argument.startswith(("--field=", "--raw-field=")):
            fields.append(argument.partition("=")[2])
        elif argument.startswith(("-f", "-F")) and argument not in ("-f", "-F"):
            fields.append(argument[2:])
        elif not argument.startswith("-") and endpoint is None:
            endpoint = argument
        previous = argument
    if previous in _GH_API_VALUE_OPTIONS:
        return False
    if method not in (None, "GET"):
        return False
    if any(field.partition("=")[2].startswith("@") for field in fields):
        return False
    if any(_is_method_override_header(header) for header in headers):
        return False
    if not fields:
        return True
    if (endpoint or "").strip("/").split("?", 1)[0] != "graphql":
        return method == "GET"
    return not any(_MUTATION_WORD.search(field) for field in fields)


def run_real_gh(arguments: list[str]) -> Any:
    """``gh`` read as JSON, through the real binary and the App token.

    A failure that reads as transient (``_TRANSIENT_READ``) on a request that
    can only read (``read_only_gh_arguments``) is retried once after
    ``READ_RETRY_DELAY_SECONDS``, with a note on stderr. A 4xx, a missing or
    unrunnable ``gh``, a non-JSON answer, a request that could write, and
    the retry's own failure are final: the guard fails closed as before."""
    real_gh = os.environ.get("GHAPP_REAL_GH", "/opt/homebrew/bin/gh")
    may_retry = read_only_gh_arguments(arguments)
    for attempt in (1, 2):
        try:
            completed = subprocess.run(
                [real_gh, *arguments],
                check=False,
                capture_output=True,
                text=True,
                timeout=READ_TIMEOUT_SECONDS,
            )
        except subprocess.TimeoutExpired as error:
            failure, transient = f"cannot read live PR state: {error}", True
        except OSError as error:
            raise GuardError(f"cannot read live PR state: {error}") from error
        else:
            if completed.returncode == 0:
                try:
                    return json.loads(completed.stdout)
                except json.JSONDecodeError as error:
                    raise GuardError(f"live PR state was not JSON: {error}") from error
            detail = completed.stderr.strip().splitlines()
            failure = "cannot read live PR state: " + (
                detail[-1] if detail else f"exit {completed.returncode}")
            transient = _TRANSIENT_READ.search(completed.stderr) is not None
        if attempt == 1 and may_retry and transient:
            print(f"queue-arm-guard: note: {failure}; a transient GitHub read, retrying once "
                  f"in {READ_RETRY_DELAY_SECONDS:g}s", file=sys.stderr)
            time.sleep(READ_RETRY_DELAY_SECONDS)
            continue
        raise GuardError(failure + (" (after one retry)" if attempt == 2 else ""))
    raise GuardError("cannot read live PR state")  # unreachable; keeps the type checker honest


def graphql(query: str, variables: dict[str, str]) -> Any:
    arguments = ["api", "graphql", "-f", f"query={query}"]
    for key, value in variables.items():
        arguments += ["-F" if key == "number" else "-f", f"{key}={value}"]
    return run_real_gh(arguments)


def split_repo(repo: str) -> tuple[str, str]:
    parts = repo.strip().split("/")
    if len(parts) >= 2 and parts[-2] and parts[-1]:
        return parts[-2], parts[-1]
    raise GuardError(f"cannot resolve repository `{repo}`")


def base_has_merge_queue(owner: str, name: str, base: str) -> bool:
    response = graphql(BASE_QUEUE_QUERY, {"owner": owner, "name": name, "base": base})
    try:
        repository = response["data"]["repository"]
    except (KeyError, TypeError) as error:
        raise GuardError("cannot read whether the base branch has a merge queue") from error
    if response.get("errors") or not isinstance(repository, dict) or "mergeQueue" not in repository:
        raise GuardError("cannot read whether the base branch has a merge queue")
    return repository["mergeQueue"] is not None


# ---------------------------------------------------------------------------
# Batch attribution: who ejected this head, and does that failure implicate it?
#
# Two separable questions. Resolving the ejecting `merge_group` run and reading
# which jobs and steps failed is repo-agnostic and read-only. Deciding whether
# those failures implicate the head is repository knowledge: only the repository
# knows which of its steps compile or execute its own content. So the guard
# collects the evidence and asks the repository's declared attributor to rule on
# it. Absent a declaration nothing here runs.
# ---------------------------------------------------------------------------


def attributor_command(start: pathlib.Path | None = None) -> tuple[list[str], pathlib.Path] | None:
    """The repository's declared batch attributor as ``(argv, repo_root)``.

    Read from ``[queue.attribution] command`` in ``.shipyard/config.toml``,
    searched upward from ``start`` (the working directory ``ghapp`` was invoked
    in, the same provenance the rest of the guard uses). ``None`` when no
    repository declares one, which is the case that must read nothing.
    """
    try:
        import tomllib
    except ModuleNotFoundError:  # pragma: no cover - Python < 3.11
        return None
    here = (start or pathlib.Path.cwd()).resolve()
    for directory in (here, *here.parents):
        config = directory / ".shipyard" / "config.toml"
        if not config.is_file():
            continue
        try:
            parsed = tomllib.loads(config.read_text(encoding="utf-8"))
        except (OSError, ValueError) as error:
            raise GuardError(f"cannot read {config}: {error}") from error
        section = parsed.get("queue")
        section = section.get("attribution") if isinstance(section, dict) else None
        if not isinstance(section, dict):
            return None
        command = section.get("command")
        # An argv list only. A shell string would make the repository's config a
        # shell-injection surface for a command the guard runs on an operator's
        # machine, so it is rejected rather than quoted.
        if not isinstance(command, list) or not command or not all(
            isinstance(part, str) and part for part in command
        ):
            raise GuardError(
                f"[queue.attribution] command in {config} must be a non-empty list of strings"
            )
        return list(command), directory
    return None


def failed_jobs(owner: str, name: str, run_id: int) -> list[dict[str, Any]]:
    """Every failing job of ``run_id`` with the names of its failing steps."""
    # Not --paginate: `gh api --paginate` concatenates one JSON object per page,
    # which is not a JSON document. One large page instead.
    response = run_real_gh(
        ["api", f"repos/{owner}/{name}/actions/runs/{run_id}/jobs?per_page=100"]
    )
    jobs = response.get("jobs") if isinstance(response, dict) else None
    if not isinstance(jobs, list):
        raise GuardError(f"cannot read the jobs of run {run_id}")
    failures = []
    for job in jobs:
        if not isinstance(job, dict) or job.get("conclusion") != "failure":
            continue
        steps = job.get("steps") if isinstance(job.get("steps"), list) else []
        failures.append(
            {
                "job": job.get("name"),
                "job_id": job.get("id"),
                "failed_steps": [
                    step.get("name")
                    for step in steps
                    if isinstance(step, dict) and step.get("conclusion") == "failure"
                ],
            }
        )
    if not failures:
        # A failed run with no failing job is not evidence of anything.
        raise GuardError(f"run {run_id} reports no failing job")
    return failures


def _contains_head(owner: str, name: str, head: str, run_head: str) -> bool:
    """Whether ``run_head``'s history contains ``head``.

    ``compare/base...head`` reports status relative to the BASE, so a batch head
    built on top of this pull request's head is ``ahead`` of it. ``behind`` and
    ``diverged`` both mean the batch did not contain this head.
    """
    response = run_real_gh(["api", f"repos/{owner}/{name}/compare/{head}...{run_head}"])
    status = response.get("status") if isinstance(response, dict) else None
    return status in ("ahead", "identical")


def resolve_ejecting_batch(
    owner: str, name: str, number: int, head: str, at: str
) -> dict[str, Any]:
    """The failed ``merge_group`` run that ejected ``number`` at ``at``.

    A batch's read-only queue branch is named after one of its entries only, so
    naming is a fast path and commit ancestry is the fallback for a pull request
    that was not the batch's namesake. The listing is bounded by creation time
    around ``at`` and a page cap, not by recency, because a busy queue buries
    the ejector under later failures within the hour. Anything unresolved
    raises: a wrong run would attribute the wrong failure.
    """
    try:
        removed = datetime.strptime(at, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc)
    except ValueError as error:
        raise GuardError(f"cannot read the removal time {at!r}") from error

    def _iso(moment: datetime) -> str:
        return moment.strftime("%Y-%m-%dT%H:%M:%SZ")

    window = (
        f"{_iso(removed - MERGE_GROUP_RUN_WINDOW)}..{_iso(removed + MERGE_GROUP_RUN_SKEW)}"
    )
    runs: list[Any] = []
    exhausted = False
    for page in range(1, MERGE_GROUP_RUN_MAX_PAGES + 1):
        response = run_real_gh(
            [
                "api",
                f"repos/{owner}/{name}/actions/runs"
                f"?event=merge_group&status=failure&created={window}"
                f"&per_page={MERGE_GROUP_RUN_PAGE}&page={page}",
            ]
        )
        listed = response.get("workflow_runs") if isinstance(response, dict) else None
        if not isinstance(listed, list):
            raise GuardError("cannot list failed merge_group runs")
        runs.extend(listed)
        if len(listed) < MERGE_GROUP_RUN_PAGE:
            exhausted = True
            break
    candidates = [
        run
        for run in runs
        if isinstance(run, dict)
        and isinstance(run.get("created_at"), str)
        and run["created_at"] <= at
        and isinstance(run.get("head_sha"), str)
    ]
    candidates.sort(key=lambda run: run["created_at"], reverse=True)
    named = f"pr-{number}-"

    def _selected(run: dict[str, Any]) -> dict[str, Any]:
        run_id = run.get("id")
        if not isinstance(run_id, int):
            raise GuardError("a failed merge_group run carries no id")
        return {
            "run_id": run_id,
            "workflow": run.get("name"),
            "url": run.get("html_url"),
            "head_sha": run["head_sha"],
            "created_at": run["created_at"],
            "failures": failed_jobs(owner, name, run_id),
        }

    def _branch(run: dict[str, Any]) -> str:
        branch = run.get("head_branch")
        return branch if isinstance(branch, str) else ""

    for run in candidates:
        if named in _branch(run):
            return _selected(run)
    # A batch's read-only queue branch names one entry, so a pull request that
    # was not the namesake needs commit ancestry. Bounded: each probe is a call.
    for run in candidates[:MERGE_GROUP_ANCESTRY_PROBES]:
        if _contains_head(owner, name, head, run["head_sha"]):
            return _selected(run)
    scope = (
        f"created {window}"
        if exhausted
        else f"in the newest {len(runs)} created {window} (read cap reached)"
    )
    raise GuardError(
        f"no failed merge_group run {scope} before {at} contains head {head[:12]}; "
        "the ejecting batch cannot be identified"
    )


def _describe(batch: dict[str, Any]) -> str:
    parts = []
    for failure in batch["failures"]:
        steps = ", ".join(step for step in failure["failed_steps"] if step) or "no failing step"
        parts.append(f"{failure['job']} ({steps})")
    return f"Batch run {batch['run_id']} failed: " + "; ".join(parts) + "."


def _stderr_tail(stderr: str | None) -> str:
    """The last few lines of an attributor's stderr, safe to print in a refusal.

    Control characters (terminal escape sequences included) are dropped, since
    the text is repository-produced and reaches an operator's terminal.
    """
    if not stderr:
        return ""
    printable = "".join(ch for ch in stderr if ch == "\n" or ch == "\t" or ch.isprintable())
    lines = [line.rstrip() for line in printable.splitlines() if line.strip()]
    tail = " | ".join(lines[-ATTRIBUTOR_STDERR_TAIL_LINES:])
    if len(tail) > ATTRIBUTOR_STDERR_TAIL_CHARS:
        tail = "..." + tail[-ATTRIBUTOR_STDERR_TAIL_CHARS:]
    return tail


def _with_stderr(detail: str, stderr: str | None) -> str:
    tail = _stderr_tail(stderr)
    return f"{detail} Attributor stderr (tail): {tail}" if tail else detail


def read_attributor_verdict(
    command: list[str], root: pathlib.Path, repo: str, number: int, batch: dict[str, Any]
) -> dict[str, Any]:
    """Run the attributor and return ``{"certified": bool, "detail": str}``.

    Certification requires all of: exit 0, a JSON object on stdout, a ``run_id``
    equal to the run the guard resolved, ``implicates_head`` exactly ``False``,
    and a ``verdict`` that positively names why. A verdict recording what was
    *not* found does not certify; neither does a missing or null
    ``implicates_head``, nor an ``other_pull_request`` verdict that names this
    same pull request.
    """
    argv = [*command, "--repo", repo, "--pr", str(number), "--run-id", str(batch["run_id"])]
    try:
        completed = subprocess.run(
            argv,
            check=False,
            capture_output=True,
            text=True,
            cwd=str(root),
            timeout=ATTRIBUTOR_TIMEOUT_SECONDS,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        return {
            "certified": False,
            "detail": f"{_describe(batch)} The attributor did not run: {error}.",
        }
    evidence = _describe(batch)
    if completed.returncode != 0:
        return {
            "certified": False,
            "detail": _with_stderr(
                f"{evidence} The attributor exited {completed.returncode}, "
                "so it did not rule.",
                completed.stderr,
            ),
        }
    try:
        verdict = json.loads(completed.stdout)
    except json.JSONDecodeError as error:
        return {
            "certified": False,
            "detail": _with_stderr(
                f"{evidence} The attributor's verdict was not JSON: {error}.",
                completed.stderr,
            ),
        }
    if not isinstance(verdict, dict):
        return {
            "certified": False,
            "detail": f"{evidence} The attributor's verdict was not an object.",
        }
    if verdict.get("run_id") != batch["run_id"]:
        return {
            "certified": False,
            "detail": (
                f"{evidence} The attributor ruled on run {verdict.get('run_id')!r}, not "
                f"{batch['run_id']}, so its verdict does not apply."
            ),
        }
    label = verdict.get("verdict")
    if verdict.get("implicates_head") is not False or label not in CERTIFYING_VERDICTS:
        return {
            "certified": False,
            "detail": (
                f"{evidence} The attributor did not certify this head "
                f"(implicates_head={verdict.get('implicates_head')!r}, verdict={label!r})."
            ),
        }
    if label == "other_pull_request":
        other = verdict.get("implicated_pr")
        if not isinstance(other, int) or other == number:
            return {
                "certified": False,
                "detail": (
                    f"{evidence} The attributor blamed another pull request but named "
                    f"{other!r}, so nothing was attributed elsewhere."
                ),
            }
        return {
            "certified": True,
            "detail": f"{evidence} It attributed the failure to PR #{other}, not #{number}.",
        }
    return {
        "certified": True,
        "detail": f"{evidence} It attributed the failure to infrastructure: "
        + str(verdict.get("evidence") or "no evidence given"),
    }


def attribute_ejecting_batch(
    classification: dict[str, Any], repo: str | None
) -> dict[str, Any] | None:
    """Ask the repository whether the ejecting batch implicates this head.

    ``None`` whenever nothing can be asked -- no attributor declared, or the
    classification is not a same-head ejection for an attributable reason -- so
    the refusal stands untouched. A failure to resolve or to certify returns an
    uncertified verdict carrying the evidence, so the refusal can say why.
    """
    if classification.get("class") != "ejected":
        return None
    if classification.get("new_head_since_removal"):
        return None
    reason = str(classification.get("reason") or "").lower()
    if reason not in BATCH_ATTRIBUTABLE_REASONS:
        return None
    declared = attributor_command()
    if declared is None:
        return None
    command, root = declared
    # The attributor is declared by whichever checkout ghapp was invoked in. If
    # that is not the pull request's own repository, its ruling is about some
    # other repository's runs and must not certify anything here.
    try:
        local: str | None = "/".join(_require_parser().current_repo_identity())
    except Exception:  # noqa: BLE001 - any failure means "identity unknown"
        local = None
    number = classification.get("pr")
    head = classification.get("head")
    at = classification.get("at")
    repo = classification.get("repo") or repo
    if (
        not isinstance(number, int)
        or not isinstance(head, str)
        or not head
        or not isinstance(at, str)
    ):
        return {
            "certified": False,
            "detail": "The ejecting batch cannot be resolved from this state.",
        }
    if not isinstance(repo, str) or not repo:
        return {"certified": False, "detail": "The repository could not be resolved."}
    if local is not None and local.lower() != repo.lower():
        return {
            "certified": False,
            "detail": (
                f"The batch attributor declared in {root} belongs to {local}, not {repo}, "
                "so it cannot rule on this pull request."
            ),
        }
    owner, name = split_repo(repo)
    try:
        batch = resolve_ejecting_batch(owner, name, number, head, at)
    except GuardError as error:
        return {"certified": False, "detail": f"{error}."}
    return read_attributor_verdict(command, root, repo, number, batch)


# ---------------------------------------------------------------------------
# Environment ejections: one same-head re-enqueue after the network, not the
# head, failed the batch. The Python twin of src/environment_requeue.rs; both
# assert against tests/fixtures/github/job_logs/.
#
# Positive evidence only. Every failing REQUIRED check on the ejecting
# merge-group commit must be an Actions job whose every failing step (jobs API
# conclusion == failure) printed an environment signature within
# FAILURE_PROXIMITY_LINES output lines of that step's first ##[error]. A step's
# own `##[group]Run` script echo is never read as output: a script can quote
# the signature. Bounded to the head's first failed_checks/merge_conflict
# ejection, and off unless the repository sets
# `[queue.environment_requeue] enabled = true`.
# ---------------------------------------------------------------------------

NETWORK_TRANSPORT_MARKERS = (
    "Could not resolve host",
    "Network is unreachable",
    "No route to host",
    "Connection reset by peer",
)
ENVIRONMENT_SIGNATURES = NETWORK_TRANSPORT_MARKERS + (
    "ENOTFOUND",
    "getaddrinfo",
    "EAI_AGAIN",
    "Tunnel connection failed",
    "Proxy CONNECT aborted",
    "Temporary failure in name resolution",
    "ECONNRESET",
    "curl: (6)",
    "curl: (56)",
)
FAILURE_PROXIMITY_LINES = 60
# Twins of INTERRUPTION_SIGNATURES, STARVATION_MIN_WAIT_MINUTES and
# INTERRUPTION_REARM_LIMIT in src/environment_requeue.rs.
INTERRUPTION_SIGNATURES = ("Upload progress stalled",)
STARVATION_MIN_WAIT_MINUTES = 10
INTERRUPTION_REARM_LIMIT = 2
SUPERSEDED_ANNOTATIONS = ("higher priority waiting request",)
_RUN_GROUP = "##[group]Run "
_END_GROUP = "##[endgroup]"
_ERROR = "##[error]"
_STAMP = re.compile(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d")


def _split_timestamp(raw: str) -> tuple[str | None, str]:
    raw = raw.lstrip("\ufeff")
    if len(raw) < 20 or not _STAMP.match(raw):
        return None, raw
    end = raw.find("Z")
    if end < 0:
        return None, raw
    text = raw[end + 1 :]
    return raw[:19], text[1:] if text.startswith(" ") else text


def _segments(log: str) -> list[dict[str, Any]]:
    """Each ``##[group]Run`` header with the output after its ``##[endgroup]``."""
    segments: list[dict[str, Any]] = []
    in_echo = False
    for raw in log.splitlines():
        stamp, text = _split_timestamp(raw)
        if text.startswith(_RUN_GROUP):
            segments.append({"started": stamp, "output": [], "has_error": False})
            in_echo = True
            continue
        if not segments:
            continue
        if in_echo:
            if text.startswith(_END_GROUP):
                in_echo = False
            continue
        if text.startswith(_ERROR):
            segments[-1]["has_error"] = True
        segments[-1]["output"].append(text)
    return segments


def failing_step_output(log: str, started_at: str) -> list[str] | None:
    """Output of the step that started at ``started_at``, through its first ``##[error]``."""
    started_at = started_at[:19]
    if len(started_at) < 19:
        return None
    output: list[str] = []
    for segment in _segments(log):
        if segment["started"] is None or segment["started"] < started_at:
            continue
        if segment["has_error"]:
            lines = segment["output"]
            error = next(i for i, line in enumerate(lines) if line.startswith(_ERROR))
            output.extend(lines[: error + 1])
            return output
        output.extend(segment["output"])
    return None


def signature_near_failure(output: list[str]) -> dict[str, str] | None:
    for line in reversed(output[-FAILURE_PROXIMITY_LINES:]):
        for signature in ENVIRONMENT_SIGNATURES:
            if signature in line:
                return {"signature": signature, "line": line.strip()[:240]}
    return None


def interruption_at_failure(output: list[str]) -> dict[str, str] | None:
    """An interruption line on the step's ``##[error]`` line or the one before it."""
    for line in reversed(output[-2:]):
        for signature in INTERRUPTION_SIGNATURES:
            if signature in line:
                return {"signature": signature, "line": line.strip()[:240]}
    return None


def read_failing_step(log: str, started_at: str) -> dict[str, Any]:
    output = failing_step_output(log, started_at)
    if output is None:
        return {"reading": "not_located"}
    hit = signature_near_failure(output)
    if hit is not None:
        return {"reading": "environment", **hit}
    interrupted = interruption_at_failure(output)
    if interrupted is not None:
        return {"reading": "interruption", **interrupted}
    return {"reading": "no_signature"}


def starved_job(job: Any, annotations: Any = ()) -> dict[str, str] | None:
    """A required job cancelled with no runner after at least the minimum wait,
    and not superseded by a concurrency group."""
    if not isinstance(job, dict) or job.get("conclusion") != "cancelled":
        return None
    for annotation in annotations if isinstance(annotations, list) else []:
        message = annotation.get("message") if isinstance(annotation, dict) else None
        if isinstance(message, str) and any(text in message for text in SUPERSEDED_ANNOTATIONS):
            return None
    if str(job.get("runner_name") or "").strip():
        return None
    created, completed = _timestamp(job.get("created_at")), _timestamp(job.get("completed_at"))
    if created is None or completed is None:
        return None
    waited = int((completed - created).total_seconds() // 60)
    if waited < STARVATION_MIN_WAIT_MINUTES:
        return None
    return {"signature": "starved", "line": f"cancelled with no runner after {waited} min queued"}


def environment_requeue_enabled(start: pathlib.Path | None = None) -> bool:
    """Whether the nearest ``.shipyard/config.toml`` opts in."""
    try:
        import tomllib
    except ModuleNotFoundError:  # pragma: no cover - Python < 3.11
        return False
    here = (start or pathlib.Path.cwd()).resolve()
    for directory in (here, *here.parents):
        config = directory / ".shipyard" / "config.toml"
        if not config.is_file():
            continue
        try:
            parsed = tomllib.loads(config.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return False
        section = parsed.get("queue")
        section = section.get("environment_requeue") if isinstance(section, dict) else None
        return isinstance(section, dict) and section.get("enabled") is True
    return False


def run_real_gh_text(arguments: list[str]) -> str:
    real_gh = os.environ.get("GHAPP_REAL_GH", "/opt/homebrew/bin/gh")
    try:
        completed = subprocess.run(
            [real_gh, *arguments], check=False, capture_output=True, text=True, timeout=60
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        raise GuardError(str(error)) from error
    if completed.returncode != 0:
        detail = completed.stderr.strip().splitlines()
        raise GuardError(detail[-1] if detail else f"exit {completed.returncode}")
    return completed.stdout


def _describe_step(step: dict[str, Any]) -> str:
    reading = step["reading"]
    if reading == "environment":
        what = f"environment ({step['signature']}): {step['line']}"
    elif reading == "interruption":
        what = f"interruption ({step['signature']}): {step['line']}"
    elif reading == "no_signature":
        what = f"no environment signature within {FAILURE_PROXIMITY_LINES} lines of its failure"
    else:
        what = "its output could not be located in the job log"
    return f"{step['check']} / {step['step']} [job {step['job_id']}]: {what}"


def _required_contexts(api_json: Any, repo: str, base: str) -> list[str]:
    contexts: list[str] = []
    rules = api_json(["api", f"repos/{repo}/rules/branches/{base}"])
    for rule in rules if isinstance(rules, list) else []:
        if not isinstance(rule, dict) or rule.get("type") != "required_status_checks":
            continue
        parameters = rule.get("parameters") if isinstance(rule.get("parameters"), dict) else {}
        for check in parameters.get("required_status_checks") or []:
            if isinstance(check, dict) and isinstance(check.get("context"), str):
                contexts.append(check["context"])
    try:
        classic = api_json(["api", f"repos/{repo}/branches/{base}/protection/required_status_checks"])
    except GuardError as error:
        if "404" not in str(error):
            raise
        classic = {}
    for context in (classic.get("contexts") if isinstance(classic, dict) else None) or []:
        if isinstance(context, str):
            contexts.append(context)
    return sorted(set(contexts))


def assess_environment_requeue(
    classification: dict[str, Any],
    repo: str | None,
    opted_in: bool,
    api_json: Any = run_real_gh,
    api_text: Any = run_real_gh_text,
) -> dict[str, Any] | None:
    """Whether the one environment re-enqueue is allowed; ``None`` when it does not apply."""
    if classification.get("class") != "ejected" or classification.get("new_head_since_removal"):
        return None
    if str(classification.get("reason") or "").lower() != "failed_checks":
        return None
    ejection = classification.get("last_ejection") or {}
    sha = ejection.get("merge_group_commit")

    def refuse(reason: str, evidence: list[dict[str, Any]] | None = None) -> dict[str, Any]:
        return {"allowed": False, "reason": reason, "merge_group_commit": sha,
                "evidence": evidence or []}

    if not opted_in:
        return refuse(
            "this repository has not opted in to environment re-enqueues "
            "(`[queue.environment_requeue] enabled = true` in .shipyard/config.toml)"
        )
    if classification.get("timeline_complete") is not True:
        return refuse(
            "the timeline window does not reach the start of history, so an earlier ejection "
            "of this head cannot be ruled out"
        )
    count = classification.get("ejections_of_current_head")
    if not isinstance(count, int) or count < 1 or count > INTERRUPTION_REARM_LIMIT:
        return refuse(
            f"the queue has ejected this head {count} times; the re-enqueues a head is allowed "
            "have been spent"
        )
    if not isinstance(sha, str) or not sha:
        return refuse(
            "the removal names no merge-group commit, so the checks that ejected it cannot be read"
        )
    repo = classification.get("repo") or repo
    number = classification.get("pr")
    if not isinstance(repo, str) or not repo or not isinstance(number, int):
        return refuse("the repository or pull request could not be resolved")
    short = sha[:12]
    try:
        pull = api_json(["api", f"repos/{repo}/pulls/{number}"])
        base = (pull.get("base") or {}).get("ref") if isinstance(pull, dict) else None
        if not isinstance(base, str):
            return refuse(f"PR #{number} carries no base ref")
        try:
            required = _required_contexts(api_json, repo, base)
        except GuardError as error:
            return refuse(f"the required checks of `{base}` could not be read ({error})")
        if not required:
            return refuse(f"`{base}` declares no required checks, so no failure can be scoped to them")
        runs = api_json(["api", f"repos/{repo}/commits/{sha}/check-runs?per_page=100"])
        listed = runs.get("check_runs") if isinstance(runs, dict) else None
        if not isinstance(listed, list):
            return refuse(f"check runs of {short} could not be read")
        if runs.get("total_count") != len(listed):
            return refuse(f"{sha} has more check runs than one page returned; refusing a partial reading")
        failed: list[dict[str, Any]] = []
        for context in required:
            named = [run for run in listed if isinstance(run, dict) and run.get("name") == context]
            if not named:
                continue
            latest = max(named, key=lambda run: run.get("id") if isinstance(run.get("id"), int) else 0)
            if latest.get("status") != "completed":
                return refuse(f"required check `{context}` on {sha} has not completed")
            conclusion = latest.get("conclusion") or "none"
            if conclusion in ("success", "neutral", "skipped"):
                continue
            app = latest.get("app") if isinstance(latest.get("app"), dict) else {}
            failed.append({"name": context, "id": latest.get("id"), "conclusion": conclusion,
                           "actions_job": app.get("slug") == "github-actions"})
        statuses = api_json(["api", f"repos/{repo}/commits/{sha}/status"])
        for status in (statuses.get("statuses") if isinstance(statuses, dict) else None) or []:
            if (isinstance(status, dict) and status.get("context") in required
                    and status.get("state") in ("failure", "error")):
                failed.append({"name": status["context"], "id": None,
                               "conclusion": status["state"], "actions_job": False})
        if not failed:
            return refuse(
                f"no required check failed on merge-group commit {short}, so the ejection is "
                "unexplained"
            )
        evidence: list[dict[str, Any]] = []
        for check in failed:
            if not check["actions_job"] or not isinstance(check["id"], int):
                return refuse(
                    f"required check `{check['name']}` ({check['conclusion']}) is not a GitHub "
                    "Actions job, so it has no log to read"
                )
            job_id = check["id"]
            if check["conclusion"] == "cancelled":
                starved = starved_job(
                    api_json(["api", f"repos/{repo}/actions/jobs/{job_id}"]),
                    api_json(["api", f"repos/{repo}/check-runs/{job_id}/annotations"]),
                )
                evidence.append({"check": check["name"], "job_id": job_id, "step": "(queued)",
                                 **({"reading": "interruption", **starved} if starved
                                    else {"reading": "no_signature"})})
                continue
            if check["conclusion"] != "failure":
                return refuse(
                    f"required check `{check['name']}` concluded `{check['conclusion']}`, which is "
                    "not an environment signature"
                )
            job = api_json(["api", f"repos/{repo}/actions/jobs/{job_id}"])
            steps = job.get("steps") if isinstance(job, dict) else None
            failing = [step for step in steps or [] if isinstance(step, dict)
                       and step.get("conclusion") == "failure"]
            if not failing:
                return refuse(
                    f"`{check['name']}` [job {job_id}] failed with no failing step recorded, which "
                    "is not evidence of anything"
                )
            try:
                log = api_text(["api", f"repos/{repo}/actions/jobs/{job_id}/logs"])
            except GuardError as error:
                return refuse(
                    f"the log of `{check['name']}` [job {job_id}] could not be read ({error})"
                )
            for step in failing:
                started = step.get("started_at")
                reading = (read_failing_step(log, started) if isinstance(started, str)
                           else {"reading": "not_located"})
                evidence.append({"check": check["name"], "job_id": job_id,
                                 "step": step.get("name") or "", **reading})
    except GuardError as error:
        return refuse(f"{error}")
    unexplained = [_describe_step(step) for step in evidence
                   if step["reading"] not in ("environment", "interruption")]
    if unexplained:
        return refuse(
            f"a required failure on merge-group commit {short} is not an environment failure or "
            "an interruption: " + "; ".join(unexplained),
            evidence,
        )
    if any(step["reading"] == "interruption" for step in evidence):
        return {
            "allowed": True,
            "class": "interruption",
            "reason": (
                f"every failing required check on merge-group commit {short} was interrupted or "
                f"failed on the network, and this is ejection {count} of at most "
                f"{INTERRUPTION_REARM_LIMIT} for this head"
            ),
            "merge_group_commit": sha,
            "evidence": evidence,
        }
    if count != 1:
        return refuse(
            f"the queue has ejected this head {count} times; the one environment re-enqueue a "
            "head is allowed has been spent",
            evidence,
        )
    return {
        "allowed": True,
        "class": "network",
        "reason": (
            f"every failing required check on merge-group commit {short} failed on the network, "
            "and this is the head's first ejection"
        ),
        "merge_group_commit": sha,
        "evidence": evidence,
    }


# ---------------------------------------------------------------------------
# Request detection.
# ---------------------------------------------------------------------------

PR_MERGE_VALUE_OPTIONS = {
    "-A", "--author-email", "-b", "--body", "-F", "--body-file", "--match-head-commit",
    "-R", "--repo", "-t", "--subject",
}


def _require_parser() -> ModuleType:
    if PARSER is None:
        raise GuardError("request parser (queue-removal-guard) is unavailable")
    return PARSER


def pr_merge_target(args: list[str]) -> tuple[str | None, str | None]:
    """Return ``(selector, repo)`` for ``pr merge`` arguments."""
    selector = None
    skip = False
    for arg in args[2:]:
        if skip:
            skip = False
            continue
        if arg in PR_MERGE_VALUE_OPTIONS:
            skip = True
            continue
        if arg.startswith("-"):
            continue
        if selector is None:
            selector = arg
    repos = _require_parser().option_values(args[2:], {"-R", "--repo"})
    return selector, (repos[-1] if repos else None)


def resolve_merge_pr(args: list[str]) -> tuple[str, str, int]:
    selector, repo = pr_merge_target(args)
    if selector:
        match = re.search(r"github\.com/([^/]+)/([^/]+)/pull/([1-9][0-9]*)", selector)
        if match:
            return match.group(1), match.group(2), int(match.group(3))
    if repo is None:
        repo = os.environ.get("GH_REPO", "")
    if not repo:
        owner, name = _require_parser().current_repo_identity()
        repo = f"{owner}/{name}"
    owner, name = split_repo(repo)
    if selector and re.fullmatch(r"#?[1-9][0-9]*", selector):
        return owner, name, int(selector.lstrip("#"))
    view = ["pr", "view", "--repo", f"{owner}/{name}", "--json", "number"]
    if selector:
        view.insert(2, selector)
    value = run_real_gh(view)
    number = value.get("number") if isinstance(value, dict) else None
    if not isinstance(number, int):
        raise GuardError(f"cannot resolve the pull request for `{selector or 'current branch'}`")
    return owner, name, number


def graphql_variables(args: list[str]) -> dict[str, Any]:
    parser = _require_parser()
    variables: dict[str, Any] = {}
    for flag, value in parser.field_options(args):
        key, separator, raw = value.partition("=")
        if not separator or key == "query":
            continue
        typed = flag in ("-F", "--field")
        if typed and raw == "@-":
            raise GuardError("cannot inspect a GraphQL variable read from stdin")
        if typed and raw.startswith("@"):
            try:
                raw = pathlib.Path(raw[1:]).read_text(encoding="utf-8").strip()
            except OSError as error:
                raise GuardError(f"cannot inspect GraphQL variable file: {error}") from error
        variables[key] = raw
    for path in parser.option_values(args, {"--input"}):
        if path == "-":
            raise GuardError("cannot inspect a GraphQL body read from stdin")
        try:
            body = json.loads(pathlib.Path(path).read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as error:
            raise GuardError(f"cannot inspect GraphQL input: {error}") from error
        if isinstance(body, dict) and isinstance(body.get("variables"), dict):
            variables.update(body["variables"])
    return variables


_LANDING_MUTATION = re.compile(
    r"(enablePullRequestAutoMerge|enqueuePullRequest|mergePullRequest)\s*\(", re.IGNORECASE
)


def _argument(tail: str, name: str, variables: dict[str, Any]) -> str | None:
    """A mutation input field's value: a literal string or a resolved variable."""
    field = re.search(
        rf"\b{name}\s*:\s*(\$[A-Za-z_][A-Za-z0-9_]*|\"([^\"]+)\")", tail
    )
    if field is None:
        return None
    if field.group(2) is not None:
        return field.group(2)
    value = variables.get(field.group(1)[1:])
    if not isinstance(value, str) or not value:
        raise GuardError(f"cannot resolve mutation variable {field.group(1)}")
    return value


def landing_mutations(document: str, variables: dict[str, Any]) -> list[tuple[str, str, str | None]]:
    """``(action, pull request node id, bound head)`` for every arm, enqueue or merge."""
    found: list[tuple[str, str, str | None]] = []
    for match in _LANDING_MUTATION.finditer(document):
        tail = document[match.end():]
        close = tail.find(")")
        inputs = tail[: close if close >= 0 else len(tail)]
        target = _argument(inputs, "pullRequestId", variables)
        if target is None:
            raise GuardError(f"cannot find the pullRequestId {match.group(1)} targets")
        action = "merge" if match.group(1).lower() in MERGE_MUTATIONS else "arm"
        found.append((action, target, _argument(inputs, "expectedHeadOid", variables)))
    if not found:
        raise GuardError("landing mutation found but no pullRequestId could be read")
    return found


def arm_pull_request_ids(document: str, variables: dict[str, Any]) -> list[str]:
    """Every pull-request node id an arm mutation in ``document`` targets."""
    return [node for action, node, _ in landing_mutations(document, variables) if action == "arm"]


def rest_fields(args: list[str]) -> dict[str, Any]:
    """``-f``/``-F`` fields and a ``--input`` file's top-level object of a REST call."""
    fields: dict[str, Any] = {}
    for value in _require_parser().option_values(args, {"-f", "-F", "--field", "--raw-field"}):
        key, separator, raw = value.partition("=")
        if separator:
            fields[key] = raw
    for path in _require_parser().option_values(args, {"--input"}):
        if path == "-":
            raise GuardError("cannot inspect a REST body read from stdin")
        try:
            body = json.loads(pathlib.Path(path).read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as error:
            raise GuardError(f"cannot inspect REST input: {error}") from error
        if isinstance(body, dict):
            fields.update(body)
    return fields


def _with_push_activity(response: Any) -> Any:
    """``response`` with its head branch's activity page attached, when it can matter."""
    pr = _pull_request(response)
    repository = pr.get("repository") if isinstance(pr, dict) else None
    repo = repository.get("nameWithOwner") if isinstance(repository, dict) else None
    return attach_push_activity(response, repo, lambda path: run_real_gh(["api", path]))


def admission_hold(response: Any) -> str | None:
    """Why the pull request in ``response`` may not be admitted for a label, or ``None``.

    The first hold label in the pull request's own spelling, or a reason the
    labels could not all be read: more labels than the page holds, a
    malformed list, or no ``labels`` at all (the query always asks for them).
    A response with no pull request object is left to the classification,
    which reads it as ``unknown``.
    """
    pr = _pull_request(response)
    if not isinstance(pr, dict):
        return None
    labels = pr.get("labels")
    if labels is None:
        return "its labels could not be read"
    nodes = labels.get("nodes") if isinstance(labels, dict) else None
    if not isinstance(nodes, list):
        return "its labels could not be read"
    names = [node.get("name") for node in nodes if isinstance(node, dict)]
    if len(names) != len(nodes) or not all(isinstance(name, str) for name in names):
        return "its labels could not be read"
    for name in names:
        lowered = name.lower()
        if lowered in ADMISSION_HOLD_LABELS or lowered.startswith(ADMISSION_HOLD_PREFIX):
            return f"it carries the hold label `{name}`"
    total = labels.get("totalCount")
    if not isinstance(total, int) or total > len(names):
        return "not all of its labels could be read"
    return None


def _target(response: Any, action: str, bound: Any) -> dict[str, Any]:
    """One classified landing target, with the base its required checks are read from."""
    response = _with_push_activity(response)
    return {**classify_pr_queue_state(response), "action": action, "base": _base_ref(response),
            "bound_head": bound if isinstance(bound, str) else None,
            "admission_hold": admission_hold(response)}


def arm_request(args: list[str]) -> list[dict[str, Any]] | None:
    """``None`` when ``args`` can neither arm, enqueue nor merge; else the classified targets.

    Each target carries ``action`` (``arm`` or ``merge``) and the head the
    request binds (``bound_head``), when it binds one.
    """
    if args[:1] != ["api"] and ("--help" in args or "-h" in args):
        return None
    if len(args) >= 2 and args[0] == "pr" and args[1] == "merge":
        if "--disable-auto" in args:
            return None
        auto = "--auto" in args
        owner, name, number = resolve_merge_pr(args)
        response = graphql(PR_BY_NUMBER_QUERY, {"owner": owner, "name": name, "number": str(number)})
        bound = _require_parser().option_values(args[2:], {"--match-head-commit"})
        action = "arm"
        if not auto:
            base = _base_ref(response)
            if base is None:
                raise GuardError("cannot read the pull request's base branch")
            # A direct merge: an administrator merge, or any merge on a base
            # with no queue. Either lands the head at once.
            if "--admin" in args or not base_has_merge_queue(owner, name, base):
                action = "merge"
        return [_target(response, action, bound[-1] if bound else None)]
    if args and args[0] == "api":
        parser = _require_parser()
        try:
            if parser.api_help_stops_dispatch(args):
                return None
            endpoint, query = parser.api_target(args)
        except parser.GuardError as error:
            if any("graphql" in arg.lower() or arg.rstrip("/").endswith("/merge") for arg in args):
                raise GuardError(str(error)) from error
            return None
        if endpoint != "graphql":
            return rest_merge_request(args, endpoint)
        try:
            document = "\n".join([parser.graphql_document(args), *query.get("query", [])])
        except parser.GuardError as error:
            raise GuardError(str(error)) from error
        compact = "".join(document.split()).lower()
        if not any(name in compact for name in (*ARM_MUTATIONS, *MERGE_MUTATIONS)):
            return None
        return [
            _target(graphql(PR_BY_ID_QUERY, {"id": node}), action, bound)
            for action, node, bound in landing_mutations(document, graphql_variables(args))
        ]
    return None


def internal_targets(args: list[str]) -> list[dict[str, Any]] | None:
    """What a Shipyard-internal landing binds, read from ``args`` alone.

    Shipyard judged it already, so no GitHub call is spent here: the ledger
    gets the repository, pull request (or GraphQL node), head and verb the
    request itself names. ``shipyard who`` matches an entry without a pull
    request number by its repository and head.
    """
    parser = _require_parser()
    repo_flag = parser.option_values(args, {"--repo", "-R"})
    repo = repo_flag[-1] if repo_flag else (os.environ.get("GH_REPO") or None)
    if len(args) >= 2 and args[0] == "pr" and args[1] == "merge":
        if "--disable-auto" in args:
            return None
        selector, flag_repo = pr_merge_target(args)
        repo = flag_repo or repo
        number: int | None = None
        if selector:
            url = re.search(r"github\.com/([^/]+/[^/]+)/pull/([1-9][0-9]*)", selector)
            if url:
                repo, number = url.group(1), int(url.group(2))
            elif re.fullmatch(r"#?[1-9][0-9]*", selector):
                number = int(selector.lstrip("#"))
        bound = parser.option_values(args[2:], {"--match-head-commit"})
        action = "arm" if "--auto" in args else "merge"
        return [{"repo": repo, "pr": number, "head": bound[-1].lower() if bound else None,
                 "action": action}]
    if args and args[0] == "api":
        endpoint, query = parser.api_target(args)
        rest = re.fullmatch(r"repos/([^/]+/[^/]+)/pulls/([1-9][0-9]*)/merge", endpoint)
        if rest:
            sha = rest_fields(args).get("sha")
            return [{"repo": rest.group(1), "pr": int(rest.group(2)),
                     "head": sha.lower() if isinstance(sha, str) else None, "action": "merge"}]
        if endpoint != "graphql":
            return None
        document = "\n".join([parser.graphql_document(args), *query.get("query", [])])
        compact = "".join(document.split()).lower()
        if not any(name in compact for name in (*ARM_MUTATIONS, *MERGE_MUTATIONS)):
            return None
        return [{"repo": repo, "pr": None, "node": node,
                 "head": bound.lower() if isinstance(bound, str) else None, "action": action}
                for action, node, bound in landing_mutations(document, graphql_variables(args))]
    return None


def rest_merge_request(args: list[str], endpoint: str) -> list[dict[str, Any]] | None:
    """The target of a REST ``PUT repos/<o>/<r>/pulls/<n>/merge``, else ``None``."""
    match = re.fullmatch(r"repos/([^/]+)/([^/]+)/pulls/([1-9][0-9]*)/merge", endpoint)
    if match is None:
        return None
    methods = _require_parser().option_values(args, {"-X", "--method"})
    fields = rest_fields(args)
    method = (methods[-1] if methods else ("POST" if fields else "GET")).upper()
    if method == "GET":
        return None
    owner, name, number = match.group(1), match.group(2), match.group(3)
    response = graphql(PR_BY_NUMBER_QUERY, {"owner": owner, "name": name, "number": number})
    return [_target(response, "merge", fields.get("sha"))]


def _base_ref(response: Any) -> str | None:
    pr = _pull_request(response)
    base = pr.get("baseRefName") if pr else None
    return base if isinstance(base, str) and base else None


def _override(message: str) -> int:
    print(
        "queue-arm-guard: WARNING: GHAPP_ALLOW_QUEUE_REARM=1 overrides a refusal: " + message,
        file=sys.stderr,
    )
    return 0


def review_override(message: str) -> bool:
    """The review rule has no override: a ``GHAPP_ALLOW_UNREVIEWED_ARM=1``
    attempt is refused, said so and audited. Always False."""
    if os.environ.get(REVIEW_OVERRIDE_ENV) == "1":
        audit_override(message, honoured=False,
                       declined="the review rule has no override")
        print(f"queue-arm-guard: {REVIEW_OVERRIDE_ENV}=1 is not honoured: the review rule "
              "has no override; the head lands only with its review verdict.",
              file=sys.stderr)
    return False


def hold_label_refusal(targets: list[dict[str, Any]]) -> bool:
    """Print and return whether a hold label refuses the landing.

    Nothing overrides it: the label is the owner's statement that the pull
    request must not land, and only removing it releases the hold.
    """
    held = [
        f"PR #{target.get('pr') or '?'}: {target['admission_hold']}"
        for target in targets
        if target.get("admission_hold")
    ]
    if not held:
        return False
    print(
        f"queue-arm-guard: refusing to arm or merge a held pull request: {' | '.join(held)}. "
        "A hold label (`shipyard:hold`, `shipyard:no-auto-merge`, `owner-decision`, "
        "`superseded`, `PARKED/<platform>`) keeps it out of admission; it lands only after "
        "the hold is released (`shipyard advance OWNER/REPO#N --release-hold` for "
        "`shipyard:no-auto-merge`).",
        file=sys.stderr,
    )
    return True


def review_refusal(targets: list[dict[str, Any]], repo: str | None) -> bool:
    """Print and return whether an unreviewed head refuses the arm.

    Nothing overrides it; a GHAPP_ALLOW_UNREVIEWED_ARM=1 attempt is audited.
    """
    refused = [
        (message, fix)
        for allowed, message, fix in (review_gate(target, repo) for target in targets)
        if not allowed
    ]
    if not refused:
        return False
    message = " | ".join(message for message, _ in refused)
    review_override(message)
    print(
        f"queue-arm-guard: refusing to arm or merge an unreviewed head: {message} "
        "Each `queue-arm-guard: fix:` line below says what to do next.",
        file=sys.stderr,
    )
    for _, fix in refused:
        if fix is not None:
            print(f"queue-arm-guard: fix: {json.dumps(fix, sort_keys=True)}", file=sys.stderr)
    return True


def review_only(args: list[str]) -> int:
    """The review rule alone, for a landing Shipyard is about to make itself.

    Shipyard judges queue state on its own paths, so only ``review_refusal``
    runs, exactly as it does for an agent's request. Every judged request is recorded in the arms ledger, allowed or
    refused; a request naming no head it can classify is refused.
    """
    repo = os.environ.get("GH_REPO") or None
    review = "on" if host_review_default() else f"off: {opt_out_reason()}"
    try:
        targets = arm_request(args)
    except GuardError as error:
        print(f"queue-arm-guard: refusing to arm or merge: the request cannot be judged: {error}",
              file=sys.stderr)
        try:
            unjudged = internal_targets(args)
        except Exception:  # noqa: BLE001 - the ledger never gates
            unjudged = None
        record_arms(unjudged or [{"repo": repo, "action": "unknown"}], repo, "refused", review)
        return 1
    if targets is None:
        return 0
    refused = hold_label_refusal(targets) or review_refusal(targets, repo)
    record_arms(targets, repo, "refused" if refused else "allowed", review)
    return 1 if refused else 0


def shipyard_nonce(purpose: str) -> bool:
    """Whether Shipyard issued this call's one-shot nonce for ``purpose``
    (the removal guard's ``consume_nonce``); without that parser, it did not."""
    try:
        return PARSER is not None and bool(PARSER.consume_nonce(purpose))
    except Exception:  # noqa: BLE001 - an unreadable record claims nothing
        return False


def main(args: list[str]) -> int:
    if args == ["--self-test", "carry-env"]:
        try:
            gh = _mirror_gh()
            _mirror_app_token(gh)
        except _MirrorUnavailable as error:
            print(f"queue-arm-guard: carry-env self-test failed: {error}", file=sys.stderr)
            return 1
        return 0
    if os.environ.get(REVIEW_ONLY_ENV) == "1":
        if shipyard_nonce("review-only"):
            return review_only(args)
        print(f"queue-arm-guard: ignoring {REVIEW_ONLY_ENV}=1: it carries no valid one-shot "
              "nonce from a call Shipyard made, so every rule applies.", file=sys.stderr)
    internal = os.environ.get("SHIPYARD_INTERNAL_QUEUE_MUTATION") == "1"
    if internal and not shipyard_nonce("internal-arm"):
        print("queue-arm-guard: ignoring SHIPYARD_INTERNAL_QUEUE_MUTATION=1: it carries no "
              "valid one-shot nonce from a call Shipyard made, so it cannot claim "
              "Shipyard's authority.", file=sys.stderr)
    elif internal:
        # Shipyard's own arm and merge paths ran the review rule already
        # (queue_arm_gate.rs); record it so `shipyard who` can name them too.
        # Never refuse here, and never fail: parsing is best effort.
        try:
            record_arms(internal_targets(args), os.environ.get("GH_REPO") or None,
                        "allowed", "shipyard internal")
        except Exception:  # noqa: BLE001 - the ledger never gates
            pass
        return 0
    seen: dict[str, Any] = {}
    status = judge(args, seen)
    review = "on" if host_review_default() else f"off: {opt_out_reason()}"
    if review != "on":
        print(f"queue-arm-guard: note: review before arm is OFF on this host "
              f"({HOST_OPT_OUT_FILE}: {opt_out_reason()})", file=sys.stderr)
    record_arms(seen.get("targets"), os.environ.get("GH_REPO") or None,
                "allowed" if status == 0 else "refused", review)
    return status


def judge(args: list[str], seen: dict[str, Any]) -> int:
    """The guard's decision for one request; ``seen["targets"]`` gets what it judged."""
    override = os.environ.get("GHAPP_ALLOW_QUEUE_REARM") == "1"
    try:
        targets = arm_request(args)
        seen["targets"] = targets
    except GuardError as error:
        message = f"refusing ambiguous queue-arm request: {error}"
        if override:
            # Nothing names the head, so its review cannot be checked.
            review_override(message)
            message += "; it names no head, so its review cannot be checked"
        print(
            f"queue-arm-guard: {message}. Inspect the PR with `shipyard landing --pr <n>` and "
            f"land it with `shipyard ship --pr <n>`. {OPERATOR_NOTE}",
            file=sys.stderr,
        )
        return 1
    if targets is None:
        return 0
    # Before the queue-state rules: GHAPP_ALLOW_QUEUE_REARM overrides those,
    # never a hold label.
    if hold_label_refusal(targets):
        return 1
    repo = os.environ.get("GH_REPO") or None
    verdicts = []
    # The queue-state rules judge arms and enqueues; a direct merge does not
    # enter the queue, so only the review rule applies to it.
    for target in (target for target in targets if target.get("action", "arm") == "arm"):
        try:
            attribution = attribute_ejecting_batch(target, repo)
        except GuardError as error:
            # A declared attributor the guard cannot even read is not a reason to
            # allow; it is a reason to say so and keep refusing.
            attribution = {"certified": False, "detail": f"{error}."}
        environment = None
        if not (attribution and attribution.get("certified") is True):
            try:
                environment = assess_environment_requeue(
                    target, repo, environment_requeue_enabled()
                )
            except GuardError as error:
                environment = {"allowed": False, "reason": f"{error}", "evidence": []}
        verdicts.append(decide(target, attribution, environment))
    refusals = [message for allowed, message in verdicts if not allowed]
    if refusals and not override:
        print(
            f"queue-arm-guard: refusing: {' | '.join(refusals)} Inspect it with "
            f"`shipyard landing --pr <n>`. {OPERATOR_NOTE}",
            file=sys.stderr,
        )
        return 1
    # Neither override stands in for a full-lane result or a review.
    if deferred_tier_refusal(targets, repo):
        return 1
    if review_refusal(targets, repo):
        return 1
    if refusals:
        return _override(" | ".join(refusals))
    for allowed, message in verdicts:
        if allowed and (
            "batch attributor certified" in message
            or "this re-enqueue is allowed" in message
        ):
            print(f"queue-arm-guard: note: {message}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
