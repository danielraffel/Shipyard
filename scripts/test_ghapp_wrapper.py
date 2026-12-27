#!/usr/bin/env python3
from __future__ import annotations

import hashlib
import json
import os
import re
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path


WRAPPER = Path(__file__).with_name("ghapp")

# The macOS Xcode license shim, reproduced exactly. Executable, present, and it
# exits 69 without running anything -- the state /usr/bin/python3 and
# /usr/bin/git were in on m3 on 2026-09-15 for seven hours. The first line is
# the cause; a wrapper's own summary lands after it, which is why a tail-only
# capture keeps the wrong half.
XCODE_LICENSE_SHIM = (
    "#!/bin/sh\n"
    "echo 'You have not agreed to the Xcode license agreements. You must agree"
    " to both license agreements below in order to use Xcode.' >&2\n"
    "exit 69\n"
)


# The variables ``ghapp`` reads the stamp's session, agent and provider from.
AMBIENT_IDENTITY = ("SHIPYARD_STAMP_SESSION_ID", "CLAUDE_CODE_SESSION_ID",
                    "CODEX_COMPANION_SESSION_ID", "CODEX_THREAD_ID", "CODEX_SESSION_ID",
                    "SHIPYARD_AGENT_ID", "SHIPYARD_PROVIDER")


class GhappWrapperTests(unittest.TestCase):
    def test_privileged_grammar_matches_verified_fleet_native_help(self) -> None:
        wrapper = WRAPPER.read_text(encoding="utf-8")
        match = re.search(r"GHAPP_COMMAND_GRAMMAR='(.*?)'\n\n", wrapper, re.S)
        self.assertIsNotNone(match)
        normalized: list[str] = []
        for line in match.group(1).splitlines():
            fields = line.split("|", 3)
            if fields[0] not in {"boolean", "value"} or fields[1] == "*":
                continue
            normalized.extend(
                f"{fields[1]}|{fields[2]}|{option}|{fields[0]}"
                for option in fields[3].split()
            )
        digest = hashlib.sha256(
            ("\n".join(sorted(normalized)) + "\n").encode()
        ).hexdigest()
        fixture = WRAPPER.with_name("fixtures") / "ghapp-native-help-digests.tsv"
        verified = {
            version: expected
            for version, expected in (
                line.split("\t", 1)
                for line in fixture.read_text(encoding="utf-8").splitlines()
                if line and not line.startswith("#")
            )
        }

        self.assertEqual(set(verified), {"2.94.0", "2.100.0", "2.101.0"})
        self.assertTrue(all(expected == digest for expected in verified.values()))

    def test_every_supported_long_boolean_preserves_following_repo(self) -> None:
        wrapper = WRAPPER.read_text(encoding="utf-8")
        grammar = re.search(
            r"GHAPP_COMMAND_GRAMMAR='(.*?)'\n\n", wrapper, re.S
        ).group(1)
        cases = []
        for line in grammar.splitlines():
            fields = line.split("|", 3)
            # `attestation verify` never mints a token or routes by --repo;
            # its tokenless path has dedicated tests below.
            if fields[0] != "boolean" or fields[1] in {"*", "attestation"}:
                continue
            cases.extend(
                (fields[1], fields[2], option)
                for option in fields[3].split()
                if option.startswith("--")
            )
        for command, subcommand, option in cases:
            with self.subTest(command=command, subcommand=subcommand, option=option):
                arguments = [command]
                if subcommand != "*":
                    arguments.append(subcommand)
                arguments.extend((option, "--repo", "owner/repo"))
                result = self.run_wrapper(*arguments)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("--repo owner/repo", self.helper_log.read_text())

    def test_every_supported_long_value_flag_cannot_swallow_repo_selector(self) -> None:
        wrapper = WRAPPER.read_text(encoding="utf-8")
        grammar = re.search(
            r"GHAPP_COMMAND_GRAMMAR='(.*?)'\n\n", wrapper, re.S
        ).group(1)
        cases = []
        for line in grammar.splitlines():
            fields = line.split("|", 3)
            if fields[0] != "value":
                continue
            cases.extend(
                (fields[1], fields[2], option)
                for option in fields[3].split()
                if option.startswith("--")
            )
        for command, subcommand, option in cases:
            with self.subTest(command=command, subcommand=subcommand, option=option):
                self.helper_log.unlink(missing_ok=True)
                self.gh_log.unlink(missing_ok=True)
                arguments = [command]
                if subcommand != "*":
                    arguments.append(subcommand)
                arguments.extend((option, "--repo", "owner/repo"))
                result = self.run_wrapper(*arguments)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"{option} requires a value before --repo", result.stderr)
                self.assertFalse(self.helper_log.exists())
                self.assertFalse(self.gh_log.exists())

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.wrapper = self.bin / "ghapp"
        self.wrapper.write_bytes(WRAPPER.read_bytes())
        self.wrapper.chmod(0o755)
        self.helper = self.root / "helper"
        self.gh = self.root / "gh"
        self.shipyard = self.bin / "shipyard"
        self.helper_log = self.root / "helper-args"
        self.gh_log = self.root / "gh-args"
        self.gh_env_log = self.root / "gh-env"
        self.resolver_log = self.root / "resolver-args"
        self.private_key = self.root / "github-app.pem"
        self.resolver_context = self.wrapper.with_name(
            f"{self.wrapper.name}.shipyard-context.json"
        )
        self.guard_log = self.root / "guard-args"
        self.helper.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "with open(os.environ['HELPER_LOG'], 'a', encoding='utf-8') as log:\n"
            "    log.write(' '.join(sys.argv[1:]) + '\\n')\n"
            "print(json.dumps({'token': 'ghs_private_fixture', "
            "'kind': 'github-app-installation', "
            "'expires_at': '2099-01-01T00:00:00Z'}, separators=(',', ':')))\n",
            encoding="utf-8",
        )
        self.gh.write_text(
            "#!/bin/sh\n"
            "[ \"$(/usr/bin/sed -n 's/^ *oauth_token: //p' \"${GH_CONFIG_DIR:-/nonexistent}/hosts.yml\" 2>/dev/null)\" = ghs_private_fixture ] || exit 92\n"
            "printf '%s\\n' \"$*\" > \"$GH_LOG\"\n"
            "printf '%s|%s|%s|%s\\n' \"${GH_HOST:-}\" \"${GH_TOKEN:-}\" \"${GH_ENTERPRISE_TOKEN:-}\" \"${GH_REPO:-}\" > \"$GH_ENV_LOG\"\n"
            "printf 'ok\\n'\n",
            encoding="utf-8",
        )
        self.shipyard.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "with open(os.environ['RESOLVER_LOG'], 'a', encoding='utf-8') as log:\n"
            "    log.write(' '.join(sys.argv[1:]) + '\\n')\n"
            "with open(os.environ['RESOLVER_LOG'] + '.env', 'a', encoding='utf-8') as log:\n"
            "    log.write(json.dumps(dict(os.environ)) + '\\n')\n"
            "wrapper = sys.argv[sys.argv.index('--wrapper') + 1]\n"
            "repo = sys.argv[sys.argv.index('--repo') + 1]\n"
            "payload = {\n"
            "    'schema_version': 1,\n"
            "    'command': 'auth.helper-argv',\n"
            "    'wrapper': wrapper,\n"
            "    'repo': repo,\n"
            "    'credential_argv': ['--app-id', '123456', '--private-key', os.environ['PRIVATE_KEY']],\n"
            "}\n"
            "mode = os.environ.get('RESOLVER_MODE')\n"
            "if mode == 'extra-key': payload['unexpected'] = True\n"
            "if mode == 'schema-bool': payload['schema_version'] = True\n"
            "if mode == 'oversize': payload['credential_argv'][1] = '1' * 17000\n"
            "if mode and mode.startswith('app-id:'): payload['credential_argv'][1] = mode.split(':', 1)[1]\n"
            "if mode and mode.startswith('private-key:'): payload['credential_argv'][3] = mode.split(':', 1)[1]\n"
            "if mode and mode.startswith('fifth:'): payload['credential_argv'].append(mode.split(':', 1)[1])\n"
            "print(json.dumps(payload, separators=(',', ':')))\n",
            encoding="utf-8",
        )
        self.helper.chmod(0o755)
        self.gh.chmod(0o755)
        self.shipyard.chmod(0o755)
        guards = self.root / "guards"
        guards.mkdir()
        close_guard = guards / "pr-close-guard"
        close_guard.write_text(
            "#!/bin/sh\n"
            "printf '%s\\n' \"$*\" >> \"$GUARD_LOG\"\n",
            encoding="utf-8",
        )
        close_guard.chmod(0o755)
        # Both queue guards are required for the requests they judge; these
        # stand-ins allow everything, so each case tests only what it names.
        for name in ("queue-removal-guard", "queue-arm-guard"):
            stand_in = guards / name
            stand_in.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            stand_in.chmod(0o755)
        # A comment write is refused without a versioned stamper answer, so
        # these cases install a stamper that answers for every request and
        # changes none: each case tests only what it names.
        stamper = guards / "verdict-session-stamp"
        stamper.write_text(
            "#!/usr/bin/env python3\nimport sys\n"
            "fields = ['SHIPYARD-STAMP-V3', *sys.argv[1:], 'SHIPYARD-STAMP-OWN', '', "
            "'SHIPYARD-STAMP-IDENT', '-', 'SHIPYARD-STAMP-END']\n"
            "sys.stdout.buffer.write(('\\0'.join(fields) + '\\0').encode())\n",
            encoding="utf-8",
        )
        stamper.chmod(0o755)
        self.environment = {
            **os.environ,
            "SHIPYARD_GITHUB_APP_TOKEN_HELPER": str(self.helper),
            "SHIPYARD_GITHUB_APP_CACHE_DIR": str(self.root / "cache"),
            "SHIPYARD_GHAPP_GH_BINARY": str(self.gh),
            "SHIPYARD_GHAPP_PYTHON_BINARY": sys.executable,
            "SHIPYARD_GHAPP_GUARDS_DIR": str(self.root / "guards"),
            "HELPER_LOG": str(self.helper_log),
            "GH_LOG": str(self.gh_log),
            "GH_ENV_LOG": str(self.gh_env_log),
            "GUARD_LOG": str(self.guard_log),
            "GH_EXPECTED": str(self.gh),
            "RESOLVER_LOG": str(self.resolver_log),
            "PRIVATE_KEY": str(self.private_key),
        }
        self.environment.pop("GH_TOKEN", None)
        self.environment.pop("GITHUB_TOKEN", None)
        self.environment.pop("GH_HOST", None)
        # The wrapper stamps the session and provider it finds in these, so a
        # test run inside a Claude or Codex session (every agent's) would
        # stamp that session's identity instead of the fixture's.
        for name in AMBIENT_IDENTITY:
            self.environment.pop(name, None)
        self.write_resolver_context()

    def tearDown(self) -> None:
        self.temporary.cleanup()

    def run_wrapper(
        self, *args: str, timeout: float | None = None
    ) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [str(self.wrapper), *args],
            cwd=self.root,
            env=self.environment,
            text=True,
            capture_output=True,
            check=False,
            timeout=timeout,
        )

    def install_identity_stubs(self, uid: int, *, stat_uid: int | None = None) -> None:
        fake_id = self.root / "id"
        fake_id.write_text(
            "#!/bin/sh\nprintf '%s\\n' \"$GHAPP_TEST_UID\"\n",
            encoding="utf-8",
        )
        fake_id.chmod(0o755)
        fake_stat = self.root / "stat"
        fake_stat.write_text(
            "#!/usr/bin/env python3\n"
            "import os, pathlib, sys\n"
            "path = pathlib.Path(sys.argv[-1])\n"
            "format = sys.argv[2]\n"
            "if format == '%u' and path.name.startswith('shipyard-ghapp'):\n"
            "    print(os.environ.get('GHAPP_TEST_STAT_UID', os.stat(path).st_uid))\n"
            "elif format in ('%m', '%Y'):\n"
            "    print(int(path.stat().st_mtime))\n"
            "else:\n"
            "    print(os.stat(path).st_uid)\n",
            encoding="utf-8",
        )
        fake_stat.chmod(0o755)
        self.wrapper.write_text(
            self.wrapper.read_text(encoding="utf-8")
            .replace("/usr/bin/id", str(fake_id))
            .replace("/usr/bin/stat", str(fake_stat)),
            encoding="utf-8",
        )
        self.wrapper.chmod(0o755)
        self.environment["GHAPP_TEST_UID"] = str(uid)
        self.environment["GHAPP_TEST_STAT_UID"] = str(
            uid if stat_uid is None else stat_uid
        )

    def write_resolver_context(self, **overrides: object) -> None:
        payload: dict[str, object] = {
            "schema_version": 1,
            "mode": "shipyard",
            "global_dir": str(self.root / "governed global"),
        }
        payload.update(overrides)
        self.resolver_context.write_text(
            json.dumps(payload, separators=(",", ":")) + "\n",
            encoding="utf-8",
        )
        self.resolver_context.chmod(0o600)

    def install_generation_wrapper(self, *, sibling_stamper: bool = True) -> list[Path]:
        home = self.root / "home"
        local = home / ".local"
        share = local / "share"
        shipyard = share / "shipyard"
        generation_store = shipyard / "auth-generations"
        generation = generation_store / ("a" * 64)
        generation.mkdir(parents=True)
        for ancestor in (home, local, share):
            ancestor.chmod(0o755)
        for private_dir in (shipyard, generation_store, generation):
            private_dir.chmod(0o700)

        generation_wrapper = generation / "ghapp"
        generation_wrapper.write_bytes(WRAPPER.read_bytes())
        generation_helper = generation / "shipyard-github-app-token"
        generation_helper.write_bytes(self.helper.read_bytes())
        generation_binary = generation / "shipyard"
        generation_binary.write_bytes(self.shipyard.read_bytes())
        generation_close_guard = generation / "pr-close-guard"
        generation_close_guard.write_bytes((self.root / "guards/pr-close-guard").read_bytes())
        executables = [generation_wrapper, generation_helper, generation_binary, generation_close_guard]
        if sibling_stamper:
            generation_stamper = generation / "verdict-session-stamp"
            generation_stamper.write_bytes(WRAPPER.with_name("ghapp_verdict_session_stamp.py").read_bytes())
            (generation / "generation.manifest").write_text(
                "stamper_sha256=" + hashlib.sha256(generation_stamper.read_bytes()).hexdigest() + "\n",
                encoding="utf-8",
            )
            executables.append(generation_stamper)
        else:
            # What an installer that predates the sibling-stamper contract
            # writes: no stamper member and no stamper keys in the manifest.
            (generation / "generation.manifest").write_text("schema_version=1\n", encoding="utf-8")
        for executable in executables:
            executable.chmod(0o700)
        context = generation / "ghapp.shipyard-context.json"
        context.write_text(
            json.dumps(
                {
                    "schema_version": 2,
                    "mode": "shipyard",
                    "global_dir": str(self.root / "governed global"),
                    "authority_identity": "b" * 64,
                    "generation_id": "a" * 64,
                },
                separators=(",", ":"),
            )
            + "\n",
            encoding="utf-8",
        )
        context.chmod(0o600)

        self.wrapper.unlink()
        self.wrapper.symlink_to(generation_wrapper)
        self.environment["HOME"] = str(home)
        return [home, local, share, shipyard, generation_store, generation]

    def install_public_trampoline(self) -> tuple[Path, Path, Path]:
        self.install_generation_wrapper()
        selected_wrapper = Path(os.readlink(self.wrapper))
        home = Path(self.environment["HOME"])
        public_bin = home / ".local/bin"
        public_bin.mkdir()
        public_bin.chmod(0o755)
        public_wrapper = public_bin / "ghapp"
        public_wrapper.write_bytes(WRAPPER.read_bytes())
        public_wrapper.chmod(0o700)
        selector = public_wrapper.with_name("ghapp.shipyard-generation")
        selector.symlink_to(selected_wrapper)
        self.wrapper = public_wrapper
        return public_wrapper, selector, selected_wrapper

    def test_public_trampoline_selects_safe_immutable_generation(self) -> None:
        _, _, selected_wrapper = self.install_public_trampoline()

        result = self.run_wrapper("token", "--repo", "danielraffel/Shipyard")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.wrapper.is_symlink())
        self.assertTrue(selected_wrapper.is_file())

    def test_generation_from_pre_stamper_installer_still_authenticates(self) -> None:
        # An older installer selects a generation around this wrapper without
        # the sibling stamper. Refusing it cut every GitHub call on the host.
        self.install_generation_wrapper(sibling_stamper=False)
        generation = Path(os.readlink(self.wrapper)).parent
        self.assertFalse((generation / "verdict-session-stamp").exists())

        result = self.run_wrapper("token", "--repo", "danielraffel/Shipyard")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("malformed or unsafe", result.stderr)

    def test_generation_declaring_stamper_without_member_is_refused(self) -> None:
        self.install_generation_wrapper()
        generation = Path(os.readlink(self.wrapper)).parent
        (generation / "verdict-session-stamp").unlink()

        result = self.run_wrapper("token", "--repo", "danielraffel/Shipyard")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("installed generation member is malformed or unsafe", result.stderr)

    def test_generation_with_undeclared_stamper_member_is_refused(self) -> None:
        self.install_generation_wrapper(sibling_stamper=False)
        generation = Path(os.readlink(self.wrapper)).parent
        stray = generation / "verdict-session-stamp"
        stray.write_bytes(WRAPPER.with_name("ghapp_verdict_session_stamp.py").read_bytes())
        stray.chmod(0o700)

        result = self.run_wrapper("token", "--repo", "danielraffel/Shipyard")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("stamper is not declared by its manifest", result.stderr)

    def test_generation_without_manifest_is_refused(self) -> None:
        self.install_generation_wrapper(sibling_stamper=False)
        generation = Path(os.readlink(self.wrapper)).parent
        (generation / "generation.manifest").unlink()

        result = self.run_wrapper("token", "--repo", "danielraffel/Shipyard")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("installed generation manifest is malformed or unsafe", result.stderr)

    def test_public_trampoline_rejects_missing_selector(self) -> None:
        _, selector, _ = self.install_public_trampoline()
        selector.unlink()

        result = self.run_wrapper("token", "--repo", "danielraffel/Shipyard")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("generation selector is missing or unsafe", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_public_trampoline_rejects_non_symlink_selector(self) -> None:
        _, selector, selected_wrapper = self.install_public_trampoline()
        selector.unlink()
        selector.write_text(str(selected_wrapper), encoding="utf-8")

        result = self.run_wrapper("token", "--repo", "danielraffel/Shipyard")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("generation selector is missing or unsafe", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_public_trampoline_rejects_selector_outside_private_store(self) -> None:
        _, selector, _ = self.install_public_trampoline()
        outside = self.root / ("f" * 64) / "ghapp"
        outside.parent.mkdir()
        outside.write_bytes(WRAPPER.read_bytes())
        outside.chmod(0o700)
        selector.unlink()
        selector.symlink_to(outside)

        result = self.run_wrapper("token", "--repo", "danielraffel/Shipyard")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("selector escapes the private store", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_generation_wrapper_accepts_safe_public_ancestors(self) -> None:
        self.install_generation_wrapper()

        result = self.run_wrapper(
            "token", "--repo", "danielraffel/Shipyard"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('"kind":"github-app-installation"', result.stdout)

    def test_generation_uses_its_paired_stamper_with_conflicting_shared_guard(self) -> None:
        self.install_generation_wrapper()
        shared = self.root / "guards/verdict-session-stamp"
        shared.write_text("#!/bin/sh\nexit 43\n", encoding="utf-8")
        self.environment["SHIPYARD_GHAPP_GUARDS_DIR"] = str(self.root / "guards")
        result = self.run_wrapper("api", "repos/owner/repo/issues/5/comments", "-f", "body=note")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("shipyard-identity:", self.gh_log.read_text())
        paired = self.wrapper.resolve().parent / "verdict-session-stamp"
        paired.write_text("#!/bin/sh\nexit 44\n", encoding="utf-8")
        result = self.run_wrapper("api", "repos/owner/repo/issues/5/comments", "-f", "body=note")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not paired", result.stderr)

    def test_selector_rollback_retains_the_shared_stamper_for_an_older_generation(self) -> None:
        _, selector, selected_wrapper = self.install_public_trampoline()
        self.use_real_stamper()
        old_generation = selected_wrapper.parent.parent / ("b" * 64)
        old_generation.mkdir(mode=0o700)
        old_wrapper = old_generation / "ghapp"
        old_wrapper.write_text(
            "#!/bin/bash\nset -e\n"
            "IFS= read -r -d '' protocol < <(\"$SHIPYARD_GHAPP_GUARDS_DIR/verdict-session-stamp\" \"$@\")\n"
            "[[ \"$protocol\" == SHIPYARD-STAMP-V2 ]]\n"
            "printf '%s\\n' \"$protocol\"\n",
            encoding="utf-8",
        )
        old_wrapper.chmod(0o700)
        selector.unlink()
        selector.symlink_to(old_wrapper)
        result = self.run_wrapper("api", "repos/owner/repo/issues/5/comments",
                                  "-f", "body=note")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "SHIPYARD-STAMP-V2\n")

    def test_generation_wrapper_accepts_gnu_stat_fallback(self) -> None:
        self.install_generation_wrapper()
        generation_wrapper = self.wrapper.resolve()
        gnu_stat = shutil.which("gstat")
        native_is_gnu = subprocess.run(
            ["/usr/bin/stat", "--version"],
            text=True,
            capture_output=True,
            check=False,
        ).returncode == 0
        if not native_is_gnu:
            if gnu_stat is None:
                self.skipTest("GNU stat is unavailable on this BSD-stat host")
            generation_wrapper.write_text(
                generation_wrapper.read_text(encoding="utf-8").replace(
                    "/usr/bin/stat", gnu_stat
                ),
                encoding="utf-8",
            )
            generation_wrapper.chmod(0o700)

        result = self.run_wrapper(
            "token", "--repo", "danielraffel/Shipyard"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('"kind":"github-app-installation"', result.stdout)

    def test_generation_wrapper_binds_the_file_opened_before_selector_swap(self) -> None:
        self.install_generation_wrapper()
        generation_a = self.wrapper.resolve().parent
        generation_b = generation_a.parent / ("b" * 64)
        shutil.copytree(generation_a, generation_b)
        context_b = generation_b / "ghapp.shipyard-context.json"
        payload = json.loads(context_b.read_text(encoding="utf-8"))
        payload["generation_id"] = "b" * 64
        context_b.write_text(
            json.dumps(payload, separators=(",", ":")) + "\n",
            encoding="utf-8",
        )
        context_b.chmod(0o600)
        for generation, marker in ((generation_a, "A"), (generation_b, "B")):
            binary = generation / "shipyard"
            binary.write_text(
                binary.read_text(encoding="utf-8").replace(
                    "log.write(' '.join(sys.argv[1:]) + '\\n')",
                    f"log.write('{marker} ' + ' '.join(sys.argv[1:]) + '\\n')",
                    1,
                ),
                encoding="utf-8",
            )
            binary.chmod(0o700)
        started = self.root / "wrapper-opened"
        release = self.root / "release-wrapper"
        self.environment["SHIPYARD_TEST_RACE_STARTED"] = str(started)
        self.environment["SHIPYARD_TEST_RACE_RELEASE"] = str(release)
        blocker = (
            '/usr/bin/touch "$SHIPYARD_TEST_RACE_STARTED"\n'
            'while [[ ! -e "$SHIPYARD_TEST_RACE_RELEASE" ]]; do '
            "/bin/sleep 0.01; done\n"
        )
        original = generation_a.joinpath("ghapp").read_text(encoding="utf-8")

        def run_race(wrapper_text: str) -> subprocess.CompletedProcess[str]:
            generation_a.joinpath("ghapp").write_text(
                wrapper_text.replace("set -euo pipefail\n", f"set -euo pipefail\n{blocker}", 1),
                encoding="utf-8",
            )
            generation_a.joinpath("ghapp").chmod(0o700)
            self.wrapper.unlink()
            self.wrapper.symlink_to(generation_a / "ghapp")
            started.unlink(missing_ok=True)
            release.unlink(missing_ok=True)
            process = subprocess.Popen(
                [str(self.wrapper), "pr", "view", "--repo", "danielraffel/Shipyard"],
                cwd=self.root,
                env=self.environment,
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
            deadline = time.monotonic() + 5
            while not started.exists() and process.poll() is None:
                if time.monotonic() >= deadline:
                    process.kill()
                    self.fail("wrapper did not reach the selector race boundary")
                time.sleep(0.01)
            next_selector = self.wrapper.with_name("ghapp.next")
            next_selector.symlink_to(generation_b / "ghapp")
            os.replace(next_selector, self.wrapper)
            release.touch()
            stdout, stderr = process.communicate(timeout=5)
            return subprocess.CompletedProcess(
                process.args, process.returncode, stdout, stderr
            )

        result = run_race(original)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(
            self.resolver_log.read_text(encoding="utf-8").startswith("A "),
            "running wrapper did not retain its opened generation",
        )

        self.resolver_log.unlink()
        selector_reread = original.replace(
            'if [[ -z "$opened_wrapper_path" || ! -f "$opened_wrapper_path" || \\\n',
            'opened_wrapper_path="$(/usr/bin/readlink "$public_wrapper_path")"\n'
            'if [[ -z "$opened_wrapper_path" || ! -f "$opened_wrapper_path" || \\\n',
            1,
        )
        self.assertNotEqual(selector_reread, original, "mutation control did not apply")
        mutation = run_race(selector_reread)
        self.assertEqual(mutation.returncode, 0, mutation.stderr)
        self.assertTrue(
            self.resolver_log.read_text(encoding="utf-8").startswith("B "),
            "selector-reread mutation did not reproduce mixed-generation binding",
        )

    def test_generation_wrapper_rejects_writable_ancestor_chain(self) -> None:
        ancestors = self.install_generation_wrapper()
        for ancestor in ancestors:
            with self.subTest(ancestor=ancestor):
                original_mode = ancestor.stat().st_mode & 0o777
                ancestor.chmod(0o733)
                result = self.run_wrapper(
                    "token", "--repo", "danielraffel/Shipyard"
                )
                ancestor.chmod(original_mode)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("malformed or unsafe", result.stderr)
                self.assertFalse(self.helper_log.exists())

    def test_generation_wrapper_rejects_symlinked_ancestor_chain(self) -> None:
        ancestors = self.install_generation_wrapper()
        for index in range(len(ancestors) - 1, -1, -1):
            ancestor = ancestors[index]
            with self.subTest(ancestor=ancestor):
                real_ancestor = ancestor.with_name(f"{ancestor.name}-real")
                ancestor.rename(real_ancestor)
                ancestor.symlink_to(real_ancestor)
                result = self.run_wrapper(
                    "token", "--repo", "danielraffel/Shipyard"
                )
                ancestor.unlink()
                real_ancestor.rename(ancestor)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("malformed or unsafe", result.stderr)
                self.assertFalse(self.helper_log.exists())

    def test_token_mode_preserves_json_helper_contract(self) -> None:
        result = self.run_wrapper("token", "--repo", "danielraffel/Shipyard")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('"kind":"github-app-installation"', result.stdout)
        self.assertIn("--repo danielraffel/Shipyard", self.helper_log.read_text())
        self.assertIn("--api-url https://api.github.com", self.helper_log.read_text())
        self.assertFalse(self.resolver_log.exists())

    def test_token_mode_preserves_explicit_no_disk_cache(self) -> None:
        self.environment["SHIPYARD_GITHUB_APP_CACHE_DIR"] = ""

        result = self.run_wrapper("token", "--repo", "danielraffel/Shipyard")

        self.assertEqual(result.returncode, 0, result.stderr)
        helper_args = self.helper_log.read_text()
        self.assertNotIn("--cache-dir", helper_args)
        self.assertIn("--repo danielraffel/Shipyard", helper_args)

    def install_env_probe_gh(self, dump: Path) -> None:
        """Install a native-gh stand-in that reports what a same-user process
        could see of it: its environment (read from outside with ps) and the
        credential directory it was handed."""
        self.gh.write_text(
            f"#!{sys.executable}\n"
            "import json, os, subprocess, sys\n"
            "config = os.environ.get('GH_CONFIG_DIR', '')\n"
            "hosts = os.path.join(config, 'hosts.yml')\n"
            "settings = os.path.join(config, 'config.yml')\n"
            "def mode(path):\n"
            "    return oct(os.stat(path).st_mode & 0o777) if os.path.exists(path) else None\n"
            "def observed(pid):\n"
            "    proc = f'/proc/{pid}/environ'\n"
            "    if os.path.exists(proc):\n"
            "        return open(proc, 'rb').read().replace(b'\\0', b'\\n').decode()\n"
            "    return subprocess.run(['/bin/ps', '-Eww', '-o', 'command=', '-p', str(pid)],\n"
            "                          capture_output=True, text=True).stdout\n"
            "state = {\n"
            "    'config': config, 'dir_mode': mode(config), 'file_mode': mode(hosts),\n"
            "    'file': open(hosts).read() if os.path.exists(hosts) else '',\n"
            "    'settings_mode': mode(settings),\n"
            "    'settings': open(settings).read() if os.path.exists(settings) else '',\n"
            "    'environ': observed(os.getpid()),\n"
            "}\n"
            "json.dump(state, open(os.environ['GH_DUMP'], 'w'))\n"
            "print(os.environ.get('GH_PROBE_OUT', 'ok'))\n",
            encoding="utf-8",
        )
        self.gh.chmod(0o755)
        self.environment["GH_DUMP"] = str(dump)
        self.environment["GH_REPO"] = "owner/repo"
        self.environment["APP_TOKEN_TEST_CANARY"] = "canary_value_7f3a"

    def assert_credentials_hidden_from_environment(self, state: dict) -> None:
        self.assertIn("canary_value_7f3a", state["environ"])
        self.assertNotIn("ghs_private_fixture", state["environ"])
        self.assertIn("ghs_private_fixture", state["file"])
        self.assertEqual(state["dir_mode"], "0o700")
        self.assertEqual(state["file_mode"], "0o600")
        self.assertFalse(
            Path(state["config"]).exists(), "credential directory must be removed"
        )

    def test_app_token_is_never_in_a_process_environment(self) -> None:
        # While native gh runs, another process of the same user can read its
        # environment. The fixture is a non-system interpreter (macOS hides the
        # environment of system binaries, which would blind this test) and has
        # its own environment read from outside by ps, as such a process would.
        # The token must not be in it; it reaches gh through a private config
        # directory that is gone afterwards. The canary proves the instrument
        # can see an environment variable at all.
        dump = self.root / "gh-observed.json"
        self.install_env_probe_gh(dump)
        endpoint = "repos/o/r/issues/5/comments"
        cases = [
            ["api", endpoint],
            ["api", "graphql", "-f", "query=query{viewer{login}}"],
            ["pr", "view", "7", "--repo", "danielraffel/Shipyard"],
            ["run", "view", "5", "--log-failed", "--repo", "owner/repo"],
        ]
        for args in cases:
            with self.subTest(args=args):
                dump.unlink(missing_ok=True)
                result = self.run_wrapper(*args, timeout=30)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assert_credentials_hidden_from_environment(
                    json.loads(dump.read_text(encoding="utf-8"))
                )

    def test_per_call_config_directory_is_under_private_parent(self) -> None:
        tmp = self.root / "tmp"
        tmp.mkdir()
        self.environment["TMPDIR"] = str(tmp)
        observed = self.root / "gh-config-path"
        self.gh.write_text(
            f"#!{sys.executable}\n"
            f"from pathlib import Path\nPath({str(observed)!r}).write_text(__import__('os').environ['GH_CONFIG_DIR'])\n",
            encoding="utf-8",
        )
        self.gh.chmod(0o755)
        result = self.run_wrapper("pr", "view", "7", "--repo", "owner/repo")
        self.assertEqual(result.returncode, 0, result.stderr)
        private = tmp / f"shipyard-ghapp-{os.getuid()}"
        self.assertEqual(Path(observed.read_text(encoding="utf-8")).parent, private)
        self.assertEqual(private.stat().st_mode & 0o777, 0o700)
        self.assertEqual(private.stat().st_uid, os.getuid())

    def test_different_uids_get_different_private_parents(self) -> None:
        tmp = self.root / "tmp"
        tmp.mkdir()
        self.environment["TMPDIR"] = str(tmp)
        observed = self.root / "gh-config-path"
        self.gh.write_text(
            f"#!{sys.executable}\n"
            f"from pathlib import Path\nPath({str(observed)!r}).write_text(__import__('os').environ['GH_CONFIG_DIR'])\n",
            encoding="utf-8",
        )
        self.gh.chmod(0o755)

        self.install_identity_stubs(4101)
        first = self.run_wrapper("pr", "view", "7", "--repo", "owner/repo")
        self.assertEqual(first.returncode, 0, first.stderr)
        first_parent = Path(observed.read_text(encoding="utf-8")).parent

        self.install_identity_stubs(4102)
        second = self.run_wrapper("pr", "view", "7", "--repo", "owner/repo")
        self.assertEqual(second.returncode, 0, second.stderr)
        second_parent = Path(observed.read_text(encoding="utf-8")).parent

        self.assertEqual(first_parent, tmp / "shipyard-ghapp-4101")
        self.assertEqual(second_parent, tmp / "shipyard-ghapp-4102")
        self.assertNotEqual(first_parent, second_parent)

    def test_foreign_private_parent_is_refused_without_touching_other_uid(self) -> None:
        tmp = self.root / "tmp"
        tmp.mkdir()
        self.environment["TMPDIR"] = str(tmp)
        self.install_identity_stubs(4101, stat_uid=4102)
        foreign = tmp / "shipyard-ghapp-4102"
        foreign.mkdir(mode=0o700)
        marker = foreign / "marker"
        marker.write_text("keep", encoding="utf-8")

        result = self.run_wrapper("pr", "view", "7", "--repo", "owner/repo")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("private temporary directory is not owned", result.stderr)
        self.assertFalse(self.gh_log.exists(), "native gh must not run")
        self.assertEqual(marker.read_text(encoding="utf-8"), "keep")

    def test_private_parent_and_legacy_stamp_use_gnu_stat_fallback(self) -> None:
        gnu_stat = shutil.which("gstat")
        native_is_gnu = subprocess.run(
            ["/usr/bin/stat", "--version"],
            text=True,
            capture_output=True,
            check=False,
        ).returncode == 0
        if not native_is_gnu and gnu_stat is None:
            self.skipTest("GNU stat is unavailable on this BSD-stat host")
        if not native_is_gnu:
            self.wrapper.write_text(
                self.wrapper.read_text(encoding="utf-8").replace(
                    "/usr/bin/stat", gnu_stat
                ),
                encoding="utf-8",
            )
            self.wrapper.chmod(0o755)

        tmp = self.root / "tmp"
        tmp.mkdir()
        private = tmp / f"shipyard-ghapp-{os.getuid()}"
        private.mkdir(mode=0o700)
        stamp = private / ".legacy-sweep"
        stamp.write_text("", encoding="utf-8")
        legacy = tmp / "shipyard-ghapp-gh.LEGACY1"
        legacy.mkdir(mode=0o700)
        old = time.time() - 3 * 3600
        os.utime(legacy, (old, old))
        self.environment["TMPDIR"] = str(tmp)

        result = self.run_wrapper("pr", "view", "7", "--repo", "owner/repo")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(
            legacy.exists(),
            "a recent legacy-sweep stamp must be read with GNU stat and suppress the sweep",
        )

    def test_symlinked_private_parent_is_refused(self) -> None:
        tmp = self.root / "tmp"
        tmp.mkdir()
        target = self.root / "elsewhere"
        target.mkdir()
        (tmp / f"shipyard-ghapp-{os.getuid()}").symlink_to(
            target, target_is_directory=True
        )
        self.environment["TMPDIR"] = str(tmp)
        result = self.run_wrapper("pr", "view", "7", "--repo", "owner/repo")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("private temporary directory", result.stderr)
        self.assertFalse(self.gh_log.exists(), "native gh must not run")

    def test_a_signal_stops_native_gh_removes_the_token_and_is_re_raised(self) -> None:
        # Native gh is a child of the wrapper so the credential directory can be
        # removed; every signal that ends the wrapper must stop gh, remove the
        # token, and reach the caller as the same signal death.
        signal_cases = (
            ("pr-view", ["pr", "view", "7", "--repo", "danielraffel/Shipyard"]),
            ("api", ["api", "repos/o/r/issues/5/comments"]),
            ("release-upload", None),
            (
                "sanitized-run",
                ["run", "view", "5", "--log-failed", "--repo", "owner/repo"],
            ),
        )
        for sig in (signal.SIGINT, signal.SIGQUIT, signal.SIGTERM, signal.SIGHUP):
            for case_name, case_args in signal_cases:
                with self.subTest(signal=sig.name, args=case_name):
                    if case_args is None:
                        asset = self.root / "signal-upload.pkg"
                        asset.write_bytes(b"pkg fixture")
                        args = [
                            "release", "upload", "v0.1.0", str(asset),
                            "--repo", "owner/repo",
                        ]
                    else:
                        args = case_args
                    started = self.root / f"gh-started-{sig.name}-{case_name}"
                    self.gh.write_text(
                        f"#!{sys.executable}\n"
                        "import os, time\n"
                        f"open({str(started)!r}, 'w').write(os.environ['GH_CONFIG_DIR'])\n"
                        "time.sleep(60)\n",
                        encoding="utf-8",
                    )
                    self.gh.chmod(0o755)
                    self.environment["GH_REPO"] = "owner/repo"
                    process = subprocess.Popen(
                        [str(self.wrapper), *args],
                        cwd=self.root, env=self.environment, text=True,
                        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                        preexec_fn=lambda: [
                            signal.signal(n, signal.SIG_DFL)
                            for n in (signal.SIGINT, signal.SIGQUIT)
                        ],
                    )
                    try:
                        deadline = time.monotonic() + 20
                        while not started.exists() and time.monotonic() < deadline:
                            time.sleep(0.05)
                        self.assertTrue(started.exists(), "native gh never started")
                        config = Path(started.read_text(encoding="utf-8"))
                        self.assertTrue(config.is_dir())
                        process.send_signal(sig)
                        process.communicate(timeout=15)
                    finally:
                        if process.poll() is None:
                            process.kill()
                            process.communicate()
                    self.assertFalse(config.exists(), "credential directory must be removed")
                    if sig != signal.SIGQUIT:
                        self.assertEqual(process.returncode, -sig.value)
                    else:
                        # SIGQUIT is a core-dump signal. A hosted Linux runner
                        # returned 143 (the forwarded TERM's status) instead of
                        # a signal death, so only the properties that matter
                        # for the credential are pinned for it: the process
                        # ended and the directory is gone (checked above).
                        self.assertIsNotNone(process.returncode)

    def test_private_config_is_marked_migrated_so_gh_never_calls_user(self) -> None:
        # Older gh (2.94) migrates an unversioned config on load by calling
        # /user with the stored token. An App installation token cannot answer
        # /user, so every call failed on hosts with that gh. The private
        # directory must declare the migrated format, and that file carries no
        # token.
        dump = self.root / "gh-observed.json"
        self.install_env_probe_gh(dump)
        result = self.run_wrapper("pr", "view", "7", "--repo", "danielraffel/Shipyard", timeout=30)
        self.assertEqual(result.returncode, 0, result.stderr)
        state = json.loads(dump.read_text(encoding="utf-8"))
        self.assertRegex(state["settings"], r'(?m)^version: "1"$')
        self.assertNotIn("ghs_private_fixture", state["settings"])
        self.assertEqual(state["settings_mode"], "0o600")
        self.assertFalse(Path(state["config"]).exists(), "credential directory must be removed")

    def test_native_gh_reads_the_private_credential_file(self) -> None:
        # The fixtures above read hosts.yml themselves; this one asks the real
        # gh, so the file format the wrapper writes is proven to be one gh
        # accepts. `auth token` prints the stored token without any network.
        real_gh = next(
            (c for c in ("/opt/homebrew/bin/gh", "/usr/local/bin/gh", "/usr/bin/gh")
             if os.access(c, os.X_OK)),
            None,
        )
        if real_gh is None:
            self.skipTest("no native gh installed")
        self.gh.write_text(
            f"#!/bin/sh\nexec {real_gh} auth token\n", encoding="utf-8"
        )
        self.gh.chmod(0o755)
        result = self.run_wrapper("pr", "view", "7", "--repo", "danielraffel/Shipyard", timeout=30)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "ghs_private_fixture")

    def test_guard_sees_no_token_in_its_environment_and_refusal_cleans_up(self) -> None:
        # A guard refusal exits after the token is written for gh; the private
        # directory must go with the wrapper. The guard records its own
        # GH_CONFIG_DIR, so the check is on that exact path and not on a glob
        # another concurrent ghapp call could disturb.
        seen = self.root / "guard-env.json"
        (self.root / "guards" / "pr-close-guard").write_text(
            f"#!{sys.executable}\n"
            "import json, os\n"
            f"open({str(seen)!r}, 'w').write(json.dumps(dict(os.environ)))\n"
            "raise SystemExit(1)\n",
            encoding="utf-8",
        )
        result = self.run_wrapper("pr", "view", "7", "--repo", "danielraffel/Shipyard")
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(self.helper_log.exists(), "the token was minted")
        self.assertFalse(self.gh_log.exists(), "gh must not run")
        environment = json.loads(seen.read_text(encoding="utf-8"))
        self.assertNotIn("ghs_private_fixture", json.dumps(environment))
        self.assertNotIn("GH_TOKEN", environment)
        self.assertIn("GH_CONFIG_DIR", environment)
        self.assertFalse(
            Path(environment["GH_CONFIG_DIR"]).exists(), "credential directory must be removed"
        )

    def test_pr_create_and_release_upload_keep_the_token_out_of_every_environment(self) -> None:
        dump = self.root / "gh-observed.json"
        self.install_env_probe_gh(dump)
        self.environment["GH_PROBE_OUT"] = "https://github.com/owner/repo/pull/77"
        result = self.run_wrapper(
            "pr", "create", "--title", "x", "--body", "y", "--repo", "owner/repo"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_credentials_hidden_from_environment(
            json.loads(dump.read_text(encoding="utf-8"))
        )
        self.assertTrue(self.owner_register_calls(), "owner register must have run")
        resolver_env = Path(str(self.resolver_log) + ".env")
        self.assertNotIn("ghs_private_fixture", resolver_env.read_text(encoding="utf-8"))

        dump.unlink()
        package = self.root / "asset.pkg"
        package.write_bytes(b"pkg")
        self.environment.pop("GH_REPO")
        result = self.run_wrapper(
            "release", "upload", "v0.1.0", str(package), "--repo", "Generous-Corp/forge-sequencer"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_credentials_hidden_from_environment(
            json.loads(dump.read_text(encoding="utf-8"))
        )

    def test_stale_credential_directories_are_swept_at_startup(self) -> None:
        tmp = self.root / "tmp"
        tmp.mkdir()
        self.environment["TMPDIR"] = str(tmp)
        private = tmp / f"shipyard-ghapp-{os.getuid()}"
        private.mkdir(mode=0o700)
        stale = private / "shipyard-ghapp-gh.STALE1"
        fresh = private / "shipyard-ghapp-gh.FRESH1"
        legacy_parent = tmp / "shipyard-ghapp"
        legacy_parent.mkdir(mode=0o700)
        (legacy_parent / ".legacy-sweep").write_text("", encoding="utf-8")
        legacy = tmp / "shipyard-ghapp-gh.LEGACY1"
        nested = tmp / "unrelated"
        nested.mkdir()
        nested_old = nested / "shipyard-ghapp-gh.NESTED"
        for directory in (stale, fresh):
            directory.mkdir(mode=0o700)
            (directory / "hosts.yml").write_text("x", encoding="utf-8")
        legacy.mkdir(mode=0o700)
        nested_old.mkdir(mode=0o700)
        old = time.time() - 3 * 3600
        for directory in (stale, legacy, nested_old):
            os.utime(directory, (old, old))
        result = self.run_wrapper("pr", "view", "7", "--repo", "danielraffel/Shipyard")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(stale.exists(), "an hour-old directory must be swept")
        self.assertFalse(legacy.exists(), "an old pre-parent directory must be swept")
        self.assertTrue(legacy_parent.is_dir(), "the old shared parent must remain for older wrappers")
        self.assertTrue(fresh.exists(), "a recent directory may belong to a live call")
        self.assertTrue(nested_old.exists(), "the sweep must not walk unrelated TMPDIR entries")
        self.assertEqual(
            [p for p in private.glob("shipyard-ghapp-gh.*") if p != fresh], []
        )

    def test_active_legacy_parent_is_preserved_during_cleanup(self) -> None:
        tmp = self.root / "tmp"
        tmp.mkdir()
        self.environment["TMPDIR"] = str(tmp)
        private = tmp / f"shipyard-ghapp-{os.getuid()}"
        private.mkdir(mode=0o700)
        legacy_parent = tmp / "shipyard-ghapp"
        legacy_parent.mkdir(mode=0o700)
        active = legacy_parent / "shipyard-ghapp-gh.ACTIVE1"
        active.mkdir(mode=0o700)
        (active / "hosts.yml").write_text("active", encoding="utf-8")

        result = self.run_wrapper("pr", "view", "7", "--repo", "danielraffel/Shipyard")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(legacy_parent.is_dir())
        self.assertEqual((active / "hosts.yml").read_text(encoding="utf-8"), "active")

    def test_a_token_of_an_unexpected_shape_is_refused_before_it_is_written(self) -> None:
        text = self.helper.read_text(encoding="utf-8")
        self.helper.write_text(
            text.replace("ghs_private_fixture", "ghs_bad-token:x"), encoding="utf-8"
        )
        result = self.run_wrapper("pr", "view", "7", "--repo", "danielraffel/Shipyard")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unexpected shape", result.stderr)
        self.assertFalse(self.gh_log.exists())

    def test_api_help_runs_without_inputs_or_app_token(self) -> None:
        self.gh.write_text(
            f"#!{sys.executable}\n"
            "import json, os, sys\n"
            "with open(os.environ['GH_LOG'], 'w') as log:\n"
            "    json.dump(sys.argv[1:], log)\n"
            "tokens = {k: os.environ[k] for k in ('GH_TOKEN', 'GITHUB_TOKEN',\n"
            "          'GH_ENTERPRISE_TOKEN', 'GITHUB_ENTERPRISE_TOKEN') if k in os.environ}\n"
            "with open(os.environ['GH_ENV_LOG'], 'w') as log:\n"
            "    json.dump(tokens, log)\n"
            "for arg in sys.argv[2:]:\n"
            "    if arg in ('--paginate=invalid', '--help=TrUe', '--help='):\n"
            "        sys.exit('invalid boolean: ' + arg)\n"
            "cfg = os.path.join(os.environ.get('GH_CONFIG_DIR', ''), 'hosts.yml')\n"
            "has_token = os.path.isfile(cfg) and 'ghs_private_fixture' in open(cfg).read()\n"
            "print('authenticated API' if has_token or tokens else 'API help')\n",
            encoding="utf-8",
        )
        self.environment.update(dict.fromkeys(
            ("GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"),
            "ambient_fixture",
        ))
        endpoint = "repos/o/r/issues/5/comments"
        cases = [
            (["--help"], "", False),
            (["-h", "graphql", "--input", "absent file.json"], "", False),
            ([endpoint, "-F", "body=@absent file.txt", "--help"], "", False),
            ([endpoint, "--help=false", "--help=true"], "", False),
            ([endpoint, "--help=true", "--help=false"], "", True),
            ([endpoint, "--help=false", "--help=T"], "", False),
            ([endpoint, "-h", "--help=0"], "", True),
            ([endpoint, "--help=T", "--", "--help=false"], "", False),
            ([endpoint, "--jq=-h"], "", True),
            ([endpoint, "--help", "--paginate=invalid"], "--paginate=invalid", False),
            ([endpoint, "--help=TrUe", "--help=false"], "--help=TrUe", False),
            ([endpoint, "--help=", "-h"], "--help=", False),
        ]
        cases.extend(([endpoint, f"--help={value}"], "", False)
                     for value in ("1", "t", "T", "true", "TRUE", "True"))
        cases.extend(([endpoint, "--help", f"--help={value}"], "", True)
                     for value in ("0", "f", "F", "false", "FALSE", "False"))
        for args, invalid, authenticated in cases:
            with self.subTest(args=args):
                for log in (self.helper_log, self.guard_log, self.gh_log, self.gh_env_log):
                    log.unlink(missing_ok=True)
                result = self.run_wrapper("api", *args, timeout=20)
                self.assertEqual(result.returncode, int(bool(invalid)), result.stderr)
                self.assertTrue(self.gh_log.is_file(), result.stderr)
                self.assertEqual(json.loads(self.gh_log.read_text()), ["api", *args])
                tokens = json.loads(self.gh_env_log.read_text())
                self.assertEqual(self.helper_log.exists(), authenticated)
                if authenticated:
                    self.assertTrue(self.guard_log.exists())
                    self.assertEqual(tokens, {})
                    self.assertEqual(result.stdout, "authenticated API\n")
                else:
                    self.assertFalse(self.guard_log.exists())
                    self.assertEqual(tokens, {})
                    if invalid:
                        self.assertEqual(result.stderr, f"invalid boolean: {invalid}\n")
                    else:
                        self.assertEqual(result.stdout, "API help\n")

    def test_api_help_still_checks_the_privileged_grammar(self) -> None:
        result = self.run_wrapper("api", "--help=true", "--unknown-option")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("outside privileged grammar", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_api_help_after_end_of_options_does_not_override_operand_validation(self) -> None:
        result = self.run_wrapper("api", "repos/o/r/issues", "--", "--help")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("expected one API endpoint", result.stderr)
        self.assertFalse(self.gh_log.exists())

    def test_api_explicit_false_help_before_endpoint_routes_to_its_repo(self) -> None:
        self.use_real_stamper()
        self.environment["GH_REPO"] = "ambient/wrong"
        args = ("api", "--help=F", "repos/o/r/issues")
        result = self.run_wrapper(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo o/r", self.helper_log.read_text())
        self.assertEqual(self.gh_log.read_text().strip(), " ".join(args))

    def test_api_attached_short_help_stops_before_credentials(self) -> None:
        for flags in (("-h=F",), ("--help", "-h=false"), ("-h=0", "--help=false")):
            with self.subTest(flags=flags):
                result = self.run_wrapper("api", *flags, "repos/o/r/issues")
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assertIn("outside privileged grammar", result.stderr)
                self.assertFalse(self.helper_log.exists())
                self.assertFalse(self.gh_log.exists())

    def test_api_explicit_boolean_read_passes_both_queue_guards(self) -> None:
        self.use_real_stamper()
        for source, name in (("ghapp_queue_removal_guard.py", "queue-removal-guard"),
                             ("ghapp_queue_arm_guard.py", "queue-arm-guard")):
            target = self.root / "guards" / name
            target.write_bytes(WRAPPER.with_name(source).read_bytes())
            target.chmod(0o755)
        args = ("api", "repos/o/r/issues", "--paginate=false", "--include=F")
        result = self.run_wrapper(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.gh_log.read_text().strip(), " ".join(args))

    def test_token_mode_rejects_api_host_override_before_helper(self) -> None:
        self.environment["GITHUB_API_URL"] = "https://attacker.example"

        result = self.run_wrapper(
            "token",
            "--api-url",
            "https://attacker.example",
            "--repo",
            "danielraffel/Shipyard",
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("pinned", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_token_mode_rejects_abbreviated_api_host_override(self) -> None:
        result = self.run_wrapper(
            "token",
            "--api-u",
            "https://attacker.example",
            "--repo",
            "danielraffel/Shipyard",
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("pinned", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_token_mode_ignores_ambient_api_host(self) -> None:
        self.environment["GITHUB_API_URL"] = "https://attacker.example"

        result = self.run_wrapper("token", "--repo", "danielraffel/Shipyard")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--api-url https://api.github.com", self.helper_log.read_text())

    def test_token_mode_rejects_multiple_repo_selectors(self) -> None:
        result = self.run_wrapper(
            "token",
            "--repo",
            "owner/one",
            "--repo",
            "owner/two",
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("exactly one", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_cli_mode_routes_api_endpoint_to_matching_repository(self) -> None:
        result = self.run_wrapper(
            "api",
            "repos/Generous-Corp/pulp/hooks",
            "--jq",
            "length",
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "ok\n")
        helper_args = self.helper_log.read_text()
        self.assertIn("--repo Generous-Corp/pulp", helper_args)
        self.assertIn("--app-id 123456", helper_args)
        self.assertIn(f"--private-key {self.private_key}", helper_args)
        self.assertEqual(
            self.resolver_log.read_text(),
            f"--mode shipyard --global-dir {self.root / 'governed global'} auth helper-argv --wrapper {self.wrapper} --repo Generous-Corp/pulp\n",
        )
        self.assertNotIn("ghs_private_fixture", helper_args)
        self.assertEqual(
            self.gh_log.read_text(),
            "api repos/Generous-Corp/pulp/hooks --jq length\n",
        )

    ESCAPED = "\x1b[36;1mline\x1b[0m\n\x1b]0;title\x07ok\tx\x1b(B\n"
    NEUTRAL = "line\nok\tx\n"

    def use_escaping_gh(self, *, knows_flag: bool = True, status: int = 0) -> None:
        """A native gh that prints escape sequences and may know the flag."""
        help_text = "--allow-escape-sequences" if knows_flag else "--jq"
        self.gh.write_text(
            "#!/bin/sh\n"
            "[ \"$(/usr/bin/sed -n 's/^ *oauth_token: //p' \"${GH_CONFIG_DIR:-/nonexistent}/hosts.yml\" 2>/dev/null)\" = ghs_private_fixture ] || exit 92\n"
            # Like native gh, the help keeps writing after the matching line,
            # far past a pipe buffer: a reader that stops at the first match
            # makes this writer die of SIGPIPE.
            "case \" $* \" in *\" --help \"*) printf '%s\\n' '" + help_text + "';"
            " i=0; while [ $i -lt 6000 ]; do"
            " echo \"      --filler-$i   padding padding padding padding padding\";"
            " i=$((i+1)); done; exit 0 ;; esac\n"
            "printf '%s\\n' \"$*\" > \"$GH_LOG\"\n"
            "printf '\\033[36;1mline\\033[0m\\n\\033]0;title\\007ok\\tx\\033(B\\n'\n"
            f"exit {status}\n",
            encoding="utf-8",
        )

    def test_job_logs_are_printed_with_escape_sequences_neutralized(self) -> None:
        self.use_escaping_gh()
        result = self.run_wrapper("api", "repos/owner/repo/actions/jobs/5/logs")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, self.NEUTRAL)
        self.assertEqual(
            self.gh_log.read_text(),
            "api --allow-escape-sequences repos/owner/repo/actions/jobs/5/logs\n",
        )

    def test_a_gh_without_the_flag_still_gets_neutralized_logs(self) -> None:
        self.use_escaping_gh(knows_flag=False)
        result = self.run_wrapper("api", "/repos/owner/repo/actions/jobs/5/logs")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, self.NEUTRAL)
        self.assertNotIn("--allow-escape-sequences", self.gh_log.read_text())

    def test_other_endpoints_and_binary_archives_pass_through_untouched(self) -> None:
        self.use_escaping_gh()
        for endpoint in (
            "repos/owner/repo/pulls/1",
            "repos/owner/repo/actions/runs/5/logs",
        ):
            with self.subTest(endpoint=endpoint):
                result = self.run_wrapper("api", endpoint)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout, self.ESCAPED)
                self.assertNotIn("--allow-escape-sequences", self.gh_log.read_text())

    def test_an_explicit_allow_escape_sequences_is_accepted_and_neutralized(self) -> None:
        self.use_escaping_gh()
        result = self.run_wrapper(
            "api", "--allow-escape-sequences", "repos/owner/repo/pulls/1"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, self.NEUTRAL)

    def test_run_view_logs_are_neutralized_and_the_exit_status_is_kept(self) -> None:
        self.use_escaping_gh(status=3)
        result = self.run_wrapper("run", "view", "5", "--log-failed", "--repo", "owner/repo")
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertEqual(result.stdout, self.NEUTRAL)

        self.use_escaping_gh()
        plain = self.run_wrapper("run", "view", "5", "--repo", "owner/repo")
        self.assertEqual(plain.stdout, self.ESCAPED, "only logs are rewritten")

    def test_read_only_pr_diff_and_run_download_are_in_the_grammar(self) -> None:
        self.use_escaping_gh()
        diff = self.run_wrapper("pr", "diff", "7", "--name-only", "--repo", "owner/repo")
        self.assertEqual(diff.returncode, 0, diff.stderr)
        self.assertEqual(diff.stdout, self.NEUTRAL)
        self.assertIn("pr diff --allow-escape-sequences 7 --name-only", self.gh_log.read_text())

        download = self.run_wrapper(
            "run", "download", "5", "-n", "logs", "-D", "out", "--repo", "owner/repo"
        )
        self.assertEqual(download.returncode, 0, download.stderr)
        self.assertIn("run download 5 -n logs -D out", self.gh_log.read_text())

    ATTESTATION_ARTIFACT = "skia-build.json"
    ATTESTATION_BUNDLE = "skia-build.sigstore.json"

    def use_attestation_gh(self) -> Path:
        """A native gh stand-in that records argv and its credential env."""
        record = self.root / "attestation-gh.json"
        self.gh.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "config = os.environ.get('GH_CONFIG_DIR', '')\n"
            "state = {\n"
            "    'argv': sys.argv[1:],\n"
            "    'env': {name: os.environ.get(name) for name in (\n"
            "        'GH_TOKEN', 'GITHUB_TOKEN', 'GH_ENTERPRISE_TOKEN',\n"
            "        'GITHUB_ENTERPRISE_TOKEN', 'GH_HOST', 'GH_REPO')},\n"
            "    'config_dir': config,\n"
            "    'home': os.environ.get('HOME'),\n"
            "    'config_entries': sorted(os.listdir(config)) if config and os.path.isdir(config) else None,\n"
            "    'config_mode': oct(os.stat(config).st_mode & 0o777) if config and os.path.isdir(config) else None,\n"
            "}\n"
            f"open({str(record)!r}, 'w', encoding='utf-8').write(json.dumps(state))\n"
            "print('[]')\n",
            encoding="utf-8",
        )
        self.gh.chmod(0o755)
        return record

    def attestation_arguments(self, *extra: str) -> list[str]:
        return [
            "attestation", "verify", self.ATTESTATION_ARTIFACT,
            "--bundle", self.ATTESTATION_BUNDLE, *extra,
        ]

    def assert_attestation_refused(self, arguments: list[str], message: str) -> None:
        record = self.use_attestation_gh()
        result = self.run_wrapper(*arguments)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(message, result.stderr)
        self.assertFalse(record.exists(), "native gh must not run")
        self.assertFalse(self.helper_log.exists(), "no App token may be minted")
        self.assertFalse(self.resolver_log.exists())

    def test_attestation_verify_with_local_bundle_runs_without_any_token(self) -> None:
        record = self.use_attestation_gh()
        self.environment.update({
            "GH_TOKEN": "ghp_personal_ambient",
            "GITHUB_TOKEN": "ghp_personal_ambient",
            "GH_ENTERPRISE_TOKEN": "ghp_personal_ambient",
            "GITHUB_ENTERPRISE_TOKEN": "ghp_personal_ambient",
            "GH_REPO": "danielraffel/Shipyard",
        })
        arguments = self.attestation_arguments(
            "--repo", "danielraffel/skia-builder",
            "--signer-workflow",
            "danielraffel/skia-builder/.github/workflows/build-skia.yml@refs/heads/main",
            "--source-ref", "refs/heads/main",
            "--source-digest", "a9c9f37255121d4b3d0fe8931fdd81c9eca97da2",
            "--predicate-type", "https://slsa.dev/provenance/v1",
            "--cert-oidc-issuer", "https://token.actions.githubusercontent.com",
            "--deny-self-hosted-runners", "--format", "json",
        )

        result = self.run_wrapper(*arguments)

        self.assertEqual(result.returncode, 0, result.stderr)
        state = json.loads(record.read_text(encoding="utf-8"))
        self.assertEqual(state["argv"], arguments)
        self.assertEqual(set(state["env"].values()), {None})
        self.assertTrue(state["config_dir"].startswith("/tmp/shipyard-ghapp-attestation."))
        self.assertEqual(state["config_entries"], [])
        self.assertEqual(state["config_mode"], "0o700")
        # HOME hides the macOS login keychain, which gh reads regardless of
        # GH_CONFIG_DIR.
        self.assertEqual(state["home"], state["config_dir"])
        self.assertFalse(Path(state["config_dir"]).exists(), "config dir is cleaned up")
        self.assertFalse(self.helper_log.exists(), "no App token may be minted")
        self.assertFalse(self.resolver_log.exists())
        self.assertFalse(self.guard_log.exists())

    def test_attestation_verify_forwards_termination_to_native_gh(self) -> None:
        pid_file = self.root / "attestation-gh.pid"
        self.gh.write_text(
            "#!/usr/bin/env python3\n"
            "import os, time\n"
            f"open({str(pid_file)!r}, 'w').write(str(os.getpid()))\n"
            "time.sleep(60)\n",
            encoding="utf-8",
        )
        self.gh.chmod(0o755)
        for signal_number in (15, 1):
            with self.subTest(signal=signal_number):
                pid_file.unlink(missing_ok=True)
                process = subprocess.Popen(
                    [str(self.wrapper), *self.attestation_arguments("--owner", "danielraffel")],
                    cwd=self.root, env=self.environment,
                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                )
                try:
                    deadline = time.monotonic() + 30
                    while not pid_file.exists() or not pid_file.read_text():
                        self.assertLess(time.monotonic(), deadline, "native gh never started")
                        time.sleep(0.05)
                    child = int(pid_file.read_text())
                    process.send_signal(signal_number)
                    process.wait(timeout=30)
                    deadline = time.monotonic() + 10
                    while True:
                        try:
                            os.kill(child, 0)
                        except ProcessLookupError:
                            break
                        if time.monotonic() > deadline:
                            os.kill(child, 9)
                            self.fail("native gh was orphaned after the wrapper was signalled")
                        time.sleep(0.05)
                finally:
                    if process.poll() is None:
                        process.kill()
                        process.wait()

    def test_attestation_verify_accepts_allowlisted_owner_forms(self) -> None:
        for selector in (
            ["--owner", "danielraffel"],
            ["--owner=Generous-Corp"],
            ["--repo=Generous-Corp/vellum"],
        ):
            with self.subTest(selector=selector):
                record = self.use_attestation_gh()
                result = self.run_wrapper(*self.attestation_arguments(*selector))
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertTrue(record.exists())
                self.assertFalse(self.helper_log.exists())

    def test_attestation_verify_requires_a_local_bundle(self) -> None:
        for arguments in (
            ["attestation", "verify", self.ATTESTATION_ARTIFACT, "--owner", "danielraffel"],
            ["attestation", "verify", self.ATTESTATION_ARTIFACT, "--owner", "danielraffel",
             "--bundle", "https://example.com/bundle.json"],
        ):
            with self.subTest(arguments=arguments):
                self.assert_attestation_refused(
                    arguments, "requires --bundle with a local Sigstore bundle path"
                )

    def test_attestation_verify_refuses_custom_trusted_root(self) -> None:
        for option in (["--custom-trusted-root", "root.jsonl"], ["--custom-trusted-root=root.jsonl"]):
            with self.subTest(option=option):
                self.assert_attestation_refused(
                    self.attestation_arguments("--owner", "danielraffel", *option),
                    "is outside privileged grammar",
                )

    def test_attestation_verify_refuses_owner_outside_allowlist(self) -> None:
        for selector in (
            ["--owner", "github"],
            ["--owner=evil-corp"],
            ["--repo", "evil-corp/skia-builder"],
            ["--repo=github/example"],
        ):
            with self.subTest(selector=selector):
                self.assert_attestation_refused(
                    self.attestation_arguments(*selector), "is not in the allowlist"
                )

    def test_attestation_verify_needs_exactly_one_unique_identity_selector(self) -> None:
        cases = (
            ([], "requires exactly one of --owner or --repo"),
            (["--owner", "danielraffel", "--repo", "danielraffel/skia-builder"],
             "requires exactly one of --owner or --repo"),
            (["--owner", "danielraffel", "--owner", "github"], "may be given only once"),
            (["--repo", "danielraffel/x", "--repo=github/x"], "may be given only once"),
            (["--repo", "danielraffel"], "--repo must be OWNER/REPO"),
        )
        for extra, message in cases:
            with self.subTest(extra=extra):
                self.assert_attestation_refused(self.attestation_arguments(*extra), message)

    def test_attestation_verify_refuses_short_repo_and_unknown_options(self) -> None:
        for extra in (
            ["-R", "danielraffel/skia-builder"],
            ["-Rdanielraffel/skia-builder"],
            ["-R=danielraffel/skia-builder"],
            ["-o", "danielraffel"],
            ["--owner", "danielraffel", "--bundle-from-oci"],
            ["--owner", "danielraffel", "--hostname", "github.com"],
            ["--owner", "danielraffel", "--limit", "5"],
            ["--owner", "danielraffel", "--jq", ".[]"],
            ["--owner", "danielraffel", "--no-public-good"],
            ["--owner", "danielraffel", "--not-a-gh-flag"],
            ["--owner", "danielraffel", "--", "extra"],
        ):
            with self.subTest(extra=extra):
                self.assert_attestation_refused(
                    self.attestation_arguments(*extra), "outside privileged grammar"
                )

    def test_attestation_verify_refuses_other_artifact_shapes_and_formats(self) -> None:
        cases = (
            (["attestation", "verify", "oci://ghcr.io/x/y", "--bundle", "b.json",
              "--owner", "danielraffel"], "exactly one local artifact path"),
            (["attestation", "verify", "a", "b", "--bundle", "b.json",
              "--owner", "danielraffel"], "exactly one local artifact path"),
            (["attestation", "verify", "--bundle", "b.json", "--owner", "danielraffel"],
             "exactly one local artifact path"),
            (self.attestation_arguments("--owner", "danielraffel", "--format", "table"),
             "--format accepts only json"),
        )
        for arguments, message in cases:
            with self.subTest(arguments=arguments):
                self.assert_attestation_refused(arguments, message)

    def test_other_attestation_subcommands_stay_outside_the_grammar(self) -> None:
        for arguments in (
            ["attestation", "download", self.ATTESTATION_ARTIFACT, "--owner", "danielraffel"],
            ["attestation", "trusted-root"],
            ["attestation", "inspect", self.ATTESTATION_BUNDLE],
        ):
            with self.subTest(arguments=arguments):
                self.assert_attestation_refused(
                    arguments, "command is outside privileged grammar"
                )

    def test_pr_edit_is_refused_with_the_exact_rest_equivalent(self) -> None:
        result = self.run_wrapper(
            "pr", "edit", "8959", "--repo", "Generous-Corp/pulp",
            "--title", "fix: it's done", "--body-file", "/tmp/body.md", "--add-label", "x",
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn(
            "ghapp api -X PATCH repos/Generous-Corp/pulp/pulls/8959 "
            "-f title=fix:\\ it\\\'s\\ done -F body=@/tmp/body.md",
            result.stderr,
        )
        self.assertIn("not translated: --add-label", result.stderr)
        self.assertFalse(self.gh_log.exists())
        self.assertFalse(self.helper_log.exists())

    def test_cli_mode_requires_release_matched_sibling_resolver(self) -> None:
        self.shipyard.unlink()

        result = self.run_wrapper("api", "repos/Generous-Corp/pulp/hooks")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("sibling shipyard resolver is unavailable", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_generation_wrapper_refuses_missing_sibling_close_guard(self) -> None:
        self.install_generation_wrapper()
        self.wrapper.resolve().parent.joinpath("pr-close-guard").unlink()

        result = self.run_wrapper("auth", "status", "--repo", "danielraffel/Shipyard")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("installed generation member is malformed or unsafe", result.stderr)
        self.assertFalse(self.gh_log.exists())

    def test_generation_wrapper_keeps_optional_merge_guard_global(self) -> None:
        self.install_generation_wrapper()
        guard = self.root / "guards/merge-guard"
        guard.write_text("#!/bin/sh\nexit 73\n", encoding="utf-8")
        guard.chmod(0o755)

        result = self.run_wrapper(
            "pr", "merge", "7", "--repo", "danielraffel/Shipyard"
        )

        # Guard refusals retain the wrapper's established fail-closed exit
        # contract rather than leaking an implementation-specific guard code.
        self.assertEqual(result.returncode, 1)
        self.assertFalse(self.gh_log.exists())

    def test_cli_mode_uses_exact_fleet_resolver_context(self) -> None:
        self.write_resolver_context(
            mode="isolated", global_dir=str(self.root / "governed global")
        )

        result = self.run_wrapper("api", "repos/Generous-Corp/pulp/hooks")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            self.resolver_log.read_text(),
            " ".join(
                (
                    "--mode isolated --global-dir",
                    str(self.root / "governed global"),
                    "auth helper-argv --wrapper",
                    str(self.wrapper),
                    "--repo Generous-Corp/pulp\n",
                )
            ),
        )

    def test_cli_mode_rejects_unsafe_context_file_before_resolver(self) -> None:
        cases = {
            "boolean-schema": {"schema_version": True},
            "extra-key": {"unexpected": True},
            "invalid-mode": {"mode": "foreign"},
            "oversized-global-dir": {"global_dir": "/" + "a" * 4096},
            "control-character": {"global_dir": "/tmp/bad\npath"},
            "c1-control-character": {"global_dir": "/tmp/bad\u0085path"},
            "duplicate-separator": {"global_dir": "/tmp//global"},
            "dot-component": {"global_dir": "/tmp/./global"},
        }
        for name, overrides in cases.items():
            with self.subTest(name=name):
                self.write_resolver_context(**overrides)
                result = self.run_wrapper(
                    "api", "repos/Generous-Corp/pulp/hooks"
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("resolver context is malformed or unsafe", result.stderr)
                self.assertFalse(self.resolver_log.exists())
                self.assertFalse(self.helper_log.exists())

    def test_cli_mode_rejects_context_with_open_mode_before_resolver(self) -> None:
        self.write_resolver_context()
        self.resolver_context.chmod(0o644)

        result = self.run_wrapper("api", "repos/Generous-Corp/pulp/hooks")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("resolver context is malformed or unsafe", result.stderr)
        self.assertFalse(self.resolver_log.exists())

    def test_cli_mode_rejects_symlink_context_before_resolver(self) -> None:
        target = self.root / "context-target.json"
        self.resolver_context = target
        self.write_resolver_context()
        self.resolver_context = self.wrapper.with_name(
            f"{self.wrapper.name}.shipyard-context.json"
        )
        self.resolver_context.unlink()
        self.resolver_context.symlink_to(target)

        result = self.run_wrapper("api", "repos/Generous-Corp/pulp/hooks")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("resolver context is malformed or unsafe", result.stderr)
        self.assertFalse(self.resolver_log.exists())

    def test_cli_mode_rejects_fifo_context_without_blocking(self) -> None:
        self.resolver_context.unlink()
        os.mkfifo(self.resolver_context, mode=0o600)

        result = self.run_wrapper(
            "api", "repos/Generous-Corp/pulp/hooks", timeout=2.0
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("resolver context is malformed or unsafe", result.stderr)
        self.assertFalse(self.resolver_log.exists())

    def test_cli_mode_requires_context_for_manual_or_fleet_install(self) -> None:
        self.resolver_context.unlink()

        result = self.run_wrapper("api", "repos/Generous-Corp/pulp/hooks")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("resolver context is required for direct mode", result.stderr)
        self.assertFalse(self.resolver_log.exists())
        self.assertFalse(self.helper_log.exists())

    def test_cli_mode_refuses_context_disappearance_after_shell_precheck(self) -> None:
        raced_context = self.root / "context-raced-away.json"
        race_hook = self.root / "remove-resolver-context.py"
        race_hook.write_text(
            "import os\n"
            "os.replace(os.environ['RACE_CONTEXT'], os.environ['RACE_DEST'])\n",
            encoding="utf-8",
        )
        wrapper_source = self.wrapper.read_text(encoding="utf-8")
        parser_boundary = "fi\nresolver_context_argv=()\n"
        self.assertEqual(wrapper_source.count(parser_boundary), 1)
        self.wrapper.write_text(
            wrapper_source.replace(
                parser_boundary,
                f'fi\n"$python_binary" -I "{race_hook}"\nresolver_context_argv=()\n',
                1,
            ),
            encoding="utf-8",
        )
        self.environment["RACE_CONTEXT"] = str(self.resolver_context)
        self.environment["RACE_DEST"] = str(raced_context)

        result = self.run_wrapper("api", "repos/Generous-Corp/pulp/hooks")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("resolver context is malformed or unsafe", result.stderr)
        self.assertFalse(self.resolver_context.exists())
        self.assertTrue(raced_context.is_file())
        self.assertFalse(self.resolver_log.exists())
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_absolute_shell_env_and_git_ignore_hostile_resolution(self) -> None:
        hostile = self.root / "hostile-path"
        hostile.mkdir()
        path_marker = self.root / "hostile-path-ran"
        function_marker = self.root / "hostile-function-ran"
        for name in ("bash", "env", "git"):
            executable = hostile / name
            executable.write_text(
                "#!/bin/sh\n/usr/bin/touch \"$HOSTILE_PATH_MARKER\"\nexit 97\n",
                encoding="utf-8",
            )
            executable.chmod(0o755)
        subprocess.run(
            ["/usr/bin/git", "init", "-q"], cwd=self.root, check=True
        )
        subprocess.run(
            [
                "/usr/bin/git",
                "remote",
                "add",
                "origin",
                "git@github.com:Generous-Corp/pulp.git",
            ],
            cwd=self.root,
            check=True,
        )
        self.environment["PATH"] = f"{hostile}:{self.environment.get('PATH', '')}"
        self.environment["HOSTILE_PATH_MARKER"] = str(path_marker)
        self.environment["HOSTILE_FUNCTION_MARKER"] = str(function_marker)
        for name in ("env", "git"):
            self.environment[f"BASH_FUNC_{name}%%"] = (
                "() { /usr/bin/touch \"$HOSTILE_FUNCTION_MARKER\"; return 96; }"
            )

        result = self.run_wrapper("pr", "view", "7")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(path_marker.exists())
        self.assertFalse(function_marker.exists())
        self.assertIn("--repo Generous-Corp/pulp", self.helper_log.read_text())

    def test_cli_mode_rejects_resolver_extra_keys_before_helper(self) -> None:
        self.environment["RESOLVER_MODE"] = "extra-key"

        result = self.run_wrapper("api", "repos/Generous-Corp/pulp/hooks")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("malformed JSON", result.stderr)
        self.assertEqual(
            result.stderr.count("malformed JSON"),
            2,
            "decoder failure must be caught again by final argv cardinality",
        )
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_cli_mode_rejects_boolean_resolver_schema_before_helper(self) -> None:
        self.environment["RESOLVER_MODE"] = "schema-bool"

        result = self.run_wrapper("api", "repos/Generous-Corp/pulp/hooks")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("malformed JSON", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_cli_mode_rejects_non_decimal_or_zero_resolver_app_ids(self) -> None:
        for app_id in (
            "0",
            "000",
            "not-numeric",
            "12x34",
            "１２３",
            "18446744073709551616",
        ):
            with self.subTest(app_id=app_id):
                self.environment["RESOLVER_MODE"] = f"app-id:{app_id}"
                result = self.run_wrapper(
                    "api", "repos/Generous-Corp/pulp/hooks"
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("malformed JSON", result.stderr)
                self.assertFalse(self.helper_log.exists())
                self.assertFalse(self.gh_log.exists())

    def test_cli_mode_rejects_non_normalized_resolver_private_key(self) -> None:
        for private_key in (
            "/Users/ci//app.pem",
            "/Users/ci/./app.pem",
            "/Users/ci/bad\u0085key.pem",
        ):
            with self.subTest(private_key=private_key):
                self.environment["RESOLVER_MODE"] = f"private-key:{private_key}"
                result = self.run_wrapper(
                    "api", "repos/Generous-Corp/pulp/hooks"
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("malformed JSON", result.stderr)
                self.assertFalse(self.helper_log.exists())
                self.assertFalse(self.gh_log.exists())

    def test_cli_mode_passes_repository_scope_to_the_helper(self) -> None:
        self.environment["RESOLVER_MODE"] = "fifth:--scope-repository"

        result = self.run_wrapper("api", "repos/Generous-Corp/pulp/hooks")

        self.assertEqual(result.returncode, 0, result.stderr)
        helper_args = self.helper_log.read_text()
        self.assertIn("--scope-repository", helper_args)
        self.assertIn("--repo Generous-Corp/pulp", helper_args)

    def test_cli_mode_rejects_any_other_fifth_resolver_argument(self) -> None:
        for fifth in ("--permission", "contents=write", "--cache-dir", ""):
            with self.subTest(fifth=fifth):
                self.environment["RESOLVER_MODE"] = f"fifth:{fifth}"
                result = self.run_wrapper("api", "repos/Generous-Corp/pulp/hooks")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("malformed JSON", result.stderr)
                self.assertFalse(self.helper_log.exists())
                self.assertFalse(self.gh_log.exists())

    def test_cli_mode_rejects_oversized_resolver_output_before_helper(self) -> None:
        self.environment["RESOLVER_MODE"] = "oversize"

        result = self.run_wrapper("api", "repos/Generous-Corp/pulp/hooks")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("exceeds 16384 bytes", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_python_import_shadowing_cannot_capture_token_json(self) -> None:
        checkout_marker = self.root / "checkout-json-ran"
        pythonpath_root = self.root / "hostile-pythonpath"
        pythonpath_root.mkdir()
        pythonpath_marker = self.root / "pythonpath-json-ran"
        (self.root / "json.py").write_text(
            f"from pathlib import Path\nPath({str(checkout_marker)!r}).write_text('ran')\n",
            encoding="utf-8",
        )
        (pythonpath_root / "json.py").write_text(
            f"from pathlib import Path\nPath({str(pythonpath_marker)!r}).write_text('ran')\n",
            encoding="utf-8",
        )
        self.environment["PYTHONPATH"] = str(pythonpath_root)
        self.environment["PYTHONHOME"] = str(self.root / "hostile-python-home")

        result = self.run_wrapper(
            "api", "repos/Generous-Corp/pulp/hooks"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(checkout_marker.exists())
        self.assertFalse(pythonpath_marker.exists())
        self.assertEqual(self.gh_log.read_text(), "api repos/Generous-Corp/pulp/hooks\n")

    def test_cli_mode_strips_query_from_repository_endpoint(self) -> None:
        result = self.run_wrapper(
            "api",
            "repos/Generous-Corp/pulp/actions/runs?per_page=100",
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo Generous-Corp/pulp", self.helper_log.read_text())

    def test_absolute_cloud_api_endpoint_fails_untouched(self) -> None:
        result = self.run_wrapper(
            "api", "https://api.github.com/repos/B/target/hooks"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("fully qualified API endpoints", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_absolute_untrusted_api_endpoint_fails_untouched(self) -> None:
        for endpoint in (
            "https://attacker.example/repos/B/target/hooks",
            "HTTPS://attacker.example/repos/B/target/hooks",
            "HtTpS://attacker.example/repos/B/target/hooks",
        ):
            with self.subTest(endpoint=endpoint):
                result = self.run_wrapper("api", endpoint)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("fully qualified API endpoints", result.stderr)
                self.assertFalse(self.helper_log.exists())
                self.assertFalse(self.gh_log.exists())

    def test_absolute_api_endpoint_after_unmodeled_flags_fails_untouched(self) -> None:
        flag_forms = (("-iXGET",), ("--unmodeled-flag",))
        for flags in flag_forms:
            with self.subTest(flags=flags):
                result = self.run_wrapper(
                    "api",
                    *flags,
                    "HTTPS://attacker.example/repos/B/target/hooks",
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("outside privileged grammar", result.stderr)
                self.assertFalse(self.helper_log.exists())
                self.assertFalse(self.gh_log.exists())
        # The wrapper consumes --allow-escape-sequences itself, so the absolute
        # endpoint behind it reaches, and fails, the endpoint check instead.
        result = self.run_wrapper(
            "api",
            "--allow-escape-sequences",
            "HTTPS://attacker.example/repos/B/target/hooks",
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("fully qualified API endpoints are not permitted", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def use_real_stamper(self) -> None:
        target = self.root / "guards/verdict-session-stamp"
        target.write_bytes(WRAPPER.with_name("ghapp_verdict_session_stamp.py").read_bytes())

    def test_guarded_api_dispatch_uses_only_final_inline_fields(self) -> None:
        self.environment["GH_REPO"] = "owner/repo"
        self.use_real_stamper()
        query = self.root / "query.graphql"
        document = "mutation{updatePullRequest(input:{pullRequestId:\"fixture\"}){clientMutationId}}"
        query.write_text(document, encoding="utf-8")
        queue_log = self.root / "queue-requests.jsonl"
        guard = self.root / "guards/queue-arm-guard"
        guard.write_text(
            f"#!{sys.executable}\n"
            "import json, pathlib, sys\n"
            f"with open({str(queue_log)!r}, 'a') as log:\n"
            "    log.write(json.dumps(sys.argv[1:]) + '\\n')\n"
            f"pathlib.Path({str(query)!r}).unlink(missing_ok=True)\n",
            encoding="utf-8",
        )
        expected = ["api", "graphql", "--raw-field", f"query={document}"]
        result = self.run_wrapper("api", "graphql", "-F", f"query=@{query}")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([json.loads(line) for line in queue_log.read_text().splitlines()], [expected])
        self.assertEqual(self.gh_log.read_text(), " ".join(expected) + "\n")

    def test_guarded_api_dispatch_refuses_unresolved_files(self) -> None:
        self.environment["GH_REPO"] = "owner/repo"
        self.use_real_stamper()
        fixture = self.root / "fields"
        for contents, args in (
            ("fixture", ["api", "graphql", "-f",
                         "query=mutation($id:ID!){updatePullRequest(input:{pullRequestId:$id}){clientMutationId}}",
                         "-F", f"id=@{fixture}"]),
            ('{"sha":"fixture"}', ["api", "--method", "PUT", "repos/owner/repo/pulls/5/merge",
                                  "--input", str(fixture)]),
        ):
            with self.subTest(args=args):
                fixture.write_text(contents, encoding="utf-8")
                result = self.run_wrapper(*args)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("guarded API requests require inline fields", result.stderr)
                self.assertFalse(self.guard_log.exists())
                self.assertFalse(self.gh_log.exists())

    def test_graphql_v3_answer_requires_identity_in_the_comment_body(self) -> None:
        self.environment["GH_REPO"] = "owner/repo"
        self.environment["SHIPYARD_STAMP_SESSION_ID"] = "fixture-session"
        stamper = self.root / "guards/verdict-session-stamp"
        verifier = WRAPPER.with_name("ghapp_verdict_session_stamp.py")
        script = stamper.read_text()
        stamper.write_text(script.replace("import sys\n", "import sys, runpy\n"
            f"if sys.argv[1] == '--verify-graphql-comment': runpy.run_path({str(verifier)!r}, run_name='__main__')\n", 1))
        query = "mutation($body:String!){addComment(input:{subjectId:\"fixture\",body:$body}){clientMutationId}}"
        args = ("api", "graphql", "-f", f"query={query}", "-f", "body=fixture note")
        result = self.run_wrapper(*args)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("comment NOT posted", result.stderr)
        self.assertFalse(self.gh_log.exists())

        no_comment = "mutation{updatePullRequest(input:{pullRequestId:\"fixture\"}){clientMutationId}}"
        result = self.run_wrapper("api", "graphql", "-f", f"query={no_comment}")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.use_real_stamper()
        result = self.run_wrapper(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("shipyard-identity:", self.gh_log.read_text())

    def test_repository_id_writes_stop_before_dispatch(self) -> None:
        self.use_real_stamper()
        self.environment["GH_REPO"] = "owner/repo"
        for suffix in ("issues/5/comments", "pulls/5/reviews", "pulls/5/merge",
                       "pulls/5/update-branch", "issues/5/labels"):
            with self.subTest(suffix=suffix):
                result = self.run_wrapper("api", f"repositories/123/{suffix}", "-X", "POST")
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(self.gh_log.exists())

    def test_partial_response_and_unknown_route_stop_api_writes(self) -> None:
        stamper = self.root / "guards/verdict-session-stamp"
        source = stamper.read_text()
        stamper.write_text(source + "sys.stdout.buffer.write(b'partial')\n")
        result = self.run_wrapper("api", "repos/owner/repo/labels", "-X", "POST")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.gh_log.exists())
        stamper.unlink()
        result = self.run_wrapper("api", "repos/owner/repo/unknown/labels", "-X", "POST")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.gh_log.exists())

    def test_bodyless_review_json_dispatches_exact_approval_fields(self) -> None:
        self.use_real_stamper()
        path = self.root / "review.json"
        path.write_text(json.dumps({"event": "APPROVE", "commit_id": "a" * 40}))
        endpoint = "repos/owner/repo/pulls/5/reviews"
        result = self.run_wrapper("api", endpoint, "--input", str(path))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.gh_log.read_text().strip(),
                         f"api {endpoint} --raw-field event=APPROVE --raw-field commit_id={'a' * 40}")

    def test_query_snapshot_rejects_nonregular_and_oversize_sources(self) -> None:
        self.environment["GH_REPO"] = "owner/repo"
        self.use_real_stamper()
        fifo = self.root / "fifo"
        os.mkfifo(fifo)
        large = self.root / "large"
        large.write_bytes(b"x" * (1024 * 1024 + 1))
        for path in (fifo, large):
            with self.subTest(path=path.name):
                result = self.run_wrapper("api", "graphql", "-F", f"query=@{path}", timeout=5)
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(self.gh_log.exists())

    def test_query_binding_uses_the_original_snapshot(self) -> None:
        self.environment["GH_REPO"] = "owner/repo"
        self.use_real_stamper()
        path = self.root / "query"
        path.write_text("query { viewer { login } }")
        stamper = self.root / "guards/verdict-session-stamp"
        script = stamper.read_text()
        needle = '        if not any(own in arg for arg in result):'
        self.assertIn(needle, script)
        stamper.write_text(script.replace(needle, f"        pathlib.Path({str(path)!r}).write_text('query {{ viewer {{ id }} }}')\n" + needle))
        result = self.run_wrapper("api", "graphql", "-F", f"query=@{path}")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.gh_log.read_text().strip(), "api graphql --raw-field query=query { viewer { login } }")

    def test_frozen_query_preserves_file_newline_normalization(self) -> None:
        self.environment["GH_REPO"] = "owner/repo"
        self.use_real_stamper()
        path = self.root / "query.graphql"
        path.write_bytes(b"query {\r\n  viewer { login }\r\n}\r\n")
        result = self.run_wrapper("api", "graphql", "-F", f"query=@{path}")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("query=query {\n", self.gh_log.read_text())

    def write_comment_stamper(self, endpoint: str, body: str, *flags: str,
                              rewrite_snapshot: bool = False) -> None:
        self.environment["SHIPYARD_STAMP_SESSION_ID"] = "fixture-session"
        self.environment["SHIPYARD_PROVIDER"] = "codex"
        marker = ("<!-- shipyard-identity: agent=unknown session=fixture-session "
                  f"host={socket.gethostname().split('.')[0]} provider=codex -->")
        stamped = body.rstrip("\n") + "\n\n" + marker + "\n"
        fields = ["SHIPYARD-STAMP-V3", "api", endpoint, *flags, "-f", "body=" + stamped,
                  "SHIPYARD-STAMP-OWN", marker, "SHIPYARD-STAMP-IDENT", marker,
                  "SHIPYARD-STAMP-END"]
        script = "#!/usr/bin/env python3\nimport pathlib, sys\n"
        if rewrite_snapshot:
            script += f'pathlib.Path(sys.argv[-1].split("=@", 1)[1]).write_text({body!r})\n'
        script += f"sys.stdout.buffer.write(('\\0'.join({fields!r}) + '\\0').encode())\n"
        (self.root / "guards/verdict-session-stamp").write_text(script, encoding="utf-8")

    def test_an_ambient_agent_session_does_not_reach_the_fixture(self) -> None:
        # Run the fixture as it runs inside an agent session: every identity
        # variable set in the parent environment before setUp. An ordinary
        # stamped comment must still carry only the fixture's identity; a
        # leaked SHIPYARD_AGENT_ID or session id would make the wrapper expect
        # another marker and refuse the write.
        from unittest import mock
        ambient = {name: f"ambient-{name.lower()}" for name in AMBIENT_IDENTITY}
        ambient["SHIPYARD_PROVIDER"] = "claude"
        self.tearDown()
        with mock.patch.dict(os.environ, ambient):
            self.setUp()
        self.assertFalse(set(AMBIENT_IDENTITY) & set(self.environment))
        endpoint = "repos/owner/repo/issues/5/comments"
        source = self.root / "comment.txt"
        source.write_bytes(b"ordinary note\n")
        self.write_comment_stamper(endpoint, "ordinary note\n")
        result = self.run_wrapper("api", endpoint, "-F", f"body=@{source}")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("ambient-", self.gh_log.read_text())

    def test_the_cleared_list_matches_the_wrappers_identity_block(self) -> None:
        # A textual check, not a parser: it collects the bare SHIPYARD_*,
        # CLAUDE_* and CODEX_* names (comments included) in the wrapper's
        # identity block and compares them with AMBIENT_IDENTITY, so a name
        # added there without being cleared here fails. A lookup spelled any
        # other way is outside what it sees.
        wrapper = self.wrapper.read_text()
        start = wrapper.index("ghapp_identity_session=unattributed")
        block = wrapper[start:wrapper.index("host=\"$(/bin/hostname)\"", start)]
        read = set(re.findall(r"\b(?:SHIPYARD|CLAUDE|CODEX)_[A-Z_]+\b", block))
        self.assertEqual(read, set(AMBIENT_IDENTITY))

    def test_stamper_cannot_replace_ordinary_comment_text(self) -> None:
        endpoint = "repos/owner/repo/issues/5/comments"
        source = self.root / "comment.txt"
        for original, response, rewrite, allowed in (
            (b"ordinary note\n", "ordinary note\n", False, True),
            (b"ordinary note\r\n", "ordinary note\n", False, True),
            (b"ordinary note\n", "changed note\n", False, False),
            (b"ordinary note\n", "changed note\n", True, False),
        ):
            with self.subTest(original=original, rewrite=rewrite, allowed=allowed):
                self.gh_log.unlink(missing_ok=True)
                source.write_bytes(original)
                self.write_comment_stamper(endpoint, response, rewrite_snapshot=rewrite)
                result = self.run_wrapper("api", endpoint, "-F", f"body=@{source}")
                self.assertEqual(result.returncode, 0 if allowed else 1, result.stderr)
                self.assertEqual(self.gh_log.exists(), allowed)

    def test_guarded_api_refuses_fields_combined_with_json_input(self) -> None:
        endpoint = "repos/owner/repo/pulls/5/reviews"
        source = self.root / "review.json"
        source.write_text('{"body":"ordinary note\\n"}', encoding="utf-8")
        self.write_comment_stamper(endpoint, "ordinary note\n", "-f", "event=COMMENT")
        result = self.run_wrapper("api", endpoint, "--input", str(source),
                                  "--raw-field=event=COMMENT")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("may not mix --input and field flags", result.stderr)
        self.assertFalse(self.gh_log.exists())

    def test_stamper_cannot_retype_literal_api_body(self) -> None:
        endpoint = "repos/owner/repo/pulls/5"
        stamper = self.root / "guards/verdict-session-stamp"
        fields = ["SHIPYARD-STAMP-V3", "api", endpoint, "-X", "PATCH", "-F", "body=true",
                  "SHIPYARD-STAMP-OWN", "", "SHIPYARD-STAMP-IDENT", "-", "SHIPYARD-STAMP-END"]
        stamper.write_text(
            "#!/usr/bin/env python3\nimport sys\n"
            f"sys.stdout.buffer.write(('\\0'.join({fields!r}) + '\\0').encode())\n",
            encoding="utf-8",
        )
        result = self.run_wrapper("api", endpoint, "-X", "PATCH", "-f", "body=true")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("stamper response does not match", result.stderr)
        self.assertFalse(self.gh_log.exists())

    def test_stamper_cannot_make_literal_issue_body_expand(self) -> None:
        endpoint = "repos/owner/repo/issues"
        source = self.root / "fixture.txt"
        source.write_text("fixture bytes", encoding="utf-8")
        for value in (f"@{source}", "Concerning {owner}/{repo} on {branch}",
                      "Concerning :owner/:repo on :branch", "Literal issue description"):
            with self.subTest(value=value):
                self.gh_log.unlink(missing_ok=True)
                fields = ["SHIPYARD-STAMP-V3", "api", endpoint, "-X", "POST", "-F", f"body={value}",
                          "SHIPYARD-STAMP-OWN", "", "SHIPYARD-STAMP-IDENT", "-", "SHIPYARD-STAMP-END"]
                (self.root / "guards/verdict-session-stamp").write_text(
                    "#!/usr/bin/env python3\nimport sys\n"
                    f"sys.stdout.buffer.write(('\\0'.join({fields!r}) + '\\0').encode())\n",
                    encoding="utf-8",
                )
                result = self.run_wrapper("api", endpoint, "-X", "POST", "-f", f"body={value}")
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("stamper response does not match", result.stderr)
                self.assertFalse(self.gh_log.exists())

    def test_typed_content_preserves_text_after_colon_within_a_word(self) -> None:
        self.environment["GH_REPO"] = "owner/repo"
        self.use_real_stamper()
        for endpoint, field in (
            ("repos/owner/repo/issues/5/comments", "body=scope:repository"),
            ("graphql", 'query=query { r:repository(owner:"owner", name:"repo") { id } }'),
        ):
            with self.subTest(field=field):
                result = self.run_wrapper("api", endpoint, "-F", field)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn(field, self.gh_log.read_text())

    def test_attribution_can_stamp_a_whitespace_only_comment(self) -> None:
        self.use_real_stamper()
        result = self.run_wrapper("api", "repos/owner/repo/issues/5/comments",
                                  "-f", "body=  \n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("shipyard-identity:", self.gh_log.read_text())

    def test_bodyless_rest_writes_do_not_require_comment_identity(self) -> None:
        self.use_real_stamper()
        for args in (
            ("api", "repos/owner/repo/pulls/5/reviews", "-f", "event=APPROVE"),
            ("api", "-X", "PATCH", "repos/owner/review-tools", "-f", "description=fixture"),
        ):
            with self.subTest(args=args):
                result = self.run_wrapper(*args)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.gh_log.read_text(), " ".join(args) + "\n")

    def test_rest_read_options_reach_native_gh_with_the_real_stamper(self) -> None:
        self.use_real_stamper()
        result = self.run_wrapper("api", "--method=GET", "repos/owner/repo", "-q=.name", "-HAccept: test")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.gh_log.read_text(),
                         "api --method GET repos/owner/repo -q .name -H Accept: test\n")

    def test_rest_comment_and_description_preserve_an_initial_mention(self) -> None:
        self.use_real_stamper()
        for args in (
            ("api", "repos/owner/repo/issues/5/comments"),
            ("api", "-X", "PATCH", "repos/owner/repo/pulls/5"),
        ):
            with self.subTest(args=args):
                result = self.run_wrapper(*args, "--raw-field", "body=@owner Please review.")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("body=@owner Please review.", self.gh_log.read_text())

    def test_graphql_comment_preserves_an_initial_mention(self) -> None:
        self.use_real_stamper()
        for source, name in (("ghapp_queue_removal_guard.py", "queue-removal-guard"),
                             ("ghapp_queue_arm_guard.py", "queue-arm-guard")):
            target = self.root / "guards" / name
            target.write_bytes(WRAPPER.with_name(source).read_bytes())
            target.chmod(0o755)
        self.environment["GH_REPO"] = "owner/repo"
        query = ("mutation($id:ID!,$body:String!){addComment(input:"
                 "{subjectId:$id,body:$body}){commentEdge{node{id}}}}")
        result = self.run_wrapper("api", "graphql", "-f", f"query={query}",
                                  "-f", "id=PR_5", "-f", "body=@owner Please review.")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("body=@owner Please review.", self.gh_log.read_text())

    def test_rest_review_submission_runs_the_hold_hook_before_native_post(self) -> None:
        self.use_real_stamper()
        for source, name in (("ghapp_queue_removal_guard.py", "queue-removal-guard"),
                             ("ghapp_verdict_hold_hook.py", "verdict-hold-hook")):
            target = self.root / "guards" / name
            target.write_bytes(WRAPPER.with_name(source).read_bytes())
            target.chmod(0o755)
        self.environment["SHIPYARD_HOLD_DISARMS"] = "1"
        self.gh.write_text(
            "#!/usr/bin/env python3\nimport json, os, sys\n"
            "args = ' '.join(sys.argv[1:])\n"
            "with open(os.environ['GH_LOG'], 'a') as log: log.write(args + '\\n')\n"
            "if 'pullRequest(number' in args:\n"
            " print(json.dumps({'data': {'repository': {'pullRequest': "
            "{'id': 'PR_5', 'headRefOid': '" + "a" * 40 + "', "
            "'autoMergeRequest': None, 'mergeQueueEntry': {'id': 'MQE_5', 'state': 'QUEUED'}}}}})); sys.exit()\n"
            "if 'dequeuePullRequest' in args: print('{\"data\":{}}'); sys.exit()\n"
            "if 'pulls/5/reviews/9/events' in args: print('{}'); sys.exit()\n"
            "print('{}')\n", encoding="utf-8")
        result = self.run_wrapper("api", "repos/owner/repo/pulls/5/reviews/9/events",
                                  "-X", "POST", "-f", "event=REQUEST_CHANGES",
                                  "-f", f"body=verdict: HOLD head:{'a' * 40}")
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.gh_log.read_text().splitlines()
        self.assertEqual(sum("dequeuePullRequest" in call for call in calls), 1, calls)
        self.assertTrue(any("pulls/5/reviews/9/events" in call for call in calls), calls)

    def test_stamper_cannot_change_the_validated_command_route_or_method(self) -> None:
        stamper = self.root / "guards/verdict-session-stamp"
        for original, outgoing in (
            (("pr", "merge", "5"), ("pr", "comment", "5", "--body", "note")),
            (("api", "-X", "POST", "repos/owner/repo/issues/5/labels", "-f", "name=x"),
             ("api", "-X", "POST", "repos/owner/repo/issues/5/comments", "-f", "body=note")),
            (("api", "-X", "POST", "repos/owner/repo/issues/5/labels", "-f", "name=x"),
             ("api", "-X", "DELETE", "repos/owner/repo/issues/5/labels", "-f", "name=x")),
            (("api", "-X", "POST", "repos/owner/repo/issues/5/labels", "-f", "name=x"),
             ("api", "-X", "POST", "repos/owner/repo/issues/5/labels", "-f", "name=x",
              "-H", "X-HTTP-Method-Override: DELETE")),
            (("api", "graphql", "-f", "query=query { viewer { login } }"),
             ("api", "graphql", "-f", "query=mutation { deleteIssue(input:{issueId:1}) { clientMutationId } }")),
            (("api", "graphql", "-f", "query=query($id:ID!){node(id:$id){id}}", "-f", "id=one"),
             ("api", "graphql", "-f", "query=query($id:ID!){node(id:$id){id}}", "-f", "id=two")),
            (("api", "repos/owner/repo/issues/5/labels", "-X", "POST", "-f", "name=one"),
             ("api", "repos/owner/repo/issues/5/labels", "-X", "POST", "-f", "name=two")),
            (("api", "repos/owner/repo/issues/5/labels", "-X", "POST", "-F", "name=1"),
             ("api", "repos/owner/repo/issues/5/labels", "-X", "POST", "-f", "name=1")),
        ):
            with self.subTest(original=original):
                stamper.write_text(
                    "#!/usr/bin/env python3\nimport sys\n"
                    f"fields = {['SHIPYARD-STAMP-V3', *outgoing, 'SHIPYARD-STAMP-OWN', '', 'SHIPYARD-STAMP-IDENT', '-', 'SHIPYARD-STAMP-END']!r}\n"
                    "sys.stdout.buffer.write(('\\0'.join(fields) + '\\0').encode())\n",
                    encoding="utf-8",
                )
                self.gh_log.unlink(missing_ok=True)
                result = self.run_wrapper(*original)
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(self.gh_log.exists(), result.stderr)

    def test_stamper_cannot_change_exact_verdict_or_head(self) -> None:
        self.use_real_stamper()
        self.environment["SHIPYARD_STAMP_SESSION_ID"] = "fixture-session"
        stamper = self.root / "guards/verdict-session-stamp"
        source = stamper.read_text()
        head, other = "a" * 64, "a" * 63 + "b"
        verdict = f"verdict: APPROVE head:{head}"
        body = self.root / "body"
        payload = self.root / "comment.json"
        endpoint = ("api", "repos/owner/repo/issues/5/comments")
        query = ('query=mutation($body:String!){addComment(input:{subjectId:"PR_fixture",'
                 'body:$body}){clientMutationId}}')
        self.environment["GH_REPO"] = "owner/repo"
        before_response = '        if not any(own in arg for arg in result):'
        self.assertIn(before_response, source)
        for args, original_file in (
            ((*endpoint, "-f", f"body={verdict}"), None),
            ((*endpoint, "-F", f"body=@{body}"), body),
            ((*endpoint, "--input", str(payload)), payload),
            (("api", "graphql", "-f", query, "-f", f"body={verdict}"), None),
            (("pr", "close", "5", "--repo", "owner/repo", "--comment", verdict), None),
        ):
            for outgoing in (verdict, f"verdict: HOLD head:{head}", f"verdict: APPROVE head:{other}"):
                with self.subTest(args=args, outgoing=outgoing):
                    body.write_text(verdict)
                    payload.write_text(json.dumps({"body": verdict}))
                    changed_source = (
                        f"        pathlib.Path({str(original_file)!r}).write_text('fixture changed')\n"
                        if original_file else ""
                    )
                    stamper.write_text(source.replace(
                        before_response,
                        changed_source
                        + f"        result = [arg.replace({verdict!r}, {outgoing!r}) for arg in result]\n"
                        + before_response,
                    ))
                    result = self.run_wrapper(*args)
                    if outgoing == verdict:
                        self.assertEqual(result.returncode, 0, result.stderr)
                        self.assertIn(verdict, self.gh_log.read_text())
                        self.gh_log.unlink()
                    else:
                        self.assertEqual(result.returncode, 1, result.stderr)
                        self.assertIn("stamper response does not match", result.stderr)
                        self.assertFalse(self.gh_log.exists())

    def test_api_option_value_is_not_mistaken_for_endpoint(self) -> None:
        result = self.run_wrapper(
            "api",
            "--raw-field",
            "body=repos/other/repo",
            "repos/Generous-Corp/pulp/issues",
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        helper_args = self.helper_log.read_text()
        self.assertIn("--repo Generous-Corp/pulp", helper_args)
        self.assertNotIn("--repo other/repo", helper_args)

    def test_api_placeholders_use_checkout_repository(self) -> None:
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        subprocess.run(
            [
                "git",
                "remote",
                "add",
                "origin",
                "git@github.com:Generous-Corp/pulp.git",
            ],
            cwd=self.root,
            check=True,
        )

        result = self.run_wrapper("api", "repos/{owner}/{repo}/releases")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo Generous-Corp/pulp", self.helper_log.read_text())

    def test_spaced_repo_flag_is_repository_provenance(self) -> None:
        result = self.run_wrapper(
            "pr", "view", "7", "--repo", "danielraffel/Shipyard"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo danielraffel/Shipyard", self.helper_log.read_text())

    def test_attached_short_repo_flag_is_repository_provenance(self) -> None:
        result = self.run_wrapper(
            "pr", "view", "7", "-Rdanielraffel/Shipyard"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo danielraffel/Shipyard", self.helper_log.read_text())

    def test_repo_shaped_option_value_is_not_repository_provenance(self) -> None:
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        subprocess.run(
            [
                "git",
                "remote",
                "add",
                "origin",
                "git@github.com:Generous-Corp/pulp.git",
            ],
            cwd=self.root,
            check=True,
        )

        result = self.run_wrapper("pr", "create", "--title", "-Rrelease/notes")

        self.assertEqual(result.returncode, 0, result.stderr)
        helper_args = self.helper_log.read_text()
        self.assertIn("--repo Generous-Corp/pulp", helper_args)
        self.assertNotIn("--repo release/notes", helper_args)

    def test_real_repo_flag_after_option_payload_wins(self) -> None:
        result = self.run_wrapper(
            "pr",
            "create",
            "--title",
            "-Rrelease/notes",
            "--repo",
            "danielraffel/Shipyard",
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        helper_args = self.helper_log.read_text()
        self.assertIn("--repo danielraffel/Shipyard", helper_args)
        self.assertNotIn("--repo release/notes", helper_args)

    def test_last_repo_flag_wins_after_release_notes_payload(self) -> None:
        result = self.run_wrapper(
            "release",
            "edit",
            "v1",
            "--notes",
            "-Rother/repo",
            "--repo",
            "danielraffel/Shipyard",
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        helper_args = self.helper_log.read_text()
        self.assertIn("--repo danielraffel/Shipyard", helper_args)
        self.assertNotIn("--repo other/repo", helper_args)

    def test_release_upload_allows_exact_existing_assets(self) -> None:
        package = self.root / "Forge Sequencer.pkg"
        checksum = self.root / "Forge Sequencer.pkg.sha256"
        package.write_bytes(b"pkg fixture")
        checksum.write_text("fixture checksum\n", encoding="utf-8")

        result = self.run_wrapper(
            "release",
            "upload",
            "v0.1.0",
            str(package),
            str(checksum),
            "--repo",
            "Generous-Corp/forge-sequencer",
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(
            "--repo Generous-Corp/forge-sequencer", self.helper_log.read_text()
        )
        gh_arguments = self.gh_log.read_text().strip()
        self.assertRegex(
            gh_arguments,
            r"^release upload v0\.1\.0 "
            r"/tmp/shipyard-ghapp-release-upload\.[^/]+/Forge Sequencer\.pkg "
            r"/tmp/shipyard-ghapp-release-upload\.[^/]+/Forge Sequencer\.pkg\.sha256 "
            r"--repo Generous-Corp/forge-sequencer$",
        )
        self.assertNotIn(str(package), gh_arguments)
        self.assertNotIn(str(checksum), gh_arguments)

    def test_release_upload_rejects_clobber_before_token_mint(self) -> None:
        package = self.root / "sequencer.pkg"
        package.write_bytes(b"pkg fixture")

        result = self.run_wrapper(
            "release",
            "upload",
            "v0.1.0",
            str(package),
            "--clobber",
            "--repo",
            "Generous-Corp/forge-sequencer",
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("outside privileged grammar", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_release_upload_replace_existing_is_narrow_and_explicit(self) -> None:
        package = self.root / "sequencer.pkg"
        package.write_bytes(b"pkg fixture")

        result = self.run_wrapper(
            "release",
            "upload",
            "v0.1.0",
            str(package),
            "--replace-existing",
            "--repo",
            "Generous-Corp/forge-sequencer",
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        gh_arguments = self.gh_log.read_text().strip()
        self.assertRegex(
            gh_arguments,
            r"^release upload v0\.1\.0 "
            r"/tmp/shipyard-ghapp-release-upload\.[^/]+/sequencer\.pkg "
            r"--repo Generous-Corp/forge-sequencer --clobber$",
        )

    def test_release_upload_rejects_option_injection_through_tag(self) -> None:
        package = self.root / "sequencer.pkg"
        package.write_bytes(b"pkg fixture")

        result = self.run_wrapper(
            "release",
            "upload",
            "--repo",
            "Generous-Corp/forge-sequencer",
            "--",
            "--clobber",
            str(package),
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("tag is malformed or ambiguous", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_release_upload_allows_native_help_with_explicit_repository(self) -> None:
        result = self.run_wrapper(
            "release",
            "upload",
            "--help",
            "--repo",
            "Generous-Corp/forge-sequencer",
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            self.gh_log.read_text().strip(),
            "release upload --help --repo Generous-Corp/forge-sequencer",
        )

    def test_release_upload_requires_explicit_repository_before_token_mint(self) -> None:
        package = self.root / "sequencer.pkg"
        package.write_bytes(b"pkg fixture")
        self.environment["GH_REPO"] = "Generous-Corp/forge-sequencer"

        result = self.run_wrapper(
            "release", "upload", "v0.1.0", str(package)
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("requires exactly one explicit --repo", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_release_upload_rejects_missing_or_ambiguous_operands(self) -> None:
        package = self.root / "sequencer.pkg"
        package.write_bytes(b"pkg fixture")
        cases = (
            ("v0.1.0",),
            ("https://github.com/acme/repo/releases/tag/v0.1.0", str(package)),
            ("bad tag", str(package)),
            ("v0.1.0", str(self.root / "missing.pkg")),
        )
        for operands in cases:
            with self.subTest(operands=operands):
                self.helper_log.unlink(missing_ok=True)
                self.gh_log.unlink(missing_ok=True)
                result = self.run_wrapper(
                    "release",
                    "upload",
                    *operands,
                    "--repo",
                    "Generous-Corp/forge-sequencer",
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(self.helper_log.exists())
                self.assertFalse(self.gh_log.exists())

    def test_release_upload_rejects_symlink_asset_before_token_mint(self) -> None:
        package = self.root / "sequencer.pkg"
        package.write_bytes(b"pkg fixture")
        linked_package = self.root / "linked.pkg"
        linked_package.symlink_to(package)

        result = self.run_wrapper(
            "release",
            "upload",
            "v0.1.0",
            str(linked_package),
            "--repo",
            "Generous-Corp/forge-sequencer",
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("asset staging failed", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_release_upload_rejects_fifo_without_blocking(self) -> None:
        fifo = self.root / "sequencer.pkg"
        os.mkfifo(fifo)

        result = self.run_wrapper(
            "release",
            "upload",
            "v0.1.0",
            str(fifo),
            "--repo",
            "Generous-Corp/forge-sequencer",
            timeout=2,
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("non-symlink regular file", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_release_upload_does_not_admit_release_lifecycle_broadening(self) -> None:
        package = self.root / "sequencer.pkg"
        package.write_bytes(b"pkg fixture")
        cases = (
            ("release", "create", "v0.1.0", str(package)),
            ("release", "delete", "v0.1.0"),
            ("release", "upload", "v0.1.0", str(package), "--tag", "v0.2.0"),
        )
        for arguments in cases:
            with self.subTest(arguments=arguments):
                self.helper_log.unlink(missing_ok=True)
                self.gh_log.unlink(missing_ok=True)
                result = self.run_wrapper(
                    *arguments,
                    "--repo",
                    "Generous-Corp/forge-sequencer",
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("outside privileged grammar", result.stderr)
                self.assertFalse(self.helper_log.exists())
                self.assertFalse(self.gh_log.exists())

    def test_untrusted_repo_host_fails_before_token_mint(self) -> None:
        result = self.run_wrapper(
            "pr", "view", "7", "--repo", "git.example.com/acme/widgets"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not trusted", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_untrusted_api_hostname_fails_before_token_mint(self) -> None:
        result = self.run_wrapper(
            "api",
            "--hostname",
            "git.example.com",
            "repos/acme/widgets/hooks",
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("must be github.com", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_generic_spaced_untrusted_hostname_fails_untouched(self) -> None:
        result = self.run_wrapper(
            "auth", "token", "--hostname", "git.example.com"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("must be github.com", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_generic_equals_untrusted_hostname_fails_untouched(self) -> None:
        result = self.run_wrapper(
            "auth", "token", "--hostname=git.example.com"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("must be github.com", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_auth_token_short_untrusted_hostname_fails_untouched(self) -> None:
        result = self.run_wrapper("auth", "token", "-h", "git.example.com")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("must be github.com", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_auth_token_attached_short_hostname_fails_untouched(self) -> None:
        for hostname_arg in ("-h=git.example.com", "-hgit.example.com"):
            with self.subTest(hostname_arg=hostname_arg):
                result = self.run_wrapper("auth", "token", hostname_arg)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("must be github.com", result.stderr)
                self.assertFalse(self.helper_log.exists())
                self.assertFalse(self.gh_log.exists())

    def test_unsupported_auth_subcommands_fail_untouched(self) -> None:
        subcommands = ("login", "logout", "refresh", "setup-git", "switch")
        hostname_args = (
            ("-h", "git.example.com"),
            ("-h=git.example.com",),
            ("-hgit.example.com",),
        )
        for subcommand in subcommands:
            for hostname_args_case in hostname_args:
                with self.subTest(subcommand=subcommand, hostname_args=hostname_args_case):
                    result = self.run_wrapper(
                        "auth", subcommand, *hostname_args_case
                    )
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("outside privileged grammar", result.stderr)
                    self.assertFalse(self.helper_log.exists())
                    self.assertFalse(self.gh_log.exists())

    def test_pull_request_url_overrides_checkout_repository(self) -> None:
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        subprocess.run(
            [
                "git",
                "remote",
                "add",
                "origin",
                "git@github.com:Generous-Corp/pulp.git",
            ],
            cwd=self.root,
            check=True,
        )

        result = self.run_wrapper(
            "pr", "view", "https://github.com/danielraffel/Shipyard/pull/487"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        helper_args = self.helper_log.read_text()
        self.assertIn("--repo danielraffel/Shipyard", helper_args)
        self.assertNotIn("--repo Generous-Corp/pulp", helper_args)

    def test_uppercase_scheme_pull_request_url_routes_trusted_host(self) -> None:
        result = self.run_wrapper(
            "pr", "view", "HTTPS://github.com/danielraffel/Shipyard/pull/487"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo danielraffel/Shipyard", self.helper_log.read_text())

    def test_mixed_scheme_untrusted_pull_request_url_fails_untouched(self) -> None:
        result = self.run_wrapper(
            "pr", "view", "HtTpS://attacker.example/a/b/pull/7"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not trusted", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_plain_http_pr_issue_urls_fail_untouched(self) -> None:
        targets = (
            ("pr", "HTTP://github.com/a/b/pull/7"),
            ("issue", "HtTp://attacker.example/a/b/issues/7"),
        )
        for command, target in targets:
            with self.subTest(command=command, target=target):
                result = self.run_wrapper(command, "view", target)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("plain-HTTP", result.stderr)
                self.assertFalse(self.helper_log.exists())
                self.assertFalse(self.gh_log.exists())

    def test_issue_url_is_repository_provenance(self) -> None:
        result = self.run_wrapper(
            "issue", "view", "https://github.com/Generous-Corp/pulp/issues/148"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo Generous-Corp/pulp", self.helper_log.read_text())

    def test_url_and_repo_selector_conflict_fails_before_token_mint(self) -> None:
        result = self.run_wrapper(
            "issue",
            "view",
            "https://github.com/A/one/issues/7",
            "--repo",
            "B/two",
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cannot be combined", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_url_after_option_value_is_repository_provenance(self) -> None:
        result = self.run_wrapper(
            "pr",
            "view",
            "--json",
            "title",
            "https://github.com/danielraffel/Shipyard/pull/487",
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo danielraffel/Shipyard", self.helper_log.read_text())

    def test_untrusted_pull_request_url_fails_before_token_mint(self) -> None:
        result = self.run_wrapper(
            "pr", "view", "https://git.example.com/acme/widgets/pull/7"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not trusted", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_untrusted_gh_host_fails_before_token_mint(self) -> None:
        self.environment["GH_HOST"] = "git.example.com"

        result = self.run_wrapper(
            "issue",
            "view",
            "https://github.com/Generous-Corp/pulp/issues/148",
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not trusted", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_repo_shaped_payload_does_not_override_checkout(self) -> None:
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        subprocess.run(
            [
                "git",
                "remote",
                "add",
                "origin",
                "git@github.com:Generous-Corp/pulp.git",
            ],
            cwd=self.root,
            check=True,
        )

        result = self.run_wrapper("pr", "create", "--body", "repos/other/repo")

        self.assertEqual(result.returncode, 0, result.stderr)
        helper_args = self.helper_log.read_text()
        self.assertIn("--repo Generous-Corp/pulp", helper_args)
        self.assertNotIn("--repo other/repo", helper_args)

    def test_http_url_option_payload_is_not_treated_as_target(self) -> None:
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        subprocess.run(
            [
                "git",
                "remote",
                "add",
                "origin",
                "git@github.com:Owner/checkout.git",
            ],
            cwd=self.root,
            check=True,
        )

        result = self.run_wrapper(
            "pr", "create", "--title", "x", "--body", "http://docs.example/path"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo Owner/checkout", self.helper_log.read_text())

    def test_value_flag_url_payloads_do_not_override_checkout(self) -> None:
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        subprocess.run(
            [
                "git",
                "remote",
                "add",
                "origin",
                "git@github.com:Owner/checkout.git",
            ],
            cwd=self.root,
            check=True,
        )
        cases = (
            ("pr", "merge", "7", "--subject", "https://github.com/other/repo/pull/9"),
            ("pr", "create", "--body", "https://github.com/other/repo/issues/9"),
        )
        for arguments in cases:
            with self.subTest(arguments=arguments):
                result = self.run_wrapper(*arguments)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("--repo Owner/checkout", self.helper_log.read_text())

    def test_close_comment_repo_flag_payload_does_not_override_checkout(self) -> None:
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        subprocess.run(
            [
                "git",
                "remote",
                "add",
                "origin",
                "git@github.com:Generous-Corp/pulp.git",
            ],
            cwd=self.root,
            check=True,
        )

        # The close carries comment text, so it needs the real stamper's
        # identity marker, not the pass-through stand-in.
        scripts = Path(__file__).resolve().parent
        guards = self.root / "guards"
        for source, name in (
            ("ghapp_verdict_session_stamp.py", "verdict-session-stamp"),
            ("ghapp_queue_arm_guard.py", "queue-arm-guard"),
        ):
            (guards / name).write_bytes((scripts / source).read_bytes())
            (guards / name).chmod(0o755)
        result = self.run_wrapper(
            "pr", "close", "7", "--comment", "-Rrelease/notes"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        helper_args = self.helper_log.read_text()
        self.assertIn("--repo Generous-Corp/pulp", helper_args)
        self.assertNotIn("--repo release/notes", helper_args)

    def test_duplicate_target_url_is_not_repository_provenance(self) -> None:
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        subprocess.run(
            [
                "git",
                "remote",
                "add",
                "origin",
                "git@github.com:Generous-Corp/pulp.git",
            ],
            cwd=self.root,
            check=True,
        )

        result = self.run_wrapper(
            "pr",
            "create",
            "--body",
            "https://github.com/other/repo/issues/456",
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        helper_args = self.helper_log.read_text()
        self.assertIn("--repo Generous-Corp/pulp", helper_args)
        self.assertNotIn("--repo other/repo", helper_args)

    def test_unsupported_issue_close_fails_before_token_mint(self) -> None:
        result = self.run_wrapper(
            "issue", "close", "123", "--repo", "danielraffel/Shipyard"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("outside privileged grammar", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_cli_mode_fails_closed_without_repository_provenance(self) -> None:
        result = self.run_wrapper("api", "rate_limit")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("exact repository provenance is required", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertNotIn("ghs_", result.stdout + result.stderr)

    def test_alias_and_extension_invocations_fail_untouched(self) -> None:
        commands = (
            ("dangerous-close-alias", "7"),
            ("alias", "exec", "dangerous-close-alias", "7"),
            ("extension", "exec", "dangerous-extension", "7"),
        )
        for arguments in commands:
            with self.subTest(arguments=arguments):
                result = self.run_wrapper(*arguments)
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(self.helper_log.exists())
                self.assertFalse(self.gh_log.exists())

    def test_repo_view_slug_is_repository_provenance(self) -> None:
        result = self.run_wrapper("repo", "view", "danielraffel/Shipyard")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo danielraffel/Shipyard", self.helper_log.read_text())

    def test_repo_clone_is_outside_privileged_surface(self) -> None:
        result = self.run_wrapper(
            "repo", "clone", "--", "Generous-Corp/pulp", "destination"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("outside privileged grammar", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_repo_option_value_is_not_mistaken_for_positional_repository(self) -> None:
        result = self.run_wrapper(
            "repo",
            "view",
            "--branch",
            "feature/topic",
            "danielraffel/Shipyard",
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        helper_args = self.helper_log.read_text()
        self.assertIn("--repo danielraffel/Shipyard", helper_args)
        self.assertNotIn("--repo feature/topic", helper_args)

    def test_repo_attached_option_value_is_not_positional_repository(self) -> None:
        result = self.run_wrapper(
            "repo",
            "view",
            "-bfeature/topic",
            "danielraffel/Shipyard",
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        helper_args = self.helper_log.read_text()
        self.assertIn("--repo danielraffel/Shipyard", helper_args)
        self.assertNotIn("--repo feature/topic", helper_args)

    def test_repo_url_is_normalized_to_repository_provenance(self) -> None:
        result = self.run_wrapper(
            "repo", "view", "https://github.com/danielraffel/Shipyard"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo danielraffel/Shipyard", self.helper_log.read_text())

    def test_uppercase_scheme_repo_url_routes_trusted_host(self) -> None:
        result = self.run_wrapper(
            "repo", "view", "HTTPS://github.com/danielraffel/Shipyard"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo danielraffel/Shipyard", self.helper_log.read_text())

    def test_mixed_scheme_untrusted_repo_url_fails_untouched(self) -> None:
        result = self.run_wrapper(
            "repo", "view", "HtTpS://attacker.example/a/b"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not trusted", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_gh_repo_environment_is_repository_provenance(self) -> None:
        self.environment["GH_REPO"] = "Generous-Corp/forge"

        result = self.run_wrapper("pr", "view", "47")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo Generous-Corp/forge", self.helper_log.read_text())

    def test_shipyard_route_binds_native_repo_over_checkout(self) -> None:
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        subprocess.run(
            [
                "git",
                "remote",
                "add",
                "origin",
                "git@github.com:Owner/checkout.git",
            ],
            cwd=self.root,
            check=True,
        )
        self.environment["SHIPYARD_GHAPP_REPO"] = "Other/route"

        result = self.run_wrapper("pr", "close", "7")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo Other/route", self.helper_log.read_text())
        self.assertEqual(
            self.gh_env_log.read_text().strip().split("|")[-1],
            "Other/route",
        )

    def test_explicit_repo_overrides_gh_repo_environment(self) -> None:
        self.environment["GH_REPO"] = "Generous-Corp/forge"

        result = self.run_wrapper(
            "repo", "view", "danielraffel/Shipyard"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        helper_args = self.helper_log.read_text()
        self.assertIn("--repo danielraffel/Shipyard", helper_args)
        self.assertNotIn("--repo Generous-Corp/forge", helper_args)

    def test_missing_repo_flag_value_fails_before_token_mint(self) -> None:
        self.environment["GH_REPO"] = "Generous-Corp/forge"

        result = self.run_wrapper("pr", "view", "47", "--repo")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--repo requires", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_later_repo_after_boolean_flag_fails_closed_before_guard(self) -> None:
        result = self.run_wrapper(
            "pr",
            "close",
            "7",
            "--repo",
            "owner/a",
            "--delete-branch",
            "--repo",
            "owner/b",
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("multiple repository selectors", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_repo_selector_after_guarded_boolean_flags_is_authoritative(self) -> None:
        result = self.run_wrapper(
            "pr",
            "merge",
            "7",
            "--auto",
            "--merge",
            "--repo",
            "owner/repo",
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo owner/repo", self.helper_log.read_text())

    def test_boolean_flag_permutations_preserve_following_repo_selector(self) -> None:
        cases = (
            ("pr", "view", "7", "--comments", "--repo", "owner/repo"),
            ("pr", "close", "7", "-d", "--repo", "owner/repo"),
            ("pr", "merge", "7", "-m", "--repo", "owner/repo"),
            ("pr", "merge", "7", "--auto", "--repo", "owner/repo"),
        )
        for arguments in cases:
            with self.subTest(arguments=arguments):
                result = self.run_wrapper(*arguments)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("--repo owner/repo", self.helper_log.read_text())

    def test_overloaded_short_booleans_preserve_repo_across_command_families(self) -> None:
        cases = (
            ("auth", "status", "-a", "--repo", "owner/repo"),
            ("issue", "view", "7", "-c", "--repo", "owner/repo"),
            ("pr", "create", "-f", "--repo", "owner/repo"),
            ("release", "view", "v1", "-w", "--repo", "owner/repo"),
            ("repo", "view", "-w", "--repo", "owner/repo"),
            ("run", "list", "-a", "--repo", "owner/repo"),
            ("secret", "list", "-u", "--repo", "owner/repo"),
            ("workflow", "list", "-a", "--repo", "owner/repo"),
        )
        for arguments in cases:
            with self.subTest(arguments=arguments):
                result = self.run_wrapper(*arguments)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("--repo owner/repo", self.helper_log.read_text())

    def test_overloaded_long_booleans_preserve_repo_across_command_families(self) -> None:
        cases = (
            ("auth", "status", "--active", "--repo", "owner/repo"),
            ("issue", "view", "7", "--comments", "--repo", "owner/repo"),
            ("pr", "create", "--fill", "--repo", "owner/repo"),
            ("release", "edit", "v1", "--draft", "--repo", "owner/repo"),
            ("release", "upload", "v1", __file__, "--repo", "owner/repo"),
            ("repo", "view", "--web", "--repo", "owner/repo"),
            ("run", "list", "--all", "--repo", "owner/repo"),
            ("secret", "list", "--user", "--repo", "owner/repo"),
            ("workflow", "list", "--all", "--repo", "owner/repo"),
        )
        for arguments in cases:
            with self.subTest(arguments=arguments):
                result = self.run_wrapper(*arguments)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("--repo owner/repo", self.helper_log.read_text())

    def test_attached_value_options_preserve_following_repo_selector(self) -> None:
        for option in ("--title=Bug", "-tBug"):
            with self.subTest(option=option):
                result = self.run_wrapper("pr", "create", option, "--repo", "owner/repo")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("--repo owner/repo", self.helper_log.read_text())

    def test_match_head_commit_attached_value_preserves_repo_selector(self) -> None:
        result = self.run_wrapper(
            "pr",
            "merge",
            "7",
            "--match-head-commit=abc123",
            "--repo",
            "owner/repo",
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo owner/repo", self.helper_log.read_text())

    def test_attached_boolean_value_preserves_repo_selector(self) -> None:
        result = self.run_wrapper(
            "release",
            "edit",
            "v1",
            "--latest=false",
            "--repo",
            "owner/repo",
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo owner/repo", self.helper_log.read_text())

    def test_missing_option_value_before_repo_fails_before_token_mint(self) -> None:
        result = self.run_wrapper(
            "pr", "create", "--title", "--repo", "owner/repo"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--title requires a value before --repo", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_explicit_dot_git_repository_name_is_preserved(self) -> None:
        result = self.run_wrapper(
            "pr", "view", "7", "--repo", "owner/project.git"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo owner/project.git", self.helper_log.read_text())

    def test_repo_selector_after_merge_short_boolean_is_authoritative(self) -> None:
        result = self.run_wrapper(
            "pr", "merge", "7", "-m", "--repo", "owner/repo"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo owner/repo", self.helper_log.read_text())

    def test_pr_merge_url_after_strategy_shorthand_routes_target(self) -> None:
        for strategy in ("-m", "-r", "-s"):
            with self.subTest(strategy=strategy):
                result = self.run_wrapper(
                    "pr",
                    "merge",
                    strategy,
                    "https://github.com/owner/target/pull/7",
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("--repo owner/target", self.helper_log.read_text())

    def test_repo_selector_after_close_short_boolean_is_authoritative(self) -> None:
        result = self.run_wrapper(
            "pr", "close", "7", "-d", "--repo", "owner/repo"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo owner/repo", self.helper_log.read_text())

    def test_multiple_repo_selectors_fail_before_token_mint(self) -> None:
        result = self.run_wrapper(
            "pr",
            "view",
            "7",
            "--repo",
            "owner/one",
            "--repo",
            "owner/two",
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("multiple repository selectors", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_auth_token_compatibility_uses_checkout_repository(self) -> None:
        subprocess.run(
            ["git", "init", "-q"],
            cwd=self.root,
            check=True,
        )
        subprocess.run(
            [
                "git",
                "remote",
                "add",
                "origin",
                "git@github.com:Generous-Corp/pulp.git",
            ],
            cwd=self.root,
            check=True,
        )

        result = self.run_wrapper("auth", "token")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo Generous-Corp/pulp", self.helper_log.read_text())
        self.assertEqual(self.gh_log.read_text(), "auth token\n")

    def test_ambiguous_checkout_remotes_fail_before_token_mint(self) -> None:
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        subprocess.run(
            ["git", "remote", "add", "origin", "git@github.com:me/fork.git"],
            cwd=self.root,
            check=True,
        )
        subprocess.run(
            ["git", "remote", "add", "upstream", "git@github.com:org/up.git"],
            cwd=self.root,
            check=True,
        )

        result = self.run_wrapper("pr", "view", "7")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("ambiguous across remotes", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_gh_default_remote_routes_checkout_repository(self) -> None:
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        subprocess.run(
            ["git", "remote", "add", "origin", "git@github.com:me/fork.git"],
            cwd=self.root,
            check=True,
        )
        subprocess.run(
            ["git", "remote", "add", "upstream", "git@github.com:org/up.git"],
            cwd=self.root,
            check=True,
        )
        subprocess.run(
            ["git", "config", "remote.upstream.gh-resolved", "base"],
            cwd=self.root,
            check=True,
        )

        result = self.run_wrapper("pr", "view", "7")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--repo org/up", self.helper_log.read_text())

    def test_existing_merge_guard_uses_app_token_before_native_gh(self) -> None:
        guards = self.root / "guards"
        guard = guards / "merge-guard"
        guard.write_text(
            "#!/bin/sh\n"
            "[ \"$(/usr/bin/sed -n 's/^ *oauth_token: //p' \"${GH_CONFIG_DIR:-/nonexistent}/hosts.yml\" 2>/dev/null)\" = ghs_private_fixture ] || exit 0\n"
            "[ \"${MERGE_GUARD_GH:-}\" = \"$GH_EXPECTED\" ] || exit 0\n"
            "exit 73\n",
            encoding="utf-8",
        )
        guard.chmod(0o755)

        result = self.run_wrapper(
            "pr", "merge", "7", "--repo", "danielraffel/Shipyard"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_inherited_repo_before_merge_subcommand_fails_before_token(self) -> None:
        result = self.run_wrapper(
            "pr", "--repo", "owner/repo", "merge", "7", "--disable-auto"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("outside privileged grammar", result.stderr)
        self.assertFalse(self.helper_log.exists())

    def test_pr_close_guard_uses_app_token_before_native_gh(self) -> None:
        guards = self.root / "guards"
        guard = guards / "pr-close-guard"
        guard.write_text(
            "#!/bin/sh\n"
            "[ \"$(/usr/bin/sed -n 's/^ *oauth_token: //p' \"${GH_CONFIG_DIR:-/nonexistent}/hosts.yml\" 2>/dev/null)\" = ghs_private_fixture ] || exit 0\n"
            "[ \"${GHAPP_REAL_GH:-}\" = \"$GH_EXPECTED\" ] || exit 0\n"
            "exit 74\n",
            encoding="utf-8",
        )
        guard.chmod(0o755)

        result = self.run_wrapper(
            "pr", "close", "7", "--repo", "danielraffel/Shipyard"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_pr_review_url_is_outside_privileged_surface_untouched(self) -> None:
        result = self.run_wrapper(
            "pr",
            "review",
            "--comment",
            "https://github.com/other/repo/pull/7",
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("outside privileged grammar", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_queue_removal_guard_uses_app_token_before_native_gh(self) -> None:
        guards = self.root / "guards"
        guard = guards / "queue-removal-guard"
        guard.write_text(
            "#!/bin/sh\n"
            "[ \"$(/usr/bin/sed -n 's/^ *oauth_token: //p' \"${GH_CONFIG_DIR:-/nonexistent}/hosts.yml\" 2>/dev/null)\" = ghs_private_fixture ] || exit 0\n"
            "[ \"${GHAPP_REAL_GH:-}\" = \"$GH_EXPECTED\" ] || exit 0\n"
            "exit 75\n",
            encoding="utf-8",
        )
        guard.chmod(0o755)

        result = self.run_wrapper(
            "api", "repos/Generous-Corp/pulp/hooks"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_queue_arm_guard_uses_app_token_before_native_gh(self) -> None:
        guards = self.root / "guards"
        guard = guards / "queue-arm-guard"
        guard.write_text(
            "#!/bin/sh\n"
            "[ \"$(/usr/bin/sed -n 's/^ *oauth_token: //p' \"${GH_CONFIG_DIR:-/nonexistent}/hosts.yml\" 2>/dev/null)\" = ghs_private_fixture ] || exit 0\n"
            "[ \"${GHAPP_REAL_GH:-}\" = \"$GH_EXPECTED\" ] || exit 0\n"
            "exit 76\n",
            encoding="utf-8",
        )
        guard.chmod(0o755)

        result = self.run_wrapper(
            "api", "repos/Generous-Corp/pulp/hooks"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    LANDINGS = (
        ("pr", "merge", "7", "--merge", "--repo", "owner/repo"),
        ("pr", "merge", "7", "--auto", "--match-head-commit", "a" * 40, "--repo", "owner/repo"),
        ("api", "graphql", "-f",
         "query=mutation($id:ID!){enablePullRequestAutoMerge(input:{pullRequestId:$id}){clientMutationId}}"),
        ("api", "graphql", "-f",
         "query=mutation($id:ID!){enqueuePullRequest(input:{pullRequestId:$id}){clientMutationId}}"),
        ("api", "-X", "PUT", "repos/owner/repo/pulls/7/merge", "-f", "sha=" + "a" * 40),
    )
    REMOVALS = (
        ("pr", "merge", "7", "--disable-auto", "--repo", "owner/repo"),
        ("api", "graphql", "-f",
         "query=mutation($id:ID!){dequeuePullRequest(input:{id:$id}){clientMutationId}}"),
        ("api", "graphql", "-f",
         "query=mutation($id:ID!){disablePullRequestAutoMerge(input:{pullRequestId:$id}){clientMutationId}}"),
    )
    READS = (
        ("api", "repos/Generous-Corp/pulp/hooks"),
        ("api", "repos/owner/repo/pulls/7/merge"),
        ("api", "graphql", "-f", "query=query{viewer{login}}"),
        ("pr", "view", "7", "--repo", "owner/repo"),
    )

    def fresh(self) -> None:
        """A clean fixture for one subtest, bound to owner/repo."""
        self.temporary.cleanup()
        self.setUp()
        self.environment["GH_REPO"] = "owner/repo"

    def run_quiet(self, *args: str) -> subprocess.CompletedProcess[str]:
        """The wrapper with an empty standard input, so a request that reads
        its body from stdin cannot wait on the test runner's."""
        return subprocess.run(
            [str(self.wrapper), *args],
            cwd=self.root,
            env=self.environment,
            text=True,
            capture_output=True,
            check=False,
            stdin=subprocess.DEVNULL,
            timeout=60,
        )

    def break_guard(self, name: str, how: str) -> None:
        guard = self.root / "guards" / name
        if how == "missing":
            guard.unlink()
        elif how == "not executable":
            guard.chmod(0o644)
        elif how == "unreadable":
            guard.chmod(0o311)

    def test_a_missing_queue_arm_guard_refuses_every_landing(self) -> None:
        for how in ("missing", "not executable", "unreadable"):
            for arguments in self.LANDINGS:
                with self.subTest(how=how, arguments=arguments):
                    self.fresh()
                    self.break_guard("queue-arm-guard", how)
                    result = self.run_quiet(*arguments)
                    self.assertEqual(result.returncode, 1, result.stderr)
                    self.assertIn(
                        "ghapp: queue-arm-guard is not installed; run `shipyard guards install`",
                        result.stderr,
                    )
                    self.assertFalse(self.gh_log.exists(), "the landing reached gh")

    def test_a_missing_queue_arm_guard_still_passes_reads_and_removals(self) -> None:
        for arguments in self.READS + self.REMOVALS:
            with self.subTest(arguments=arguments):
                self.fresh()
                self.break_guard("queue-arm-guard", "missing")
                result = self.run_quiet(*arguments)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertTrue(self.gh_log.exists())

    def test_a_missing_queue_removal_guard_refuses_every_removal(self) -> None:
        for arguments in self.REMOVALS:
            with self.subTest(arguments=arguments):
                self.fresh()
                self.break_guard("queue-removal-guard", "missing")
                result = self.run_quiet(*arguments)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn(
                    "ghapp: queue-removal-guard is not installed; run `shipyard guards install`",
                    result.stderr,
                )
                self.assertFalse(self.gh_log.exists(), "the removal reached gh")
        for arguments in self.READS + self.LANDINGS[:5]:
            with self.subTest(arguments=arguments):
                self.fresh()
                self.break_guard("queue-removal-guard", "missing")
                result = self.run_quiet(*arguments)
                self.assertEqual(result.returncode, 0, result.stderr)

    def queue_kinds(self, *arguments: str) -> set[str]:
        """What the wrapper's own classifier says about one request, run
        under /bin/bash exactly as the wrapper defines it."""
        wrapper = WRAPPER.read_text(encoding="utf-8")
        start = wrapper.index("ghapp_queue_body() {")
        body_end = wrapper.index("\n}\n", wrapper.index("ghapp_queue_mutation_kinds() {")) + 3
        script = self.root / "kinds.sh"
        script.write_text(wrapper[start:body_end], encoding="utf-8")
        result = subprocess.run(
            ["/bin/bash", "-c", 'set -euo pipefail; source "$0"; ghapp_queue_mutation_kinds "$@"',
             str(script), *arguments],
            text=True, capture_output=True, check=True, stdin=subprocess.DEVNULL, timeout=30,
        )
        return set(result.stdout.split())

    def test_every_landing_shape_is_classified(self) -> None:
        body = self.root / "body.json"
        body.write_text('{"query":"mutation{enqueuePullRequest(input:{})}"}', encoding="utf-8")
        escaped = self.root / "escaped.json"
        escaped.write_text('{"query":"mutation{\\u0065nqueuePullRequest(input:{})}"}',
                           encoding="utf-8")
        # A symlinked body counts as both whatever it points at now: what gh
        # reads later may not be what this check read.
        harmless = self.root / "harmless.json"
        harmless.write_text('{"query":"query{viewer{login}}"}', encoding="utf-8")
        link = self.root / "link.json"
        link.symlink_to(harmless)
        fifo = self.root / "fifo"
        os.mkfifo(fifo)
        merge = "repos/o/r/pulls/7/merge"
        landings = {
            "--method as its own argument": ("api", "--method", "PUT", merge),
            "-X lower case": ("api", "-X", "put", merge),
            "-XPUT combined": ("api", "-XPUT", merge),
            "--method= combined": ("api", "--method=put", merge),
            "leading slash": ("api", "-X", "PUT", "/" + merge),
            "full URL": ("api", "-X", "PUT", "https://api.github.com/" + merge),
            "GHES URL": ("api", "-X", "PUT", "https://ghe.example.com/api/v3/" + merge),
            "trailing slash": ("api", "-X", "PUT", merge + "/"),
            "query string": ("api", "-X", "PUT", merge + "?x=1"),
            "query string after a slash": ("api", "-X", "PUT", merge + "/?x=1"),
            "upper-case path": ("api", "-X", "PUT", "REPOS/O/R/PULLS/7/MERGE"),
            "field-implied method": ("api", merge, "-f", "sha=x"),
            "method-override header": ("api", "-H", "X-HTTP-Method-Override: PUT", merge),
            "graphql by path": ("api", "/graphql", "-f", "query=mutation{enqueuePullRequest}"),
            "graphql by URL": ("api", "https://api.github.com/graphql", "-f",
                               "query=mutation{enablePullRequestAutoMerge(input:{})}"),
            "--raw-field": ("api", "graphql", "--raw-field", "query=mutation{mergePullRequest}"),
            "-F literal": ("api", "graphql", "-F", "query=mutation{mergePullRequest}"),
            "alias": ("api", "graphql", "-f", "query=mutation{ a: enqueuePullRequest(input:{}) }"),
            "comment and newlines": ("api", "graphql", "-f",
                                     "query=mutation # landing\n{\n  EnqueuePullRequest\n}"),
            "--input file": ("api", "graphql", "--input", str(body)),
            "@file": ("api", "graphql", "-f", f"query=@{body}"),
            "JSON escapes": ("api", "graphql", "--input", str(escaped)),
            "--input stdin": ("api", "graphql", "--input", "-"),
            "--input /dev/stdin": ("api", "graphql", "--input", "/dev/stdin"),
            "--input fifo": ("api", "graphql", "--input", str(fifo)),
            "--input symlink": ("api", "graphql", "--input", str(link)),
            "--input=": ("api", "graphql", f"--input={body}"),
            "@/dev/stdin": ("api", "graphql", "-f", "query=@/dev/stdin"),
            "pr merge": ("pr", "merge", "7"),
            "pr -R before merge": ("pr", "-R", "o/r", "merge", "7"),
            "pr --repo before merge": ("pr", "--repo", "o/r", "merge", "7", "--auto"),
            "pr --repo= before merge": ("pr", "--repo=o/r", "merge", "7"),
        }
        for label, arguments in landings.items():
            with self.subTest(label):
                self.assertIn("landing", self.queue_kinds(*arguments), arguments)
        reads = {
            "GET merge state": ("api", merge),
            "full-URL GET": ("api", "https://api.github.com/" + merge),
            "explicit GET with a field": ("api", "-X", "GET", merge, "-f", "a=1"),
            "graphql query": ("api", "graphql", "-f", "query=query{viewer{login}}"),
            "pull": ("api", "repos/o/r/pulls/7"),
            "pr view after -R": ("pr", "-R", "o/r", "view", "7"),
        }
        for label, arguments in reads.items():
            with self.subTest(label):
                self.assertEqual(self.queue_kinds(*arguments), set(), arguments)
        self.assertEqual(self.queue_kinds("pr", "--repo", "o/r", "merge", "7", "--disable-auto"),
                         {"removal"})

    def test_a_missing_queue_arm_guard_refuses_the_new_shapes_end_to_end(self) -> None:
        for arguments in (
            ("api", "--method", "PUT", "repos/owner/repo/pulls/7/merge"),
            ("api", "-X", "PUT", "/repos/owner/repo/pulls/7/merge/"),
            ("api", "-X", "PUT", "repos/owner/repo/pulls/7/merge?a=1"),
            ("api", "/graphql", "-f", "query=mutation{enqueuePullRequest(input:{})}"),
            ("pr", "-R", "owner/repo", "merge", "7"),
        ):
            with self.subTest(arguments=arguments):
                self.fresh()
                self.break_guard("queue-arm-guard", "missing")
                result = self.run_quiet(*arguments)
                self.assertNotEqual(result.returncode, 0, result.stderr)
                # `pr -R <repo> merge` is already outside ghapp's grammar.
                self.assertTrue(
                    "queue-arm-guard is not installed" in result.stderr
                    or "outside privileged grammar" in result.stderr,
                    result.stderr,
                )
                self.assertFalse(self.gh_log.exists(), "the landing reached gh")

    def test_installed_queue_guards_judge_as_before(self) -> None:
        for arguments in self.LANDINGS + self.REMOVALS + self.READS:
            with self.subTest(arguments=arguments):
                self.fresh()
                result = self.run_quiet(*arguments)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertTrue(self.gh_log.exists())

    def test_branch_refresh_guard_uses_app_token_before_native_gh(self) -> None:
        guards = self.root / "guards"
        guard = guards / "branch-refresh-guard"
        guard.write_text(
            "#!/bin/sh\n"
            "[ \"$(/usr/bin/sed -n 's/^ *oauth_token: //p' \"${GH_CONFIG_DIR:-/nonexistent}/hosts.yml\" 2>/dev/null)\" = ghs_private_fixture ] || exit 0\n"
            "[ \"${GHAPP_REAL_GH:-}\" = \"$GH_EXPECTED\" ] || exit 0\n"
            "exit 77\n",
            encoding="utf-8",
        )
        guard.chmod(0o755)

        result = self.run_wrapper(
            "api", "repos/Generous-Corp/pulp/hooks"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_absent_branch_refresh_guard_is_optional(self) -> None:
        self.assertFalse((self.root / "guards" / "branch-refresh-guard").exists())

        result = self.run_wrapper(
            "api", "repos/Generous-Corp/pulp/hooks"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(self.gh_log.exists())

    def test_missing_pr_close_guard_fails_before_native_gh(self) -> None:
        (self.root / "guards/pr-close-guard").unlink()

        result = self.run_wrapper(
            "pr", "close", "7", "--repo", "danielraffel/Shipyard"
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("required PR-close guard is unavailable", result.stderr)
        self.assertTrue(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_mutation_capable_surfaces_dispatch_pr_close_guard(self) -> None:
        commands = (
            ("api", "repos/owner/repo/issues/7", "-XPATCH", "-fstate=closed"),
            ("pr", "close", "7", "--repo", "owner/repo"),
            ("pr", "create", "--title", "fixture", "--repo", "owner/repo"),
            ("pr", "merge", "7", "--merge", "--repo", "owner/repo"),
            ("pr", "update-branch", "7", "--repo", "owner/repo"),
            ("release", "edit", "v1", "--draft", "--repo", "owner/repo"),
            ("run", "cancel", "1", "--repo", "owner/repo"),
            ("run", "rerun", "1", "--repo", "owner/repo"),
            ("secret", "set", "NAME", "--body", "value", "--repo", "owner/repo"),
            ("variable", "set", "NAME", "--body", "value", "--repo", "owner/repo"),
            ("workflow", "run", "build.yml", "--repo", "owner/repo"),
        )
        for command in commands:
            with self.subTest(command=command):
                self.guard_log.unlink(missing_ok=True)
                result = self.run_wrapper(*command)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.guard_log.read_text().strip(), " ".join(command))


    def test_api_binding_uses_the_python_that_passed_the_probe(self) -> None:
        dead = self.bin / "python3"
        dead.write_text(XCODE_LICENSE_SHIM, encoding="utf-8")
        dead.chmod(0o755)
        resolver = self.shipyard.read_text(encoding="utf-8")
        self.shipyard.write_text(
            resolver.replace("#!/usr/bin/env python3", f"#!{sys.executable}", 1),
            encoding="utf-8",
        )
        wrapper = self.wrapper.read_text(encoding="utf-8")
        self.assertIn('trusted_path="/opt/', wrapper)
        wrapper = wrapper.replace('trusted_path="/opt/', f'trusted_path="{self.bin}:/opt/', 1)
        candidates = "/opt/homebrew/bin/python3 /usr/local/bin/python3 /usr/bin/python3"
        self.assertIn(candidates, wrapper)
        self.wrapper.write_text(
            wrapper.replace(candidates, f'"{dead}" "{sys.executable}"', 1),
            encoding="utf-8",
        )
        self.use_real_stamper()
        stamper = self.root / "guards/verdict-session-stamp"
        needle = "def main(args: list[str]) -> int:"
        source = stamper.read_text()
        self.assertIn(needle, source)
        stamper.write_text(source.replace(needle, needle + "\n    assert sys.flags.isolated and 'GH_TOKEN' not in os.environ"))
        self.environment["GH_REPO"] = "owner/repo"
        for override in (sys.executable, None):
            with self.subTest(override=override):
                if override is None:
                    self.environment.pop("SHIPYARD_GHAPP_PYTHON_BINARY", None)
                else:
                    self.environment["SHIPYARD_GHAPP_PYTHON_BINARY"] = override
                result = self.run_wrapper("api", "repos/o/r")
                self.assertEqual(result.returncode, 0, result.stderr)
                query = 'mutation($body:String!){addComment(input:{subjectId:"fixture",body:$body}){clientMutationId}}'
                comment = self.run_wrapper("api", "graphql", "-f", "query=" + query, "-f", "body=fixture")
                self.assertEqual(comment.returncode, 0, comment.stderr)
                self.assertIn("shipyard-identity:", self.gh_log.read_text())
                escaped = self.run_wrapper("api", "repos/o/r", "-X", "GET", "-f", r"filter=\u0061")
                self.assertEqual(escaped.returncode, 0, escaped.stderr)

    def test_dead_python_override_fails_loudly_and_prints_the_cause(self) -> None:
        """End-to-end: the shipped wrapper, with a dead interpreter pinned."""
        shim = self.root / "dead-python3"
        shim.write_text(XCODE_LICENSE_SHIM, encoding="utf-8")
        shim.chmod(0o755)
        self.environment["SHIPYARD_GHAPP_PYTHON_BINARY"] = str(shim)

        result = self.run_wrapper("api", "rate_limit", "--repo", "owner/repo")

        self.assertNotEqual(result.returncode, 0)
        # The cause, not merely the wrapper's own conclusion about its input.
        self.assertIn(
            "You have not agreed to the Xcode license agreements", result.stderr
        )
        self.assertIn(str(shim), result.stderr)
        self.assertIn("does not run", result.stderr)

    def test_dead_git_override_fails_loudly_and_prints_the_cause(self) -> None:
        shim = self.root / "dead-git"
        shim.write_text(XCODE_LICENSE_SHIM, encoding="utf-8")
        shim.chmod(0o755)
        self.environment["SHIPYARD_GHAPP_GIT_BINARY"] = str(shim)

        result = self.run_wrapper("api", "rate_limit", "--repo", "owner/repo")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn(
            "You have not agreed to the Xcode license agreements", result.stderr
        )
        self.assertIn(str(shim), result.stderr)

    # Identity binding: which installation the token is minted for, and
    # saying so when GitHub refuses.

    def minted_repos(self) -> list[str]:
        if not self.helper_log.exists():
            return []
        repos = []
        for line in self.helper_log.read_text().splitlines():
            words = line.split()
            if "--repo" in words:
                repos.append(words[words.index("--repo") + 1])
        return repos

    def write_create_gh(self, output: str, status: int = 0) -> None:
        self.gh.write_text(
            "#!/bin/sh\n"
            "printf '%s\\n' \"$*\" > \"$GH_LOG\"\n"
            f"printf '%s\\n' '{output}'\n"
            f"exit {status}\n",
            encoding="utf-8",
        )
        self.gh.chmod(0o755)

    def owner_register_calls(self) -> list[str]:
        if not self.resolver_log.exists():
            return []
        return [
            line
            for line in self.resolver_log.read_text().splitlines()
            if " owner register " in f" {line} "
        ]

    def test_pr_create_registers_the_owner_without_changing_its_output(self) -> None:
        url = "https://github.com/owner/repo/pull/77"
        self.write_create_gh(url)
        result = self.run_wrapper(
            "pr", "create", "--title", "x", "--body", "y", "--repo", "owner/repo"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, url + "\n")
        self.assertEqual(
            self.owner_register_calls(),
            [
                f"--mode shipyard --global-dir {self.root / 'governed global'} "
                "owner register --pr 77 --repo owner/repo --after-create"
            ],
        )

    def test_pr_create_value_that_looks_like_web_does_not_disable_registration(
        self,
    ) -> None:
        self.write_create_gh("https://github.com/owner/repo/pull/77")
        result = self.run_wrapper(
            "pr", "create", "--title", "--web", "--body", "x",
            "--repo", "owner/repo",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.owner_register_calls()), 1)

    def test_pr_create_rejects_a_boolean_token_as_the_repo_value(self) -> None:
        self.write_create_gh("https://github.com/owner/repo/pull/77")
        result = self.run_wrapper(
            "pr", "create", "--title", "x", "--repo", "--web",
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--repo requires a value before --web", result.stderr)
        self.assertFalse(self.helper_log.exists())
        self.assertFalse(self.gh_log.exists())

    def test_pr_create_boolean_assignments_honor_true_for_dry_guards(self) -> None:
        self.make_duplicate_fixture()
        for option in ("--dry-run=true", "--web=true"):
            with self.subTest(option=option):
                result = self.run_wrapper(
                    "pr", "create", option, "--title", "x", "--body", "y",
                    "--repo", "owner/repo",
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.owner_register_calls(), [])

    def test_pr_create_boolean_assignments_honor_false_for_dry_guards(self) -> None:
        self.make_duplicate_fixture()
        for option in ("--dry-run=false", "--web=false"):
            with self.subTest(option=option):
                result = self.run_wrapper(
                    "pr", "create", option, "--title", "x", "--body", "y",
                    "--repo", "owner/repo",
                )
                self.assertEqual(result.returncode, 1)
                self.assertIn("#555", result.stderr)

    def test_pr_create_that_fails_or_prints_no_pull_request_registers_nothing(
        self,
    ) -> None:
        self.write_create_gh("no url here", status=1)
        result = self.run_wrapper(
            "pr", "create", "--title", "x", "--body", "y", "--repo", "owner/repo"
        )
        self.assertEqual(result.returncode, 1)
        self.write_create_gh("a pull request already exists")
        result = self.run_wrapper(
            "pr", "create", "--title", "x", "--body", "y", "--repo", "owner/repo"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.owner_register_calls(), [])

    def test_a_cancelled_pr_create_stops_the_native_create(self) -> None:
        started = self.root / "create-started"
        finished = self.root / "create-finished"
        self.gh.write_text(
            "#!/bin/sh\n"
            f"touch '{started}'\n"
            "sleep 5\n"
            f"touch '{finished}'\n",
            encoding="utf-8",
        )
        self.gh.chmod(0o755)
        process = subprocess.Popen(
            [str(self.wrapper), "pr", "create", "--title", "x", "--body", "y",
             "--repo", "owner/repo"],
            cwd=self.root,
            env=self.environment,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        deadline = time.monotonic() + 20
        while not started.exists() and time.monotonic() < deadline:
            time.sleep(0.05)
        self.assertTrue(started.exists())
        process.terminate()
        process.communicate(timeout=20)
        time.sleep(0.5)
        self.assertFalse(finished.exists(), "gh outlived the cancelled wrapper")
        self.assertEqual(process.returncode, -signal.SIGTERM.value)

    def test_pr_create_still_passes_its_stdin_to_gh(self) -> None:
        self.gh.write_text(
            "#!/bin/sh\n"
            "cat > \"$GH_LOG\"\n"
            "printf '%s\\n' https://github.com/owner/repo/pull/78\n",
            encoding="utf-8",
        )
        self.gh.chmod(0o755)
        result = subprocess.run(
            [str(self.wrapper), "pr", "create", "--title", "x", "--body-file", "-",
             "--repo", "owner/repo"],
            cwd=self.root,
            env=self.environment,
            input="the body\n",
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.gh_log.read_text(), "the body\n")

    def make_duplicate_fixture(
        self, other_base: str = "main", head: str = "other"
    ) -> None:
        """A checkout on branch `feature`, and a gh whose open-PR list holds
        one pull request with the same head tree (and `other_base`)."""
        env = {**os.environ, "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_SYSTEM": "/dev/null"}
        def git(*args: str) -> str:
            return subprocess.run(
                ["git", *args], cwd=self.root, env=env, text=True, check=True,
                capture_output=True,
            ).stdout.strip()
        git("init", "-q", "-b", "feature")
        (self.root / "f.txt").write_text("x\n")
        git("add", "f.txt")
        git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "c")
        tree = git("rev-parse", "HEAD^{tree}")
        listing = json.dumps({"data": {"repository": {
            "defaultBranchRef": {"name": "main"},
            "pullRequests": {"nodes": [{
                "number": 555, "url": "https://github.com/owner/repo/pull/555",
                "baseRefName": other_base, "headRefName": head,
                "isCrossRepository": False,
                "headRef": {"target": {"tree": {"oid": tree}}},
            }]},
        }}})
        (self.root / "graphql.json").write_text(listing)
        self.gh.write_text(
            "#!/bin/sh\n"
            "if [ \"$1 $2\" = 'api graphql' ]; then cat \"$GRAPHQL_FIXTURE\"; exit 0; fi\n"
            "printf '%s\\n' \"$*\" > \"$GH_LOG\"\n"
            "printf '%s\\n' https://github.com/owner/repo/pull/556\n",
            encoding="utf-8",
        )
        self.gh.chmod(0o755)
        self.environment["GRAPHQL_FIXTURE"] = str(self.root / "graphql.json")

    def test_pr_create_refuses_a_duplicate_of_an_open_pull_request(self) -> None:
        self.make_duplicate_fixture()
        result = self.run_wrapper(
            "pr", "create", "--title", "x", "--body", "y", "--repo", "owner/repo"
        )
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("#555", result.stderr)
        self.assertIn("/pull/555", result.stderr)
        self.assertFalse(self.gh_log.exists(), "gh pr create must not run")
        self.assertEqual(self.owner_register_calls(), [])

    def test_pr_create_duplicate_guard_parses_attached_short_head_and_base(self) -> None:
        self.make_duplicate_fixture()
        result = self.run_wrapper(
            "pr", "create", "-Hfeature", "-Bmain", "--title", "x",
            "--body", "y", "--repo", "owner/repo",
        )
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("#555", result.stderr)
        self.assertFalse(self.gh_log.exists(), "gh pr create must not run")

    def test_pr_create_refuses_a_duplicate_on_the_same_head_branch(self) -> None:
        self.make_duplicate_fixture(head="feature")
        result = self.run_wrapper(
            "pr", "create", "--title", "x", "--body", "y", "--repo", "owner/repo"
        )
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("#555", result.stderr)
        self.assertFalse(self.gh_log.exists(), "gh pr create must not run")

    def test_pr_create_duplicate_guard_paginates_open_pull_requests(self) -> None:
        self.make_duplicate_fixture()
        duplicate = json.loads((self.root / "graphql.json").read_text())
        pages = self.root / "graphql-pages"
        pages.mkdir()
        for index in range(101):
            page = {
                "data": {
                    "repository": {
                        "defaultBranchRef": {"name": "main"},
                        "pullRequests": {
                            "nodes": [],
                            "pageInfo": {
                                "hasNextPage": index < 100,
                                "endCursor": (
                                    f"cursor-{index}" if index < 100 else None
                                ),
                            },
                        },
                    }
                }
            }
            if index == 100:
                page = duplicate
                page["data"]["repository"]["pullRequests"]["pageInfo"] = {
                    "hasNextPage": False,
                    "endCursor": None,
                }
            (pages / f"page-{index}.json").write_text(
                json.dumps(page), encoding="utf-8"
            )
        count_path = self.root / "graphql-count"
        self.environment.update(
            GRAPHQL_PAGES=str(pages),
            GRAPHQL_COUNT=str(count_path),
        )
        self.gh.write_text(
            "#!/bin/sh\n"
            "if [ \"$1 $2\" = 'api graphql' ]; then\n"
            "  count=0\n"
            "  if [ -f \"$GRAPHQL_COUNT\" ]; then count=$(cat \"$GRAPHQL_COUNT\"); fi\n"
            "  cat \"$GRAPHQL_PAGES/page-$count.json\"\n"
            "  printf '%s' $((count + 1)) > \"$GRAPHQL_COUNT\"\n"
            "  exit 0\n"
            "fi\n"
            "printf '%s\\n' \"$*\" > \"$GH_LOG\"\n"
            "printf '%s\\n' https://github.com/owner/repo/pull/556\n",
            encoding="utf-8",
        )
        self.gh.chmod(0o755)
        result = self.run_wrapper(
            "pr", "create", "--title", "x", "--body", "y", "--repo", "owner/repo"
        )
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("#555", result.stderr)
        self.assertFalse(self.gh_log.exists(), "gh pr create must not run")

    def test_pr_create_proceeds_when_the_open_pull_request_list_is_malformed(self) -> None:
        self.make_duplicate_fixture()
        (self.root / "graphql.json").write_text('{"errors":[{"message":"boom"}]}')
        result = self.run_wrapper(
            "pr", "create", "--title", "x", "--body", "y", "--repo", "owner/repo"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(self.gh_log.exists(), "gh pr create must run")
        self.assertIn("creating anyway", result.stderr)

    def test_pr_create_proceeds_when_the_page_cursor_repeats(self) -> None:
        self.make_duplicate_fixture()
        page = json.loads((self.root / "graphql.json").read_text())
        page["data"]["repository"]["pullRequests"]["nodes"] = []
        page["data"]["repository"]["pullRequests"]["pageInfo"] = {"hasNextPage": True, "endCursor": "same"}
        (self.root / "graphql.json").write_text(json.dumps(page))
        result = self.run_wrapper(
            "pr", "create", "--title", "x", "--body", "y", "--repo", "owner/repo"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(self.gh_log.exists(), "gh pr create must run")

    def test_pr_create_allows_the_same_tree_on_a_different_base(self) -> None:
        self.make_duplicate_fixture(other_base="release")
        result = self.run_wrapper(
            "pr", "create", "--title", "x", "--body", "y", "--repo", "owner/repo"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(self.gh_log.exists())

    def test_pr_create_duplicate_guard_honours_the_operator_override(self) -> None:
        self.make_duplicate_fixture()
        self.environment["SHIPYARD_GHAPP_ALLOW_DUPLICATE_PR"] = "1"
        result = self.run_wrapper(
            "pr", "create", "--title", "x", "--body", "y", "--repo", "owner/repo"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("SHIPYARD_GHAPP_ALLOW_DUPLICATE_PR", result.stderr)

    def test_the_duplicate_refusal_does_not_name_its_override(self) -> None:
        self.make_duplicate_fixture()
        result = self.run_wrapper(
            "pr", "create", "--title", "x", "--body", "y", "--repo", "owner/repo"
        )
        self.assertNotIn("ALLOW", result.stderr)

    def test_a_pr_created_before_gh_failed_a_later_step_is_still_registered(
        self,
    ) -> None:
        self.write_create_gh("https://github.com/owner/repo/pull/77", status=1)
        result = self.run_wrapper(
            "pr", "create", "--title", "x", "--body", "y", "--repo", "owner/repo"
        )
        self.assertEqual(result.returncode, 1)
        self.assertEqual(len(self.owner_register_calls()), 1)

    def test_a_pr_create_dry_run_registers_nothing(self) -> None:
        self.write_create_gh("https://github.com/owner/repo/pull/77")
        result = self.run_wrapper(
            "pr", "create", "--dry-run", "--title", "x", "--body", "y",
            "--repo", "owner/repo",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.owner_register_calls(), [])

    def make_checkout(self, remote: str) -> None:
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        subprocess.run(
            ["git", "remote", "add", "origin", remote], cwd=self.root, check=True
        )

    def fail_gh_with(self, stderr: str, code: int) -> None:
        self.gh.write_text(
            "#!/bin/sh\n"
            "[ \"$(/usr/bin/sed -n 's/^ *oauth_token: //p' \"${GH_CONFIG_DIR:-/nonexistent}/hosts.yml\" 2>/dev/null)\" = ghs_private_fixture ] || exit 92\n"
            "printf '%s\\n' \"$*\" > \"$GH_LOG\"\n"
            "printf 'partial-stdout\\n'\n"
            f"printf '%s\\n' '{stderr}' >&2\n"
            f"exit {code}\n",
            encoding="utf-8",
        )

    def test_fleet_alias_binds_the_installation(self) -> None:
        self.make_checkout("git@github.com:danielraffel/tartci.git")
        self.environment["SHIPYARD_GH_APP_REPO"] = "Generous-Corp/pulp"

        result = self.run_wrapper("pr", "view", "7")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.minted_repos(), ["Generous-Corp/pulp"])
        self.assertEqual(
            self.gh_env_log.read_text().strip().split("|")[-1], "Generous-Corp/pulp"
        )

    def test_canonical_name_outranks_alias_and_gh_repo(self) -> None:
        self.environment["SHIPYARD_GHAPP_REPO"] = "Generous-Corp/pulp"
        self.environment["SHIPYARD_GH_APP_REPO"] = "generous-corp/PULP"
        self.environment["GH_REPO"] = "danielraffel/tartci"

        result = self.run_wrapper("pr", "view", "7")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.minted_repos(), ["Generous-Corp/pulp"])

    def test_alias_outranks_gh_repo(self) -> None:
        self.environment["SHIPYARD_GH_APP_REPO"] = "Generous-Corp/pulp"
        self.environment["GH_REPO"] = "danielraffel/tartci"

        result = self.run_wrapper("pr", "view", "7")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.minted_repos(), ["Generous-Corp/pulp"])

    def test_conflicting_explicit_bindings_are_refused_naming_both(self) -> None:
        self.environment["SHIPYARD_GHAPP_REPO"] = "Generous-Corp/pulp"
        self.environment["SHIPYARD_GH_APP_REPO"] = "danielraffel/tartci"

        result = self.run_wrapper("pr", "view", "7")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("SHIPYARD_GHAPP_REPO=Generous-Corp/pulp", result.stderr)
        self.assertIn("SHIPYARD_GH_APP_REPO=danielraffel/tartci", result.stderr)
        self.assertIn("disagree", result.stderr)
        self.assertEqual(self.minted_repos(), [])
        self.assertFalse(self.gh_log.exists())

    def test_repos_path_binds_to_its_repo_from_a_foreign_checkout(self) -> None:
        self.make_checkout("git@github.com:danielraffel/tartci.git")
        for endpoint in (
            "repos/Generous-Corp/pulp/actions/runners",
            "/repos/Generous-Corp/pulp/actions/runners?per_page=1",
        ):
            with self.subTest(endpoint=endpoint):
                self.helper_log.unlink(missing_ok=True)
                result = self.run_wrapper("api", endpoint)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.minted_repos(), ["Generous-Corp/pulp"])

    def test_org_path_from_a_foreign_checkout_is_refused_before_minting(self) -> None:
        self.make_checkout("git@github.com:danielraffel/tartci.git")
        for endpoint in (
            "orgs/Generous-Corp/actions/runners?per_page=1",
            "/orgs/Generous-Corp/actions/runners",
        ):
            with self.subTest(endpoint=endpoint):
                result = self.run_wrapper("api", endpoint)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(
                    "ghapp: this request targets org Generous-Corp, but the App token "
                    "would be minted for danielraffel/tartci (from cwd:",
                    result.stderr,
                )
                self.assertIn(
                    "a different installation. Bind it: "
                    "GH_REPO=Generous-Corp/<some-repo> ghapp ...",
                    result.stderr,
                )
                self.assertEqual(self.minted_repos(), [])
                self.assertFalse(self.gh_log.exists())

    def test_org_path_proceeds_when_checkout_or_binding_matches(self) -> None:
        self.make_checkout("git@github.com:generous-corp/pulp.git")
        result = self.run_wrapper("api", "orgs/Generous-Corp/actions/runners")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.minted_repos(), ["generous-corp/pulp"])

        self.helper_log.unlink()
        self.environment["GH_REPO"] = "Generous-Corp/pulp"
        subprocess.run(
            ["git", "remote", "set-url", "origin", "git@github.com:danielraffel/tartci.git"],
            cwd=self.root,
            check=True,
        )
        result = self.run_wrapper("api", "orgs/Generous-Corp/actions/runners")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.minted_repos(), ["Generous-Corp/pulp"])

    def test_forbidden_from_a_mismatched_binding_is_called_an_identity_mismatch(self) -> None:
        self.environment["GH_REPO"] = "danielraffel/tartci"
        native = "gh: Resource not accessible by integration (HTTP 403)"
        self.fail_gh_with(native, 1)

        result = self.run_wrapper("api", "orgs/Generous-Corp/actions/runners")

        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertIn("partial-stdout", result.stderr)
        self.assertIn(native, result.stderr)
        self.assertIn(
            "ghapp: token was minted for installation covering danielraffel/tartci "
            "(bound via GH_REPO); the request targeted orgs/Generous-Corp/actions/runners. "
            "If the target belongs to another account/org, bind with "
            "GH_REPO=Generous-Corp/<repo>. This is an identity mismatch, not proof that "
            "a permission is missing.",
            result.stderr,
        )
        self.assertNotIn("lacks this permission", result.stderr)

    def test_forbidden_from_the_targets_own_installation_says_permission_missing(self) -> None:
        native = "gh: Resource not accessible by integration (HTTP 403)"
        self.fail_gh_with(native, 1)

        result = self.run_wrapper("api", "repos/Generous-Corp/pulp/actions/runners")

        self.assertEqual(result.returncode, 1)
        self.assertIn(native, result.stderr)
        self.assertIn(
            "ghapp: token was minted for installation covering Generous-Corp/pulp "
            "(bound via api path repos/Generous-Corp/pulp), which is the target's own "
            "installation: the installation for Generous-Corp/pulp lacks this permission.",
            result.stderr,
        )
        self.assertNotIn("identity mismatch", result.stderr)

    def test_not_found_on_a_foreign_org_is_annotated_and_exit_code_kept(self) -> None:
        self.environment["SHIPYARD_GH_APP_REPO"] = "danielraffel/tartci"
        native = "gh: Not Found (HTTP 404)"
        self.fail_gh_with(native, 4)

        result = self.run_wrapper("api", "orgs/Generous-Corp/actions/runners")

        self.assertEqual(result.returncode, 4)
        self.assertIn(native, result.stderr)
        self.assertIn("(bound via SHIPYARD_GH_APP_REPO)", result.stderr)
        self.assertIn("This is an identity mismatch", result.stderr)

    def test_forbidden_without_a_concrete_target_gets_no_verdict(self) -> None:
        self.environment["GH_REPO"] = "Generous-Corp/pulp"
        native = "gh: Resource not accessible by integration (HTTP 403)"
        self.fail_gh_with(native, 1)
        for endpoint in (
            ("graphql", "-f", "query=mutation{enablePullRequestAutoMerge(input:{pullRequestId:\"x\"}){clientMutationId}}"),
            ("rate_limit",),
            ("repos/{owner}/{repo}/actions/runners",),
        ):
            with self.subTest(endpoint=endpoint[0]):
                result = self.run_wrapper("api", *endpoint)
                self.assertEqual(result.returncode, 1)
                self.assertIn(native, result.stderr)
                self.assertIn(
                    "ghapp: token was minted for installation covering Generous-Corp/pulp "
                    f"(bound via GH_REPO); the account that owns what {endpoint[0]} touches "
                    "could not be determined from the request, so this refusal is neither "
                    "attributed to an identity mismatch nor to a missing permission.",
                    result.stderr,
                )
                self.assertNotIn("This is an identity mismatch", result.stderr)
                self.assertNotIn("lacks this permission", result.stderr)

    def test_forbidden_on_the_bound_org_says_permission_missing(self) -> None:
        self.environment["GH_REPO"] = "generous-corp/pulp"
        self.fail_gh_with("gh: Resource not accessible by integration (HTTP 403)", 1)

        result = self.run_wrapper("api", "orgs/Generous-Corp/hooks")

        self.assertEqual(result.returncode, 1)
        self.assertIn(
            "the installation for generous-corp/pulp lacks this permission.", result.stderr
        )
        self.assertNotIn("identity mismatch", result.stderr)

    def test_closed_stderr_falls_back_to_plain_exec(self) -> None:
        self.environment["GH_REPO"] = "danielraffel/tartci"
        self.fail_gh_with("gh: Resource not accessible by integration (HTTP 403)", 1)

        result = subprocess.run(
            ["/bin/bash", "-c", '"$0" api orgs/Generous-Corp/actions/runners 2>&-', str(self.wrapper)],
            cwd=self.root,
            env=self.environment,
            text=True,
            capture_output=True,
            check=False,
        )

        self.assertEqual(result.returncode, 1)
        self.assertNotIn("ghapp: token was minted", result.stdout + result.stderr)

    def test_broken_stderr_pipe_keeps_the_native_exit_code(self) -> None:
        self.environment["GH_REPO"] = "danielraffel/tartci"
        self.fail_gh_with("gh: Resource not accessible by integration (HTTP 403)", 1)

        result = subprocess.run(
            [
                "/bin/bash",
                "-c",
                '"$0" api orgs/Generous-Corp/actions/runners 2>&1 >/dev/null | : ; '
                'echo "status=${PIPESTATUS[0]}"',
                str(self.wrapper),
            ],
            cwd=self.root,
            env=self.environment,
            text=True,
            capture_output=True,
            check=False,
        )

        self.assertIn("status=1", result.stdout)
        self.assertNotIn("status=141", result.stdout)

    def test_graphql_query_from_stdin_reaches_native_gh_inline(self) -> None:
        self.use_real_stamper()
        body = self.root / "stdin-seen"
        self.gh.write_text(
            "#!/bin/sh\n"
            "[ \"$(/usr/bin/sed -n 's/^ *oauth_token: //p' \"${GH_CONFIG_DIR:-/nonexistent}/hosts.yml\" 2>/dev/null)\" = ghs_private_fixture ] || exit 92\n"
            "printf '%s\\n' \"$*\" > \"$GH_LOG\"\n"
            f"cat > '{body}'\n",
            encoding="utf-8",
        )

        result = subprocess.run(
            [str(self.wrapper), "api", "graphql", "--input", "-"],
            cwd=self.root,
            env={**self.environment, "GH_REPO": "Generous-Corp/pulp"},
            input='{"query":"query{viewer{login}}"}',
            text=True,
            capture_output=True,
            check=False,
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.gh_log.read_text(),
                         "api graphql --raw-field query=query{viewer{login}}\n")
        self.assertEqual(body.read_text(), "")

    def test_term_is_forwarded_to_native_gh_and_capture_is_removed(self) -> None:
        marker = self.root / "gh-got-term"
        capture_log = self.root / "gh-stderr-path"
        self.gh.write_text(
            "#!/bin/bash\n"
            "[ \"$(/usr/bin/sed -n 's/^ *oauth_token: //p' \"${GH_CONFIG_DIR:-/nonexistent}/hosts.yml\" 2>/dev/null)\" = ghs_private_fixture ] || exit 92\n"
            # Linux exposes the stderr target under /proc; macOS needs lsof.
            f"if [ -e /proc/$$/fd/2 ]; then readlink /proc/$$/fd/2; "
            f"else /usr/sbin/lsof -a -p $$ -d 2 -Fn | sed -n 's/^n//p'; fi > '{capture_log}'\n"
            f"trap 'echo term > \"{marker}\"; exit 143' TERM\n"
            "i=0; while [ \"$i\" -lt 600 ]; do sleep 0.1; i=$((i+1)); done\n",
            encoding="utf-8",
        )
        process = subprocess.Popen(
            [str(self.wrapper), "api", "repos/Generous-Corp/pulp/hooks"],
            cwd=self.root,
            env=self.environment,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        deadline = time.monotonic() + 20
        while not capture_log.exists() or not capture_log.read_text().strip():
            self.assertLess(time.monotonic(), deadline, "gh never started")
            time.sleep(0.05)
        capture = Path(capture_log.read_text().strip())
        self.assertTrue(capture.name.startswith("shipyard-ghapp-api-stderr."), capture)
        self.assertTrue(capture.exists())

        process.terminate()
        process.communicate(timeout=10)

        self.assertEqual(process.returncode, -signal.SIGTERM.value)
        self.assertEqual(marker.read_text().strip(), "term")
        self.assertFalse(capture.exists(), "capture file must not outlive ghapp")

    def test_failed_api_call_sends_its_error_body_to_stderr(self) -> None:
        # Native gh prints the error body on stdout; a caller that reads stdout
        # before the exit code would count `{"message":"Not Found"}` as data.
        body = '{"message":"Not Found","status":"404"}'
        self.gh.write_text(
            "#!/bin/sh\n"
            "[ \"$(/usr/bin/sed -n 's/^ *oauth_token: //p' \"${GH_CONFIG_DIR:-/nonexistent}/hosts.yml\" 2>/dev/null)\" = ghs_private_fixture ] || exit 92\n"
            f"printf '%s\\n' '{body}'\n"
            "printf 'gh: Not Found (HTTP 404)\\n' >&2\n"
            "exit 1\n",
            encoding="utf-8",
        )

        result = self.run_wrapper("api", "repos/Generous-Corp/pulp/pulls/999999")

        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertIn(body, result.stderr)
        self.assertIn("gh: Not Found (HTTP 404)", result.stderr)

    def test_successful_api_call_keeps_its_body_on_stdout(self) -> None:
        # Control for the test above: the same fixture shape, exit 0.
        body = '{"number":7}'
        self.gh.write_text(
            "#!/bin/sh\n"
            "[ \"$(/usr/bin/sed -n 's/^ *oauth_token: //p' \"${GH_CONFIG_DIR:-/nonexistent}/hosts.yml\" 2>/dev/null)\" = ghs_private_fixture ] || exit 92\n"
            f"printf '%s\\n' '{body}'\n"
            "exit 0\n",
            encoding="utf-8",
        )

        result = self.run_wrapper("api", "repos/Generous-Corp/pulp/pulls/7")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, body + "\n")
        self.assertNotIn(body, result.stderr)

    def test_unrelated_api_failure_is_passed_through_unannotated(self) -> None:
        native = "gh: Bad credentials (HTTP 401)"
        self.fail_gh_with(native, 3)

        result = self.run_wrapper("api", "repos/Generous-Corp/pulp/hooks")

        self.assertEqual(result.returncode, 3)
        # The failed call's stdout body moves to stderr ahead of gh's own
        # message; nothing else is added.
        self.assertEqual(result.stdout, "")
        self.assertEqual(result.stderr.strip(), f"partial-stdout\n{native}")

    def test_non_api_commands_are_not_annotated(self) -> None:
        self.environment["GH_REPO"] = "danielraffel/tartci"
        native = "GraphQL: Resource not accessible by integration (addComment)"
        self.fail_gh_with(native, 1)

        result = self.run_wrapper("pr", "view", "7")

        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stderr.strip(), native)
        self.assertEqual(self.minted_repos(), ["danielraffel/tartci"])


class GhappInterpreterHealthTests(unittest.TestCase):
    """An interpreter is acceptable only if it RUNS, not if it is executable."""

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary.name)

    def tearDown(self) -> None:
        self.temporary.cleanup()

    def write_stub(self, name: str, body: str) -> Path:
        path = self.root / name
        path.write_text(body, encoding="utf-8")
        path.chmod(0o755)
        return path

    def probe_block(self) -> str:
        """The selection helpers as they appear in the wrapper, not a copy.

        A reimplementation here would pass while the shipped wrapper regressed,
        which is the class of test this whole change exists to stop writing.
        """
        wrapper = WRAPPER.read_text(encoding="utf-8")
        start = wrapper.index("shipyard_rejected_candidates=()")
        end = wrapper.index('python_binary="${SHIPYARD_GHAPP_PYTHON_BINARY:-}"')
        block = wrapper[start:end]
        self.assertIn("shipyard_probe_binary() {", block)
        return block

    def run_probe(self, candidate: Path, *probe_argv: str) -> subprocess.CompletedProcess[str]:
        script = (
            "set -uo pipefail\n"
            + self.probe_block()
            + '\nif shipyard_probe_binary python "$1" "${@:2}"; then\n'
            '    echo ACCEPTED\n'
            "else\n"
            '    echo REJECTED\n'
            "    shipyard_print_rejected_candidates\n"
            "fi\n"
        )
        return subprocess.run(
            ["/bin/bash", "-c", script, "probe", str(candidate), *probe_argv],
            text=True,
            capture_output=True,
            check=False,
        )

    def test_executable_but_dead_interpreter_is_rejected_with_its_own_stderr(self) -> None:
        shim = self.write_stub("python3", XCODE_LICENSE_SHIM)
        self.assertTrue(os.access(shim, os.X_OK), "control: the shim must pass -x")

        result = self.run_probe(shim, "-I", "-c", "import sys")

        self.assertIn("REJECTED", result.stdout)
        self.assertIn("You have not agreed to the Xcode license agreements", result.stderr)
        self.assertIn(str(shim), result.stderr)
        self.assertIn("exit 69", result.stderr)

    def test_a_working_interpreter_is_accepted_and_records_nothing(self) -> None:
        result = self.run_probe(Path(sys.executable), "-I", "-c", "import sys")

        self.assertIn("ACCEPTED", result.stdout)
        self.assertNotIn("does not run", result.stderr)

    def test_dead_git_is_rejected_by_the_same_probe(self) -> None:
        shim = self.write_stub("git", XCODE_LICENSE_SHIM)

        result = self.run_probe(shim, "--version")

        self.assertIn("REJECTED", result.stdout)
        self.assertIn("You have not agreed to the Xcode license agreements", result.stderr)

    def test_candidate_order_prefers_a_homebrew_build_over_the_xcode_shim(self) -> None:
        wrapper = WRAPPER.read_text(encoding="utf-8")
        for kind, expected in (
            ("python3", "/opt/homebrew/bin/python3 /usr/local/bin/python3 /usr/bin/python3"),
            ("git", "/opt/homebrew/bin/git /usr/local/bin/git /usr/bin/git"),
        ):
            with self.subTest(kind=kind):
                needle = f"for candidate in {expected}; do"
                self.assertTrue(
                    needle in wrapper,
                    f"ghapp no longer selects {kind} in the order {expected!r}",
                )

    def test_no_candidate_is_accepted_on_an_executability_test_alone(self) -> None:
        """`-x` may screen an absent path; it may never be the acceptance test."""
        wrapper = WRAPPER.read_text(encoding="utf-8")
        start = wrapper.index("shipyard_rejected_candidates=()")
        end = wrapper.index("git_binary=")
        selection = wrapper[start:end]
        for loop in re.finditer(r"for candidate in [^\n]+\n(.*?)\n    done", selection, re.S):
            body = loop.group(1)
            self.assertTrue(
                "shipyard_probe_binary" in body,
                "a candidate loop accepts without an execution probe",
            )
            self.assertFalse(
                '-x "$candidate"' in body,
                "a candidate loop accepts on an -x test alone",
            )


if __name__ == "__main__":
    unittest.main()
