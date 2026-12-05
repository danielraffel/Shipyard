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
| `pass-runner` | fleet-handbook `scripts/pass-runner` | the live pass-runner directory | fleet-handbook's `install-pass-runner.sh`, which self-tests the source first and backs up what it replaces |
| `fleet-loop` | fleet-handbook `scripts/fleet-loop` and `scripts/pass-runner/pr_trust.py` | the live fleet-loop directory | fleet-handbook's `install-fleet-loop.sh` (self-tests first). Runs only on a host that already has `~/.config/fleet-loop/config.json`; the installer keeps that file, and the mode (`--backup-for <primary_host>` for a backup host) and `--webhook` (when the webhook agent is installed) are read back from the host. Runs last, bounded by `FLEET_DEPLOY_FLEET_LOOP_TIMEOUT_S`; it changes only when the source tree hashes change |
| `launcher` | a signed bundle staged at `~/.local/share/shipyard/launcher/staged/ShipyardLauncher.app` (macOS only) | `~/.local/libexec/ShipyardLauncher.app` | `tools/shipyard-launcher/shipyard-launcher-check --verify-bundle` on the staged bundle and again on the copy: Developer ID by the pinned team, the launcher's bundle identifier, notarized, and a CFBundleVersion at or above the highest installed; then `--activate` once the owner's grant is in place |

A unit is installed only when its source changed. Files are replaced through a
temporary file and `mv`, so a running script keeps reading the old file, and
the previous file is kept as `<dest>.bak-<stamp>` (five per file). A unit
that fails validation or install is left as it was and logged as `refused` on
every run until `main` is fixed.

Before installing `pass-runner`, fleet-deploy checks the installer's `--print-lists`
manifest against `FLEET_PASS_LIVE` (default `~/.local/share/shipyard-steward/pass-runner`).
A live file must match a historical blob for the same path on fleet-handbook's
`origin/main`; missing files are allowed. Unknown content refuses the whole unit,
leaves live files and the revision record unchanged, writes full `<name> <blob>`
lines to `$FLEET_DEPLOY_ROOT/pass-runner.drift`, and logs `reason=live-drift` once
per state change. To intentionally overwrite it, an operator writes those exact
lines to `pass-runner.drift-ack` in the same directory; acknowledgements and the
drift marker are removed only after a successful install. There is no environment
bypass.

The `launcher` unit never builds or signs anything and never activates the
launcher; see `tools/shipyard-launcher/README.md`. Its standing states
(`absent`, `current`, `refused`) are logged once when they change.

Every action is one line in the steward tick's `summary.log`:

```text
<stamp> fleet-deploy unit=pass-runner installed rev=<sha> from=<sha>
<stamp> fleet-deploy unit=tick refused rev=<sha> reason=syntax
```

The script exits 0 in every case.

## Settings

| Variable | Default |
| --- | --- |
| `SHIPYARD_FLEET_DEPLOY` | `on`; `off` disables it |
| `FLEET_DEPLOY_INTERVAL_S` | `600` |
| `FLEET_DEPLOY_ROOT` | `~/.local/share/shipyard-steward/deploy` |
| `FLEET_DEPLOY_KEEP_BACKUPS` | `5` |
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
