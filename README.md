# Shipyard

[![CI](https://github.com/danielraffel/Shipyard/actions/workflows/ci.yml/badge.svg)](https://github.com/danielraffel/Shipyard/actions/workflows/ci.yml)

Shipyard is a command-line tool that gets pull requests from a branch to a
merge on evidence about the exact commit. It runs your build and tests on the
machines you configure (this Mac, SSH hosts, GitHub Actions, or disposable VMs
through [tartci](https://github.com/danielraffel/tartci)), records each result
against the commit SHA, opens and watches the pull request, and can hand a
green, approved head to GitHub's merge queue on a timer. GitHub stays the
authority for pull requests, checks and merge order, and your build system
stays the authority for how code is built.

Our own fleet runs on it. On 2026-12-13 it merged 130 pull requests across
five repositories. Shipyard's steward admitted 123 of them; the other 7 were
automated version-number commits.

## What it runs on

| Piece | Needed? | Role |
| --- | --- | --- |
| GitHub and the [`gh` CLI](https://cli.github.com/) | Yes | Pull requests, checks, merge queue, auth |
| macOS or Linux machine for the CLI | Yes | Runs `shipyard`; can also be a target |
| SSH hosts (macOS, Linux, Windows) | Optional | Validation targets |
| GitHub Actions workflows | Optional | `cloud` targets, hosted or self-hosted runners |
| [tartci](https://github.com/danielraffel/tartci) on Apple Silicon Macs | Optional | A fresh macOS, Linux or Windows VM per Actions job, with warm build caches |
| An always-on machine with a timer | Optional | Runs the steward that admits approved, green pull requests |
| A GitHub App | Optional | Separate rate-limit budget and a bot identity for agents |
| Claude Code plugin | Optional | Slash commands and skills around the same CLI |

## What it does

- **Validates one commit everywhere.** `shipyard run` sends HEAD to every
  configured target (local, SSH, Actions dispatch, or a host pool with fallback)
  and records pass or fail per target against the SHA.
- **Opens and follows the pull request.** `shipyard pr` pushes, opens the pull
  request and validates it. State is kept on disk, so a closed terminal or a
  reboot does not lose it.
- **Waits without polling.** `shipyard wait pr <n> --state green|merged|actionable`
  blocks once and exits when the condition holds; `actionable` returns only when
  someone has to act.
- **Admits work to GitHub on a timer.** `shipyard runner steward --apply`
  enqueues approved, green, exact heads into the merge queue. On a repository
  with no queue that requires a `review-verdict` check, it merges the exact
  head instead. It re-reads the pull request immediately before acting and
  does nothing when a fact is unreadable.
- **Ties review to the exact head.** With review turned on, a
  `verdict: APPROVE head:<sha>` comment counts only for that SHA. A HOLD locks
  its head until a new push. `shipyard review-verdict --pr <n>` prints the
  decision.
- **Carries an approval across clean base merges.** An approval survives up to
  three merge-only updates from the base within 48 hours, never when the update
  changes workflows, CI configuration or signing files. `shipyard merge-check` proves a base merge
  dropped no base content.
- **Refuses smuggled commits.** The steward will not admit a head that carries
  another open pull request's unapproved commits.
- **Detects stalls and retries infrastructure failures.** It flags stuck merge
  groups and repeat ejections. A check that failed on a lost runner or a GitHub
  5xx is re-run at most twice per head, with a backoff, before it is reported
  as an outage.
- **Explains red checks.** `shipyard diagnose` and `shipyard cause` reduce a
  failed job to its failing step and a few evidence lines.
- **Reports how a repository lands.** `shipyard landing` reads the merge queue,
  branch protection and where each required check runs, from the API.

## Quick start

This uses only GitHub and your machine.

```bash
# 1. Install the CLI and sign in to GitHub
curl -fsSL https://generouscorp.com/Shipyard/install.sh | sh
gh auth status || gh auth login

# 2. Describe the project
cd your-repo
shipyard init
```

`init` detects the build system and writes `.shipyard/config.toml` with build
and test commands and one target per inferred platform. Before committing it:

- Keep the `local` target. Delete each `cloud` target unless the repository has
  a GitHub Actions workflow for it ([targets](docs/targets.md)).
- Unless the repository has Shipyard's skill-sync and version-bump scripts, the
  file needs `[validation] pr_gates = false`
  ([gate scripts](docs/gate-scripts.md)). Add it if `init` did not.

```bash
# 3. Commit the config, then validate and open a pull request
git add .shipyard .gitignore && git commit -m "Add Shipyard config"
git switch -c my-change            # make a change and commit it
shipyard run                       # validate HEAD on every target
shipyard pr --no-arm               # push, open the PR, validate it
shipyard wait pr <number> --state green
```

`--no-arm` leaves the merge to you. Without it, Shipyard arms GitHub's
auto-merge when the repository's review rule allows. To have pull requests merged on a timer, with or without a review
step, read [Draining pull requests automatically](docs/automated-draining.md).

For Claude Code:

```bash
claude plugin marketplace add danielraffel/Shipyard
claude plugin install shipyard
```

## When to run it yourself

With a few Apple Silicon Macs, Shipyard and tartci give you required checks in
a clean VM per job, build caches kept on the host, and no per-minute bill.
Measured on our fleet on 2026-12-14: on one host, tartci clones a macOS VM in
under a second and has a runner registered with GitHub about 80 seconds later
(medians). Pulp's required gate, a full C++ build and test in such a VM, took a
median of 22 minutes over 10 merge-queue runs, and the gate host we checked had
a 98% ccache hit rate.

The cost is that you own the hardware and its upkeep: OS and Xcode updates,
VM images, disk space and the occasional stuck runner. If you have no spare
Macs, run few jobs, or want concurrency you do not have to manage, a hosted
runner is the better choice. GitHub's standard runners are free for public
repositories, and macOS runners cost $0.062 per minute for private ones
([GitHub Actions billing](https://docs.github.com/en/billing/concepts/product-billing/github-actions),
checked 2026-12-14). Shipyard works with hosted runners too.

## Documentation

- [Installation](docs/install.md): binaries, source builds, auth
- [Examples](docs/examples.md) and [targets](docs/targets.md): configurations
- [CLI reference](docs/cli-reference.md): every command and option
- [Draining pull requests automatically](docs/automated-draining.md): steward,
  reviewer and merge queue working together
- [Landing model](docs/landing-model.md) and [governance](docs/governance.md):
  exact-head evidence, branch protection, merge queues
- [Waiting](docs/waiting.md), [PR watch](docs/pr-watch.md),
  [cause records](docs/cause-records.md): following and explaining pull requests
- [GitHub App quota](docs/github-app-quota.md): App auth and rate-limit budgets
- [Agent integration](docs/agent-integration.md): Claude Code, Codex and others
- [How we run it](docs/example-fleet.md): our own fleet, as an example
- [Cirrus Orchard](docs/orchard.md): using Shipyard without tartci

## What it does not do

- It does not replace GitHub's pull request or merge-queue authority.
- It does not replace your build system.
- It does not provide machines or VM images; tartci or your own hosts do.
- It does not edit code or guess when evidence is missing.

This project is independent of Shipyard CI and other products named Shipyard.

## Contributing

```bash
cargo build --release --locked
cargo test --locked
```

[AGENTS.md](AGENTS.md) and [CLAUDE.md](CLAUDE.md) hold the rules for changes to
this repository, which lands through our own fleet. Release setup is in
[RELEASING.md](RELEASING.md).

## License

See [LICENSE](LICENSE).
