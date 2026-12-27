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
| `pass-runner` | fleet-handbook `scripts/pass-runner` | `~/.local/share/shipyard-steward/pass-runner` | fleet-handbook's `install-pass-runner.sh` tests the source and the staged installation |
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

Deploy records SHA-256 hashes of files it installs in `.fleet-deploy.json` in
the live directory. A revision receipt identifies the previous deployment. A
manifest identifies which files it owns. If the manifest disappears after
migration, deploy refuses until an operator restores a verified manifest.

A live file that differs from both its installed hash and upstream is a hot
patch, unless its content matches the file at some commit on fleet-handbook
`main` (searching the last 2000 commits that touch it, all ancestors of the
revision being deployed). Such a file is a stale install, for example one left
by a direct `install-pass-runner.sh` run, so deploy replaces it like any other
change and logs `hot-patch superseded <file> live=<sha> matched=<commit>`.
Several superseded files publish together in one run. If the history search
fails for any reason, the file is treated as a hot patch.

Deploy preserves a hot patch, reports an `INCIDENT` with both hashes, and exits 1.
When upstream matches the live file, deploy clears the incident. An unmanaged
file that matches upstream stays unmanaged until upstream changes it or deploy
installs it with `--force-overwrite`.
If upstream removes the file, the incident persists. After saving a
copy of the patch and removing the live file, use `--retire-hot-patch FILE`.
That command requires the file to be absent from both the upstream install
list and the live path.

Deploy assembles the installed files and preserved hot patches in a staging
directory with the same generation links used by the live directory. It runs
`fleet-pass.sh --selftest` through its installed alias, then runs the installer
suite with the suite's source-only files beside the aliases. A failed test
leaves the current generation active.

Deploy prepares existing aliases while they still resolve to the old files.
One atomic rename of `.fleet-deploy-active` publishes the candidate. Deploy
creates aliases for new files after the rename. If interrupted, the next run
restores missing aliases from the active generation. Runner state stays in the
live directory. Deploy keeps up to five previous generations and saves a backup
before replacing a live file.

A scheduled run logs `unit=lock refused reason=held` when another run or editor
holds the lock. It logs `unit=lock recovered reason=stale_owner` when it recovers
an interrupted run and skips the usual interval for that retry. A legacy
`lock` directory requires an operator to verify that its holder has exited
before removing the directory.

Hold the same file lock for the full duration of a manual edit, replacement,
or removal. Leave the lock file in place so every caller locks the same inode.

```bash
root="${FLEET_DEPLOY_ROOT:-$HOME/.local/share/shipyard-steward/deploy}"
live="${FLEET_PASS_LIVE:-$HOME/.local/share/shipyard-steward/pass-runner}"
python3 - "$root/lock" "${EDITOR:-vi}" "$live/review-workspace.py" <<'PYLOCK'
import fcntl
import subprocess
import sys

with open(sys.argv[1], "a") as lock:
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    subprocess.run(sys.argv[2:], pass_fds=(lock.fileno(),), check=True)
PYLOCK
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
| `FLEET_DEPLOY_PASS_RUNNER_TIMEOUT_S` | `3600` (bound on each installer command; its self-tests take up to half an hour on a loaded host) |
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

Then load the launchd agent that runs the tick:

```bash
python3 scripts/install_steward_tick_agent.py             # print the change
python3 scripts/install_steward_tick_agent.py --install --wait-secs 1500
```

The agent has `ProcessType` `Interactive`. Without it launchd runs the tick
below the priority of the builds on the host, and a busy host then slows a pass
until its time limits end it. The installer keeps the interval and the
environment variables of an agent that is already there and drops any other key
of the old file, so read the printed difference first. It saves the old file
next to the new one. Directly before it unloads the job it asks launchd, and it
stops when a tick is running or launchd gives no clear answer.

## Tests

```bash
python3 -m unittest tools/fleet-deploy/test_fleet_deploy.py
```
