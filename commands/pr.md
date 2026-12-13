---
name: pr
description: One-shot push-a-PR — skill-sync and read-only version gate, then hand off to `shipyard ship`. Version files are assigned after merge.
---

Run `shipyard pr` to orchestrate the full push-a-PR flow:

Pass `--pre-review` to run the configured fleet standing-review prompt against
the local `origin/<base>...HEAD` diff before any PR side effect. A blocking
`HOLD` stops the command; `--pre-review-advisory` records the result and
continues. `shipyard pre-review` runs the same check without opening a PR.
The prompt source defaults to the installed pass-runner (or a
fleet-handbook checkout); configure `[pre_review] prompt_path`, `agent`, and
the timeout as needed. This is an author-side check only: it never posts a
verdict or writes `review-verdict`.

1. `scripts/skill_sync_check.py --mode=report` — hard-fails if a mapped path was touched without updating the corresponding `SKILL.md` (or without a `Skill-Update: skip skill=<name> reason="..."` trailer on a commit in the PR range).
2. `scripts/version_bump_check.py --mode=report` confirms the branch does not edit the single-writer version files (dependency and feature edits in `Cargo.toml` and `Cargo.lock` pass).
3. The post-merge `version-at-land` workflow assigns versions through one coalesced bump pull request; its merge triggers the release tag.
4. Hands off to `shipyard ship` for push + `gh pr create` + cross-platform validate + merge on green.
5. When the protected base branch has `[merge_steward].auto_handoff = true` (or `--workstream-id` is supplied), writes the exact-head `shipyard/steward-handoff` receipt and managed label immediately after PR creation. The PR branch cannot enable this project default for itself.

On merge, `.github/workflows/auto-release.yml` detects the `Cargo.toml` package-version move and creates a `v<x.y.z>` tag. The existing tag-triggered `release.yml` then builds + publishes the binaries.

Do NOT run `gh pr create` + `shipyard ship` separately. Do NOT run the skill-sync or version-bump scripts by hand — `shipyard pr` invokes the read-only gates in the right order.

If GitHub GraphQL quota is exhausted, Shipyard falls back from `gh pr list/create/view` to the REST Pulls API. That keeps the PR in Shipyard's tracker instead of forcing a manual `gh api` escape hatch that the GUI cannot see.

```bash
shipyard pr $ARGUMENTS
```

## Flags

- `--base <ref>` — base branch to ship into (default `main`).
- `--allow-unreachable-targets` — forwarded to `shipyard ship`.
- `--workstream-id <id>` — opt into an atomic steward receipt and use this durable work item ID.
- `--context-url <url>` — receipt link; defaults to the newly-created PR URL.
- `--no-steward-handoff` — explicitly override a project-configured automatic handoff.

## Bypass trailers (tip commit, never PR body)

| Gate          | Trailer                                                      |
|---------------|--------------------------------------------------------------|
| Version bump  | `Version-Bump: <surface>=<patch\|minor\|major\|skip> reason="..."` |
| Skill update  | `Skill-Update: skip skill=<name> reason="..."`              |
| Auto-release  | `Release: skip reason="..."`                                 |

The release workflow requires `RELEASE_BOT_TOKEN`; it refuses to run with the default `GITHUB_TOKEN`, which cannot trigger the downstream release workflow.
