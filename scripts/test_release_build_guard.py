#!/usr/bin/env python3
from __future__ import annotations

import hashlib
import importlib
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from contextlib import redirect_stdout
from io import StringIO
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import package_release  # noqa: E402
import release_build_guard as guard  # noqa: E402


def _stub_runner(calls: list[list[str]]):
    """Real `ps`, canned answers for the slow or host-specific tools."""

    def run(args, timeout, env):
        calls.append(list(args))
        if args[0] == "ps":
            return guard._run_diagnostic(args, timeout, env)
        if args[0] == "sample":
            Path(args[args.index("-file") + 1]).write_text("Call graph:\n  wait4\n", encoding="utf-8")
            return ""
        if args[0] == "security":
            return f"{' '.join(args[1:])}: ok\n"
        return f"{args[0]} output\n"

    return run


class BoundedBuildTests(unittest.TestCase):
    def test_module_imports_without_pwd_as_on_windows(self) -> None:
        try:
            with mock.patch.dict(sys.modules, {"pwd": None}):
                reloaded = importlib.reload(guard)
                self.assertEqual(reloaded._real_home(), os.environ.get("HOME", "/"))
        finally:
            importlib.reload(guard)

    @unittest.skipIf(shutil.which("ps") is None, "needs ps")
    def test_stalled_build_is_killed_after_writing_diagnostics(self) -> None:
        calls: list[list[str]] = []
        with tempfile.TemporaryDirectory() as temp:
            diag = Path(temp) / "diag"
            marker = Path(temp) / "child.pid"
            script = f"sleep 120 & echo $! > {marker}; echo compiling-shipyard; sleep 120"

            def diagnose(*args, **kwargs):
                return guard.capture_diagnostics(*args, run=_stub_runner(calls), **kwargs)

            started = time.monotonic()
            with redirect_stdout(StringIO()) as out, self.assertRaises(guard.BuildTimedOut) as raised:
                guard.run_bounded(["/bin/sh", "-c", script], cwd=Path(temp), timeout=1.0,
                                  diagnostics_dir=diag, diagnose=diagnose)
            self.assertLess(time.monotonic() - started, 30)
            self.assertNotEqual(raised.exception.code, 0)
            self.assertIn("stall-report.txt", str(raised.exception.code))
            report = (diag / "stall-report.txt").read_text(encoding="utf-8")
            child = int(marker.read_text(encoding="utf-8").strip())
            for section in ("process tree", "lsof", "sample", "last output lines", "default keychain"):
                self.assertIn(f"===== {section}", report)
            # The tree is the build's own processes, found by real ps.
            self.assertIn("sleep 120", report)
            self.assertIn(str(child), report)
            self.assertIn("compiling-shipyard", report)
            self.assertIn("show-keychain-info: ok", report)
            self.assertIn("wait4", report)
            self.assertIn("compiling-shipyard", (diag / "cargo-build.log").read_text(encoding="utf-8"))
            self.assertIn("compiling-shipyard", out.getvalue())
            self.assertTrue(any(c[0] == "lsof" and str(child) in c[-1] for c in calls))
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                try:
                    os.kill(child, 0)
                except ProcessLookupError:
                    break
                time.sleep(0.05)
            else:
                os.kill(child, 9)
                self.fail("a build child outlived the time limit")

    def test_a_child_that_ignores_sigterm_is_still_killed(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            marker = Path(temp) / "child.pid"
            # The leader exits on SIGTERM; its child ignores SIGTERM.
            script = f"(trap '' TERM; exec sleep 120) & echo $! > {marker}; sleep 120"
            with redirect_stdout(StringIO()), self.assertRaises(guard.BuildTimedOut), \
                    mock.patch.object(guard, "KILL_GRACE_SECS", 0.5):
                guard.run_bounded(["/bin/sh", "-c", script], cwd=Path(temp), timeout=1.0,
                                  diagnostics_dir=Path(temp), diagnose=lambda *a, **k: Path(temp) / "r")
            child = int(marker.read_text(encoding="utf-8").strip())
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                try:
                    os.kill(child, 0)
                except ProcessLookupError:
                    break
                time.sleep(0.05)
            else:
                os.kill(child, 9)
                self.fail("a SIGTERM-ignoring child outlived the build kill")

    def test_report_keeps_sections_collected_before_a_kill(self) -> None:
        def run(args, timeout, env):
            if args[0] == "ps":
                return "100 1 100 S 01:00 0.0 cargo build\n"
            raise KeyboardInterrupt  # the step is killed while lsof runs

        with tempfile.TemporaryDirectory() as temp, redirect_stdout(StringIO()):
            with self.assertRaises(KeyboardInterrupt):
                guard.capture_diagnostics(100, ["last cargo line\n"], Path(temp), run=run, redact=lambda t: t)
            report = (Path(temp) / "stall-report.txt").read_text(encoding="utf-8")
        self.assertIn("last cargo line", report)
        self.assertIn("cargo build", report)

    def test_signing_refuses_binaries_other_than_the_built_ones(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            binary, companion = root / "shipyard", root / "shipyard-workstream-provider"
            binary.write_bytes(b"built")
            companion.write_bytes(b"built companion")
            manifest = root / "manifest.sha256"
            with redirect_stdout(StringIO()):
                package_release.write_build_manifest(manifest, [binary, companion])
                package_release.verify_build_manifest(manifest, [binary, companion])
                binary.write_bytes(b"swapped")
                with self.assertRaises(SystemExit) as raised:
                    package_release.verify_build_manifest(manifest, [binary, companion])
                self.assertIn("refusing to sign", str(raised.exception.code))
                with self.assertRaises(SystemExit):
                    package_release.verify_build_manifest(root / "missing", [binary, companion])

    def test_skip_build_checks_the_manifest_before_anything_runs(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            binary, companion = root / "shipyard", root / "shipyard-workstream-provider"
            binary.write_bytes(b"a")
            companion.write_bytes(b"b")
            manifest = root / "manifest.sha256"
            manifest.write_text("0" * 64 + "  shipyard\n" + "0" * 64 + "  shipyard-workstream-provider\n")
            args = package_release.parse_args([
                "--target", "macos-arm64", "--skip-build", "--binary", str(binary),
                "--companion-binary", str(companion), "--tag", "v1.0.0", "--dist-dir", str(root / "dist")])
            with mock.patch.dict(os.environ, {package_release.BUILD_MANIFEST_ENV: str(manifest)}), \
                    mock.patch.object(package_release, "smoke_binary_pair") as smoke, \
                    redirect_stdout(StringIO()), self.assertRaises(SystemExit) as raised:
                package_release.package(args)
            smoke.assert_not_called()
            self.assertIn("refusing to sign", str(raised.exception.code))

    def test_windows_stops_the_tree_with_taskkill_not_process_groups(self) -> None:
        proc = mock.Mock(pid=4242)
        ran: list[list[str]] = []
        for taskkill_error in (None, FileNotFoundError("taskkill")):
            with self.subTest(taskkill_error=taskkill_error):
                ran.clear()
                proc.reset_mock()

                def fake_run(args, **kwargs):
                    ran.append(list(args))
                    if taskkill_error:
                        raise taskkill_error
                    return subprocess.CompletedProcess(args, 0, "", "")

                with mock.patch.object(guard, "_is_windows", return_value=True), \
                        mock.patch.object(guard.subprocess, "run", side_effect=fake_run), \
                        mock.patch.object(guard.os, "killpg", side_effect=AssertionError("POSIX only")):
                    guard._stop_group(proc)
                self.assertEqual(ran, [["taskkill", "/T", "/F", "/PID", "4242"]])
                proc.kill.assert_called_once()

    def test_windows_popen_uses_a_new_process_group_not_a_session(self) -> None:
        with mock.patch.object(guard, "_is_windows", return_value=True):
            kwargs = guard._popen_group_kwargs()
        self.assertIn("creationflags", kwargs)
        self.assertNotIn("start_new_session", kwargs)
        self.assertEqual(guard._popen_group_kwargs(), {"start_new_session": True})

    def test_windows_timeout_path_kills_the_build_without_posix_calls(self) -> None:
        ran: list[list[str]] = []

        def fake_run(args, **kwargs):
            ran.append(list(args))
            return subprocess.CompletedProcess(args, 0, "", "")

        with tempfile.TemporaryDirectory() as temp, redirect_stdout(StringIO()), \
                mock.patch.object(guard, "_is_windows", return_value=True), \
                mock.patch.object(guard, "_popen_group_kwargs", return_value={}), \
                mock.patch.object(guard.subprocess, "run", side_effect=fake_run), \
                mock.patch.object(guard.os, "killpg", side_effect=AssertionError("POSIX only")):
            started = time.monotonic()
            with self.assertRaises(guard.BuildTimedOut):
                guard.run_bounded(["/bin/sh", "-c", "exec sleep 60"], cwd=Path(temp), timeout=0.5,
                                  diagnostics_dir=Path(temp), diagnose=lambda *a, **k: Path(temp) / "r")
            self.assertLess(time.monotonic() - started, 20)
        self.assertEqual(ran[0][:4], ["taskkill", "/T", "/F", "/PID"])

    def test_a_build_that_cannot_start_is_a_build_failure(self) -> None:
        with tempfile.TemporaryDirectory() as temp, redirect_stdout(StringIO()):
            with self.assertRaises(guard.BuildFailed):
                guard.run_bounded([str(Path(temp) / "no-such-cargo")], cwd=Path(temp), timeout=5,
                                  diagnostics_dir=Path(temp))

    def test_a_diagnostic_that_cannot_run_is_reported_not_raised(self) -> None:
        with mock.patch.object(guard.subprocess, "run", side_effect=PermissionError("denied")):
            self.assertIn("could not run", guard._run_diagnostic(["lsof"], 5))

    def test_failed_build_raises_build_failed_without_diagnostics(self) -> None:
        diagnose = mock.Mock()
        with tempfile.TemporaryDirectory() as temp, redirect_stdout(StringIO()):
            with self.assertRaises(guard.BuildFailed):
                guard.run_bounded(["/bin/sh", "-c", "echo boom; exit 3"], cwd=Path(temp), timeout=30,
                                  diagnostics_dir=Path(temp), diagnose=diagnose)
        diagnose.assert_not_called()

    def test_stdin_is_closed_and_output_is_timestamped_and_redacted(self) -> None:
        read_fd, write_fd = os.pipe()
        saved = os.dup(0)
        os.dup2(read_fd, 0)
        try:
            with tempfile.TemporaryDirectory() as temp, redirect_stdout(StringIO()) as out:
                guard.run_bounded(["/bin/sh", "-c", "read line || echo eof; echo s3cret-token"],
                                  cwd=Path(temp), timeout=10, diagnostics_dir=Path(temp),
                                  redact=lambda t: t.replace("s3cret-token", "<redacted>"))
                log = (Path(temp) / "cargo-build.log").read_text(encoding="utf-8")
        finally:
            os.dup2(saved, 0)
            for fd in (saved, read_fd, write_fd):
                os.close(fd)
        self.assertIn("eof", log)
        self.assertNotIn("s3cret-token", log + out.getvalue())
        self.assertRegex(log, r"^\[\d\d:\d\d:\d\dZ \+\s*\d+\.\ds\] eof", )

    def test_diagnostics_list_only_the_build_tree_and_redact(self) -> None:
        ps = "\n".join([
            "  100     1   100 S 01:00 0.0 cargo build --release",
            "  101   100   100 S 01:00 0.0 rustc --crate-name shipyard",
            "  102   101   100 S 01:00 0.0 cc -o build-script",
            "  103     1   100 S 01:00 0.0 orphaned-build-script",
            "  200     1   200 S 01:00 0.0 notarytool --password hunter2",
        ])

        def run(args, timeout, env):
            if args[0] == "ps":
                return ps
            return "hunter2 seen\n"

        with tempfile.TemporaryDirectory() as temp, redirect_stdout(StringIO()):
            path = guard.capture_diagnostics(100, ["last hunter2 line\n"], Path(temp), run=run,
                                             redact=lambda t: t.replace("hunter2", "<redacted>"))
            report = path.read_text(encoding="utf-8")
        self.assertIn("orphaned-build-script", report)
        self.assertIn("cc -o build-script", report)
        self.assertNotIn("notarytool", report)
        self.assertNotIn("hunter2", report)

    def test_sample_targets_prefer_leaves_then_root(self) -> None:
        rows = guard.parse_ps("100 1 100 x\n101 100 100 x\n102 101 100 x\n103 100 100 x\n")
        self.assertEqual(guard.sample_targets(guard.build_tree(rows, 100), 100), [102, 103, 100])
        self.assertEqual(len(guard.sample_targets(guard.build_tree(rows, 100), 100, limit=1)), 1)

    def test_network_env_defaults_do_not_override_the_operator(self) -> None:
        env = guard.build_env({"CARGO_NET_RETRY": "2", "PATH": "/bin"})
        self.assertEqual(env["CARGO_NET_RETRY"], "2")
        self.assertEqual(env["CARGO_HTTP_TIMEOUT"], "60")
        self.assertEqual(env["CARGO_HTTP_LOW_SPEED_LIMIT"], "10")
        self.assertEqual(env["CARGO_TERM_PROGRESS_WHEN"], "never")
        self.assertEqual(env["GIT_TERMINAL_PROMPT"], "0")
        self.assertEqual(env["CARGO_REGISTRIES_CRATES_IO_PROTOCOL"], "sparse")

    def _fetch(self, outcomes, *, attempts=guard.FETCH_ATTEMPTS):
        calls: list[dict] = []
        sleeps: list[float] = []
        queue = list(outcomes)

        def runner(args, **kwargs):
            calls.append({"args": args, **kwargs})
            outcome = queue.pop(0)
            if outcome is not None:
                raise outcome

        with redirect_stdout(StringIO()):
            try:
                result = guard.fetch_with_retries(
                    cwd=Path("/repo"),
                    diagnostics_dir=Path("/diag"),
                    attempts=attempts,
                    env={"PATH": "/bin"},
                    sleep=sleeps.append,
                    runner=runner,
                )
                error = None
            except SystemExit as exc:
                result, error = None, exc
        return result, error, calls, sleeps

    def test_fetch_retries_a_slow_transfer_then_succeeds(self) -> None:
        slow = guard.BuildFailed("download of config.json failed; transfer too slow")
        result, error, calls, sleeps = self._fetch([slow, guard.BuildTimedOut("stalled"), None])
        self.assertIsNone(error)
        self.assertEqual(result, 3)
        self.assertEqual(sleeps, [30.0, 90.0])
        for call in calls:
            self.assertEqual(call["args"], ["cargo", "fetch", "--locked"])
            self.assertEqual(call["timeout"], guard.FETCH_ATTEMPT_TIMEOUT_SECS)
            self.assertEqual(call["env"]["CARGO_NET_RETRY"], "10")
        self.assertEqual(
            [c["diagnostics_dir"] for c in calls],
            [Path("/diag/fetch-attempt-1"), Path("/diag/fetch-attempt-2"), Path("/diag/fetch-attempt-3")],
        )

    def test_fetch_gives_up_after_its_attempts_and_names_each_failure(self) -> None:
        failure = guard.BuildFailed("transfer too slow")
        result, error, calls, sleeps = self._fetch([failure] * guard.FETCH_ATTEMPTS)
        self.assertIsInstance(error, guard.BuildFailed)
        self.assertEqual(len(calls), guard.FETCH_ATTEMPTS)
        self.assertEqual(sleeps, list(guard.FETCH_BACKOFF_SECS))
        self.assertIn(f"failed after {guard.FETCH_ATTEMPTS} attempts", str(error))
        self.assertIn("attempt 4: transfer too slow", str(error))

    def test_fetch_retries_fit_inside_the_workflow_step_limit(self) -> None:
        import yaml

        workflow = yaml.safe_load(
            (Path(__file__).resolve().parents[1] / ".github" / "workflows" / "release.yml").read_text(
                encoding="utf-8"
            )
        )
        step = next(
            s for s in workflow["jobs"]["sign-and-upload-macos"]["steps"]
            if s.get("name") == "Use vendored crate sources, else fetch with retries"
        )
        worst = guard.FETCH_ATTEMPTS * guard.FETCH_ATTEMPT_TIMEOUT_SECS + sum(guard.FETCH_BACKOFF_SECS)
        self.assertLessEqual(worst + 60, int(step["timeout-minutes"]) * 60)
        self.assertTrue(step["run"].strip().splitlines()[-1].startswith("python3 scripts/release_build_guard.py seed "))
        vendor = next(
            s for s in workflow["jobs"]["vendor-crates"]["steps"] if s.get("id") == "vendor"
        )
        self.assertLessEqual(worst + 60, int(vendor["timeout-minutes"]) * 60)

    def test_timeout_is_configurable_and_validated(self) -> None:
        self.assertEqual(guard.timeout_seconds({}), 20 * 60)
        self.assertEqual(guard.timeout_seconds({guard.TIMEOUT_ENV: "2.5"}), 150)
        for bad in ("0", "-1", "soon"):
            with self.assertRaises(SystemExit):
                guard.timeout_seconds({guard.TIMEOUT_ENV: bad})

    def test_release_build_runs_cargo_verbose_under_the_guard(self) -> None:
        with mock.patch.object(guard, "run_bounded") as bounded, \
                mock.patch.dict(os.environ, {guard.TIMEOUT_ENV: "7", guard.DIAGNOSTICS_ENV: "/tmp/diag-x"}):
            package_release.build_release(None)
        args = bounded.call_args.args[0]
        self.assertEqual(args[:3], ["cargo", "build", "-v"])
        self.assertIn("--locked", args)
        kwargs = bounded.call_args.kwargs
        self.assertEqual(kwargs["timeout"], 7 * 60)
        self.assertEqual(kwargs["diagnostics_dir"], Path("/tmp/diag-x"))
        self.assertEqual(kwargs["env"]["GIT_TERMINAL_PROMPT"], "0")

    def test_macos_build_disables_objcopy_strip_and_strips_binaries(self) -> None:
        target = package_release.TARGETS["macos-arm64"]
        with mock.patch.object(package_release.release_build_guard, "run_bounded") as bounded:
            with tempfile.TemporaryDirectory() as temp:
                diagnostics = Path(temp)
                (diagnostics / "cargo-build.log").write_text("build ok\n", encoding="utf-8")
                with mock.patch.dict(os.environ, {guard.DIAGNOSTICS_ENV: str(diagnostics)}):
                    package_release.build_release(None, target)
            env = bounded.call_args.kwargs["env"]
        self.assertEqual(env["CARGO_PROFILE_RELEASE_STRIP"], "false")
        self.assertEqual(env["CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_STRIP"], "false")

    def test_macos_strip_records_before_and_after_sizes(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            binaries = [Path(temp) / "shipyard", Path(temp) / "shipyard-workstream-provider"]
            for binary in binaries:
                binary.write_bytes(b"debug-info-placeholder")
            with mock.patch.object(package_release, "run") as run:
                package_release.strip_macos_binaries(binaries)
        self.assertEqual(run.call_args_list[0].args[0][:2], ["/usr/bin/strip", "-S"])
        self.assertEqual(run.call_args_list[1].args[0][:2], ["/usr/bin/strip", "-S"])

    def test_objcopy_failure_in_build_log_fails_and_clean_log_is_negative_control(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            log = Path(temp) / "cargo-build.log"
            log.write_text("build ok\n", encoding="utf-8")
            with mock.patch.object(package_release.release_build_guard, "run_bounded"):
                with mock.patch.dict(os.environ, {guard.DIAGNOSTICS_ENV: temp}):
                    package_release.build_release(None)
            log.write_text("warning: stripping debug info with `rust-objcopy` failed\n", encoding="utf-8")
            with mock.patch.object(package_release.release_build_guard, "run_bounded"):
                with mock.patch.dict(os.environ, {guard.DIAGNOSTICS_ENV: temp}):
                    with self.assertRaisesRegex(SystemExit, "rust-objcopy"):
                        package_release.build_release(None)

    def test_build_only_builds_records_hashes_and_packages_nothing(self) -> None:
        args = package_release.parse_args(["--target", "macos-arm64", "--build-only"])
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            manifest = root / "m.sha256"
            names = (package_release.BIN_NAME, package_release.COMPANION_BIN_NAME)

            def fake_path(target, cargo_target, name=package_release.BIN_NAME):
                path = root / name
                path.write_bytes(b"debug info\n" + name.encode())
                return path

            def fake_strip(command):
                path = Path(command[2])
                path.write_bytes(path.read_bytes().removeprefix(b"debug info\n"))

            with mock.patch.object(package_release, "build_release") as build, \
                    mock.patch.object(package_release, "default_binary_path", side_effect=fake_path), \
                    mock.patch.object(package_release, "run", side_effect=fake_strip) as run, \
                    mock.patch.dict(os.environ, {package_release.BUILD_MANIFEST_ENV: str(manifest)}), \
                    redirect_stdout(StringIO()):
                self.assertEqual(package_release.package(args), [])
            build.assert_called_once_with(None, package_release.TARGETS["macos-arm64"])
            self.assertEqual(run.call_args_list, [
                mock.call(["/usr/bin/strip", "-S", str(root / name)]) for name in names
            ])
            self.assertEqual(manifest.read_text(encoding="utf-8").splitlines(), [
                f"{hashlib.sha256(name.encode()).hexdigest()}  {name}" for name in names
            ])
        bad = package_release.parse_args(["--target", "macos-arm64", "--build-only", "--skip-build"])
        with self.assertRaises(SystemExit):
            package_release.package(bad)


class VendoredCrateTests(unittest.TestCase):
    def setUp(self) -> None:
        self._temp = tempfile.TemporaryDirectory()
        self.root = Path(self._temp.name)
        self.cargo_home = self.root / "cargo-home"
        (self.root / "Cargo.lock").write_text(
            f'[[package]]\nname = "a"\nsource = "{guard.CRATES_IO_SOURCE}"\n', encoding="utf-8")

    def tearDown(self) -> None:
        self._temp.cleanup()

    def _vendor(self) -> tuple[Path, str]:
        archive = self.root / "crate-sources.tar.gz"
        calls: list[list[str]] = []

        def runner(args, **kwargs):
            calls.append(args)
            crate = Path(args[-1]) / "a-1.0.0"
            crate.mkdir(parents=True)
            (crate / ".cargo-checksum.json").write_text('{"files":{},"package":"x"}', encoding="utf-8")

        with redirect_stdout(StringIO()):
            digest = guard.vendor_archive(cwd=self.root, archive=archive,
                                          diagnostics_dir=self.root / "diag", runner=runner)
        self.assertEqual(calls[0][:4], ["cargo", "vendor", "--locked", "--versioned-dirs"])
        return archive, digest

    def _seed(self, archive: Path, digest: str, fetch=None) -> tuple[str, str]:
        fetch = fetch or mock.Mock(return_value=1)
        out = StringIO()
        with redirect_stdout(out):
            mode = guard.seed_crates(cwd=self.root, archive=archive, sha256=digest, dest=self.root / "src",
                                     cargo_home=str(self.cargo_home), diagnostics_dir=self.root / "diag",
                                     fetch=fetch)
        return mode, out.getvalue()

    def test_vendored_archive_replaces_crates_io_without_a_fetch(self) -> None:
        archive, digest = self._vendor()
        fetch = mock.Mock()
        mode, _ = self._seed(archive, digest.upper(), fetch)
        self.assertEqual(mode, "vendored")
        fetch.assert_not_called()
        config = (self.cargo_home / "config.toml").read_text(encoding="utf-8")
        vendor = (self.root / "src" / "vendor").resolve()
        self.assertIn('[source.crates-io]\nreplace-with = "shipyard-vendored"', config)
        self.assertIn(f'directory = "{vendor}"', config)
        self.assertTrue((vendor / "a-1.0.0" / ".cargo-checksum.json").is_file())
        # The only config written is the fixed source replacement.
        self.assertNotIn("rustc", config)
        self.assertNotIn("linker", config)

    def test_missing_archive_or_digest_falls_back_to_a_fetch_loudly(self) -> None:
        archive, digest = self._vendor()
        for path, sha in ((self.root / "absent.tar.gz", digest), (archive, "")):
            with self.subTest(path=path.name, sha=sha):
                fetch = mock.Mock(return_value=1)
                mode, out = self._seed(path, sha, fetch)
                self.assertEqual(mode, "fetched")
                fetch.assert_called_once()
                self.assertIn("::warning title=Release crates fetched from crates.io::", out)
                self.assertFalse((self.cargo_home / "config.toml").exists())

    def test_digest_mismatch_is_fatal_not_a_fallback(self) -> None:
        archive, _ = self._vendor()
        fetch = mock.Mock()
        with self.assertRaises(guard.BuildFailed):
            self._seed(archive, "0" * 64, fetch)
        fetch.assert_not_called()
        self.assertFalse((self.cargo_home / "config.toml").exists())

    def test_archive_entries_outside_vendor_are_refused(self) -> None:
        import hashlib
        import tarfile

        archive = self.root / "evil.tar.gz"
        payload = self.root / "payload"
        payload.write_text("x", encoding="utf-8")
        with tarfile.open(archive, "w:gz") as tar:
            tar.add(payload, arcname="vendor/../../escape")
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        with self.assertRaises(guard.BuildFailed):
            self._seed(archive, digest)

    def test_unset_cargo_home_is_refused(self) -> None:
        with self.assertRaises(guard.BuildFailed):
            guard.seed_crates(cwd=self.root, archive=self.root / "x", sha256="", dest=self.root / "src",
                              cargo_home="", diagnostics_dir=self.root, fetch=mock.Mock())

    def test_vendor_refuses_a_lockfile_with_other_sources(self) -> None:
        (self.root / "Cargo.lock").write_text(
            'source = "git+https://example.com/x#abc"\n', encoding="utf-8")
        with self.assertRaises(guard.BuildFailed):
            guard.vendor_archive(cwd=self.root, archive=self.root / "a.tar.gz",
                                 diagnostics_dir=self.root, runner=mock.Mock())

    def test_seed_refuses_other_lock_sources_on_both_paths(self) -> None:
        archive, digest = self._vendor()
        (self.root / "Cargo.lock").write_text(
            'source = "git+https://example.com/x#abc"\n', encoding="utf-8")
        for path, sha in ((self.root / "absent.tar.gz", ""), (archive, digest)):
            with self.subTest(path=path.name):
                fetch = mock.Mock(return_value=1)
                with self.assertRaises(guard.BuildFailed) as caught:
                    self._seed(path, sha, fetch)
                self.assertIn("non-crates.io", str(caught.exception))
                fetch.assert_not_called()
                self.assertFalse((self.cargo_home / "config.toml").exists())

    def test_repository_lockfile_uses_crates_io_only(self) -> None:
        lock = (Path(__file__).resolve().parents[1] / "Cargo.lock").read_text(encoding="utf-8")
        self.assertEqual(guard.lock_sources(lock), {guard.CRATES_IO_SOURCE})


if __name__ == "__main__":
    unittest.main()
