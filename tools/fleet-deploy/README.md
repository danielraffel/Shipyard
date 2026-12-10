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
| `pass-runner` | fleet-handbook `scripts/pass-runner` | `~/.local/share/shipyard-steward/pass-runner` | fleet-handbook's `install-pass-runner.sh` tests the staged source and assembled changes. Deploy runs the runner self-test in the installed layout |
| `fleet-loop` | fleet-handbook `scripts/fleet-loop` and `scripts/pass-runner/pr_trust.py` | the live fleet-loop directory | fleet-handbook's `install-fleet-loop.sh` (self-tests first). Runs only on a host that already has `~/.config/fleet-loop/config.json`; the installer keeps that file, and the mode (`--backup-for <primary_host>` for a backup host) and `--webhook` (when the webhook agent is installed) are read back from the host. Runs last, bounded by `FLEET_DEPLOY_FLEET_LOOP_TIMEOUT_S`; it changes only when the source tree hashes change |
| `launcher` | a signed bundle staged at `~/.local/share/shipyard/launcher/staged/ShipyardLauncher.app` (macOS only) | `~/.local/libexec/ShipyardLauncher.app` | `tools/shipyard-launcher/shipyard-launcher-check --verify-bundle` on the staged bundle and again on the copy: Developer ID by the pinned team, the launcher's bundle identifier, notarized, and a CFBundleVersion at or above the highest installed; then `--activate` once the owner's grant is in place |

Tick and deploy replace files by atomic rename, saving up to five
`<dest>.bak-<stamp>` backups each. A source that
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

Deploy records SHA-256 hashes in `.fleet-deploy.json` in the live directory.
During migration it uses the last recorded handbook revision as the baseline.
Without a recorded revision, it records the live hashes and reports differences
from upstream as incidents. A later run keeps those files until upstream matches
or an operator names them with `--force-overwrite`. If the manifest disappears
after migration, deploy refuses until an operator restores a verified manifest.

A live file that differs from both its installed hash and upstream is a hot
patch. Deploy preserves it, reports an `INCIDENT` with both hashes, and exits 1.
An unmanaged symlink also raises an incident. Force overwrite replaces the link
without writing to its target.
When upstream matches the live file, deploy updates the hash and clears the
incident. If upstream removes the file, the incident persists. After saving a
copy of the patch and removing the live file, use `--retire-hot-patch FILE`.
That command requires the file to be absent from both the upstream install
list and the live path.

Deploy stages the installed files and preserved hot patches together. If this
tree differs from upstream, the installer runs its self-tests against the
assembled files in a private checkout. Deploy also runs the runner self-test
with only the candidate files in scope. A failed test leaves the current
generation active. Live script paths point through `.fleet-deploy-active`,
which changes by atomic rename. Runner state stays in the live directory.
Deploy keeps up to five previous generations and saves a per-file backup
before replacing a live file.

Hold the deploy lock for the full duration of a manual edit, replacement, or
removal. Use the same `FLEET_DEPLOY_ROOT` as the scheduled deploy. For example:

```bash
(
  root="${FLEET_DEPLOY_ROOT:-$HOME/.local/share/shipyard-steward/deploy}"
  mkdir "$root/lock" || exit 1
  trap 'rmdir "$root/lock"' EXIT
  live="${FLEET_PASS_LIVE:-$HOME/.local/share/shipyard-steward/pass-runner}"
  "${EDITOR:-vi}" "$live/review-workspace.py"
)
```

After releasing the lock, use the following command to replace one hot patch
with upstream. It skips the interval check, takes the deploy lock, backs up the
file, and logs `reason=--force-overwrite` with both hashes.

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
