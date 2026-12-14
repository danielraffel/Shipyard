# How we run it

This page describes the fleet that develops Shipyard, tartci and the projects
that use them. Treat it as one worked example. Nothing here is a default, and
none of it is needed to use Shipyard. Host names, wrappers, labels and paths
below are ours; pick your own.

## Machines

A handful of Apple Silicon Macs on a home network, reachable by SSH under short
names (`m1`, `m3`, `m5`, `m5s`). Each runs tartci, which serves GitHub Actions
jobs in a fresh VM per job. One Mac (`m3`) also runs the Shipyard steward, the
reviewer passes and the merge-queue gate VMs. GitHub-hosted runners take
sanitizer, coverage and release lanes that do not need our caches.

The repositories it serves are listed one per line in
`~/.local/share/shipyard-steward/fleet-repos.txt` on the steward host.

## How a pull request lands

1. An agent opens the pull request with `shipyard pr --base main --no-arm` and
   stops. Agents never arm, enqueue or merge.
2. CI runs on tartci VMs and GitHub-hosted runners.
3. Once required checks are green at the head, a reviewer session posts
   `verdict: APPROVE head:<sha>` or a HOLD naming what to fix.
4. On a HOLD, a repair agent fixes it with a test, merges the base branch (never
   a rebase), pushes once and comments `repaired: ... at <sha>`.
5. A launchd timer runs `shipyard runner steward --apply` every 5 minutes on
   the steward host. Repositories with a merge queue get approved heads
   enqueued; the others get the exact approved head merged, with rulesets that
   require CI and the `review-verdict` check bound to GitHub Actions.

Two labels take a pull request out of this flow: `owner-decision` (needs a
person) and `PARKED/<platform>` (a Linux- or Windows-only failure parked with
evidence so it does not block a macOS landing). `superseded` marks one replaced
by another.

[Draining pull requests automatically](automated-draining.md) explains the
same loop for any repository.

## Review

Review is required on our repositories even when their config does not say so:
`REVIEW_REQUIRED_REPOS` in `src/head_approval.rs` lists them. Your repository is
not on that list. It requires review only when its base branch sets
`[auto_merge] arm_requires_head_approval = true`, and it names the accounts
whose verdicts count with `reviewer_logins` or `human_reviewers`.

Our reviewers post through a GitHub App, `shipyard-local`. That login is the
counted reviewer identity when a repository lists none of its own. A verdict
stamped with the agent id of the process that wants to land the change does
not count.

## GitHub access

Agents reach GitHub through two shell wrappers rather than a personal `gh`
login:

- `ghapp` authenticates as our GitHub App, so agent traffic has its own rate
  limit and identity. It also carries guards that refuse an arm, enqueue or
  queue removal the review rule does not allow; see
  [ghapp guards](ghapp-guards.md). `shipyard guards` installs and audits them.
- `ghread` is a read-only App with its own budget, used for bulk reads.

Shipyard's own App settings are `[github.auth] token_command` and
`[github.admission_auth]`; see [GitHub App quota](github-app-quota.md). Without
them Shipyard uses the ambient `gh` login.

## Agents

Coding agents are Claude Code and Codex sessions, started through a local
router (Subrouter, `sr claude` / `sr codex`) that pools several subscriptions
and switches provider when one runs out. Small models do mechanical work;
larger ones review security, signing and release changes.

Agents learn the workflow from three places:

- each repository's `AGENTS.md` and `CLAUDE.md`, which state how a pull request
  lands there (this repository's are an example);
- the Shipyard Claude Code plugin's skills (`skills/shipyard`, `skills/ci`);
- a private operator handbook with fleet-wide rules: never merge your own work,
  never rebase a reviewed branch, every wait has a deadline.

Reviewer and repair passes are short sessions started by timers, given a written
brief and a queue computed by a script, so no session has to stay open.

## Logs

The steward writes one line per repository per pass to
`~/Library/Logs/shipyard-steward-tick/summary.log` on the steward host, with
counts such as `enqueued`, `waiting_approval` and `errors`.
