# fleet-deploy

Installs merged fleet scripts on a host so that a fix on `main` reaches the
machine that runs it, and a host that falls behind says so.

The steward tick starts `~/.local/libexec/shipyard-fleet-deploy.sh` at its start, detached in its own session so the tick never waits for it.
At most every 10 minutes it fetches `main` of Shipyard and fleet-handbook into
private clones under `~/.local/share/shipyard-steward/deploy/` and installs:

| Unit | Source | Installed to | Validation |
| --- | --- | --- | --- |
| `tick` | `tools/steward-tick/shipyard-steward-tick.sh` | `~/.local/libexec/shipyard-steward-tick.sh` | `bash -n` |
| `deploy` | `tools/fleet-deploy/fleet-deploy.sh` | `~/.local/libexec/shipyard-fleet-deploy.sh` | `bash -n` |
| `pass-runner` | fleet-handbook `scripts/pass-runner` | `~/.local/share/shipyard-steward/pass-runner` | fleet-handbook's `install-pass-runner.sh` self-tests and stages the source before deployment |
| `fleet-loop` | fleet-handbook `scripts/fleet-loop` and `scripts/pass-runner/pr_trust.py` | the live fleet-loop directory | fleet-handbook's `install-fleet-loop.sh` (self-tests first). Runs only on a host that already has `~/.config/fleet-loop/config.json`; the installer keeps that file, and the mode (`--backup-for <primary_host>` for a backup host) and `--webhook` (when the webhook agent is installed) are read back from the host. Runs last, bounded by `FLEET_DEPLOY_FLEET_LOOP_TIMEOUT_S`; it changes only when the source tree hashes change |
| `launcher` | a signed bundle staged at `~/.local/share/shipyard/launcher/staged/ShipyardLauncher.app` (macOS only) | `~/.local/libexec/ShipyardLauncher.app` | `tools/shipyard-launcher/shipyard-launcher-check --verify-bundle` on the staged bundle and again on the copy: Developer ID by the pinned team, the launcher's bundle identifier, notarized, and a CFBundleVersion at or above the highest installed; then `--activate` once the owner's grant is in place |

Deploy replaces files by atomic rename and keeps the previous file as
`<dest>.bak-<stamp>`. Tick and deploy keep five backups each. A source that
fails validation is logged as `refused` and retried on the next run.

The `launcher` unit never builds or signs anything and never activates the
launcher; see `tools/shipyard-launcher/README.md`. Its standing states
(`absent`, `current`, `refused`) are logged once when they change.

Every action is one line in the steward tick's `summary.log`:

```text
<stamp> fleet-deploy unit=pass-runner installed rev=<sha> from=<sha>
<stamp> fleet-deploy unit=tick refused rev=<sha> reason=syntax
```

## Pass-runner hot patches

Deploy records each installed pass-runner file's SHA-256 in
`.fleet-deploy.json` in the live directory. On upgrade, it can recover the
baseline from the last deploy's recorded handbook revision. A fresh install
with no recorded revision installs the staged source and records its hashes.

When a live file differs from both its recorded SHA-256 and the new source,
deploy keeps the live file and installs the other files. It records a hot-patch
note in the manifest, writes `hot-patch preserved <file> live=<sha> source=<sha>`
and an `INCIDENT` to the summary log, and exits 1. When upstream matches the
live file, deploy records the matching SHA-256 and clears the note. The
detached deploy leaves the steward tick running in either case.

To replace one hot patch with the current source, run the following command
on the deploy host. It skips the interval check, honors the deploy lock, backs
up the file, and logs `reason=--force-overwrite` with the two hashes.

```bash
~/.local/libexec/shipyard-fleet-deploy.sh --force-overwrite review-workspace.py
```

## Settings

| Variable | Default |
| --- | --- |
| `SHIPYARD_FLEET_DEPLOY` | `on`; `off` disables it |
| `FLEET_DEPLOY_INTERVAL_S` | `600` |
| `FLEET_DEPLOY_ROOT` | `~/.local/share/shipyard-steward/deploy` |
| `FLEET_DEPLOY_KEEP_BACKUPS` | `5` |
| `FLEET_PASS_LIVE` | `~/.local/share/shipyard-steward/pass-runner` |
| `FLEET_DEPLOY_FLEET_LOOP` | `on`; `off` disables the fleet-loop unit |
| `FLEET_DEPLOY_FLEET_LOOP_TIMEOUT_S` | `2400` (bound on the installer, which waits up to 30 min for a pre-queue worker) |
| `FLEET_DEPLOY_LAUNCHER_STAGED` | `~/.local/share/shipyard/launcher/staged/ShipyardLauncher.app` |
| `FLEET_DEPLOY_LAUNCHER_DEST` | `~/.local/libexec/ShipyardLauncher.app` |
| `FLEET_DEPLOY_LAUNCHER_TIMEOUT_S` | `45` (bound on each launcher call) |
| `SHIPYARD_LAUNCHER_AUTO_ACTIVATE` | `on`; `off` leaves activation to `shipyard-launcher-check --activate` |

## First install on a host

Once per host, copy the two scripts into place; after that the tick keeps them
current:

```bash
install -m 0755 tools/fleet-deploy/fleet-deploy.sh ~/.local/libexec/shipyard-fleet-deploy.sh
install -m 0755 tools/steward-tick/shipyard-steward-tick.sh ~/.local/libexec/shipyard-steward-tick.sh
```

## Tests

```bash
python3 -m unittest tools/fleet-deploy/test_fleet_deploy.py
```
