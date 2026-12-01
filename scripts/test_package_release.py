#!/usr/bin/env python3
from __future__ import annotations

import json
import os
import shutil
import stat
import subprocess
import tempfile
import time
import unittest
from contextlib import redirect_stdout
from io import StringIO
from pathlib import Path
from shlex import quote as shlex_quote
from unittest import mock

import package_release


class PackageReleaseTests(unittest.TestCase):
    def test_codesign_uses_explicit_ephemeral_keychain_when_configured(self) -> None:
        with mock.patch.dict(
            os.environ,
            {
                "SHIPYARD_SIGNING_IDENTITY": "identity",
                "SHIPYARD_SIGNING_KEYCHAIN": "/tmp/signing keychain.keychain-db",
                "SHIPYARD_SIGNING_HOME": "/tmp/isolated signing home",
            },
            clear=True,
        ), mock.patch.object(package_release, "run") as run:
            package_release.sign_binary(Path("/tmp/shipyard"))
            package_release.sign_dmg(Path("/tmp/shipyard.dmg"))
        for call in run.call_args_list:
            self.assertIn("--keychain", call.args[0])
            self.assertIn("/tmp/signing keychain.keychain-db", call.args[0])
            self.assertEqual(call.kwargs["env"]["HOME"], "/tmp/isolated signing home")

    def test_artifact_filename_keeps_dev_safe_prefix(self) -> None:
        self.assertEqual(
            package_release.artifact_filename(
                "shipyard",
                package_release.TARGETS["macos-arm64"],
            ),
            "shipyard-macos-arm64",
        )
        self.assertEqual(
            package_release.artifact_filename(
                "shipyard",
                package_release.TARGETS["windows-x64"],
            ),
            "shipyard-windows-x64.exe",
        )

    def test_require_signing_env_reports_all_missing_values(self) -> None:
        with mock.patch.dict(os.environ, {}, clear=True):
            with self.assertRaises(SystemExit) as ctx:
                package_release.require_signing_env(notarize=True)
        message = str(ctx.exception)
        self.assertIn("SHIPYARD_SIGNING_IDENTITY", message)
        self.assertIn("SHIPYARD_NOTARIZE_APPLE_ID", message)
        self.assertIn("SHIPYARD_NOTARIZE_TEAM_ID", message)
        self.assertIn("SHIPYARD_NOTARIZE_APP_PASSWORD", message)

    def test_require_signing_env_accepts_complete_api_key_mode(self) -> None:
        with mock.patch.dict(
            os.environ,
            {
                "SHIPYARD_SIGNING_IDENTITY": "identity",
                "SHIPYARD_NOTARIZE_KEY_PATH": "/tmp/AuthKey_TEST.p8",
                "SHIPYARD_NOTARIZE_KEY_ID": "KEY123",
                "SHIPYARD_NOTARIZE_ISSUER_ID": "issuer-uuid",
            },
            clear=True,
        ):
            package_release.require_signing_env(notarize=True)

    def test_incomplete_api_key_mode_fails_closed(self) -> None:
        with mock.patch.dict(
            os.environ,
            {
                "SHIPYARD_SIGNING_IDENTITY": "identity",
                "SHIPYARD_NOTARIZE_KEY_PATH": "/tmp/AuthKey_TEST.p8",
            },
            clear=True,
        ):
            with self.assertRaises(SystemExit) as ctx:
                package_release.require_signing_env(notarize=True)
        self.assertIn("SHIPYARD_NOTARIZE_KEY_ID", str(ctx.exception))
        self.assertIn("SHIPYARD_NOTARIZE_ISSUER_ID", str(ctx.exception))

    def test_release_paths_expand_home_without_a_shell(self) -> None:
        with mock.patch.dict(
            os.environ,
            {
                "HOME": "/tmp/release-home",
                "SHIPYARD_NOTARIZE_KEY_PATH": "$HOME/keys/AuthKey_TEST.p8",
            },
            clear=True,
        ):
            path = package_release.expanded_env_path("SHIPYARD_NOTARIZE_KEY_PATH")
        self.assertEqual(
            path,
            Path("/tmp/release-home/keys/AuthKey_TEST.p8").resolve(),
        )

    def test_redact_args_hides_authorization_headers_and_bearer_values(self) -> None:
        with mock.patch.dict(os.environ, {}, clear=True):
            shown = " ".join(
                package_release.redact_args(
                    [
                        "curl",
                        "-fsSL",
                        "-H",
                        "Authorization: Bearer ghs_FAKE_SECRET_123",
                        "--header",
                        "authorization: token gho_FAKE_SECRET_456",
                        "--header=Authorization: Basic dXNlcjpwYXNz",
                        "-H",
                        "Accept: application/json",
                        "x=Bearer ghs_FAKE_SECRET_789",
                        "https://api.github.com/repos/o/r",
                    ]
                )
            )
        for secret in ("ghs_FAKE_SECRET_123", "gho_FAKE_SECRET_456", "dXNlcjpwYXNz", "ghs_FAKE_SECRET_789"):
            self.assertNotIn(secret, shown)
        self.assertIn("-H Authorization: <redacted>", shown)
        self.assertIn("-H Accept: application/json", shown)
        self.assertIn("https://api.github.com/repos/o/r", shown)

    def test_redact_text_hides_github_token_env_values(self) -> None:
        with mock.patch.dict(os.environ, {"GITHUB_TOKEN": "ghs_FAKE_SECRET_123"}):
            self.assertEqual(
                package_release.redact_text("echoed ghs_FAKE_SECRET_123"),
                "echoed <redacted>",
            )

    def test_run_redacts_secrets_from_command_failures(self) -> None:
        result = subprocess.CompletedProcess(
            args=["fake"],
            returncode=1,
            stdout="",
            stderr="stderr contains app-secret and temp-secret",
        )
        with mock.patch.dict(
            os.environ,
            {
                "SHIPYARD_NOTARIZE_APP_PASSWORD": "app-secret",
                "SHIPYARD_SIGNING_IDENTITY": "developer-id-secret",
            },
            clear=True,
        ), mock.patch.object(package_release.subprocess, "run", return_value=result):
            with self.assertRaises(package_release.CommandFailed) as ctx:
                package_release.run(
                    [
                        "xcrun",
                        "notarytool",
                        "submit",
                        "--password",
                        "app-secret",
                        "--sign",
                        "developer-id-secret",
                        "-p",
                        "temp-secret",
                    ],
                    capture=True,
                    redact_values=("temp-secret",),
                )

        message = str(ctx.exception)
        self.assertIn("--password <redacted>", message)
        self.assertIn("-p <redacted>", message)
        self.assertNotIn("app-secret", message)
        self.assertNotIn("developer-id-secret", message)
        self.assertNotIn("temp-secret", message)

    def test_write_checksums_replaces_existing_artifact_line(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            artifact = root / "shipyard-linux-x64"
            artifact.write_text("one", encoding="utf-8")
            checksums = package_release.write_checksums(root, artifact)

            artifact.write_text("two", encoding="utf-8")
            package_release.write_checksums(root, artifact)

            lines = checksums.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(lines), 1)
            self.assertTrue(lines[0].endswith("  shipyard-linux-x64"))

    def test_plain_packaging_copies_binary_and_writes_checksum(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            fake_binary = root / "shipyard"
            fake_binary.write_text("#!/bin/sh\necho 'shipyard 0.1.0'\n", encoding="utf-8")
            fake_binary.chmod(fake_binary.stat().st_mode | stat.S_IXUSR)
            fake_companion = root / "shipyard-workstream-provider"
            fake_companion.write_text(
                "#!/bin/sh\necho 'shipyard-workstream-provider 0.1.0'\n",
                encoding="utf-8",
            )
            fake_companion.chmod(fake_companion.stat().st_mode | stat.S_IXUSR)

            args = package_release.parse_args(
                [
                    "--skip-build",
                    "--binary",
                    str(fake_binary),
                    "--companion-binary",
                    str(fake_companion),
                    "--target",
                    "linux-x64",
                    "--tag",
                    "v-test",
                    "--dist-dir",
                    str(root / "dist"),
                ]
            )
            with redirect_stdout(StringIO()):
                artifacts = package_release.package(args)

            artifact = root / "dist" / "v-test" / "shipyard-linux-x64"
            companion = (
                root
                / "dist"
                / "v-test"
                / "shipyard-workstream-provider-linux-x64"
            )
            self.assertEqual(artifacts, [artifact, companion])
            self.assertTrue(artifact.exists())
            self.assertTrue(companion.exists())
            checksums = root / "dist" / "v-test" / "checksums.sha256"
            self.assertEqual(len(checksums.read_text(encoding="utf-8").splitlines()), 2)

    def test_packaging_refuses_a_missing_companion_binary(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            fake_binary = root / "shipyard"
            fake_binary.write_text("#!/bin/sh\necho 'shipyard 0.1.0'\n", encoding="utf-8")
            fake_binary.chmod(0o755)
            args = package_release.parse_args(
                [
                    "--skip-build",
                    "--binary",
                    str(fake_binary),
                    "--companion-binary",
                    str(root / "missing-provider"),
                    "--target",
                    "linux-x64",
                ]
            )

            with self.assertRaisesRegex(SystemExit, "companion binary"):
                package_release.package(args)

    def test_packaging_rejects_semantic_version_mismatch_before_copy(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            binary = root / "shipyard"
            binary.write_text("#!/bin/sh\necho 'shipyard 0.127.0'\n", encoding="utf-8")
            binary.chmod(0o755)
            companion = root / "shipyard-workstream-provider"
            companion.write_text(
                "#!/bin/sh\necho 'shipyard-workstream-provider 0.127.1'\n",
                encoding="utf-8",
            )
            companion.chmod(0o755)
            dist = root / "dist"
            args = package_release.parse_args(
                [
                    "--skip-build",
                    "--binary",
                    str(binary),
                    "--companion-binary",
                    str(companion),
                    "--target",
                    "linux-x64",
                    "--dist-dir",
                    str(dist),
                ]
            )

            with self.assertRaisesRegex(SystemExit, "version mismatch"):
                package_release.package(args)

            self.assertFalse(dist.exists())

    def test_signed_dmg_stages_and_signs_both_binaries(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            binary = root / "shipyard"
            companion = root / "shipyard-workstream-provider"
            for path, name in (
                (binary, "shipyard"),
                (companion, "shipyard-workstream-provider"),
            ):
                path.write_text(f"#!/bin/sh\necho '{name} 0.127.0'\n", encoding="utf-8")
                path.chmod(0o755)
            args = package_release.parse_args(
                [
                    "--skip-build",
                    "--binary",
                    str(binary),
                    "--companion-binary",
                    str(companion),
                    "--target",
                    "macos-arm64",
                    "--tag",
                    "v0.127.0",
                    "--dist-dir",
                    str(root / "dist"),
                    "--dmg",
                    "--sign-macos",
                ]
            )
            staged_names: set[str] = set()

            def fake_create_dmg(stage: Path, output: Path, **_kwargs: object) -> None:
                staged_names.update(path.name for path in stage.iterdir())
                output.write_text("dmg", encoding="utf-8")

            with mock.patch.object(package_release, "require_commands"), \
                    mock.patch.object(package_release, "require_signing_env"), \
                    mock.patch.object(package_release, "prepared_signing_keychain"), \
                    mock.patch.object(package_release, "verify_signing_probe"), \
                    mock.patch.object(package_release, "sign_binary") as sign_binary, \
                    mock.patch.object(package_release, "sign_dmg"), \
                    mock.patch.object(
                        package_release, "create_dmg", side_effect=fake_create_dmg
                    ), mock.patch.object(
                        package_release,
                        "smoke_dmg",
                        return_value="shipyard 0.127.0\nshipyard-workstream-provider 0.127.0",
                    ) as smoke_dmg, redirect_stdout(StringIO()):
                artifacts = package_release.package(args)

            self.assertEqual(
                staged_names,
                {"shipyard", "shipyard-workstream-provider"},
            )
            self.assertEqual(
                {call.args[0].name for call in sign_binary.call_args_list},
                {"shipyard", "shipyard-workstream-provider"},
            )
            smoke_dmg.assert_called_once_with(
                artifacts[0],
                ("shipyard", "shipyard-workstream-provider"),
                ci_mode=False,
                expected_tag=None,
            )

    def test_version_equals_tag_accepts_an_exact_match(self) -> None:
        self.assertEqual(
            package_release.require_version_equals_tag(
                "shipyard 0.438.0\n", "shipyard", "v0.438.0", source="test"
            ),
            "0.438.0",
        )

    def test_version_equals_tag_names_binary_expected_and_actual(self) -> None:
        with self.assertRaises(package_release.LaunchGateFailed) as ctx:
            package_release.require_version_equals_tag(
                "shipyard-workstream-provider 9.9.9",
                "shipyard-workstream-provider",
                "v0.438.0",
                source="test",
            )
        message = str(ctx.exception.code)
        self.assertIn("shipyard-workstream-provider --version reports 9.9.9", message)
        self.assertIn("expected 0.438.0 from tag v0.438.0", message)

    def test_version_equals_tag_rejects_suffixes_extra_text_and_empty_output(self) -> None:
        for output in (
            "shipyard 0.438.0-dirty",
            "shipyard 0.438.0+build.1",
            "shipyard 0.438.0 (abc123)",
            "warning: x\nshipyard 0.438.0",
            "shipyard",
            "other 0.438.0",
            "",
        ):
            with self.subTest(output=output):
                with self.assertRaises(package_release.LaunchGateFailed):
                    package_release.require_version_equals_tag(
                        output, "shipyard", "v0.438.0", source="test"
                    )

    def test_version_equals_tag_requires_a_v_semver_tag(self) -> None:
        for tag in ("0.438.0", "dev", "latest", "v0.438", ""):
            with self.subTest(tag=tag):
                with self.assertRaises(package_release.LaunchGateFailed):
                    package_release.require_version_equals_tag(
                        "shipyard 0.438.0", "shipyard", tag, source="test"
                    )

    def _write_pair(self, root: Path, primary: str, companion: str) -> tuple[Path, Path]:
        binary = root / "shipyard"
        binary.write_text(f"#!/bin/sh\necho '{primary}'\n", encoding="utf-8")
        binary.chmod(0o755)
        provider = root / "shipyard-workstream-provider"
        provider.write_text(f"#!/bin/sh\necho '{companion}'\n", encoding="utf-8")
        provider.chmod(0o755)
        return binary, provider

    def _plain_args(self, root: Path, binary: Path, provider: Path, *extra: str):
        return package_release.parse_args(
            [
                "--skip-build",
                "--binary",
                str(binary),
                "--companion-binary",
                str(provider),
                "--target",
                "linux-x64",
                "--tag",
                "v0.438.0",
                "--dist-dir",
                str(root / "dist"),
                *extra,
            ]
        )

    def test_tag_packaging_passes_when_both_binaries_report_the_tag(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            binary, provider = self._write_pair(
                root, "shipyard 0.438.0", "shipyard-workstream-provider 0.438.0"
            )
            with redirect_stdout(StringIO()):
                artifacts = package_release.package(
                    self._plain_args(root, binary, provider, "--version-must-match-tag")
                )
            self.assertEqual(len(artifacts), 2)

    def test_tag_packaging_fails_when_the_pair_agrees_but_lies(self) -> None:
        # A build.rs override moves both binaries together, so the pair check
        # alone cannot see it.
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            binary, provider = self._write_pair(
                root, "shipyard 9.9.9", "shipyard-workstream-provider 9.9.9"
            )
            with self.assertRaisesRegex(
                package_release.LaunchGateFailed, "reports 9.9.9, expected 0.438.0"
            ):
                package_release.package(
                    self._plain_args(root, binary, provider, "--version-must-match-tag")
                )
            self.assertFalse((root / "dist").exists())

    def test_tag_packaging_is_off_without_the_flag(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            binary, provider = self._write_pair(
                root, "shipyard 0.1.0", "shipyard-workstream-provider 0.1.0"
            )
            with redirect_stdout(StringIO()):
                artifacts = package_release.package(self._plain_args(root, binary, provider))
            self.assertEqual(len(artifacts), 2)

    def test_tag_packaging_refuses_to_skip_the_smoke(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            binary, provider = self._write_pair(
                root, "shipyard 0.438.0", "shipyard-workstream-provider 0.438.0"
            )
            with self.assertRaisesRegex(SystemExit, "--no-smoke"):
                package_release.package(
                    self._plain_args(
                        root, binary, provider, "--version-must-match-tag", "--no-smoke"
                    )
                )

    def test_dmg_smoke_checks_each_mounted_binary_against_the_tag(self) -> None:
        def fake_run(args: list[str], **_kwargs: object) -> str:
            if args[:2] == ["hdiutil", "attach"]:
                return ""
            if args[1:] == ["--version"]:
                name = Path(args[0]).name
                return f"{name} 0.438.0" if name == "shipyard" else f"{name} 0.437.0"
            raise AssertionError(f"unexpected command: {args}")

        with mock.patch.object(package_release, "require_commands"), \
                mock.patch.object(package_release, "run", side_effect=fake_run), \
                mock.patch.object(package_release, "detach_dmg"):
            with self.assertRaisesRegex(
                package_release.LaunchGateFailed,
                "shipyard-workstream-provider --version reports 0.437.0",
            ):
                package_release.smoke_dmg(
                    Path("fake.dmg"),
                    ("shipyard", "shipyard-workstream-provider"),
                    ci_mode=False,
                    expected_tag="v0.438.0",
                )

    def test_dmg_smoke_failures_surface_as_the_launch_gate(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            binary, provider = self._write_pair(
                root, "shipyard 0.438.0", "shipyard-workstream-provider 0.438.0"
            )
            args = package_release.parse_args(
                [
                    "--skip-build",
                    "--binary",
                    str(binary),
                    "--companion-binary",
                    str(provider),
                    "--target",
                    "macos-arm64",
                    "--tag",
                    "v0.438.0",
                    "--dist-dir",
                    str(root / "dist"),
                    "--dmg",
                    "--version-must-match-tag",
                ]
            )

            def fake_create_dmg(_stage: Path, output: Path, **_kwargs: object) -> None:
                output.write_text("dmg", encoding="utf-8")

            with mock.patch.object(package_release, "require_commands"), \
                    mock.patch.object(
                        package_release, "create_dmg", side_effect=fake_create_dmg
                    ), mock.patch.object(
                        package_release,
                        "smoke_dmg",
                        side_effect=package_release.CommandFailed("mount failed"),
                    ) as smoke_dmg:
                with self.assertRaisesRegex(package_release.LaunchGateFailed, "mount failed"):
                    package_release.package(args)
            self.assertEqual(smoke_dmg.call_args.kwargs["expected_tag"], "v0.438.0")

    def test_ci_mode_softens_dmg_mount_failure(self) -> None:
        def fake_run(args: list[str], **_kwargs: object) -> str:
            if args[:2] == ["hdiutil", "attach"]:
                raise package_release.CommandFailed("mount failed")
            raise AssertionError(f"unexpected command: {args}")

        with mock.patch.object(package_release, "require_commands"), \
                mock.patch.object(package_release, "run", side_effect=fake_run):
            result = package_release.smoke_dmg(
                Path("fake.dmg"),
                ("shipyard", "shipyard-workstream-provider"),
                ci_mode=True,
            )

        self.assertIn("DMG mount skipped in CI mode", result)

    def test_local_mode_keeps_dmg_mount_failure_fatal(self) -> None:
        def fake_run(args: list[str], **_kwargs: object) -> str:
            if args[:2] == ["hdiutil", "attach"]:
                raise package_release.CommandFailed("mount failed")
            raise AssertionError(f"unexpected command: {args}")

        with mock.patch.object(package_release, "require_commands"), \
                mock.patch.object(package_release, "run", side_effect=fake_run):
            with self.assertRaises(package_release.CommandFailed):
                package_release.smoke_dmg(
                    Path("fake.dmg"),
                    ("shipyard", "shipyard-workstream-provider"),
                    ci_mode=False,
                )

    def test_detach_retries_a_busy_volume_until_it_unmounts(self) -> None:
        calls: list[list[str]] = []
        mounted = iter([True, True, False])
        sleeps: list[float] = []

        def fake_run(args, **_kwargs):
            calls.append(args)
            return subprocess.CompletedProcess(args, 16, "", "hdiutil: couldn't unmount: Resource busy")

        with mock.patch.object(package_release.subprocess, "run", side_effect=fake_run):
            package_release.detach_dmg(
                Path("/tmp/mnt"),
                sleep=sleeps.append,
                is_mounted=lambda _path: next(mounted),
            )

        self.assertEqual(len(calls), 3)
        self.assertEqual(sleeps, [1.0, 2.0])
        self.assertNotIn("-force", calls[-1])

    def test_detach_forces_the_last_attempt_and_names_the_refusal(self) -> None:
        calls: list[list[str]] = []

        def fake_run(args, **_kwargs):
            calls.append(args)
            return subprocess.CompletedProcess(args, 16, "", "hdiutil: couldn't unmount: Resource busy")

        with mock.patch.object(package_release.subprocess, "run", side_effect=fake_run):
            with self.assertRaises(package_release.CommandFailed) as raised:
                package_release.detach_dmg(
                    Path("/tmp/mnt"),
                    sleep=lambda _seconds: None,
                    is_mounted=lambda _path: True,
                )

        self.assertEqual(len(calls), package_release.DETACH_ATTEMPTS)
        self.assertEqual(calls[-1][-1], "-force")
        self.assertIn("could not detach /tmp/mnt", str(raised.exception))
        self.assertIn("Resource busy", str(raised.exception))

    def _smoke_with_detach(self, detach_error, still_mounted: bool) -> tuple[object, list[Path]]:
        created: list[Path] = []
        real_mkdtemp = package_release.tempfile.mkdtemp

        def fake_mkdtemp(**kwargs):
            path = Path(real_mkdtemp(**kwargs))
            created.append(path)
            return str(path)

        def fake_detach(_mount):
            if detach_error is not None:
                raise detach_error

        outcome: object
        with mock.patch.object(package_release, "require_commands"), \
                mock.patch.object(package_release, "run", return_value=""), \
                mock.patch.object(package_release.tempfile, "mkdtemp", side_effect=fake_mkdtemp), \
                mock.patch.object(package_release, "smoke_binary_pair", return_value="smoke ok"), \
                mock.patch.object(package_release, "detach_dmg", side_effect=fake_detach), \
                mock.patch.object(package_release.os.path, "ismount", return_value=still_mounted):
            try:
                outcome = package_release.smoke_dmg(
                    Path("fake.dmg"),
                    ("shipyard", "shipyard-workstream-provider"),
                    ci_mode=False,
                )
            except BaseException as error:  # noqa: BLE001 - the test inspects it
                outcome = error
        return outcome, created

    def test_dmg_smoke_never_walks_into_a_volume_it_could_not_detach(self) -> None:
        refused = package_release.CommandFailed("could not detach /x/mnt after 5 attempts: busy")
        outcome, created = self._smoke_with_detach(refused, still_mounted=True)
        try:
            self.assertIs(outcome, refused, "the detach failure is the error, not EROFS")
            self.assertTrue(created[0].exists(), "a still-mounted temp dir is left in place")
        finally:
            shutil.rmtree(created[0], ignore_errors=True)

    def test_dmg_smoke_removes_its_temp_dir_once_detached(self) -> None:
        outcome, created = self._smoke_with_detach(None, still_mounted=False)
        self.assertEqual(outcome, "smoke ok")
        self.assertFalse(created[0].exists())

    SUBMISSION_ID = "2efe2717-52ef-43a5-96dc-0797e4ca1041"
    # `notarytool submit` without --wait, after Apple holds the whole file.
    UPLOADED = (
        "Conducting pre-submission checks for shipyard.dmg and initiating connection "
        "to the Apple notary service...\n"
        "Submission ID received\n"
        "  id: 2efe2717-52ef-43a5-96dc-0797e4ca1041\n"
        "Upload progress: 100.00% (2.9 MB of 2.9 MB)\n"
        "Successfully uploaded file\n"
        "  id: 2efe2717-52ef-43a5-96dc-0797e4ca1041\n"
        "  path: /tmp/shipyard.dmg\n"
    )
    # `notarytool info <id>`.
    ACCEPTED = (
        "Successfully received submission info\n"
        "  createdDate: 2026-12-01T05:00:00.000Z\n"
        "  id: 2efe2717-52ef-43a5-96dc-0797e4ca1041\n"
        "  name: shipyard.dmg\n"
        "  status: Accepted\n"
    )
    IN_PROGRESS = ACCEPTED.replace("status: Accepted", "status: In Progress")
    INVALID = ACCEPTED.replace("status: Accepted", "status: Invalid")

    def _fake_notary(self, streamed: list[list[str]], *, info=None):
        """run_streamed stand-in: submit uploads, info answers from ``info``."""
        answers = list(info or [(0, self.ACCEPTED)])

        def fake_streamed(args: list[str], **kwargs: object) -> tuple[int | None, str]:
            streamed.append(args)
            if args[:3] == ["xcrun", "notarytool", "store-credentials"]:
                self.assertEqual(
                    kwargs["timeout"], package_release.NOTARY_CREDENTIAL_TIMEOUT_SECS
                )
                return 0, ""
            if args[:3] == ["xcrun", "notarytool", "submit"]:
                self.assertEqual(kwargs["timeout"], package_release.NOTARY_SUBMIT_TIMEOUT_SECS)
                return 0, self.UPLOADED
            self.assertEqual(args[:4], ["xcrun", "notarytool", "info", self.SUBMISSION_ID])
            self.assertEqual(kwargs["timeout"], package_release.NOTARY_INFO_TIMEOUT_SECS)
            return answers.pop(0)

        return fake_streamed

    def test_notarize_uses_keychain_profile_for_upload_and_polls(self) -> None:
        calls: list[list[str]] = []
        streamed: list[list[str]] = []

        def fake_run(args: list[str], **_kwargs: object) -> str:
            calls.append(args)
            return ""

        with mock.patch.dict(
            os.environ,
            {
                "SHIPYARD_NOTARIZE_APPLE_ID": "apple@example.com",
                "SHIPYARD_NOTARIZE_TEAM_ID": "TEAM123",
                "SHIPYARD_NOTARIZE_APP_PASSWORD": "app-secret",
            },
            clear=True,
        ), mock.patch.object(
            package_release,
            "create_notary_keychain",
            return_value=(Path("/tmp/notary.keychain-db"), "keychain-secret"),
        ), mock.patch.object(
            package_release,
            "delete_notary_keychain",
        ) as delete_keychain, mock.patch.object(
            package_release, "run", side_effect=fake_run
        ), mock.patch.object(
            package_release, "run_streamed", side_effect=self._fake_notary(streamed)
        ), redirect_stdout(StringIO()):
            package_release.notarize_and_staple(Path("shipyard.dmg"))

        store, submit, info = streamed
        self.assertEqual(store[:3], ["xcrun", "notarytool", "store-credentials"])
        self.assertEqual(submit[:3], ["xcrun", "notarytool", "submit"])
        self.assertIn("--password", store)
        for call in (submit, info):
            self.assertNotIn("--password", call)
            self.assertIn("--keychain-profile", call)
            self.assertIn("--keychain", call)
        # Upload only: the verdict comes from bounded `info` polls, never a
        # long-lived `--wait` that cannot be resumed when it is killed.
        self.assertNotIn("--wait", submit)
        self.assertNotIn("--timeout", submit)
        self.assertEqual(info[:4], ["xcrun", "notarytool", "info", self.SUBMISSION_ID])
        self.assertIn(["xcrun", "stapler", "staple", "shipyard.dmg"], calls)
        delete_keychain.assert_called_once_with(Path("/tmp/notary.keychain-db"))

    def test_notarize_api_key_mode_uses_direct_credentials(self) -> None:
        calls: list[list[str]] = []
        streamed: list[list[str]] = []

        def fake_run(args: list[str], **_kwargs: object) -> str:
            calls.append(args)
            return ""

        with mock.patch.dict(
            os.environ,
            {
                "SHIPYARD_NOTARIZE_KEY_PATH": "/tmp/AuthKey_TEST.p8",
                "SHIPYARD_NOTARIZE_KEY_ID": "KEY123",
                "SHIPYARD_NOTARIZE_ISSUER_ID": "issuer-uuid",
            },
            clear=True,
        ), mock.patch.object(package_release, "run", side_effect=fake_run), \
                mock.patch.object(package_release, "run_streamed",
                                  side_effect=self._fake_notary(streamed)), \
                redirect_stdout(StringIO()):
            package_release.notarize_and_staple(Path("shipyard.dmg"))

        submit, info = streamed
        self.assertEqual(submit[:3], ["xcrun", "notarytool", "submit"])
        for call in (submit, info):
            self.assertIn("--key", call)
            self.assertIn("--key-id", call)
            self.assertIn("--issuer", call)
            self.assertNotIn("--password", call)
        self.assertNotIn("--wait", submit)
        self.assertNotIn("store-credentials", " ".join(" ".join(call) for call in calls))

    def _submit(self, submits, infos=(), *, attempts=3, env=None, path=Path("shipyard.dmg")):
        """Drive submit_for_notarization over scripted (returncode, output) pairs.

        ``submits`` answer `notarytool submit`, ``infos`` answer `notarytool
        info`. A fake clock advances only by the sleeps, so a poll deadline is
        reached after ``poll_deadline`` seconds of polling.
        """
        streamed: list[list[str]] = []
        sleeps: list[float] = []
        submit_queue = list(submits)
        info_queue = list(infos)
        now = [0.0]

        def fake_sleep(seconds: float) -> None:
            sleeps.append(seconds)
            now[0] += seconds

        def fake_streamed(args: list[str], **kwargs: object) -> tuple[int | None, str]:
            streamed.append(args)
            if args[:3] == ["xcrun", "notarytool", "log"]:
                return 0, '{"issues": [{"message": "The binary is not signed."}]}'
            if args[:3] == ["xcrun", "notarytool", "submit"]:
                self.assertEqual(kwargs["timeout"], package_release.NOTARY_SUBMIT_TIMEOUT_SECS)
                return submit_queue.pop(0)
            self.assertEqual(args[2], "info")
            self.assertEqual(kwargs["timeout"], package_release.NOTARY_INFO_TIMEOUT_SECS)
            return info_queue.pop(0)

        out = StringIO()
        with mock.patch.object(package_release, "run_streamed", side_effect=fake_streamed), \
                mock.patch.dict(os.environ, env or {}, clear=True), redirect_stdout(out):
            try:
                result = package_release.submit_for_notarization(
                    path,
                    ["--key", "k.p8"],
                    attempts=attempts,
                    poll_interval=30.0,
                    poll_deadline=300.0,
                    sleep=fake_sleep,
                    clock=lambda: now[0],
                )
                error = None
            except SystemExit as exc:
                result, error = None, exc
        return result, error, streamed, sleeps, out.getvalue()

    def test_notarization_accepted_logs_the_submission_id(self) -> None:
        result, error, streamed, sleeps, out = self._submit(
            [(0, self.UPLOADED)], [(0, self.ACCEPTED)]
        )
        self.assertIsNone(error)
        self.assertEqual(result, self.SUBMISSION_ID)
        self.assertEqual([args[2] for args in streamed], ["submit", "info"])
        self.assertEqual(sleeps, [])
        self.assertIn(f"notarization submission id: {self.SUBMISSION_ID}", out)
        self.assertIn(f"xcrun notarytool log {self.SUBMISSION_ID}", out)

    def test_in_progress_is_polled_on_the_same_id_without_uploading_again(self) -> None:
        result, error, streamed, sleeps, out = self._submit(
            [(0, self.UPLOADED)],
            [(0, self.IN_PROGRESS), (None, ""), (1, "Error: network\n"), (0, self.ACCEPTED)],
        )
        self.assertIsNone(error)
        self.assertEqual(result, self.SUBMISSION_ID)
        # One upload; a stalled or failed status read is retried on the same id.
        self.assertEqual([args[2] for args in streamed], ["submit", "info", "info", "info", "info"])
        self.assertTrue(all(args[3] == self.SUBMISSION_ID for args in streamed[1:]))
        self.assertEqual(sleeps, [30.0, 30.0, 30.0])
        self.assertIn("status In Progress", out)

    def test_accepted_from_a_failed_or_killed_info_is_not_a_verdict(self) -> None:
        for bad in ((1, self.ACCEPTED), (None, self.ACCEPTED)):
            with self.subTest(returncode=bad[0]):
                result, error, streamed, sleeps, out = self._submit(
                    [(0, self.UPLOADED)], [bad, (0, self.ACCEPTED)]
                )
                # Re-polled on the same id; only the clean exit 0 accepts.
                self.assertIsNone(error)
                self.assertEqual(result, self.SUBMISSION_ID)
                self.assertEqual([a[2] for a in streamed], ["submit", "info", "info"])
                self.assertEqual(sleeps, [30.0])
                self.assertIn("ignored", out)
                # And with only failing answers it never publishes.
                result, error, *_ = self._submit([(0, self.UPLOADED)], [bad] * 20)
                self.assertIsNone(result)
                self.assertIn("no verdict", str(error))

    def test_poll_deadline_fails_with_the_id_and_never_uploads_again(self) -> None:
        result, error, streamed, sleeps, _ = self._submit(
            [(0, self.UPLOADED)], [(0, self.IN_PROGRESS)] * 20
        )
        self.assertIsNotNone(error)
        self.assertEqual([args[2] for args in streamed].count("submit"), 1)
        # A 300 s deadline polled every 30 s: bounded, not open-ended.
        self.assertLessEqual(sum(sleeps), 300.0)
        self.assertGreaterEqual(len(sleeps), 9)
        message = str(error)
        self.assertIn("no verdict", message)
        self.assertIn(self.SUBMISSION_ID, message)
        self.assertIn("status In Progress", message)

    def test_hung_upload_with_no_id_is_resubmitted_with_backoff(self) -> None:
        result, error, streamed, sleeps, _ = self._submit(
            [(None, "Conducting pre-submission checks...\n"), (0, self.UPLOADED)],
            [(0, self.ACCEPTED)],
        )
        self.assertIsNone(error)
        self.assertEqual(result, self.SUBMISSION_ID)
        self.assertEqual([args[2] for args in streamed], ["submit", "submit", "info"])
        self.assertEqual(sleeps, [60.0])

    def test_upload_that_never_returns_an_id_fails_in_about_half_an_hour(self) -> None:
        # v0.480.0: no id on any attempt. Each attempt is capped at 10 minutes,
        # so the whole failure is three caps and two backoffs, not 80 minutes.
        stuck = (None, "Conducting pre-submission checks...\n")
        result, error, streamed, sleeps, _ = self._submit([stuck, stuck, stuck])
        self.assertIsNotNone(error)
        self.assertEqual([args[2] for args in streamed], ["submit"] * 3)
        self.assertEqual(sleeps, [60.0, 180.0])
        self.assertEqual(package_release.NOTARY_SUBMIT_TIMEOUT_SECS, 10 * 60)
        worst = 3 * package_release.NOTARY_SUBMIT_TIMEOUT_SECS + sum(sleeps)
        self.assertLessEqual(worst, 35 * 60)
        message = str(error)
        self.assertIn("did not upload after 3 attempts", message)
        self.assertIn("submission id never received", message)
        self.assertIn("killed after 600s", message)

    def test_id_without_a_finished_upload_is_uploaded_again(self) -> None:
        # notarytool prints the id before the upload; a stall mid-upload
        # leaves Apple without the file, so polling that id cannot succeed.
        mid_upload = (
            "Submission ID received\n"
            f"  id: {self.SUBMISSION_ID}\n"
            "Upload progress: 42.00% (1.2 MB of 2.9 MB)\n"
        )
        result, error, streamed, sleeps, out = self._submit(
            [(None, mid_upload), (0, self.UPLOADED)], [(0, self.ACCEPTED)]
        )
        self.assertIsNone(error)
        self.assertEqual([args[2] for args in streamed], ["submit", "submit", "info"])
        self.assertIn(f"notarization submission id: {self.SUBMISSION_ID}", out)
        self.assertIn("did not complete", out)

    def test_auth_failure_is_not_retried(self) -> None:
        result, error, streamed, sleeps, _ = self._submit(
            [(69, "Error: HTTP status code: 401. Invalid credentials.\n")]
        )
        self.assertIsNotNone(error)
        self.assertEqual(len(streamed), 1)
        self.assertEqual(sleeps, [])
        self.assertIn("non-retryable", str(error))

    def test_auth_failure_while_polling_is_not_retried(self) -> None:
        result, error, streamed, sleeps, _ = self._submit(
            [(0, self.UPLOADED)], [(69, "Error: HTTP status code: 401. Invalid credentials.\n")]
        )
        self.assertIsNotNone(error)
        self.assertEqual([args[2] for args in streamed], ["submit", "info"])
        self.assertEqual(sleeps, [])
        self.assertIn("non-retryable", str(error))

    def test_store_credentials_is_bounded_and_retried_once(self) -> None:
        calls: list[tuple[list[str], float]] = []
        sleeps: list[float] = []
        results = [(None, ""), (0, "")]

        def fake_streamed(args: list[str], **kwargs: object):
            calls.append((args, kwargs["timeout"]))
            return results.pop(0)

        with mock.patch.dict(
            os.environ,
            {
                "SHIPYARD_NOTARIZE_APPLE_ID": "apple@example.com",
                "SHIPYARD_NOTARIZE_TEAM_ID": "TEAM123",
                "SHIPYARD_NOTARIZE_APP_PASSWORD": "app-secret",
            },
            clear=True,
        ), mock.patch.object(package_release, "run_streamed", side_effect=fake_streamed), \
                redirect_stdout(StringIO()):
            package_release.store_notary_credentials(
                "profile", Path("/tmp/k.keychain-db"), sleep=sleeps.append
            )
        self.assertEqual(len(calls), 2)
        self.assertTrue(all(t == package_release.NOTARY_CREDENTIAL_TIMEOUT_SECS for _, t in calls))
        self.assertEqual(sleeps, [package_release.NOTARY_CREDENTIAL_BACKOFF_SECS])

    def test_upload_killed_after_it_completed_is_polled_not_resubmitted(self) -> None:
        # Apple holds the file even though notarytool was stopped afterwards.
        result, error, streamed, sleeps, _ = self._submit(
            [(None, self.UPLOADED)], [(0, self.ACCEPTED)]
        )
        self.assertIsNone(error)
        self.assertEqual([args[2] for args in streamed], ["submit", "info"])
        self.assertEqual(sleeps, [])

    def test_transient_upload_error_is_retried_at_most_twice(self) -> None:
        failure = (1, "Error: HTTP status code: 503. Service Unavailable\n")
        result, error, streamed, sleeps, _ = self._submit([failure, failure, failure])
        self.assertIsNotNone(error)
        self.assertEqual(len(streamed), 3)
        self.assertEqual(sleeps, [60.0, 180.0])
        message = str(error)
        self.assertIn("did not upload after 3 attempts", message)
        self.assertIn("submission id never received", message)
        self.assertIn("upload attempt 3: notarytool exited 1", message)

    def test_invalid_verdict_fails_loudly_with_the_notary_log_and_no_retry(self) -> None:
        result, error, streamed, sleeps, _ = self._submit(
            [(0, self.UPLOADED)], [(0, self.INVALID)]
        )
        self.assertIsNotNone(error)
        self.assertEqual(sleeps, [])
        self.assertEqual(
            streamed[-1][:4], ["xcrun", "notarytool", "log", self.SUBMISSION_ID]
        )
        self.assertIn("--key", streamed[-1])
        message = str(error)
        self.assertIn("Notarization Invalid", message)
        self.assertIn(self.SUBMISSION_ID, message)
        self.assertIn("The binary is not signed.", message)

    def test_uploaded_id_is_recorded_and_resumed_only_for_the_same_bytes(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            dmg = Path(temp) / "shipyard.dmg"
            dmg.write_bytes(b"signed dmg bytes")
            record = Path(temp) / "state" / "notary-submission.json"
            env = {package_release.NOTARY_SUBMISSION_FILE_ENV: str(record)}

            # First run: uploads, records the id with the file's digest, then
            # is stopped while Apple still processes it.
            _, error, streamed, _, _ = self._submit(
                [(0, self.UPLOADED)], [(0, self.IN_PROGRESS)] * 20, env=env, path=dmg
            )
            self.assertIsNotNone(error)
            saved = json.loads(record.read_text(encoding="utf-8"))
            self.assertEqual(saved["submission_id"], self.SUBMISSION_ID)
            self.assertEqual(saved["sha256"], package_release.sha256(dmg))

            # Same bytes: resume that submission, no second upload.
            result, error, streamed, _, out = self._submit(
                [], [(0, self.ACCEPTED)], env=env, path=dmg
            )
            self.assertIsNone(error)
            self.assertEqual(result, self.SUBMISSION_ID)
            self.assertEqual([args[2] for args in streamed], ["info"])
            self.assertIn("resuming recorded submission", out)

            # Different bytes (a rebuilt DMG): the record is ignored, upload again.
            dmg.write_bytes(b"rebuilt and re-signed dmg bytes")
            result, error, streamed, _, out = self._submit(
                [(0, self.UPLOADED)], [(0, self.ACCEPTED)], env=env, path=dmg
            )
            self.assertIsNone(error)
            self.assertEqual([args[2] for args in streamed], ["submit", "info"])
            self.assertIn("ignoring the record", out)

    def test_current_status_line_is_not_read_as_a_verdict(self) -> None:
        self.assertIsNone(
            package_release.notary_final_status("Current status: Accepted...\n")
        )
        self.assertEqual(
            package_release.notary_final_status("Current status: In Progress\n  status: Accepted\n"),
            "Accepted",
        )

    def test_submission_id_is_appended_to_the_step_summary(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            summary = Path(temp) / "summary.md"
            with mock.patch.dict(os.environ, {"GITHUB_STEP_SUMMARY": str(summary)}), \
                    redirect_stdout(StringIO()):
                package_release.report_notary_submission(self.SUBMISSION_ID)
            self.assertIn(self.SUBMISSION_ID, summary.read_text(encoding="utf-8"))

    def test_run_streamed_kills_a_stalled_process_group_and_keeps_its_output(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            marker = Path(temp) / "child.pid"
            # The grandchild stands in for an upload helper that outlives a
            # killed parent: the whole process group must go.
            script = (
                f"sleep 60 & echo $! > {shlex_quote(str(marker))}; "
                "echo 'Submission ID received'; sleep 60"
            )
            out = StringIO()
            started = time.monotonic()
            with redirect_stdout(out):
                returncode, output = package_release.run_streamed(
                    ["/bin/sh", "-c", script], timeout=1.0
                )
            elapsed = time.monotonic() - started
            self.assertIsNone(returncode)
            self.assertLess(elapsed, 20)
            self.assertIn("Submission ID received", output)
            self.assertIn("Submission ID received", out.getvalue())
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
                self.fail("grandchild outlived the timeout kill")

    def test_run_streamed_closes_stdin_and_redacts(self) -> None:
        # Hold the parent's stdin on a pipe nobody writes, as a runner's can
        # be: a child that inherited it would block in `read` until the cap.
        read_fd, write_fd = os.pipe()
        saved_stdin = os.dup(0)
        os.dup2(read_fd, 0)
        try:
            with mock.patch.dict(os.environ, {"SHIPYARD_NOTARIZE_APP_PASSWORD": "app-secret"}), \
                    redirect_stdout(StringIO()) as out:
                returncode, output = package_release.run_streamed(
                    ["/bin/sh", "-c", "read line || echo eof; echo app-secret"], timeout=5
                )
        finally:
            os.dup2(saved_stdin, 0)
            for fd in (saved_stdin, read_fd, write_fd):
                os.close(fd)
        self.assertEqual(returncode, 0)
        self.assertIn("eof", output)
        self.assertNotIn("app-secret", output)
        self.assertNotIn("app-secret", out.getvalue())

    def test_run_timeout_raises_command_failed(self) -> None:
        with self.assertRaisesRegex(package_release.CommandFailed, "timed out after"):
            package_release.run(["/bin/sleep", "30"], timeout=0.5)

    def test_signing_keychain_is_first_and_search_list_is_restored(self) -> None:
        calls: list[list[str]] = []
        with tempfile.TemporaryDirectory() as temp:
            keychain = Path(temp) / "pulp-signing.keychain-db"
            keychain.touch()

            def fake_run(args: list[str], **kwargs: object) -> str:
                calls.append(args)
                if args == ["security", "list-keychains", "-d", "user"]:
                    return '"/tmp/login.keychain-db"\n'
                return ""

            with mock.patch.dict(
                os.environ,
                {
                    "SHIPYARD_SIGNING_KEYCHAIN": str(keychain),
                    "SHIPYARD_SIGNING_HOME": "/tmp/isolated signing home",
                },
                clear=True,
            ), mock.patch.object(package_release, "run", side_effect=fake_run) as run:
                with package_release.signing_keychain_first():
                    calls.append(["inside"])

        prefix = ["security", "list-keychains", "-d", "user", "-s"]
        set_calls = [call for call in calls if call[:5] == prefix]
        self.assertEqual(str(keychain.resolve()), set_calls[0][5])
        self.assertEqual(set_calls[-1], [*prefix, "/tmp/login.keychain-db"])
        for call in run.call_args_list:
            if call.args[0][:2] == ["security", "list-keychains"]:
                self.assertEqual(call.kwargs["env"]["HOME"], "/tmp/isolated signing home")

    def test_empty_search_list_fails_before_any_write(self) -> None:
        calls: list[list[str]] = []
        with tempfile.TemporaryDirectory() as temp:
            keychain = Path(temp) / "signing.keychain-db"
            keychain.touch()

            def fake_run(args: list[str], **_kwargs: object) -> str:
                calls.append(args)
                return ""

            with mock.patch.dict(
                os.environ,
                {
                    "SHIPYARD_SIGNING_KEYCHAIN": str(keychain),
                    "SHIPYARD_SIGNING_HOME": "/tmp/isolated signing home",
                },
                clear=True,
            ), mock.patch.object(package_release, "run", side_effect=fake_run):
                with self.assertRaises(SystemExit):
                    with package_release.signing_keychain_first():
                        pass

        self.assertFalse(any("-s" in call for call in calls))

    def test_signing_keychain_is_listed_uses_isolated_home(self) -> None:
        with mock.patch.dict(
            os.environ,
            {
                "SHIPYARD_SIGNING_HOME": "/tmp/isolated signing home",
            },
            clear=True,
        ), mock.patch.object(
            package_release,
            "run",
            return_value='"/tmp/ephemeral.keychain-db"\n',
        ) as run:
            self.assertTrue(
                package_release.signing_keychain_is_listed(
                    Path("/tmp/ephemeral.keychain-db")
                )
            )
        self.assertEqual(run.call_args.kwargs["env"]["HOME"], "/tmp/isolated signing home")

    def test_disposable_keychain_imports_p12_with_full_partition_list(self) -> None:
        calls: list[list[str]] = []
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            p12 = root / "signing.p12"
            p12.touch()

            def fake_run(args: list[str], **_kwargs: object) -> str:
                calls.append(args)
                return ""

            with mock.patch.dict(
                os.environ,
                {
                    "SHIPYARD_SIGNING_P12": str(p12),
                    "SHIPYARD_SIGNING_P12_PASSWORD": "p12-secret",
                },
                clear=True,
            ), mock.patch.object(package_release, "run", side_effect=fake_run):
                keychain, _password = package_release.create_disposable_signing_keychain(root)

        imported = next(call for call in calls if call[:2] == ["security", "import"])
        partitions = next(
            call
            for call in calls
            if call[:2] == ["security", "set-key-partition-list"]
        )
        self.assertIn(str(keychain), imported)
        self.assertIn("/usr/bin/codesign", imported)
        self.assertIn("apple-tool:,apple:,codesign:", partitions)

    def test_partition_failure_never_enters_signing_body(self) -> None:
        entered = False
        with tempfile.TemporaryDirectory() as temp:
            p12 = Path(temp) / "signing.p12"
            p12.touch()

            def fake_run(args: list[str], **_kwargs: object) -> str:
                if args[:2] == ["security", "set-key-partition-list"]:
                    raise package_release.CommandFailed("partition setup failed")
                return ""

            with mock.patch.dict(
                os.environ,
                {
                    "SHIPYARD_SIGNING_P12": str(p12),
                    "SHIPYARD_SIGNING_P12_PASSWORD": "p12-secret",
                },
                clear=True,
            ), mock.patch.object(package_release, "run", side_effect=fake_run):
                with self.assertRaises(package_release.CommandFailed):
                    with package_release.prepared_signing_keychain():
                        entered = True

        self.assertFalse(entered)

    def test_explicit_keychain_without_p12_fails_before_codesign(self) -> None:
        with mock.patch.dict(
            os.environ,
            {
                "SHIPYARD_SIGNING_KEYCHAIN": "/tmp/persistent.keychain-db",
                "SHIPYARD_SIGNING_IDENTITY": "identity",
            },
            clear=True,
        ), mock.patch.object(package_release, "verify_signing_probe") as probe:
            with self.assertRaises(SystemExit) as ctx:
                with package_release.prepared_signing_keychain():
                    probe()

        self.assertIn("disposable", str(ctx.exception))
        probe.assert_not_called()

    def test_ci_prepared_keychain_does_not_require_local_p12(self) -> None:
        with mock.patch.dict(
            os.environ,
            {
                "SHIPYARD_SIGNING_KEYCHAIN": "/tmp/ci.keychain-db",
                "SHIPYARD_SIGNING_KEYCHAIN_READY": "1",
                "CI": "true",
            },
            clear=True,
        ), mock.patch.object(package_release, "signing_keychain_first") as prepared:
            with package_release.prepared_signing_keychain():
                pass
        prepared.assert_called_once_with()

    def test_ci_prepared_keychain_wins_over_a_p12_in_the_environment(self) -> None:
        with mock.patch.dict(
            os.environ,
            {
                "SHIPYARD_SIGNING_KEYCHAIN": "/tmp/ci.keychain-db",
                "SHIPYARD_SIGNING_KEYCHAIN_READY": "1",
                "CI": "true",
                "SHIPYARD_SIGNING_P12": "/tmp/host-local.p12",
                "SHIPYARD_SIGNING_P12_PASSWORD": "host-secret",
            },
            clear=True,
        ), mock.patch.object(package_release, "signing_keychain_first") as prepared, \
                mock.patch.object(package_release, "create_disposable_signing_keychain") as disposable:
            with package_release.prepared_signing_keychain():
                self.assertEqual(os.environ["SHIPYARD_SIGNING_KEYCHAIN"], "/tmp/ci.keychain-db")
        prepared.assert_called_once_with()
        disposable.assert_not_called()

    def test_local_ready_marker_cannot_bypass_disposable_keychain(self) -> None:
        with mock.patch.dict(
            os.environ,
            {
                "SHIPYARD_SIGNING_KEYCHAIN": "/tmp/local.keychain-db",
                "SHIPYARD_SIGNING_KEYCHAIN_READY": "1",
            },
            clear=True,
        ):
            with self.assertRaises(SystemExit):
                with package_release.prepared_signing_keychain():
                    pass

    def test_disposable_keychain_is_preserved_if_search_list_still_references_it(self) -> None:
        with tempfile.TemporaryDirectory() as parent:
            temp = Path(parent) / "lease"
            temp.mkdir()
            keychain = temp / "shipyard-signing.keychain-db"
            keychain.touch()
            with mock.patch.dict(
                os.environ,
                {
                    "SHIPYARD_SIGNING_P12": "/tmp/signing.p12",
                    "SHIPYARD_SIGNING_P12_PASSWORD": "p12-secret",
                },
                clear=True,
            ), mock.patch.object(
                package_release.tempfile,
                "mkdtemp",
                return_value=str(temp),
            ), mock.patch.object(
                package_release,
                "create_disposable_signing_keychain",
                return_value=(keychain, "keychain-secret"),
            ), mock.patch.object(
                package_release,
                "signing_keychain_first",
                return_value=package_release.contextlib.nullcontext(),
            ), mock.patch.object(
                package_release,
                "signing_keychain_is_listed",
                return_value=True,
            ), mock.patch.object(
                package_release,
                "delete_notary_keychain",
            ) as delete, mock.patch.object(package_release.shutil, "rmtree") as rmtree:
                with package_release.prepared_signing_keychain():
                    pass

            delete.assert_not_called()
            rmtree.assert_not_called()
            self.assertTrue(keychain.exists())

    def test_disposable_keychain_is_deleted_only_after_restored_search_list(self) -> None:
        with tempfile.TemporaryDirectory() as parent:
            temp = Path(parent) / "lease"
            temp.mkdir()
            keychain = temp / "shipyard-signing.keychain-db"
            keychain.touch()
            with mock.patch.dict(
                os.environ,
                {
                    "SHIPYARD_SIGNING_P12": "/tmp/signing.p12",
                    "SHIPYARD_SIGNING_P12_PASSWORD": "p12-secret",
                },
                clear=True,
            ), mock.patch.object(
                package_release.tempfile,
                "mkdtemp",
                return_value=str(temp),
            ), mock.patch.object(
                package_release,
                "create_disposable_signing_keychain",
                return_value=(keychain, "keychain-secret"),
            ), mock.patch.object(
                package_release,
                "signing_keychain_first",
                return_value=package_release.contextlib.nullcontext(),
            ), mock.patch.object(
                package_release,
                "signing_keychain_is_listed",
                return_value=False,
            ), mock.patch.object(
                package_release,
                "delete_notary_keychain",
            ) as delete, mock.patch.object(package_release.shutil, "rmtree") as rmtree:
                with package_release.prepared_signing_keychain():
                    pass

            delete.assert_called_once_with(keychain)
            rmtree.assert_called_once_with(temp, ignore_errors=True)


if __name__ == "__main__":
    unittest.main()
