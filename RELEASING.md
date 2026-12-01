# Releasing Shipyard

## Quick path: `shipyard release-bot setup`

The guided command is the primary way to wire up `RELEASE_BOT_TOKEN` — it detects current state, recommends the right PAT path (fresh per-project PAT vs reusing one you already have), opens the pre-filled creation URL, stores the secret via `gh secret set`, and then dispatches a real workflow run to prove `actions/checkout` accepts it. One command replaces the manual steps below.

```sh
shipyard release-bot status                # what's configured, is it rejected?
shipyard release-bot setup                 # guided wizard
shipyard release-bot setup --paste         # skip wizard; just (re-)paste a token
shipyard release-bot setup --reconfigure   # replace existing secret value
shipyard release-bot setup --shared-name shipyard-release-bot  # one PAT across repos
shipyard release-bot setup --siblings other/repo --siblings other/repo2  # hint existing peers
```

If the wizard can't run (headless, no `gh`, etc.), the manual steps below remain the fallback.

## Operational GitHub auth is separate

`[github.auth]` in Shipyard config controls Shipyard's own built-in
GitHub CLI calls: PR checks, wait/auto-merge probes, cloud dispatch,
governance, doctor rate-limit checks, and related operations. It can use
ambient `gh`, an env token, or a command helper, including a helper that
mints GitHub App installation tokens.

That auth is intentionally separate from `RELEASE_BOT_TOKEN`. Release-bot
setup/status remain operator actions and use ambient `gh` auth while they
create or inspect repository secrets. Changing `[github.auth]` does not
change the workflow secret or the auto-release contract.

Moving Shipyard to another Mac means moving non-secret config and
reprovisioning credentials externally. Do not place raw tokens, GitHub App
private keys, Keychain exports, or token caches in release artifacts or
Shipyard config. Use `shipyard auth export` / `shipyard auth import` only for
sanitized `[github.auth]` config movement.

## One-time setup: `RELEASE_BOT_TOKEN` secret

The auto-release workflow needs a fine-grained PAT to push tags so that downstream `release.yml` actually fires. **Without this secret, auto-release silently degrades**: tags are still created via `GITHUB_TOKEN`, but GitHub Actions deliberately does not chain workflows from `GITHUB_TOKEN`-pushed tags (anti-infinite-loop safety), so `release.yml` never runs and no binaries ship.

Run `shipyard doctor` to check whether the secret is configured. If it shows `RELEASE_BOT_TOKEN: missing`, set it up:

1. **Generate the token.** github.com → top-right avatar → Settings → Developer settings → Personal access tokens → **Fine-grained tokens** → Generate new token.
2. **Token name:** `shipyard-release-bot` (or any descriptive name).
3. **Expiration:** 1 year (mark your calendar to renew).
4. **Resource owner:** the org or user that owns this repo.
5. **Repository access:** *Only select repositories* → include the repo(s) where this PAT will be used as `RELEASE_BOT_TOKEN`. **Why this is strict:** fine-grained PATs are authorized per-repo; GitHub enforces that `actions/checkout@v5` can only use the PAT against repos explicitly listed here. If you add the PAT as a secret to a second repo that isn't listed, auto-release fails on that repo with `fatal: could not read Username`.

   **Which repos belong here?** Just the project(s) whose `auto-release.yml` will use this token — typically *your own project*, not the Shipyard repo itself. You're setting up release automation for the codebase *using* Shipyard, not for Shipyard's own releases (unless you maintain a Shipyard fork).

   **Multi-project tip:** if you run Shipyard on multiple projects and want one rotation point, list them all here and use `shipyard release-bot setup --shared-name shipyard-release-bot` on each. Easier to rotate once; wider blast radius if the token leaks. Default per-project PATs are least privilege.
6. **Permissions** (Repository permissions section): **Contents: Read and write** is required. **Metadata: Read-only** is auto-added (required baseline). On a repo that runs `version-at-land.yml` (Shipyard itself), also grant **Pull requests: Read and write** and **Commit statuses: Read and write**: the workflow opens the bump pull request and posts its steward-handoff status with this token, and without them it pushes the bump branch but never opens the pull request, so nothing releases. Optional: **Workflows: Read and write** only if you plan to commit changes to `.github/workflows/*` under this token — auto-release only pushes tags, so it's not required.
7. **Generate**, copy the token (starts with `github_pat_…`). The token is shown once and cannot be retrieved later.
8. **Add to repo secrets, on every consumer repo.** The PAT's "Selected repositories" list only authorizes the token to *operate against* those repos; you still have to store the token *value* as a secret named `RELEASE_BOT_TOKEN` on each repo separately. The fastest way is one `gh` command per repo:

   ```sh
   # Paste the token once, then Ctrl-D, for each repo:
   gh secret set RELEASE_BOT_TOKEN --repo <owner>/<repo-A>
   gh secret set RELEASE_BOT_TOKEN --repo <owner>/<repo-B>
   ```

   Or via the web UI: github.com/<owner>/<repo>/settings/secrets/actions → **New repository secret** → name `RELEASE_BOT_TOKEN`, paste value.

**If auto-release is failing with `fatal: could not read Username`,** there are two independent causes to check:

1. **PAT scope:** edit the existing token at https://github.com/settings/personal-access-tokens → add the failing repo to **Selected repositories** → **Update**. No secret re-set needed; the stored value stays valid.
2. **Secret value drift:** the `RELEASE_BOT_TOKEN` secret on this repo holds a *different* token than the one you expanded in step 1. This happens when the secret was seeded from an earlier PAT that was later revoked or replaced. Re-run `gh secret set RELEASE_BOT_TOKEN --repo <owner>/<repo>` with the current token value.

Both can be true at once. Verify by checking the timestamp of the secret (`gh secret list --repo <owner>/<repo>`) against the last token regeneration time on https://github.com/settings/personal-access-tokens.

That's it — no code change needed. The workflow already reads {% raw %}`${{ secrets.RELEASE_BOT_TOKEN || secrets.GITHUB_TOKEN }}`{% endraw %}. `shipyard doctor` will then report `RELEASE_BOT_TOKEN: configured`.

### What if you can't or don't want to set the secret?

The chain still works but requires one manual step per release:

```bash
gh workflow run release.yml --ref v<x.y.z>
```

Run that after the auto-tag appears. The release workflow will pick up the existing tag and publish the binaries. (Pulp's first auto-released tag, `v0.4.0`, used this fallback before its `RELEASE_BOT_TOKEN` was provisioned.)

## macOS release is a signed + stapled .dmg

**macOS binaries ship as stapled `.dmg` artifacts.** This supersedes the "bare Mach-O, notarized at release" path used through v0.43.0. With `CI_MACOS_SIGNING_ENABLED=true` (the setting today), `release.yml`'s `sign-and-upload-macos` job builds, signs, notarizes, staples, attests and publishes the DMG on the self-hosted `local-mac` runner on m5studio (see "CI macOS signing (enabled)" below); nobody runs anything by hand. `scripts/release-macos-local.sh`, described next, is what that job runs in `--ci-mode`, and the break-glass path on a maintainer Mac when the CI job cannot run.

**What we learned** (issue [#219](https://github.com/danielraffel/Shipyard/issues/219)):

1. **CI-signed bare Mach-O binaries (v0.42.0, v0.43.0):** passed every CI check — `codesign --verify`, `spctl --assess`, an on-runner launch gate running `--version` under the signed+notarized state — and still SIGKILL'd with "Taskgated Invalid Signature" on the maintainer's Mac. We originally blamed CI signing.
2. **Locally-signed bare Mach-O (v0.43.0 re-upload):** worked the first time, then SIGKILL'd a few hours later on the same Mac with the same bytes. The delta wasn't CI vs local — it was that **bare Mach-O binaries depend on an online notarization check at launch**, and that check is unreliable on some Macs (contention, Apple CDN state, macOS 26.3+ `com.apple.provenance` enforcement, or all three).
3. **Stapled `.dmg`:** the only durable fix. A `.dmg` wrapper carries the notarization ticket **inside** the artifact. When macOS mounts the dmg, Gatekeeper verifies the ticket **offline**. The binary extracted from the mount inherits "trusted origin" provenance. No online check, no per-Mac flakiness, no dice rolls. End-to-end verified working on the same Mac that rejected every earlier artifact.

### How to cut a macOS release

Tag pushes create a draft GitHub release with the Linux x64 and Linux ARM64
artifacts, plus Windows x64 when `CI_PLATFORM_FOCUS=all` (the default, `macos`,
omits Windows). The macOS job builds and launch-smokes the Rust binary, but
does not upload an unsigned artifact unless the optional CI signing
experiment is explicitly enabled. The maintainer-local path remains the
primary macOS release path because it proves the exact DMG on the Mac
that will use it.

```bash
# One-time setup — either .env file or shell rc.
export SHIPYARD_NOTARIZE_APPLE_ID=<apple-id-email>
export SHIPYARD_NOTARIZE_TEAM_ID=<team-id>              # 10-char from developer.apple.com/account
export SHIPYARD_NOTARIZE_APP_PASSWORD=<app-specific>    # appleid.apple.com → Sign-In and Security
export SHIPYARD_SIGNING_IDENTITY=<SHA1-or-CN>           # `security find-identity -v -p codesigning`

# After release.yml creates the draft release:
./scripts/release-macos-local.sh --tag vX.Y.Z --upload --rollback-tag vPREVIOUS
```

M5 uses the existing file-backed App Store Connect API key and dedicated
signing keychain. Both dotenv files must be mode `0600`; the script maps the
existing `PULP_SIGN_*` and `PULP_NOTARY_*` names without copying secrets:

```bash
./scripts/release-macos-local.sh \
  --env-file ~/.config/pulp/secrets/keychain.env \
  --env-file ~/.config/pulp/secrets/notary.env \
  --check-auth

./scripts/release-macos-local.sh \
  --env-file ~/.config/pulp/secrets/keychain.env \
  --env-file ~/.config/pulp/secrets/notary.env \
  --tag vX.Y.Z --upload --rollback-tag vPREVIOUS
```

When both standard M5 files exist, the local release script discovers them
automatically; the explicit flags above document the portable contract and
remain useful for a nonstandard checkout. An explicit signing keychain without
the local `.p12` and its file-backed password fails before `codesign` rather
than risking a Keychain UI prompt.

`--check-auth` runs a timestamped hardened-runtime signature against a
disposable Mach-O. When a signing keychain is configured, the release path
snapshots the user keychain search list, places that keychain first, pins
`codesign` to it, and restores the original list on every exit. API-key
notarization invokes `notarytool` directly with the local key file; Apple-ID
and app-password authentication remains supported for other environments. The
full local release command runs this same check automatically before building;
failed import, partition setup, search-list preparation, or probe is terminal
and cannot fall through to artifact signing.

The script runs the full pipeline on the local Mac:

1. Fails fast if any env var is missing (before the Rust release build).
2. Builds `target/release/shipyard` and `target/release/shipyard-workstream-provider` unless both are supplied with `--skip-build --binary <path> --companion-binary <path>`.
3. Signs both Mach-O binaries with `--options runtime --timestamp` (notarytool prerequisites).
4. Packages both signed binaries into one `.dmg`, signs the DMG, uploads it with `xcrun notarytool submit` (no `--wait`), polls `xcrun notarytool info <id>` for the verdict, and staples the accepted ticket. Every `notarytool` process has a wall-clock cap with stdin closed: 10 minutes per upload, 2 minutes per status read. A stalled or failed upload is retried at most twice, after 60 s and 180 s, so an upload that never gets an id (v0.480.0) fails in about 34 minutes instead of 80. Once Apple holds the whole upload the id is never uploaded again: it is polled every 30 s until a verdict or 35 minutes after the upload. The id is printed (and written to the step summary in CI) as soon as it arrives, so `xcrun notarytool info <id>` and `xcrun notarytool log <id>` can diagnose a run later. With `SHIPYARD_NOTARY_SUBMISSION_FILE` set (CI sets it and uploads the file as the `notary-submission-<run>-<attempt>` artifact, even when the step fails), the uploaded id is also recorded there with the DMG's SHA-256, and a later call for the same bytes polls that submission instead of uploading; a record for other bytes is ignored. In CI the record is per run and per attempt and no step downloads it, so it never resumes anything across a heal or manual re-run (which rebuilds and re-signs the DMG anyway): it is a manual-recovery aid, the id to give `xcrun notarytool info|log` when a job was killed. Its upload step has `continue-on-error: true` and a 5-minute limit, so it can neither fail nor hold the release. An `Invalid` or `Rejected` verdict fails at once and prints `notarytool log`. In CI the signing step has `timeout-minutes: 105` and the job `timeout-minutes: 260`, so a hang can no longer hold a release draft for the 6-hour default. The CI crate download and build run before it in their own steps (see "Bounded release build").
5. **Runs both binaries' `--version` from the mounted DMG locally.** If either fails, the script exits and does NOT upload. This is the whole point — the Mac running the script is the same Mac that will need to launch the binaries tomorrow. Each binary must also report exactly the tag's version (`shipyard 0.438.0` for `v0.438.0`), checked here (exit 3), by the `install.sh` E2E for every installed tag (exit 4, release back to draft), and by the Linux release build on every `v*` tag before upload.
6. On launch success: uploads via `gh release upload --clobber`, updates `checksums.sha256`, verifies public asset visibility, and runs the `install.sh` E2E. In CI the release workflow splits this: the upload step runs with `--defer-publish` (the release stays a draft), the DMG is attested, and only then does a `--publish-only` step publish it and run the install E2E. A host never sees a published release without an attestation, because `fleet-update` refuses one. Every `actions/attest` step (DMG and non-macOS assets) gets three attempts with 30 s and 90 s backoff, since Sigstore has transient TLS and 5xx failures; the action cannot report why it failed, so a deterministic failure also uses all three attempts before it fails the job.
7. With `--rollback-tag`, verifies baseline install, pair upgrade, and rollback in an isolated temp install directory; rollback before v0.127.0 must remove the provider companion.
8. **Rolls the published tag out to the fleet and verifies every host.** It runs the controller's `shipyard --json runner fleet-update --to vX.Y.Z --all-hosts --apply --lagging-only`, so hosts already on the tag are skipped rather than reinstalled. That governed rollout updates each configured host class one at a time, with the controller's own host last. It then re-reads each host in a fresh process:
   - the installed `shipyard --version` must equal the tag;
   - the daemon must answer `daemon status` as that version from the refreshed pid;
   - when the release ships `shipyard guards`, its ghapp guards are installed (the install's own result is authoritative, and any replaced copy is named) and must be current.

   A host whose update may have committed but did not verify (failed verification, rejected evidence, pair-hash drift, or a timeout) is rolled back automatically to the version it ran before, through the same governed path, and re-verified. If that rollback fails, the host is quarantined, an alert issue is opened, and the stage prints "FLEET ROLLBACK FAILED … needs an operator now". No rollout touches a quarantined host until `shipyard runner fleet-update --clear-host <class>`. If another rollout holds the controller lock (exit 75), the stage warns and hands over instead of failing. The run stops at that host and ends with a `fleet_summary` naming verified, failed and not-attempted hosts. A failure exits `6` and names every lagging host. **The release is not reverted**: it is already public and install-verified. Fix the host, then rerun `shipyard runner fleet-update --to vX.Y.Z --host-class <class> --apply`. TartCI self-update also rolls a lagging host forward after its soak.

   `--no-fleet-rollout` skips the stage with a warning. It is also skipped with a warning when `--ci-mode` is set (CI has no fleet), when the controller binary predates verified fleet rollouts (its `runner fleet-update` has no `--lagging-only`), or when the Mac declares no `[host_class.*]`. In all of those cases TartCI self-update picks the release up (see below).

Running without `--upload` is the diagnostic mode (used to confirm the local signing path actually works on a given Mac). Script-helper tests under `scripts/test_*.py` ensure missing creds / bad flags / bash syntax errors all surface before the expensive build step.

### CI macOS signing (enabled)

CI signing runs when the repository variable `CI_MACOS_SIGNING_ENABLED=true`
is set, as it is today; without it, publishing falls back to the local script
above. When enabled, the macOS release
job imports a Developer ID identity into an ephemeral keychain, resolves
the identity by Team ID, and runs `scripts/release-macos-local.sh
--ci-mode --upload`.

`--ci-mode` does not weaken publication closure: an upload still requires the
DMG to mount and launch both binaries, the full asset set for the platform focus (Linux x64, Linux
ARM64, macOS, and Windows under `all`) and checksum entries to be visible, and the public installer E2E to pass. Any
failure re-drafts the release, including one that was already public.

CI publication uses only the job-scoped `GITHUB_TOKEN` and native `gh` from a
system installation path. It requires `GITHUB_ACTIONS=true`, pins the CLI path
for the invocation, and overrides ambient `GH_TOKEN`. Do not install persistent
release App credentials in the shared `ci` account: it also runs PR jobs.
Local releases continue to require the managed `ghapp` wrapper; CI authentication
is not a fallback for local-agent publication.

Required CI secret names. They are repository secrets for now; moving them into
the `release` environment is a later owner step. The signing job names that
environment, whose deployment policy admits tags `v*` only, so it runs only for
`v*` tags (an environment job still receives repository secrets). A tag push runs the
tagged commit's own workflow file, so what keeps an unmerged commit away from
the environment is the `v*` tag rulesets (creation limited to the tagging App, no
moving or deleting); the policy may admit `v*` only after they exist.
`scripts/test_workflow_secret_environments.py` pins which environment each
workflow credential is read from.

| Secret | What |
|---|---|
| `MACOS_NOTARIZE_APPLE_ID` | Apple ID email used for notarization |
| `MACOS_NOTARIZE_TEAM_ID` | 10-char Team ID from developer.apple.com/account |
| `MACOS_NOTARIZE_APP_PASSWORD` | App-specific Apple ID password |
| `MACOS_SIGN_P12_BASE64` | Base64-encoded Developer ID Application cert + private key |
| `MACOS_SIGN_P12_PASSWORD` | Export password for the `.p12` |

If the variable is unset, the macOS CI job is build-health-only. Forks
and pull requests from external contributors are not blocked by signing
credentials.

### Lesson codified

We shipped v0.42.0 and v0.43.0 with the same class of breakage because
we declared "works" based on partial verification. The release script
now enforces the actual success criterion: `install.sh` downloads the
DMG, mounts it, extracts both binaries, and both `--version` probes launch.
If any step in that chain fails, the release fails regardless of what
`codesign --verify` or `spctl --assess` said earlier.

The same lesson applies one step further out. On 2026-09-23 every fleet host
was still on v0.205.0 while v0.208.0 was published, because nothing ran the
governed rollout after a release. **A release is done when the fleet
verifies it, not when the DMG is public.** The local release script therefore
ends with the verified fleet rollout above. For a release that reached GitHub
any other way (CI signing, a manual upload, an opted-out run), TartCI
self-update rolls it out: each Shipyard release goes to the canary host (m5)
first, then to the other hosts after a 2-hour healthy soak; they also wait for the steward host to verify the release (see tartci `fleet/tool-rollout.json`). `tartci fleet-macos
tool-freshness` reports each host's installed version, and fleet-liveness
alerts when self-update is halted, starved or failed. To roll a host by hand,
use `shipyard runner fleet-update`.

**Adding a machine** to the fleet means adding its `[host_class.<name>]` (and
its tartci profile) to the controller's machine-global config. Exactly one Mac
is the controller; `shipyard doctor --fleet` flags a remote host that also
declares host classes. No host is
named in code; the next release or self-update rolls and verifies it like
every other host.
`shipyard doctor` reports each host's version against the latest release.

## ShipyardLauncher.app is signed separately and rarely

`tools/shipyard-launcher/build_launcher.py --sign --notarize` builds, signs,
notarizes and staples the launcher bundle on the maintainer's Mac, with the
same signing environment as the release DMG. It is not part of a CLI release:
the bundle changes rarely, and each host's Full Disk Access grant survives a
rebuild as long as the bundle identifier and team stay the same. See
`tools/shipyard-launcher/README.md` for staging, the owner's one-time grant and
activation.

## Preferred runner provider

Shipyard's own CI defaults to GitHub-hosted runners. Namespace remains an
explicit opt-in for accounts that have access, but it is not the safe default.
If a repo variable was previously set to Namespace, flip it back:

```sh
gh variable set DEFAULT_RUNNER_PROVIDER --repo danielraffel/Shipyard --body github-hosted
```

Every subsequent PR push, tag push, and scheduled release picks that up without
workflow edits. Per-run overrides still work via
`gh workflow run ci.yml --ref <branch> -f runner_provider=namespace` when
Namespace access is available.

**Current default:** GitHub-hosted runners, limited by `CI_PLATFORM_FOCUS` (default `macos`: macOS ARM64 for CI; macOS, Linux x64 and Linux ARM64 for releases; `all` adds Windows and the Linux CI lane). This is slower
than a warm paid pool, but it avoids paid Namespace capacity and keeps public
repo CI available while local/self-hosted runners are being set up.

**When to opt into Namespace:**
- Only when the account has active Namespace access.
- Only for trusted branches/repos; paid or self-hosted capacity should not run
  untrusted fork code by default.

The resolution order per target in `ci.yml` / `release.yml` is:
1. `workflow_dispatch` input (per-run override — all targets).
2. `vars.DEFAULT_RUNNER_PROVIDER` (repo-wide default).
3. Hardcoded fallback `github-hosted`.

The workflow also supports explicit `*_runner_selector_json` inputs for trusted
manual runs. There is intentionally no hidden repo-variable fallback to a local
macOS runner; if you want a self-hosted runner for one run, pass the selector
explicitly via `workflow_dispatch`.

## Default path: automatic on merge

Normal releases are automatic through draft creation. The macOS DMG
publish step still follows the signed release runbook above unless CI
macOS signing is explicitly enabled.

1. Open a PR via `shipyard pr` (or `shipyard ship`).
2. CI runs `.github/workflows/version-skill-check.yml`, which confirms the right bump(s) are present via `scripts/version_bump_check.py` + `scripts/skill_sync_check.py`. The steward merges the exact approved head once the required checks are green; see [Draining pull requests automatically](docs/automated-draining.md).
3. On push to `main`, `.github/workflows/auto-release.yml` diffs `Cargo.toml`'s package version against the previous push. If it moved, the workflow creates a `v<x.y.z>` tag.
4. The existing tag-triggered `release.yml` builds Linux x64, Linux ARM64, and
   macOS ARM64 release candidates (plus Windows x64 under
   `CI_PLATFORM_FOCUS=all`), creates a draft GitHub Release, and
   leaves macOS signing/upload to the runbook unless CI macOS signing is
   explicitly enabled.

Plugin-version bumps (`.claude-plugin/plugin.json`) are intentionally **not** tagged — plugin files are delivered from git, not from the binary. Bumping the plugin version still requires a PR and goes through the same gate, but it doesn't cut a binary release.

## Version-at-land assignment

The post-merge `version-at-land.yml` workflow assigns CLI and plugin versions
from the merged change range. Pull requests do not change versions, so
patch-only changes are assigned and released without a per-PR counter race.
The PR gate (`scripts/version_bump_check.py`) refuses any edit to a version
file, except in `Cargo.toml` and `Cargo.lock`. There, dependency, feature,
profile and lint edits pass, while the `[package]` table, the build-target and
workspace tables (`[lib]`, `[[bin]]`, `[[example]]`, `[[test]]`, `[[bench]]`,
`[workspace]`, top-level `auto*` keys) and the crate's own `Cargo.lock` version
must not change. A version file that is added, deleted, changes mode, is not a
regular file, or cannot be parsed is refused too. Only
`Release: allow-version-files reason="..."` admits these edits.
The writer updates Cargo.lock with Cargo.toml and records a marker for replay
safety.

Main's ruleset requires the `Test macOS ARM64` and `review-verdict` checks, so the
writer never pushes to `main`: it rebuilds the bot-owned `release/version-at-land`
branch from the main tip with one cumulative bump commit and opens, or updates, the
single pull request for it. The workflow labels that pull request `shipyard:managed`
and posts the `shipyard/steward-handoff` status on its exact head, so the merge
steward lands it once its required checks are green and a reviewer approves that
head; `auto-release.yml` tags the merge.
Every landing re-plans from the last bump that reached `main`, so the pull
request never stacks bumps, and the run on its own merge is a no-op. A landing
that needs no version leaves the branch head, and any approval of it, alone.

## When to go manual

Only when the automatic flow is genuinely unavailable:

- The auto-release workflow is disabled or broken.
- An emergency hotfix needs direct tag control (rare — prefer a PR even for hotfixes).

### Manual fallback

```bash
./scripts/release.sh patch    # 0.1.0 → 0.1.1 (bug fixes)
./scripts/release.sh minor    # 0.1.0 → 0.2.0 (new features)
./scripts/release.sh major    # 0.1.0 → 1.0.0 (breaking changes)
./scripts/release.sh 0.3.0    # explicit version
```

The script:

0. Runs `scripts/version_bump_check.py --mode=report` and refuses to tag if the required bumps aren't present. `RELEASE_SKIP_VERSION_CHECK=1` bypasses this for emergencies; log a reason in the commit trailer.
1. Bumps the version in `Cargo.toml` and plugin manifests
2. Commits the version bump
3. Tags the commit (`v0.1.1`)
4. Pushes the tag
5. The tag push triggers `.github/workflows/release.yml` which:
   - Builds Linux x64, Linux ARM64, and macOS ARM64 release candidates, plus Windows x64 when `CI_PLATFORM_FOCUS=all`
   - Uploads non-macOS binaries plus SHA256 checksums to a draft GitHub Release
   - Leaves macOS signing/upload to `scripts/release-macos-local.sh` unless CI macOS signing is explicitly enabled
   - Uses the configured runner provider, with GitHub-hosted as the safe default

## Bounded release build

`scripts/package_release.py` runs the release `cargo build` through
`scripts/release_build_guard.py`, locally and in CI. The build:

- stops after `SHIPYARD_RELEASE_BUILD_TIMEOUT_MINUTES` (default 20);
- gets `CARGO_NET_RETRY=10`, `CARGO_HTTP_TIMEOUT=60` and
  `CARGO_HTTP_LOW_SPEED_LIMIT=10` unless already set, so one slow crates.io
  transfer is retried (v0.461.0 failed on "transfer too slow");
- runs with stdin from /dev/null, `GIT_TERMINAL_PROMPT=0`, `cargo -v`, no
  progress bar and a timestamp on every line;
- uses crates.io's sparse index (`CARGO_REGISTRIES_CRATES_IO_PROTOCOL=sparse`).

In CI the crates are downloaded first, in their own step "Fetch locked crate
sources with retries" (`python3 scripts/release_build_guard.py fetch`):
`cargo fetch --locked`, which checks every crate against `Cargo.lock`, capped
at 5 minutes per attempt, 4 attempts with 30, 90 and 180 s backoff
(`timeout-minutes: 27`). The build step then runs with `CARGO_NET_OFFLINE=true`,
so a missing crate fails at once and the build limit measures compilation
only. v0.461.0 and v0.467.0 failed on one crates.io "transfer too slow" on
Shipyard-m1-01.

At the limit it writes, before killing the build, the build's own process tree
(`ps` filtered to its descendants and process group, never the whole host),
`lsof` for those processes, a 3-second `sample` of up to 4 of them (leaves
first; `spindump` needs sudo and is not used), the last 200 output lines and
`security show-keychain-info` for the default keychain. All of it is redacted,
echoed to the log and saved in `SHIPYARD_RELEASE_BUILD_DIAGNOSTICS_DIR`
(default `dist/build-diagnostics`). In CI the build is its own step, "Build
release binaries under a hard time limit" (`timeout-minutes: 27`: the 20-minute
limit, the diagnostics budget and 2 minutes of slack), before the signing
identity is imported. Each report section is saved as soon as it is collected,
and a failed or cancelled job uploads the directory as the
`release-build-diagnostics-<run>-<attempt>` artifact. The build step records
the SHA-256 of both binaries in `SHIPYARD_RELEASE_BUILD_MANIFEST`; the signing
step packages them with `--skip-build` and refuses to sign unless both hashes
match. At the limit the build's process group gets SIGTERM, then SIGKILL after
5 seconds whether or not the leader exited. v0.464.0's build sat at 0% CPU
with no sockets for over an hour inside the signing step, whose only bound was
115 minutes.

## Stuck drafts heal automatically

A release stays a draft until the last `release.yml` job attests and publishes
the DMG. If that run fails (for example the self-hosted macOS runner cannot
download the Rust toolchain), the `release-heal.yml` workflow runs on every
push to `main`, every 10 minutes (GitHub delivers the schedule about every
30 minutes in practice), and at once when a tag-push Release run of this
repository fails (`workflow_run`; a hand-dispatched or foreign run does not
start that pass). With no grace, all three attempts can be spent inside one
outage; the scheduled spacing used to spread them over 30 to 50 minutes.
For the current `Cargo.toml` version it re-runs the failed jobs of the release
run (never a cancelled one) once the run has been finished for 20 minutes, or
at once in the pass a failed run triggered, at most 3 attempts in total. When attempts are exhausted, or a
successful run still left a draft, the job fails and prints the failing steps.
A run still in progress is cancelled and re-run, inside the same 3 attempts,
when the step it is on has run longer than the largest of 20 minutes, 3x that
step's median over the last 10 green release runs, and the step's own
`timeout-minutes` plus 5. The last term means heal never cuts short a step
that bounds itself (the notarization step may run over an hour); it backs up a
runner that failed to enforce a limit and steps that have none. The current
step's `started_at` is the progress signal, so a run moving through its steps
is never cancelled, and a job with no step reported in progress is left alone.
Step limits come from `release.yml` at the run's own commit, not main's; a
step with neither a known `timeout-minutes` nor any green history is never
cancelled (the job timeout still bounds it). Heal uses a normal cancel
(force-cancel would skip the keychain restore), waits up to 8 minutes for the
run to stop, re-runs it, confirms from the API that `run_attempt` increased,
and comments on an open `release-blocked` issue. Heal records each cancel in two commit comments on the run's head
commit, posted by `github-actions[bot]`: an intent marker before `POST /cancel`
(if it cannot be written, heal does not cancel), and an accepted marker with
the same nonce once GitHub accepts the cancel. A refused cancel, including a
409 for a run already stopping, writes no accepted marker and re-runs nothing.
If a pass dies or gives up after an accepted cancel, the next pass re-runs the
run only when both markers name the exact run id, attempt and nonce and a
cancelled step had run past its threshold. An intent marker alone, a run a
maintainer or the concurrency group cancelled, and a run whose markers cannot
be read are all left for a human. Every mutating call heal makes (cancel, re-run failed jobs,
re-run one job) is classed as accepted, definitively refused (403, 404, 409 or
422 with a GitHub error body) or unknown (a transport error, timeout, 5xx,
other status or unparseable body). Only a definitive refusal may lead to
another mutating call; an unknown outcome, or a deciding read that fails,
stops the pass with a non-zero exit. At attempt 3 it neither cancels nor re-runs; it
fails with the reason. To keep a stalled run dead, unset the variable or
delete the draft. If `release.yml` at the run's commit cannot be read, that
pass judges no stall and cancels or resumes nothing.

Cancelling is off until the repository variable `RELEASE_HEAL_CANCEL_STALLED`
is `true`; until then a stall fails the heal run with the same reason and
nothing is cancelled. Leave the variable unset until the resume, attempt and
tag-timeout handling above is on main and one cancel has been exercised
against the real repository with `--dry-run` and then once for real, as
`docs/autonomy-contract.md` requires before a default-off recovery is enabled.
It only acts when `CI_MACOS_SIGNING_ENABLED=true` and never publishes or edits
a release itself. Run `python3 scripts/release_draft_heal.py --dry-run` locally
(with `GH_TOKEN`) to see the decision. An exhausted draft keeps Release Heal
red on every push and schedule pass until a newer release run exists.

## Release concurrency

`release.yml` uses one concurrency group, `release`, for every tag. A running
release always finishes (it may be mid-signing on the local Mac), and a newer
tag replaces any older release still waiting. A burst of merges therefore
publishes the newest version instead of queueing one signing run per merge.

## Monitoring a release

```bash
# Watch the build
gh run list --repo danielraffel/Shipyard --limit 3

# Check the release page
gh release view v0.1.1 --repo danielraffel/Shipyard
```

## Using Namespace runners for a release build

```bash
gh workflow run release.yml --repo danielraffel/Shipyard -f runner_provider=namespace
```

Only use this when the Namespace account is active.

## Version locations

The binary and plugin versions live in 3 places (all updated by `release.sh`):

| File | Field |
|------|-------|
| `Cargo.toml` | `[package] version = "X.Y.Z"` |
| `.claude-plugin/plugin.json` | `"version": "X.Y.Z"` |
| `.claude-plugin/marketplace.json` | `"version": "X.Y.Z"` |

## Versioning convention

- **Patch** (0.1.x): bug fixes, small improvements
- **Minor** (0.x.0): new features, new commands, new ecosystem detectors
- **Major** (x.0.0): breaking changes to config format, CLI output schema, or behavior

The `--json` output schema has its own version (`schema_version` field) that
increments independently when the output format changes.

## Version-at-land release flow

Pull requests do not edit `Cargo.toml`, `Cargo.lock`, or the plugin manifest
versions. The `version-at-land.yml` workflow is the single writer after a
merge: it computes the next version, commits the files with a
`Version-Bump-Applied:` marker on the `release/version-at-land` branch, and
keeps one bump pull request open for it (see "Version-at-land assignment").
`auto-release.yml` tags the merge of that pull request. The
tagged `release.yml` workflow and `shipyard update` path remain unchanged.

Inspect the break-glass release path without changing files or creating a tag:

```bash
./scripts/release.sh --dry-run patch
```
