"""Tests for tools/fleet-deploy/fleet-deploy.sh against local git remotes."""
import hashlib
import json
import os
import pathlib
import re
import shutil
import signal
import subprocess
import time
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
SCRIPT = HERE / "fleet-deploy.sh"
CHECK = HERE.parent / "shipyard-launcher" / "shipyard-launcher-check"

FAKE_CODESIGN = """#!/bin/bash
# Stand-in for /usr/bin/codesign: -dv reports a team, --verify obeys the test.
case "$1" in
  -dv) echo "TeamIdentifier=TEAM123456" >&2; exit 0 ;;
  -dvvv) echo "TeamIdentifier=TEAM123456" >&2; echo "CDHash=0123456789abcdef0123456789abcdef01234567" >&2; exit 0 ;;
  --verify) [ -f "$FAKE_TOOLS/codesign-refuses" ] && { echo "invalid signature" >&2; exit 1; }; exit 0 ;;
esac
exit 2
"""
FAKE_OPEN = """#!/bin/bash
# Stand-in for /usr/bin/open answering the launcher's grant probe.
result="${@: -1}"
printf '{"schema":1,"full_disk_access":"%s","errno":0,"ppid":1}\\n' "${FAKE_FDA:-denied}" > "$result"
"""
FAKE_SPCTL = """#!/bin/bash
echo "$4: accepted"
echo "source=Notarized Developer ID"
"""

FAKE_PS = """#!/bin/bash
[ "$#" = 4 ] && [ "$1" = -p ] && [ "$3" = -o ] && [ "$4" = lstart= ] || exit 2
kill -0 "$2" 2>/dev/null || exit 1
echo 'Fri Jan  2 03:04:05 2026'
"""

FAKE_INSTALLER = """#!/bin/bash
# Stand-in for fleet-handbook's install-pass-runner.sh.
set -e
if [ "${1:-}" = --print-lists ]; then
    for f in scripts/pass-runner/*.py; do printf 'FILES %s\\n' "${f##*/}"; done
    exit 0
fi
[ -f "$(dirname "$0")/FAIL" ] && { echo "self-test failed" >&2; exit 3; }
if [ "${1:-}" = --self-test-only ]; then
    source_dir="${2:-scripts/pass-runner}"
    if [ -f "$source_dir/check_assembly.py" ]; then
        TEST_INSTALLED=1 python3 "$source_dir/check_assembly.py"
    fi
    exit 0
fi
if [ -f scripts/pass-runner/check_assembly.py ]; then
    python3 scripts/pass-runner/check_assembly.py
fi
for f in scripts/pass-runner/*.py; do install -m 0755 "$f" "$FLEET_PASS_LIVE/"; done
echo "$(git rev-parse --short=12 HEAD)" >> "$FIXTURE_PASS_LIVE/installs"
"""

FAKE_LOOP_INSTALLER = """#!/bin/bash
# Stand-in for fleet-handbook's install-fleet-loop.sh: records its arguments.
here="$(cd "$(dirname "$0")" && pwd)"
[ -f "$here/LOOP_FAIL" ] && { echo "tests fail" >&2; exit 1; }
[ -f "$here/LOOP_HANG" ] && sleep 30
echo "$*" >> "$FLEET_PASS_LIVE/loop-installs"
"""


def git(cwd, *args):
    subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, text=True)


class FleetDeployTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        t = pathlib.Path(self.tmp.name)
        self.t = t
        self.live = t / "live"
        self.live.mkdir()
        self.manifest_path = self.live / ".fleet-deploy.json"
        (t / "logs").mkdir()
        self.log = t / "logs" / "summary.log"
        self.shipyard = self.make_repo("Shipyard", {
            "tools/steward-tick/shipyard-steward-tick.sh": "#!/bin/bash\necho tick v1\n",
            "tools/fleet-deploy/fleet-deploy.sh": SCRIPT.read_text(),
            "tools/shipyard-launcher/shipyard-launcher-check": CHECK.read_text(),
        })
        self.handbook = self.make_repo("fleet-handbook", {
            "scripts/install-pass-runner.sh": FAKE_INSTALLER,
            "scripts/fleet-loop/install-fleet-loop.sh": FAKE_LOOP_INSTALLER,
            "scripts/fleet-loop/fleet_loop.py": "print(1)\n",
            "scripts/pass-runner/pr_trust.py": "TRUST = 1\n",
            "scripts/pass-runner/review-workspace.py": "WORKSPACE = 1\n",
        })
        self.tick_dest = t / "libexec" / "shipyard-steward-tick.sh"
        self.self_dest = t / "libexec" / "shipyard-fleet-deploy.sh"
        self.env = os.environ.copy()
        self.env.update({
            "HOME": str(t),
            "FLEET_DEPLOY_ROOT": str(t / "deploy"),
            "FLEET_DEPLOY_LOG": str(self.log),
            "FLEET_DEPLOY_INTERVAL_S": "0",
            "FLEET_DEPLOY_SHIPYARD_REMOTE": str(self.shipyard),
            "FLEET_DEPLOY_HANDBOOK_REMOTE": str(self.handbook),
            "FLEET_DEPLOY_TICK_DEST": str(self.tick_dest),
            "FLEET_DEPLOY_SELF_DEST": str(self.self_dest),
            "FLEET_PASS_LIVE": str(self.live),
            "FIXTURE_PASS_LIVE": str(self.live),
            "GIT_CONFIG_GLOBAL": str(t / "gitconfig"),
            "FAKE_TOOLS": str(t / "tools"),
            "SHIPYARD_LAUNCHER_CHECK_CODESIGN": str(t / "tools" / "codesign"),
            "SHIPYARD_LAUNCHER_CHECK_SPCTL": str(t / "tools" / "spctl"),
            "SHIPYARD_LAUNCHER_CHECK_OPEN": str(t / "tools" / "open"),
            "SHIPYARD_LAUNCHER_CHECK_TEST_MODE": "1",
            "SHIPYARD_LAUNCHER_CHECK_TEAM": "TEAM123456",
            "SHIPYARD_LAUNCHER_CHECK_HOME": str(t),
            "SHIPYARD_LAUNCHER_CHECK_WAIT_SECS": "3",
        })
        (t / "tools").mkdir()
        for name, text in (("codesign", FAKE_CODESIGN), ("spctl", FAKE_SPCTL), ("open", FAKE_OPEN)):
            (t / "tools" / name).write_text(text)
            (t / "tools" / name).chmod(0o755)
        if os.environ.get("FLEET_DEPLOY_TEST_REAL_PS") != "1":
            ps = t / "tools" / "ps"
            ps.write_text(FAKE_PS)
            ps.chmod(0o755)
        self.env["PATH"] = os.pathsep.join((str(t / "tools"), self.env["PATH"]))
        (t / ".local" / "bin").mkdir(parents=True)
        (t / ".local" / "bin" / "shipyard").write_text("#!/bin/sh\n")
        self.staged = t / ".local" / "share" / "shipyard" / "launcher" / "staged" / "ShipyardLauncher.app"
        self.launcher_dest = t / ".local" / "libexec" / "ShipyardLauncher.app"
        (t / "gitconfig").write_text("[user]\n\tname = t\n\temail = t@example.invalid\n[init]\n\tdefaultBranch = main\n")

    def tearDown(self):
        self.tmp.cleanup()

    def make_repo(self, name, files):
        work = self.t / f"{name}-work"
        bare = self.t / f"{name}.git"
        work.mkdir()
        env = {"GIT_CONFIG_GLOBAL": str(self.t / "gitconfig")}
        (self.t / "gitconfig").write_text("[user]\n\tname = t\n\temail = t@example.invalid\n[init]\n\tdefaultBranch = main\n")
        os.environ.update(env)
        git(work, "init", "-q", "-b", "main")
        for path, text in files.items():
            p = work / path
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(text)
        git(work, "add", "-A")
        git(work, "commit", "-q", "-m", "init")
        subprocess.run(["git", "clone", "-q", "--bare", str(work), str(bare)], check=True)
        git(work, "remote", "add", "origin", str(bare))
        return bare

    def commit(self, name, path, text):
        work = self.t / f"{name}-work"
        p = work / path
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)
        git(work, "add", "-A")
        git(work, "commit", "-q", "-m", "change")
        git(work, "push", "-q", "origin", "main")

    def run_deploy(self, *args, **env):
        e = self.env.copy()
        e.update(env)
        return subprocess.run(["bash", str(SCRIPT), *args], env=e, capture_output=True, text=True)

    def installs(self):
        p = self.live / "installs"
        return p.read_text().split() if p.exists() else []

    def pass_manifest(self):
        return json.loads(self.manifest_path.read_text())

    def update_runner(self, name, content):
        self.commit("fleet-handbook", "scripts/pass-runner/" + name, content)

    def test_first_pass_deploy_records_installed_shas(self):
        runner = self.live / "review-workspace.py"
        result = self.run_deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(runner.read_text(), "WORKSPACE = 1\n")
        self.assertTrue(self.manifest_path.is_file())
        self.assertEqual(self.pass_manifest()["installed"][runner.name], hashlib.sha256(runner.read_bytes()).hexdigest())

    def test_first_deploy_preserves_unmanaged_files_until_force_or_upstream_match(self):
        runner = self.live / "review-workspace.py"
        trust = self.live / "pr_trust.py"
        for path in (runner, trust):
            path.write_text("LOCAL = True\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(self.pass_manifest()["installed"], {})
        self.assertIn(f"INCIDENT hot-patch preserved {runner.name}", result.stderr)
        self.assertEqual(self.run_deploy().returncode, 1)
        self.assertEqual(runner.read_text(), "LOCAL = True\n")
        result = self.run_deploy("--force-overwrite", runner.name)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(runner.read_text(), "WORKSPACE = 1\n")
        self.assertEqual(trust.read_text(), "LOCAL = True\n")
        self.update_runner(trust.name, "LOCAL = True\n")
        self.assertEqual(self.run_deploy().returncode, 0)
        self.assertFalse(self.pass_manifest()["hot_patches"])

    def test_first_deploy_force_overwrites_only_the_named_file(self):
        runner = self.live / "review-workspace.py"
        trust = self.live / "pr_trust.py"
        for path in (runner, trust):
            path.write_text("LOCAL = True\n")
        result = self.run_deploy("--force-overwrite", runner.name)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(runner.read_text(), "WORKSPACE = 1\n")
        self.assertEqual(trust.read_text(), "LOCAL = True\n")

    def test_unchanged_pass_file_is_replaced_and_recorded(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        self.update_runner("review-workspace.py", "WORKSPACE = 2\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        runner = self.live / "review-workspace.py"
        self.assertEqual(runner.read_text(), "WORKSPACE = 2\n")
        self.assertTrue(os.access(runner, os.X_OK))
        self.assertEqual([p.read_text() for p in self.live.glob(runner.name + ".bak-*")], ["WORKSPACE = 1\n"])
        self.assertEqual(self.pass_manifest()["installed"][runner.name], hashlib.sha256(runner.read_bytes()).hexdigest())

    def test_pass_hot_patch_is_preserved_while_other_files_deploy(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "review-workspace.py"
        baseline = hashlib.sha256(runner.read_bytes()).hexdigest()
        runner.write_text("WORKSPACE = 'local'\n")
        source = "WORKSPACE = 2\n"
        self.update_runner(runner.name, source)
        self.update_runner("pr_trust.py", "TRUST = 2\n")
        result = self.run_deploy()
        self.assertEqual(runner.read_text(), "WORKSPACE = 'local'\n")
        self.assertEqual((self.live / "pr_trust.py").read_text(), "TRUST = 2\n")
        self.assertEqual(result.returncode, 1, result.stderr)
        live_sha = hashlib.sha256(runner.read_bytes()).hexdigest()
        source_sha = hashlib.sha256(source.encode()).hexdigest()
        log = self.log.read_text()
        self.assertIn(f"hot-patch preserved {runner.name} live={live_sha} source={source_sha}", log)
        self.assertIn(f"INCIDENT hot-patch preserved {runner.name}", log)
        self.assertIn(f"INCIDENT hot-patch preserved {runner.name}", result.stderr)
        manifest = self.pass_manifest()
        self.assertEqual(manifest["installed"][runner.name], baseline)
        self.assertEqual(manifest["hot_patches"][runner.name], {"live": live_sha, "source": source_sha})
        self.assertEqual(self.run_deploy().returncode, 1)
        self.assertEqual(len(self.installs()), 2)

    def test_force_overwrite_replaces_only_the_named_hot_patch(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "review-workspace.py"
        runner.write_text("WORKSPACE = 'local'\n")
        trust = self.live / "pr_trust.py"
        trust.write_text("TRUST = 'local'\n")
        result = self.run_deploy("--force-overwrite", runner.name, FLEET_DEPLOY_INTERVAL_S="3600")
        self.assertEqual(runner.read_text(), "WORKSPACE = 1\n")
        self.assertEqual(trust.read_text(), "TRUST = 'local'\n")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"pass-runner overwritten {runner.name}", self.log.read_text())
        self.assertIn("reason=--force-overwrite", self.log.read_text())
        self.assertEqual(set(self.pass_manifest()["hot_patches"]), {trust.name})
        self.assertEqual(self.run_deploy("--force-overwrite", trust.name).returncode, 0)
        self.assertEqual(self.pass_manifest()["hot_patches"], {})

    def test_pass_hot_patch_note_clears_when_source_matches_live(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "review-workspace.py"
        patch = "WORKSPACE = 'local'\n"
        runner.write_text(patch)
        first = self.run_deploy()
        self.update_runner(runner.name, patch)
        result = self.run_deploy()
        self.assertIn(f"hot-patch cleared {runner.name}", self.log.read_text())
        self.assertEqual(first.returncode, 1, first.stderr)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.pass_manifest()["hot_patches"], {})
        self.assertEqual(self.pass_manifest()["installed"][runner.name], hashlib.sha256(patch.encode()).hexdigest())

    def test_pass_guard_upgrade_preserves_files_without_ownership_records(self):
        (self.t / "deploy").mkdir()
        previous = subprocess.check_output(["git", "--git-dir", str(self.handbook), "rev-parse", "--short=12", "main"],
                                           text=True)
        (self.t / "deploy/pass-runner.rev").write_text(previous)
        (self.live / "pr_trust.py").write_text("TRUST = 1\n")
        runner = self.live / "review-workspace.py"
        runner.write_text("WORKSPACE = 'local'\n")
        self.update_runner("pr_trust.py", "TRUST = 2\n")
        result = self.run_deploy()
        self.assertEqual(runner.read_text(), "WORKSPACE = 'local'\n")
        # The unrecorded copy matches a commit on main, so it is a stale install.
        self.assertEqual((self.live / "pr_trust.py").read_text(), "TRUST = 2\n")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(list(self.pass_manifest()["installed"]), ["pr_trust.py"])
        self.assertEqual(list(self.pass_manifest()["hot_patches"]), [runner.name])

    def test_missing_manifest_after_partial_rollout_refuses_even_with_force(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "review-workspace.py"
        trust = self.live / "pr_trust.py"
        runner.write_text("WORKSPACE = 'local'\n")
        self.update_runner(runner.name, "WORKSPACE = 2\n")
        self.update_runner(trust.name, "TRUST = 2\n")
        self.assertEqual(self.run_deploy().returncode, 1)
        self.assertEqual(trust.read_text(), "TRUST = 2\n")
        self.manifest_path.unlink()
        self.update_runner(trust.name, "TRUST = 3\n")
        result = self.run_deploy("--force-overwrite", runner.name)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("manifest missing after migration", result.stderr)
        self.assertEqual(runner.read_text(), "WORKSPACE = 'local'\n")
        self.assertEqual(trust.read_text(), "TRUST = 2\n")
        self.assertFalse(self.manifest_path.exists())

    def test_migration_marker_blocks_missing_manifest_without_a_generation_pointer(self):
        deploy = self.t / "deploy"
        deploy.mkdir()
        (deploy / "pass-runner.migrated").write_text("1\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("manifest missing after migration", result.stderr)
        self.assertFalse((self.live / "review-workspace.py").exists())

    def test_incompatible_assembled_runner_keeps_the_previous_generation(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "review-workspace.py"
        trust = self.live / "pr_trust.py"
        runner.write_text("WORKSPACE = 'local'\n")
        prior_manifest = self.manifest_path.read_bytes()
        installer = FAKE_INSTALLER.replace(
            "for f in scripts/pass-runner/*.py; do printf 'FILES %s\\n' \"${f##*/}\"; done",
            "for f in scripts/pass-runner/*.py; do [ \"${f##*/}\" = check_assembly.py ] || printf 'FILES %s\\n' \"${f##*/}\"; done",
        ).replace(
            'for f in scripts/pass-runner/*.py; do install -m 0755 "$f" "$FLEET_PASS_LIVE/"; done',
            'for f in scripts/pass-runner/*.py; do [ "${f##*/}" = check_assembly.py ] || install -m 0755 "$f" "$FLEET_PASS_LIVE/"; done',
        )
        self.commit("fleet-handbook", "scripts/install-pass-runner.sh", installer)
        self.update_runner(runner.name, "WORKSPACE = 2\n")
        self.update_runner(trust.name, "TRUST = 2\n")
        self.update_runner("check_assembly.py",
                           "import runpy\nfrom pathlib import Path\n"
                           "assert runpy.run_path(str(Path(__file__).with_name('review-workspace.py')))['WORKSPACE'] == 2\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("assembled pass-runner self-test failed", result.stderr)
        self.assertEqual(runner.read_text(), "WORKSPACE = 'local'\n")
        self.assertEqual(trust.read_text(), "TRUST = 1\n")
        self.assertFalse((self.live / "check_assembly.py").exists())
        self.assertEqual(self.manifest_path.read_bytes(), prior_manifest)
        result = self.run_deploy("--force-overwrite", runner.name)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(trust.read_text(), "TRUST = 2\n")
        self.assertEqual(runner.read_text(), "WORKSPACE = 2\n")

    def test_assembled_self_test_receives_the_installer(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        self.update_runner(
            "check_assembly.py",
            "from pathlib import Path\n"
            "assert (Path(__file__).parent.parent / 'install-pass-runner.sh').is_file()\n",
        )
        self.update_runner("review-workspace.py", "WORKSPACE = 2\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_hung_pass_runner_is_bounded_and_logged(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        installer = FAKE_INSTALLER.replace(
            '[ -f "$(dirname "$0")/FAIL" ]',
            'if [ "${1:-}" != --self-test-only ]; then sleep 10; fi\n'
            '[ -f "$(dirname "$0")/FAIL" ]',
        )
        installer = installer.replace(
            'if [ "${1:-}" != --self-test-only ]; then sleep 10; fi',
            'if [ "${1:-}" != --self-test-only ]; then '
            '(sleep 2; echo escaped > "$FIXTURE_PASS_LIVE/escaped") & sleep 10; fi',
        )
        self.commit("fleet-handbook", "scripts/install-pass-runner.sh", installer)
        self.update_runner("review-workspace.py", "WORKSPACE = 2\n")
        started = time.time()
        result = self.run_deploy(FLEET_DEPLOY_PASS_RUNNER_TIMEOUT_S="1")
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertLess(time.time() - started, 8)
        self.assertIn("reason=timeout", result.stderr)
        self.assertIn("timed out after 1s", self.log.read_text())
        time.sleep(3)
        self.assertFalse((self.live / "escaped").exists())

    def test_the_default_limit_leaves_a_loaded_host_time_for_the_self_tests(self):
        # 2026-12-25, a host at load 40: 900 s killed the installer, and the same install then passed in 1,680 s.
        default = re.search(r'"FLEET_DEPLOY_PASS_RUNNER_TIMEOUT_S", "(\d+)"', SCRIPT.read_text())
        self.assertIsNotNone(default)
        self.assertGreaterEqual(int(default[1]), 2 * 1680)
        self.assertIn(f"`FLEET_DEPLOY_PASS_RUNNER_TIMEOUT_S` | `{default[1]}`", (HERE / "README.md").read_text())

    def test_pass_runner_rejects_nonfinite_timeout_with_a_receipt(self):
        result = self.run_deploy(FLEET_DEPLOY_PASS_RUNNER_TIMEOUT_S="nan")
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("finite and positive", result.stderr)
        self.assertIn("FLEET_DEPLOY_PASS_RUNNER_TIMEOUT_S must be finite and positive", self.log.read_text())

    def test_bootstrap_pointer_already_has_the_old_files_and_manifest(self):
        runner = self.live / "review-workspace.py"
        runner.write_text("WORKSPACE = 'local'\n")
        (self.t / "sitecustomize.py").write_text(
            """import os
from pathlib import Path
replace = Path.replace
live = Path(os.environ["FIXTURE_PASS_LIVE"])

def stop_at_bootstrap(self, destination):
    result = replace(self, destination)
    if destination == live / ".fleet-deploy-active":
        os._exit(73)
    return result

Path.replace = stop_at_bootstrap
"""
        )
        result = self.run_deploy("--force-overwrite", runner.name, PYTHONPATH=str(self.t))
        self.assertEqual(result.returncode, 73, result.stderr)
        active = self.live / ".fleet-deploy-active"
        self.assertEqual((active / runner.name).read_bytes(), runner.read_bytes())
        self.assertEqual((active / self.manifest_path.name).read_bytes(), self.manifest_path.read_bytes())
        self.assertFalse((self.live / "pr_trust.py").is_symlink())
        self.assertEqual(self.run_deploy("--force-overwrite", runner.name).returncode, 0)
        self.assertEqual(runner.read_text(), "WORKSPACE = 1\n")
        self.assertEqual((self.live / "pr_trust.py").read_text(), "TRUST = 1\n")

    def test_force_publication_has_one_visible_commit_point(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "review-workspace.py"
        outside = self.t / "outside.py"
        outside.write_text("OUTSIDE = True\n")
        runner.unlink()
        runner.symlink_to("../outside.py")
        self.update_runner(runner.name, "WORKSPACE = 2\n")
        self.update_runner("pr_trust.py", "TRUST = 2\n")
        self.update_runner("new_helper.py", "HELPER = True\n")
        self.assertEqual(self.run_deploy().returncode, 1)
        self.update_runner("pr_trust.py", "TRUST = 3\n")
        self.update_runner("newest_helper.py", "NEWEST = True\n")
        old_manifest = self.manifest_path.read_bytes()
        baseline = self.t / "baseline"
        shutil.copytree(self.live, baseline, symlinks=True)

        (self.t / "sitecustomize.py").write_text(
            r"""import json
import os
from pathlib import Path
replace = Path.replace
live = Path(os.environ["FIXTURE_PASS_LIVE"])
active = live / ".fleet-deploy-active"
old_generation = active.resolve()
fault = os.environ["PASS_PUBLISH_FAULT"]

def read_tree():
    def read(name):
        path = live / name
        return path.read_text() if path.exists() else None

    manifest = json.loads(read(".fleet-deploy.json"))
    snapshot = (read("review-workspace.py"), read("pr_trust.py"), read("newest_helper.py"),
                "review-workspace.py" in manifest["hot_patches"])
    old = ("OUTSIDE = True\n", "TRUST = 2\n", None, True)
    new = ("WORKSPACE = 2\n", "TRUST = 3\n", "NEWEST = True\n", False)
    new_before_alias = (*new[:2], None, new[3])
    if snapshot not in (old, new_before_alias, new):
        raise OSError("mixed pass-runner tree: " + repr(snapshot))
    path = live / "newest_helper.py"
    if path.is_symlink() and not path.exists():
        raise OSError("dangling alias: " + path.name)

def inject(self, destination):
    parent, name = destination.parent, destination.name
    step = {
        (old_generation, "review-workspace.py"): "old-backing",
        (live, "review-workspace.py"): "forced-alias",
        (live, "newest_helper.py"): "new-alias",
        (live, active.name): "active",
        ((live.parent / "deploy").resolve(), "pass-runner.rev"): "receipt",
    }.get((parent.resolve() if parent != live else live, name))
    if step:
        read_tree()
        if step == fault:
            raise OSError("injected at " + step)
    result = replace(self, destination)
    if step:
        read_tree()
    return result

symlink_to = Path.symlink_to

def inject_alias(self, target, *args, **kwargs):
    if self == live / "newest_helper.py":
        read_tree()
        if fault == "new-alias":
            raise OSError("injected at new-alias")
    result = symlink_to(self, target, *args, **kwargs)
    if self == live / "newest_helper.py":
        read_tree()
    return result

Path.replace = inject
Path.symlink_to = inject_alias
"""
        )
        for step in ("old-backing", "forced-alias", "new-alias", "active", "receipt"):
            with self.subTest(step=step):
                shutil.rmtree(self.live)
                shutil.copytree(baseline, self.live, symlinks=True)
                result = self.run_deploy("--force-overwrite", runner.name, PYTHONPATH=str(self.t),
                                         PASS_PUBLISH_FAULT=step)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn("injected at " + step, result.stderr)
                committed = step in ("new-alias", "receipt")
                self.assertEqual(runner.read_text(), "WORKSPACE = 2\n" if committed else outside.read_text())
                self.assertEqual((self.live / "pr_trust.py").read_text(),
                                 "TRUST = 3\n" if committed else "TRUST = 2\n")
                if step == "receipt":
                    self.assertEqual((self.live / "newest_helper.py").read_text(), "NEWEST = True\n")
                else:
                    self.assertFalse((self.live / "newest_helper.py").is_symlink())
                if not committed:
                    self.assertEqual(self.manifest_path.read_bytes(), old_manifest)
                self.assertEqual(self.run_deploy("--force-overwrite", runner.name).returncode, 0)
                self.assertEqual(runner.read_text(), "WORKSPACE = 2\n")
                self.assertEqual(outside.read_text(), "OUTSIDE = True\n")

    def test_sigkill_at_each_publication_step_recovers_without_dangling_aliases(self):
        self.update_runner("new_helper.py", "HELPER = True\n")
        runner = self.live / "review-workspace.py"
        upstream = "WORKSPACE = 1\n"
        local = "WORKSPACE = 'local'\n"
        helper = self.live / "new_helper.py"
        trust = self.live / "pr_trust.py"
        active = self.live / ".fleet-deploy-active"
        root = self.t / "deploy"
        (self.t / "sitecustomize.py").write_text(
            """import os
from pathlib import Path
import shutil
import signal

live = Path(os.environ["FIXTURE_PASS_LIVE"])
root = live.parent / "deploy"
fault = os.environ["PASS_PUBLISH_FAULT"]
replace = Path.replace
symlink_to = Path.symlink_to
copytree = shutil.copytree
copy2 = shutil.copy2

def kill_at(step):
    if step == fault:
        os.killpg(os.getpgrp(), signal.SIGKILL)

def replace_at(self, path):
    step = None
    if path == live / ".fleet-deploy-active":
        step = "swap" if path.is_symlink() else "bootstrap"
    elif path.parent == live:
        step = {".fleet-deploy.json": "manifest", "review-workspace.py": "existing-alias"}.get(path.name)
    elif path.parent.parent == live and path.parent.name.startswith(".fleet-deploy-generation-"):
        step = "old-link" if path.name == "review-workspace.py" else "old-manifest"
    elif path.parent == root:
        step = {"pass-runner.migrated": "migration", "pass-runner.rev": "receipt"}.get(path.name)
    result = replace(self, path)
    kill_at(step)
    return result

def symlink_at(self, target, *args, **kwargs):
    result = symlink_to(self, target, *args, **kwargs)
    if self in (live / "new_helper.py", live / "pr_trust.py"):
        kill_at(self.name)
    return result

def copy_at(src, dst, *args, **kwargs):
    result = copytree(src, dst, *args, **kwargs)
    if Path(dst).parent == live:
        kill_at("candidate")
    return result

def backup_at(src, dst, *args, **kwargs):
    result = copy2(src, dst, *args, **kwargs)
    if Path(dst).parent == live and Path(dst).name.startswith("review-workspace.py.bak-"):
        kill_at("backup")
    return result

Path.replace = replace_at
Path.symlink_to = symlink_at
shutil.copytree = copy_at
shutil.copy2 = backup_at
"""
        )
        steps = ("manifest", "migration", "backup", "candidate", "old-link", "old-manifest", "bootstrap",
                 "existing-alias", "swap", "new_helper.py", "pr_trust.py", "receipt")
        for step in steps:
            with self.subTest(step=step):
                if root.exists():
                    shutil.rmtree(root)
                shutil.rmtree(self.live)
                self.live.mkdir()
                runner.write_text(local)
                args = ["bash", str(SCRIPT), "--force-overwrite", runner.name]
                with subprocess.Popen(
                    args, env={**self.env, "PYTHONPATH": str(self.t), "PASS_PUBLISH_FAULT": step},
                    start_new_session=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                ) as deploy:
                    try:
                        _, stderr = deploy.communicate(timeout=30)
                    except subprocess.TimeoutExpired:
                        os.killpg(deploy.pid, signal.SIGKILL)
                        deploy.communicate()
                        raise
                self.assertEqual(deploy.returncode, -signal.SIGKILL, stderr)
                for path in (runner, helper, trust, active, self.manifest_path):
                    self.assertFalse(path.is_symlink() and not path.exists(), path.name)
                swapped = step in ("swap", "new_helper.py", "pr_trust.py", "receipt")
                self.assertEqual(runner.read_text(), upstream if swapped else local)
                self.assertEqual(helper.exists(), step in ("new_helper.py", "pr_trust.py", "receipt"))
                self.assertEqual(trust.exists(), step in ("pr_trust.py", "receipt"))

                count = len(self.installs())
                args = () if swapped else ("--force-overwrite", runner.name)
                result = self.run_deploy(*args, FLEET_DEPLOY_INTERVAL_S="3600")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(runner.read_text(), upstream)
                self.assertEqual(helper.read_text(), "HELPER = True\n")
                self.assertEqual(trust.read_text(), "TRUST = 1\n")
                self.assertEqual(len(self.installs()), count + (not swapped))
                self.assertEqual((root / "pass-runner.rev").read_text().strip(), self.pass_manifest()["revision"])
                self.assertFalse((root / "lock.owner").exists())

    def install_log(self):
        logs = sorted((self.t / "deploy").glob("pass-runner-install-*.log"))
        return logs[-1].read_text() if logs else ""

    def test_candidate_self_test_runs_in_a_copy_of_the_deploy_checkout(self):
        # The installer's self-tests run against real files in a checkout of the revision being deployed,
        # never the live directory: FLEET_PASS_LIVE names the copy and siblings resolve inside it.
        self.update_runner("check_assembly.py",
                           "import os, runpy\nfrom pathlib import Path\n"
                           "runner = Path(__file__).resolve()\n"
                           "assert runpy.run_path(str(runner.with_name('pr_trust.py')))['TRUST'] == 1\n"
                           "if os.getenv('TEST_INSTALLED'):\n"
                           "    assert not Path(__file__).is_symlink()\n"
                           "    assert runner.parent == Path(os.environ['FLEET_PASS_LIVE']).resolve()\n"
                           "    assert runner.parent != Path(os.environ['FIXTURE_PASS_LIVE']).resolve()\n"
                           "    assert (runner.parents[2] / '.git').exists()\n"
                           "    print('installed self-test ran')\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("installed self-test ran", self.install_log())

    def test_candidate_overlay_preserves_checkout_modes_for_git_clean_installer(self):
        installer = """#!/bin/bash
set -e
if [ "${1:-}" = --print-lists ]; then
    printf 'FILES fleet-pass.sh\\n'
    for f in scripts/pass-runner/*.py; do printf 'FILES %s\\n' "${f##*/}"; done
    exit 0
fi
if [ "${1:-}" = --self-test-only ]; then
    status=$(git status --porcelain -- scripts/pass-runner)
    if [ -n "$status" ]; then
        echo "refusing: SHA256SUMS is not pinned; set PASS_RUNNER_MANIFEST_SHA256 ..." >&2
        exit 1
    fi
    exit 0
fi
for f in scripts/pass-runner/*.py scripts/pass-runner/fleet-pass.sh; do install -m 0755 "$f" "$FLEET_PASS_LIVE/"; done
"""
        self.commit("fleet-handbook", "scripts/install-pass-runner.sh", installer)
        self.update_runner("fleet-pass.sh", "#!/bin/bash\nexit 0\n")
        work = self.t / "fleet-handbook-work"
        for name in ("pr_trust.py", "review-workspace.py"):
            (work / "scripts/pass-runner" / name).chmod(0o644)
        (work / "scripts/pass-runner/fleet-pass.sh").chmod(0o755)
        git(work, "add", "scripts/pass-runner")
        git(work, "commit", "-qm", "set runner modes")
        git(work, "push", "-q", "origin", "main")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("refusing:", self.install_log())

    def test_candidate_content_difference_refusal_includes_installer_reason(self):
        installer = FAKE_INSTALLER.replace(
            'if [ "${1:-}" = --self-test-only ]; then',
            'if [ "${1:-}" = --self-test-only ]; then\n'
            '    echo "refusing: SHA256SUMS is not pinned; set PASS_RUNNER_MANIFEST_SHA256 ..." >&2\n'
            '    exit 1\n'
        )
        self.commit("fleet-handbook", "scripts/install-pass-runner.sh", installer)
        self.update_runner("review-workspace.py", "WORKSPACE = 2\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("reason=refusing: SHA256SUMS is not pinned; set PASS_RUNNER_MANIFEST_SHA256 ...", result.stderr)

    def test_candidate_self_tests_see_the_full_repository_layout(self):
        # fleet-handbook self-tests read sibling directories of scripts/pass-runner, CI workflow files and
        # fixtures/ exactly as CI lays them out. All three must exist for the candidate check.
        self.assertEqual(self.run_deploy().returncode, 0)
        self.commit("fleet-handbook", ".github/workflows/ci.yml", "name: ci\n")
        self.commit("fleet-handbook", "scripts/pass-runner/fixtures/probe/data.json", '{"ok": true}\n')
        self.update_runner("check_assembly.py",
                           "import json, os\nfrom pathlib import Path\n"
                           "if os.environ.get('TEST_INSTALLED'):\n"
                           "    here = Path(__file__).resolve().parent\n"
                           "    root = Path(__file__).resolve().parents[2]\n"
                           "    assert (here.parent / 'fleet-loop' / 'fleet_loop.py').read_text() == 'print(1)\\n'\n"
                           "    assert (root / '.github' / 'workflows' / 'ci.yml').read_text() == 'name: ci\\n'\n"
                           "    assert json.loads((here / 'fixtures' / 'probe' / 'data.json').read_text())['ok'] is True\n"
                           "    print('repository layout self-test ran')\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("repository layout self-test ran", self.install_log())
        generation = (self.live / ".fleet-deploy-active").resolve()
        for name in ("fixtures", "fleet-loop", ".github"):
            self.assertFalse((generation / name).exists(), name)
            self.assertFalse((self.live / name).exists(), name)
        self.assertEqual(list((self.t / "deploy").glob("pass-runner-stage-*")), [])

    def test_candidate_self_test_reads_the_preserved_hot_patch_not_the_source(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "review-workspace.py"
        runner.write_text("WORKSPACE = 'local'\n")
        self.update_runner(runner.name, "WORKSPACE = 2\n")
        self.update_runner("check_assembly.py",
                           "import os, runpy\nfrom pathlib import Path\n"
                           "if os.environ.get('TEST_INSTALLED'):\n"
                           "    here = Path(__file__).resolve().parent\n"
                           "    assert not (here / 'review-workspace.py').is_symlink()\n"
                           "    seen = runpy.run_path(str(here / 'review-workspace.py'))['WORKSPACE']\n"
                           "    assert (here.parent / 'fleet-loop').is_dir()\n"
                           "    print(f'self-test saw WORKSPACE={seen!r}')\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("self-test saw WORKSPACE='local'", self.install_log())
        self.assertEqual(runner.read_text(), "WORKSPACE = 'local'\n")
        self.assertIn(f"INCIDENT hot-patch preserved {runner.name}", self.log.read_text())
        # The deploy checkout itself still holds the source; the overlay lived only in the private copy.
        clone = self.t / "deploy" / "fleet-handbook" / "scripts" / "pass-runner" / runner.name
        self.assertEqual(clone.read_text(), "WORKSPACE = 2\n")

    def test_runner_self_test_cannot_use_installer_only_siblings(self):
        installer = FAKE_INSTALLER.replace(
            "    for f in scripts/pass-runner/*.py;",
            "    printf 'FILES fleet-pass.sh\\n'\n    for f in scripts/pass-runner/*.py;",
        ).replace(
            'echo "$(git rev-parse',
            'bash scripts/pass-runner/fleet-pass.sh --selftest\n'
            'install -m 0755 scripts/pass-runner/fleet-pass.sh "$FLEET_PASS_LIVE/"\n'
            'echo "$(git rev-parse',
        ).replace('if [ -f "$source_dir/check_assembly.py" ]; then',
                  'bash "$source_dir/fleet-pass.sh" --selftest\n'
                  '    if [ -f "$source_dir/check_assembly.py" ]; then')
        self.commit("fleet-handbook", "scripts/install-pass-runner.sh", installer)
        self.update_runner("checkout-only.sh", "")
        self.update_runner("fleet-pass.sh", '#!/bin/bash\ntest -f "$(dirname "$0")/checkout-only.sh"\n')
        result = self.run_deploy()
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("assembled pass-runner self-test failed", result.stderr)
        self.assertFalse((self.live / ".fleet-deploy-active").exists())

    def test_an_absolute_alias_through_a_resolved_parent_stays_managed(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        alternate = self.t / "alternate"
        alternate.symlink_to(self.live)
        runner = self.live / "review-workspace.py"
        runner.unlink()
        runner.symlink_to(alternate / ".fleet-deploy-active" / runner.name)
        self.update_runner(runner.name, "WORKSPACE = 2\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(runner.read_text(), "WORKSPACE = 2\n")

    def test_failed_publish_keeps_old_files_and_can_retry(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        state_dir = self.live / "review-claims"
        state_dir.mkdir()
        claim = state_dir / "claim.txt"
        claim.write_text("in progress\n")
        state_inode = state_dir.stat().st_ino
        active = self.live / ".fleet-deploy-active"
        previous = active.readlink()
        previous_manifest = self.manifest_path.read_bytes()
        self.update_runner("review-workspace.py", "WORKSPACE = 2\n")
        self.update_runner("pr_trust.py", "TRUST = 2\n")
        self.update_runner("new_helper.py", "HELPER = True\n")
        (self.t / "sitecustomize.py").write_text(
            "from pathlib import Path\n"
            "replace = Path.replace\n"
            "def fail_publish(self, target):\n"
            "    if Path(target).name == '.fleet-deploy-active':\n"
            "        raise OSError('injected publish failure')\n"
            "    return replace(self, target)\n"
            "Path.replace = fail_publish\n"
        )
        result = self.run_deploy(PYTHONPATH=str(self.t))
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("injected publish failure", result.stderr)
        self.assertEqual(active.readlink(), previous)
        self.assertEqual((self.live / "pr_trust.py").read_text(), "TRUST = 1\n")
        self.assertEqual((self.live / "review-workspace.py").read_text(), "WORKSPACE = 1\n")
        self.assertFalse((self.live / "new_helper.py").exists())
        self.assertEqual(self.manifest_path.read_bytes(), previous_manifest)
        self.assertEqual(self.run_deploy().returncode, 0)
        self.assertNotEqual(active.readlink(), previous)
        self.assertEqual((self.live / "pr_trust.py").read_text(), "TRUST = 2\n")
        self.assertEqual((self.live / "review-workspace.py").read_text(), "WORKSPACE = 2\n")
        self.assertTrue((self.live / "new_helper.py").exists())
        self.assertEqual(state_dir.stat().st_ino, state_inode)
        self.assertEqual(claim.read_text(), "in progress\n")

    def test_edit_during_validation_aborts_publication(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "review-workspace.py"
        trust = self.live / "pr_trust.py"
        runner.write_text("WORKSPACE = 'local'\n")
        self.update_runner(trust.name, "TRUST = 2\n")
        installer = FAKE_INSTALLER.replace('if [ "${1:-}" = --self-test-only ]; then',
                                           'if [ "${1:-}" = --self-test-only ]; then\n'
                                           '    printf "TRUST = 99\\n" > "$FIXTURE_PASS_LIVE/pr_trust.py"')
        self.commit("fleet-handbook", "scripts/install-pass-runner.sh", installer)
        result = self.run_deploy()
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn(f"pass-runner file changed during deploy: {trust.name}", result.stderr)
        self.assertEqual(runner.read_text(), "WORKSPACE = 'local'\n")
        self.assertEqual(trust.read_text(), "TRUST = 99\n")

    def test_removed_hot_patch_incident_requires_explicit_retirement(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "review-workspace.py"
        runner.write_text("WORKSPACE = 'local'\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 1, result.stderr)
        checkout = self.t / "fleet-handbook-work"
        git(checkout, "rm", f"scripts/pass-runner/{runner.name}")
        git(checkout, "commit", "-qm", "remove runner")
        git(checkout, "push", "-q", "origin", "main")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("source=removed", result.stderr)
        self.assertEqual(runner.read_text(), "WORKSPACE = 'local'\n")
        self.assertEqual(self.run_deploy("--retire-hot-patch", runner.name).returncode, 2)
        runner.unlink()
        result = self.run_deploy()
        self.assertEqual(result.returncode, 1, result.stderr)
        result = self.run_deploy("--retire-hot-patch", runner.name)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn(runner.name, self.pass_manifest()["hot_patches"])
        self.assertFalse((self.live / ".fleet-deploy-active" / runner.name).exists())

    def test_unmanaged_symlink_is_preserved_until_forced(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "review-workspace.py"
        target = self.t / "outside-runner.py"
        target.write_text("OUTSIDE = True\n")
        runner.unlink()
        runner.symlink_to(target)
        self.update_runner(runner.name, "WORKSPACE = 2\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertTrue(runner.is_symlink())
        self.assertEqual(runner.resolve(), target.resolve())
        self.assertEqual(target.read_text(), "OUTSIDE = True\n")
        self.assertIn("hot-patch preserved review-workspace.py", result.stderr)
        result = self.run_deploy("--force-overwrite", runner.name)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(runner.is_symlink())
        self.assertNotEqual(runner.resolve(), target.resolve())
        self.assertEqual(runner.read_text(), "WORKSPACE = 2\n")
        self.assertEqual(target.read_text(), "OUTSIDE = True\n")

    def handbook_head(self):
        return subprocess.check_output(["git", "--git-dir", str(self.handbook), "rev-parse", "main"],
                                       text=True).strip()

    def test_stale_live_copy_from_main_history_is_superseded(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "review-workspace.py"
        # A direct installer run puts main's v2 in place without telling deploy.
        self.update_runner(runner.name, "WORKSPACE = 2\n")
        v2 = self.handbook_head()
        runner.unlink()
        runner.write_text("WORKSPACE = 2\n")
        self.update_runner(runner.name, "WORKSPACE = 3\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(runner.read_text(), "WORKSPACE = 3\n")
        live_sha = hashlib.sha256(b"WORKSPACE = 2\n").hexdigest()
        self.assertIn(f"hot-patch superseded {runner.name} live={live_sha} matched={v2}", self.log.read_text())
        self.assertNotIn("INCIDENT", self.log.read_text())
        manifest = self.pass_manifest()
        self.assertEqual(manifest["hot_patches"], {})
        self.assertEqual(manifest["installed"][runner.name], hashlib.sha256(b"WORKSPACE = 3\n").hexdigest())

    def test_unique_live_edit_is_still_preserved(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "review-workspace.py"
        self.update_runner(runner.name, "WORKSPACE = 2\n")
        runner.unlink()
        runner.write_text("WORKSPACE = 'never on main'\n")
        self.update_runner(runner.name, "WORKSPACE = 3\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(runner.read_text(), "WORKSPACE = 'never on main'\n")
        self.assertIn(f"INCIDENT hot-patch preserved {runner.name}", result.stderr)
        self.assertNotIn("hot-patch superseded", self.log.read_text())
        self.assertIn(runner.name, self.pass_manifest()["hot_patches"])

    def test_several_superseded_files_publish_together(self):
        # Mirrors a host whose files came from a direct installer run: the
        # first deploy has no record and every live copy is an older main.
        self.update_runner("review-workspace.py", "WORKSPACE = 2\n")
        self.update_runner("pr_trust.py", "TRUST = 2\n")
        self.update_runner("must_review.py", "REVIEW = 2\n")
        for name, text in (("review-workspace.py", "WORKSPACE = 2\n"), ("pr_trust.py", "TRUST = 2\n"),
                           ("must_review.py", "REVIEW = 2\n")):
            (self.live / name).write_text(text)
        installer = FAKE_INSTALLER.replace(
            "for f in scripts/pass-runner/*.py; do printf 'FILES %s\\n' \"${f##*/}\"; done",
            "for f in scripts/pass-runner/*.py; do [ \"${f##*/}\" = check_assembly.py ] || printf 'FILES %s\\n' \"${f##*/}\"; done",
        ).replace(
            'for f in scripts/pass-runner/*.py; do install -m 0755 "$f" "$FLEET_PASS_LIVE/"; done',
            'for f in scripts/pass-runner/*.py; do [ "${f##*/}" = check_assembly.py ] || install -m 0755 "$f" "$FLEET_PASS_LIVE/"; done',
        )
        self.assertNotEqual(installer, FAKE_INSTALLER)
        self.commit("fleet-handbook", "scripts/install-pass-runner.sh", installer)
        self.update_runner("review-workspace.py", "WORKSPACE = 3\n")
        self.update_runner("pr_trust.py", "TRUST = 3\n")
        self.update_runner("must_review.py", "REVIEW = 3\n")
        # The new self-test needs all three files at v3 at once.
        self.update_runner("check_assembly.py",
                           "import runpy\nfrom pathlib import Path\n"
                           "here = Path(__file__).parent\n"
                           "assert runpy.run_path(str(here / 'review-workspace.py'))['WORKSPACE'] == 3\n"
                           "assert runpy.run_path(str(here / 'pr_trust.py'))['TRUST'] == 3\n"
                           "assert runpy.run_path(str(here / 'must_review.py'))['REVIEW'] == 3\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        log = self.log.read_text()
        for name, text in (("review-workspace.py", "WORKSPACE = 3\n"), ("pr_trust.py", "TRUST = 3\n"),
                           ("must_review.py", "REVIEW = 3\n")):
            self.assertEqual((self.live / name).read_text(), text)
            self.assertIn(f"hot-patch superseded {name}", log)
        self.assertEqual(self.pass_manifest()["hot_patches"], {})
        self.assertNotIn("INCIDENT", log)

    def test_candidate_self_tests_can_read_their_fixtures(self):
        # fleet-handbook self-tests read data from scripts/pass-runner/fixtures/; the candidate check
        # must give them that directory, or every fixture-reading self-test refuses the deploy.
        self.assertEqual(self.run_deploy().returncode, 0)
        self.commit("fleet-handbook", "scripts/pass-runner/fixtures/probe/data.json", '{"ok": true}\n')
        self.update_runner("check_assembly.py",
                           "import json, os\nfrom pathlib import Path\n"
                           "if os.environ.get('TEST_INSTALLED'):\n"
                           "    data = Path(__file__).parent / 'fixtures' / 'probe' / 'data.json'\n"
                           "    assert json.loads(data.read_text())['ok'] is True\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("self-test failed", self.log.read_text())
        # The fixtures stay beside the candidate for the self-test; they never enter the published generation.
        generation = (self.live / ".fleet-deploy-active").resolve()
        self.assertFalse((generation / "fixtures").exists())
        self.assertFalse((self.live / "fixtures").exists())

    def test_history_lookup_failure_preserves(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "review-workspace.py"
        self.update_runner(runner.name, "WORKSPACE = 2\n")
        runner.unlink()
        runner.write_text("WORKSPACE = 2\n")
        self.update_runner(runner.name, "WORKSPACE = 3\n")
        real_git = shutil.which("git")
        wrapper = self.t / "tools" / "git"
        wrapper.write_text(
            "#!/bin/bash\n"
            "for arg in \"$@\"; do\n"
            "  case \"$arg\" in rev-list|cat-file) echo 'fatal: history unavailable' >&2; exit 128 ;; esac\n"
            "done\n"
            f"exec {real_git} \"$@\"\n")
        wrapper.chmod(0o755)
        result = self.run_deploy()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(runner.read_text(), "WORKSPACE = 2\n")
        self.assertIn(f"INCIDENT hot-patch preserved {runner.name}", result.stderr)
        self.assertNotIn("hot-patch superseded", self.log.read_text())
        wrapper.unlink()
        result = self.run_deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(runner.read_text(), "WORKSPACE = 3\n")

    def test_removed_upstream_edit_creates_an_incident(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "review-workspace.py"
        runner.write_text("WORKSPACE = 'local'\n")
        checkout = self.t / "fleet-handbook-work"
        git(checkout, "rm", f"scripts/pass-runner/{runner.name}")
        git(checkout, "commit", "-qm", "remove runner")
        git(checkout, "push", "-q", "origin", "main")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("source=removed", result.stderr)
        self.assertIn(runner.name, self.pass_manifest()["hot_patches"])

    def test_malformed_lock_owner_refuses_forced_publication(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "review-workspace.py"
        lock = self.t / "deploy/lock.owner"
        lock.write_text("null")
        runner.write_text("WORKSPACE = 'local'\n")
        result = self.run_deploy("--force-overwrite", runner.name)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("could not acquire the deploy lock", result.stderr)
        self.assertEqual(runner.read_text(), "WORKSPACE = 'local'\n")
        lock.unlink()
        self.assertEqual(self.run_deploy().returncode, 1)
        self.assertEqual(runner.read_text(), "WORKSPACE = 'local'\n")

    def test_live_holder_blocks_and_sigkill_lock_is_recovered(self):
        root = self.t / "deploy"
        owner = root / "lock.owner"
        ready = self.t / "lock-ready"
        (self.t / "sitecustomize.py").write_text(
            """import os
from pathlib import Path
import signal

replace = os.replace

def pause_after_record(src, dst, *args, **kwargs):
    result = replace(src, dst, *args, **kwargs)
    if Path(dst) == Path(os.environ["FLEET_DEPLOY_ROOT"]) / "lock.owner":
        Path(os.environ["LOCK_READY"]).touch()
        signal.pause()
    return result

os.replace = pause_after_record
"""
        )
        env = {**self.env, "PYTHONPATH": str(self.t), "LOCK_READY": str(ready)}
        with subprocess.Popen(["bash", str(SCRIPT)], env=env, start_new_session=True) as holder:
            try:
                deadline = time.monotonic() + 10
                while not ready.exists() and holder.poll() is None and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(ready.exists())
                pid, start = json.loads(owner.read_text())
                self.assertEqual(pid, holder.pid)
                self.assertTrue(start)
                self.assertEqual(self.run_deploy().returncode, 0)
                result = self.run_deploy("--force-overwrite", "pr_trust.py")
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertEqual(self.log.read_text().count("unit=lock refused reason=held\n"), 2)
                self.assertFalse(self.tick_dest.exists())
                self.assertEqual(json.loads(owner.read_text()), [pid, start])
            finally:
                if holder.poll() is None:
                    os.killpg(holder.pid, signal.SIGKILL)
                holder.wait(timeout=10)
        self.assertEqual(holder.returncode, -signal.SIGKILL)
        self.assertTrue(owner.exists())
        result = self.run_deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(self.tick_dest.exists())
        self.assertFalse(owner.exists())
        self.assertIn("unit=lock recovered reason=stale_owner\n", self.log.read_text())

    def test_lock_with_reused_pid_is_recovered(self):
        root = self.t / "deploy"
        root.mkdir()
        (root / "lock.owner").write_text(json.dumps([os.getpid(), "Thu Jan  1 00:00:00 1970"]))
        result = self.run_deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(self.tick_dest.exists())
        self.assertIn("unit=lock recovered reason=stale_owner\n", self.log.read_text())

    def test_new_upstream_file_does_not_replace_a_different_local_copy(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "repair_preclaim.py"
        runner.write_text("RULE = 'local'\n")
        self.update_runner(runner.name, "RULE = 'main'\n")
        result = self.run_deploy()
        self.assertEqual(runner.read_text(), "RULE = 'local'\n")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertNotIn(runner.name, self.pass_manifest()["installed"])

    def test_matching_local_file_stays_unmanaged_until_forced(self):
        for initial in (True, False):
            with self.subTest(initial=initial):
                name = "pr_trust.py" if initial else "new_local.py"
                runner = self.live / name
                local = "TRUST = 1\n"
                runner.write_text(local)
                if not initial:
                    self.update_runner(name, local)
                result = self.run_deploy()
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertNotIn(name, self.pass_manifest()["installed"])
                self.update_runner(name, "TRUST = 2\n")
                result = self.run_deploy()
                # The local copy is content main once shipped: superseded, not a hot patch.
                self.assertEqual(runner.read_text(), "TRUST = 2\n")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn(f"hot-patch superseded {name}", self.log.read_text())
                self.assertEqual(self.pass_manifest()["installed"][name],
                                 hashlib.sha256(b"TRUST = 2\n").hexdigest())
                runner.write_text(local)
                self.update_runner(name, local)
                result = self.run_deploy("--force-overwrite", name)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.pass_manifest()["installed"][name], hashlib.sha256(local.encode()).hexdigest())
                self.update_runner(name, "TRUST = 3\n")
                self.assertEqual(self.run_deploy().returncode, 0)
                self.assertEqual(runner.read_text(), "TRUST = 3\n")

    def test_pass_deploy_recovers_a_rename_interrupted_before_recording_the_sha(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        runner = self.live / "review-workspace.py"
        intermediate = "WORKSPACE = 2\n"
        manifest = self.pass_manifest()
        manifest["pending"][runner.name] = hashlib.sha256(intermediate.encode()).hexdigest()
        self.manifest_path.write_text(json.dumps(manifest))
        runner.write_text(intermediate)
        self.update_runner(runner.name, "WORKSPACE = 3\n")
        result = self.run_deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(runner.read_text(), "WORKSPACE = 3\n")
        self.assertEqual(self.pass_manifest()["pending"], {})

    def test_corrupt_pass_manifest_refuses_to_overwrite(self):
        self.assertEqual(self.run_deploy().returncode, 0)
        self.manifest_path.write_text("{invalid JSON")
        self.update_runner("review-workspace.py", "WORKSPACE = 2\n")
        result = self.run_deploy()
        self.assertEqual((self.live / "review-workspace.py").read_text(), "WORKSPACE = 1\n")
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("INCIDENT unit=pass-runner refused", self.log.read_text())

    def test_first_run_installs_every_unit(self):
        r = self.run_deploy()
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(self.tick_dest.read_text(), "#!/bin/bash\necho tick v1\n")
        self.assertTrue(os.access(self.tick_dest, os.X_OK))
        self.assertEqual(self.self_dest.read_text(), SCRIPT.read_text())
        self.assertEqual(len(self.installs()), 1)
        log = self.log.read_text()
        self.assertIn("unit=tick installed", log)
        self.assertIn("unit=deploy installed", log)
        self.assertIn("unit=pass-runner installed", log)

    def test_unchanged_main_installs_nothing(self):
        self.run_deploy()
        before = self.log.read_text()
        r = self.run_deploy()
        self.assertEqual(r.returncode, 0)
        self.assertEqual(self.log.read_text(), before)
        self.assertEqual(len(self.installs()), 1)

    def test_a_merged_change_is_deployed_with_a_backup(self):
        self.run_deploy()
        self.commit("Shipyard", "tools/steward-tick/shipyard-steward-tick.sh", "#!/bin/bash\necho tick v2\n")
        self.commit("fleet-handbook", "scripts/pass-runner/x.py", "print(1)\n")
        self.run_deploy()
        self.assertIn("tick v2", self.tick_dest.read_text())
        backups = list(self.tick_dest.parent.glob("shipyard-steward-tick.sh.bak-*"))
        self.assertEqual(len(backups), 1)
        self.assertIn("tick v1", backups[0].read_text())
        self.assertEqual(len(self.installs()), 2)

    def test_a_broken_script_on_main_is_refused_and_keeps_the_old_one(self):
        self.run_deploy()
        self.commit("Shipyard", "tools/steward-tick/shipyard-steward-tick.sh", "#!/bin/bash\nif then fi (\n")
        r = self.run_deploy()
        self.assertEqual(r.returncode, 0)
        self.assertIn("tick v1", self.tick_dest.read_text())
        self.assertIn("unit=tick refused", self.log.read_text())
        self.assertIn("reason=syntax", self.log.read_text())

    def test_a_failing_installer_is_retried_and_logged(self):
        self.commit("fleet-handbook", "scripts/FAIL", "1\n")
        r = self.run_deploy()
        self.assertEqual(r.returncode, 0)
        self.assertEqual(self.installs(), [])
        self.assertIn("unit=pass-runner refused", self.log.read_text())
        self.commit("fleet-handbook", "scripts/FAIL", "")
        os.remove(self.t / "fleet-handbook-work" / "scripts" / "FAIL")
        git(self.t / "fleet-handbook-work", "add", "-A")
        git(self.t / "fleet-handbook-work", "commit", "-q", "-m", "fix")
        git(self.t / "fleet-handbook-work", "push", "-q", "origin", "main")
        self.run_deploy()
        self.assertEqual(len(self.installs()), 1)

    def loop_installs(self):
        p = self.live / "loop-installs"
        return p.read_text().splitlines() if p.exists() else []

    def enable_loop(self, config='{"mode": "primary"}'):
        cfg = self.t / ".config" / "fleet-loop" / "config.json"
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(config)

    def test_fleet_loop_is_left_alone_on_a_host_that_does_not_run_it(self):
        self.run_deploy()
        self.assertEqual(self.loop_installs(), [])
        self.assertNotIn("unit=fleet-loop", self.log.read_text())

    def test_fleet_loop_is_installed_once_and_again_only_when_its_files_change(self):
        self.enable_loop()
        self.run_deploy()
        self.assertEqual(self.loop_installs(), [""])
        self.assertIn("unit=fleet-loop installed", self.log.read_text())
        self.run_deploy()
        self.assertEqual(len(self.loop_installs()), 1)
        # a change elsewhere in the handbook is not a loop change
        self.commit("fleet-handbook", "docs/x.md", "x\n")
        self.run_deploy()
        self.assertEqual(len(self.loop_installs()), 1)
        # the merged pair_conflicts.py case
        self.commit("fleet-handbook", "scripts/fleet-loop/pair_conflicts.py", "print(2)\n")
        self.run_deploy()
        self.assertEqual(len(self.loop_installs()), 2)
        # the trusted-author predicate the loop installs beside its modules
        self.commit("fleet-handbook", "scripts/pass-runner/pr_trust.py", "TRUST = 2\n")
        self.run_deploy()
        self.assertEqual(len(self.loop_installs()), 3)

    def test_fleet_loop_keeps_a_backup_host_a_backup_and_a_webhook_host_a_webhook_host(self):
        self.enable_loop('{"mode": "backup", "primary_host": "m3"}')
        hook = self.t / "Library" / "LaunchAgents" / "com.danielraffel.fleet-loop.webhook.plist"
        hook.parent.mkdir(parents=True)
        hook.write_text("<plist/>")
        self.run_deploy(FLEET_DEPLOY_FLEET_LOOP_WEBHOOK_PLIST=str(hook))
        self.assertEqual(self.loop_installs(), ["--backup-for m3 --webhook"])

    def test_fleet_loop_unreadable_config_is_refused_not_guessed(self):
        self.enable_loop("{not json")
        self.run_deploy()
        self.assertEqual(self.loop_installs(), [])
        self.assertIn("unit=fleet-loop refused reason=config_unreadable", self.log.read_text())

    def test_a_failing_fleet_loop_installer_is_logged_and_retried(self):
        self.enable_loop()
        self.commit("fleet-handbook", "scripts/fleet-loop/LOOP_FAIL", "1\n")
        self.run_deploy()
        self.assertEqual(self.loop_installs(), [])
        self.assertIn("unit=fleet-loop refused", self.log.read_text())
        work = self.t / "fleet-handbook-work"
        os.remove(work / "scripts" / "fleet-loop" / "LOOP_FAIL")
        git(work, "add", "-A")
        git(work, "commit", "-q", "-m", "fix")
        git(work, "push", "-q", "origin", "main")
        self.run_deploy()
        self.assertEqual(len(self.loop_installs()), 1)

    def test_a_hung_fleet_loop_installer_cannot_hold_the_deploy(self):
        self.enable_loop()
        self.commit("fleet-handbook", "scripts/fleet-loop/LOOP_HANG", "1\n")
        started = time.time()
        r = self.run_deploy(FLEET_DEPLOY_FLEET_LOOP_TIMEOUT_S="2")
        self.assertEqual(r.returncode, 0)
        self.assertLess(time.time() - started, 20)
        self.assertIn("unit=fleet-loop refused rc=124", self.log.read_text())

    def test_fleet_loop_rejects_invalid_roles_and_hosts(self):
        for config in ('{"mode":"unknown"}', '{"mode":"backup", "primary_host":""}',
                       '{"mode":"backup", "primary_host":"bad host"}',
                       '{"mode":"backup", "primary_host":"*.local"}'):
            with self.subTest(config=config):
                self.enable_loop(config)
                self.run_deploy()
                self.assertEqual(self.loop_installs(), [])
                self.assertIn("unit=fleet-loop refused reason=config_unreadable", self.log.read_text())

    def test_fleet_loop_timeout_kills_delayed_descendant(self):
        self.enable_loop()
        self.commit("fleet-handbook", "scripts/fleet-loop/install-fleet-loop.sh",
                    "#!/bin/bash\n(sleep 3; echo escaped > \"$FLEET_PASS_LIVE/escaped\") &\nwait\n")
        self.run_deploy(FLEET_DEPLOY_FLEET_LOOP_TIMEOUT_S="1")
        time.sleep(4)
        self.assertFalse((self.live / "escaped").exists())
        self.assertIn("unit=fleet-loop refused rc=124", self.log.read_text())

    def test_fleet_loop_rejects_malformed_timeout_without_starting_installer(self):
        self.enable_loop()
        self.commit("fleet-handbook", "scripts/fleet-loop/install-fleet-loop.sh",
                    "#!/bin/bash\necho started > \"$FLEET_PASS_LIVE/started\"\n"
                    "(sleep 1; echo escaped > \"$FLEET_PASS_LIVE/escaped\") &\nwait\n")
        self.run_deploy(FLEET_DEPLOY_FLEET_LOOP_TIMEOUT_S="not-a-number")
        time.sleep(2)
        self.assertFalse((self.live / "started").exists())
        self.assertFalse((self.live / "escaped").exists())
        self.assertIn("unit=fleet-loop refused rc=125", self.log.read_text())

    def test_fleet_loop_off_switch(self):
        self.enable_loop()
        self.run_deploy(FLEET_DEPLOY_FLEET_LOOP="off")
        self.assertEqual(self.loop_installs(), [])

    def test_unreachable_remote_logs_and_exits_zero(self):
        r = self.run_deploy(FLEET_DEPLOY_SHIPYARD_REMOTE=str(self.t / "missing.git"))
        self.assertEqual(r.returncode, 0)
        self.assertIn("unit=tick refused reason=fetch_failed", self.log.read_text())
        self.assertFalse(self.tick_dest.exists())

    def test_off_switch_and_interval(self):
        r = self.run_deploy(SHIPYARD_FLEET_DEPLOY="off")
        self.assertEqual(r.returncode, 0)
        self.assertFalse(self.log.exists())
        self.run_deploy(FLEET_DEPLOY_INTERVAL_S="3600")
        self.commit("Shipyard", "tools/steward-tick/shipyard-steward-tick.sh", "#!/bin/bash\necho tick v3\n")
        self.run_deploy(FLEET_DEPLOY_INTERVAL_S="3600")
        self.assertIn("tick v1", self.tick_dest.read_text())

    # -- launcher unit (macOS only: it needs ditto) --------------------------

    def stage_launcher(self, version, bundle_version="1", active_body=None):
        info = self.staged / "Contents" / "Info.plist"
        info.parent.mkdir(parents=True, exist_ok=True)
        info.write_text(
            '<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0"><dict>'
            f"<key>CFBundleVersion</key><string>{bundle_version}</string></dict></plist>\n"
        )
        exe = self.staged / "Contents" / "MacOS" / "shipyard-launcher"
        exe.parent.mkdir(parents=True, exist_ok=True)
        extra = f"    {active_body}\n" if active_body else ""
        exe.write_text(
            "#!/bin/sh\n"
            "# Stand-in for the launcher: active only once a record exists.\n"
            "case \"$1\" in\n"
            "  --launcher-active)\n"
            + extra
            + "    [ -f \"$HOME/.local/share/shipyard/launcher/activation.json\" ] && "
            "{ echo '{\"active\":true,\"reason\":\"grant_cached\"}'; exit 0; }\n"
            "    echo '{\"active\":false,\"reason\":\"not_activated\"}'; exit 1 ;;\n"
            "  --launcher-verify) echo '{\"ok\":true,\"target\":\"/x/shipyard\"}'; exit 0 ;;\n"
            "esac\n"
            f"echo {version}\n"
        )
        exe.chmod(0o755)

    @unittest.skipUnless(sys.platform == "darwin", "the launcher unit runs on macOS only")
    def test_launcher_absent_is_logged_once(self):
        self.run_deploy()
        self.run_deploy()
        self.assertEqual(self.log.read_text().count("unit=launcher absent"), 1)
        self.assertFalse(self.launcher_dest.exists())

    @unittest.skipUnless(sys.platform == "darwin", "the launcher unit runs on macOS only")
    def test_verified_launcher_is_installed_backed_up_and_never_activated(self):
        self.stage_launcher("v1")
        self.run_deploy()
        exe = self.launcher_dest / "Contents" / "MacOS" / "shipyard-launcher"
        self.assertIn("v1", exe.read_text())
        self.assertIn("unit=launcher installed", self.log.read_text())
        before = self.log.read_text()
        self.run_deploy()
        self.assertEqual(self.log.read_text(), before, "an unchanged bundle is not reinstalled")
        self.stage_launcher("v2")
        self.run_deploy()
        self.assertIn("v2", exe.read_text())
        backups = list(self.launcher_dest.parent.glob("ShipyardLauncher.app.bak-*"))
        self.assertEqual(len(backups), 1)
        self.assertIn("v1", (backups[0] / "Contents" / "MacOS" / "shipyard-launcher").read_text())
        self.assertFalse((self.t / ".local" / "share" / "shipyard" / "launcher" / "activation.json").exists())
        self.assertEqual(self.log.read_text().count("unit=launcher-activation waiting reason=full_disk_access=denied"), 1)

    @unittest.skipUnless(sys.platform == "darwin", "the launcher unit runs on macOS only")
    def test_launcher_is_activated_once_the_owner_granted_access(self):
        self.stage_launcher("v1")
        self.run_deploy()
        record = self.t / ".local" / "share" / "shipyard" / "launcher" / "activation.json"
        self.assertFalse(record.exists())
        self.run_deploy(FAKE_FDA="granted")
        self.assertTrue(record.exists())
        self.assertEqual(json.loads(record.read_text())["schema"], 2)
        self.assertIn("unit=launcher-activation activated", self.log.read_text())
        before = self.log.read_text()
        self.run_deploy(FAKE_FDA="granted")
        self.assertEqual(self.log.read_text(), before, "an active launcher is left alone")

    @unittest.skipUnless(sys.platform == "darwin", "the launcher unit runs on macOS only")
    def test_auto_activation_off_switch(self):
        self.stage_launcher("v1")
        self.run_deploy(FAKE_FDA="granted", SHIPYARD_LAUNCHER_AUTO_ACTIVATE="off")
        self.assertFalse((self.t / ".local" / "share" / "shipyard" / "launcher" / "activation.json").exists())
        self.assertNotIn("launcher-activation", self.log.read_text())

    @unittest.skipUnless(sys.platform == "darwin", "the launcher unit runs on macOS only")
    def test_unverified_launcher_is_refused_and_installed_one_kept(self):
        self.stage_launcher("v1")
        self.run_deploy()
        (self.t / "tools" / "codesign-refuses").write_text("")
        self.stage_launcher("v2-unsigned")
        self.run_deploy()
        self.run_deploy()
        exe = self.launcher_dest / "Contents" / "MacOS" / "shipyard-launcher"
        self.assertIn("v1", exe.read_text())
        log = self.log.read_text()
        self.assertEqual(log.count("unit=launcher refused"), 1, log)
        self.assertIn("signature does not satisfy", log)
        self.assertEqual(list(self.launcher_dest.parent.glob("*.tmp.*")), [])

    @unittest.skipUnless(sys.platform == "darwin", "the launcher unit runs on macOS only")
    def test_an_older_staged_launcher_is_never_installed_or_activated(self):
        self.stage_launcher("v2", bundle_version="2")
        self.run_deploy()
        exe = self.launcher_dest / "Contents" / "MacOS" / "shipyard-launcher"
        self.assertIn("v2", exe.read_text())
        self.stage_launcher("v1", bundle_version="1")
        self.run_deploy(FAKE_FDA="granted")
        self.assertIn("v2", exe.read_text())
        self.assertIn("unit=launcher refused rev=", self.log.read_text())
        self.assertIn("reason=downgrade staged=1 installed_floor=2", self.log.read_text())
        # A hand-copied older bundle at the install path is not activated either.
        shutil.rmtree(self.launcher_dest)
        subprocess.run(["ditto", str(self.staged), str(self.launcher_dest)], check=True)
        shutil.rmtree(self.staged)
        record = self.t / ".local" / "share" / "shipyard" / "launcher" / "activation.json"
        record.unlink(missing_ok=True)
        self.run_deploy(FAKE_FDA="granted")
        self.assertIn("unit=launcher-activation waiting reason=downgraded installed=1 floor=2", self.log.read_text())
        self.assertFalse((self.t / ".local" / "share" / "shipyard" / "launcher" / "activation.json").exists())

    @unittest.skipUnless(sys.platform == "darwin", "the launcher unit runs on macOS only")
    def test_a_hung_launcher_cannot_hold_the_deploy(self):
        self.stage_launcher("v1", active_body="sleep 30")
        started = time.monotonic()
        r = self.run_deploy(FLEET_DEPLOY_LAUNCHER_TIMEOUT_S="1", SHIPYARD_LAUNCHER_CHECK_TOOL_TIMEOUT_SECS="1")
        self.assertEqual(r.returncode, 0)
        self.assertLess(time.monotonic() - started, 25)
        self.assertFalse((self.t / ".local" / "share" / "shipyard" / "launcher" / "activation.json").exists())
        self.assertIn("unit=launcher-activation waiting", self.log.read_text())

    @unittest.skipUnless(sys.platform == "darwin", "the launcher unit runs on macOS only")
    def test_the_tick_from_main_is_bound_and_a_local_edit_never_is(self):
        import hashlib
        installed = self.t / ".local" / "libexec" / "shipyard-steward-tick.sh"
        record = self.t / ".local" / "share" / "shipyard" / "launcher" / "activation.json"
        self.stage_launcher("v1")
        self.run_deploy(FAKE_FDA="granted", FLEET_DEPLOY_TICK_DEST=str(installed))
        bound = json.loads(record.read_text())["scripts"]["steward-tick"]
        self.assertEqual(bound["sha256"], hashlib.sha256(installed.read_bytes()).hexdigest())
        self.assertIn("unit=launcher-bind bound steward-tick", self.log.read_text())
        # A local edit is never bound: the next run puts main's tick back and the
        # binding is unchanged (the check tool's own test covers a refused bind).
        installed.write_text("#!/bin/bash\necho edited\n")
        self.run_deploy(FAKE_FDA="granted", FLEET_DEPLOY_TICK_DEST=str(installed), FLEET_DEPLOY_INTERVAL_S="0")
        self.assertEqual(json.loads(record.read_text())["scripts"]["steward-tick"], bound)


if __name__ == "__main__":
    unittest.main()
