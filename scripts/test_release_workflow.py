#!/usr/bin/env python3
from __future__ import annotations

import json
import re
import unittest
from pathlib import Path
import sys


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import package_release  # noqa: E402


RELEASE_WORKFLOW = ROOT / ".github" / "workflows" / "release.yml"
AUTO_RELEASE_WORKFLOW = ROOT / ".github" / "workflows" / "auto-release.yml"
VERSION_AT_LAND_WORKFLOW = ROOT / ".github" / "workflows" / "version-at-land.yml"
POST_TAG_SYNC_WORKFLOW = ROOT / ".github" / "workflows" / "post-tag-sync.yml"
ATTEST = "uses: actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d6 # v4.2.2"
CHECKOUT = "actions/checkout@fbc6f3992d24b796d5a048ff273f7fcc4a7b6c09 # v5.1.0"


class ReleaseWorkflowTests(unittest.TestCase):
    def test_release_runs_one_at_a_time_and_newest_supersedes_pending(self) -> None:
        import yaml

        workflow = yaml.safe_load(RELEASE_WORKFLOW.read_text(encoding="utf-8"))
        concurrency = workflow.get("concurrency") or {}
        self.assertEqual(concurrency.get("group"), "release")
        # A running release must never be cancelled mid-signing.
        self.assertIs(concurrency.get("cancel-in-progress"), False)

    def test_release_workflow_keeps_macos_local_signing_gate(self) -> None:
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("draft: true", text)
        self.assertIn("macOS release artifacts are intentionally not uploaded", text)
        self.assertIn("scripts/release-macos-local.sh", text)
        self.assertIn("--ci-mode", text)
        self.assertIn("CI_MACOS_SIGNING_ENABLED == 'true'", text)

    def test_macos_job_auth_is_checked_before_expensive_work(self) -> None:
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        job = text.split("  sign-and-upload-macos:", 1)[1]
        config, steps = job.split("    steps:", 1)
        self.assertNotIn("SHIPYARD_GHAPP_PATH", job)
        self.assertIn("GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}", steps)
        self.assertLess(steps.index("from release_macos_local import require_ci_gh"),
                        steps.index("- name: Install pinned Rust toolchain at the fixed runner path"))
        self.assertLess(steps.index("from release_macos_local import require_ci_gh"),
                        steps.index("- name: Import Developer ID signing identity"))

    def test_release_is_gated_on_the_live_github_smoke(self) -> None:
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("  live-smoke:\n    needs: build\n", text)
        self.assertIn("  release:\n    needs: [build, live-smoke]\n", text)
        self.assertIn("if: always() && startsWith(github.ref, 'refs/tags/v')", text)
        release = text.split("  release:\n", 1)[1].split("\n  sign-and-upload-macos:", 1)[0]
        self.assertIn("name: Require verified build and live smoke", release)
        self.assertIn('BUILD_RESULT: ${{ needs.build.result }}', release)
        self.assertIn('LIVE_SMOKE_RESULT: ${{ needs.live-smoke.result }}', release)
        self.assertIn('release withheld: build=$BUILD_RESULT live-smoke=$LIVE_SMOKE_RESULT', release)
        self.assertIn("scripts/release_live_smoke.py --binary", text)
        self.assertIn("name: release-linux-x64", text)
        self.assertIn("Generous-Corp/pulp", text)
        live = text.split("  live-smoke:", 1)[1].split("\n  release:", 1)[0]
        self.assertNotIn("--apply", live)
        self.assertNotIn("continue-on-error", live)
        self.assertIn("    permissions:\n      contents: read\n", live)
        self.assertNotIn("write", live.split("steps:", 1)[0])

    def test_only_the_macos_health_check_leg_is_non_gating(self) -> None:
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        build = text.split("\n  build:\n", 1)[1].split("\n  # Release gate:", 1)[0]
        # The leg uploads nothing; the signing job builds the shipped DMG itself.
        self.assertIn("macOS release artifacts are intentionally not uploaded", build)
        self.assertIn("--build-only", text.split("  sign-and-upload-macos:", 1)[1])
        # Only that leg may fail without failing `build`, and it is time-bounded.
        self.assertIn("continue-on-error: ${{ matrix.package_target == 'macos-arm64' }}", build)
        self.assertIn("timeout-minutes: ${{ matrix.package_target == 'macos-arm64' && 60 || 360 }}", build)
        self.assertEqual(build.count("continue-on-error"), 1 + build.count("continue-on-error: true"))
        # Control: the release gate still requires `build` to succeed, and the
        # live smoke and the release job stay fail-closed.
        release = text.split("  release:\n", 1)[1].split("\n  sign-and-upload-macos:", 1)[0]
        self.assertIn('if [[ "$BUILD_RESULT" != success || "$LIVE_SMOKE_RESULT" != success ]]', release)
        self.assertNotIn("continue-on-error", text.split("  live-smoke:", 1)[1].split("\n  release:", 1)[0])

    def test_macos_publication_retries_with_the_release_gate(self) -> None:
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        signing = text.split("  sign-and-upload-macos:\n", 1)[1]
        self.assertIn(
            "if: always() && startsWith(github.ref, 'refs/tags/v') && "
            "vars.CI_MACOS_SIGNING_ENABLED == 'true'",
            signing,
        )
        self.assertIn("name: Require published non-macOS release gate", signing)
        self.assertIn('RELEASE_RESULT: ${{ needs.release.result }}', signing)
        self.assertIn('macOS publication withheld: release=$RELEASE_RESULT', signing)

    def test_live_smoke_prefers_a_dedicated_read_token(self) -> None:
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        self.assertIn(
            "secrets.RELEASE_SMOKE_GH_TOKEN || github.token",
            text,
        )
        self.assertNotIn("secrets.RELEASE_BOT_TOKEN", text)

    def test_release_workflow_uses_current_ci_signing_secret_names_only(self) -> None:
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("MACOS_SIGN_P12_BASE64", text)
        self.assertIn("MACOS_SIGN_P12_PASSWORD", text)
        self.assertIn("MACOS_NOTARIZE_APPLE_ID", text)
        self.assertIn("MACOS_NOTARIZE_APP_PASSWORD", text)
        self.assertIn("MACOS_NOTARIZE_TEAM_ID", text)
        self.assertNotIn("secrets.APPLE_ID", text)
        self.assertNotIn("secrets.SHIPYARD_NOTARIZE_APPLE_ID", text)
        self.assertNotIn("SIGNING_CERTIFICATE", text)

    def test_release_workflow_resolves_ci_signing_identity_by_team_id(self) -> None:
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        self.assertIn('SIGN_TEAM_ID: ${{ secrets.MACOS_NOTARIZE_TEAM_ID }}', text)
        self.assertIn("required secret missing when CI_MACOS_SIGNING_ENABLED=true", text)
        self.assertIn('awk -v team="(${SIGN_TEAM_ID})"', text)
        self.assertIn('/Developer ID Application/ && index($0, team)', text)
        self.assertIn("no Developer ID Application identity for Team ID", text)

    def test_release_workflow_always_restores_keychain_state(self) -> None:
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("ci_macos_signing_keychain.py prepare", text)
        self.assertIn("ci_macos_signing_keychain.py restore", text)
        self.assertIn("Restore user keychains and delete ephemeral signing keychain", text)
        self.assertIn("if: always()", text)
        self.assertIn("SHIPYARD_SIGNING_KEYCHAIN_STATE", text)
        self.assertIn("SHIPYARD_SIGNING_HOME", text)
        self.assertIn("SHIPYARD_SIGNING_KEYCHAIN_READY=1", text)
        self.assertIn("apple-tool:,apple:,codesign:", text)
        self.assertIn("shipyard-ci-home-${GITHUB_RUN_ID}", text)
        self.assertNotIn("existing_keychains", text)
        self.assertNotIn('security default-keychain -s "$KEYCHAIN"', text)

    def test_release_workflow_covers_release_platform_set(self) -> None:
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("linux_arm64_runner_selector_json", text)
        self.assertIn("NAMESPACE_LINUX_ARM64_RUNS_ON_JSON", text)
        self.assertIn("linux-arm64|macos-arm64", text)
        self.assertIn("linux-x64|windows-x64", text)
        self.assertNotIn("macos-x64", text)

    def test_release_workflow_builds_and_packages_the_binary_pair(self) -> None:
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        self.assertIn(
            "--bin shipyard --bin shipyard-workstream-provider",
            text,
        )
        self.assertIn('--companion-binary "${{ matrix.companion_binary }}"', text)
        self.assertIn("target/release/shipyard-workstream-provider --version", text)

    def test_tag_builds_require_binary_versions_to_equal_the_tag(self) -> None:
        steps = self._steps("build")
        step = next(s for s in steps if s.startswith("name: Package non-macOS artifact"))
        # Same predicate the release job publishes on, read from the runner
        # environment rather than a new expression interpolation.
        self.assertIn('if [[ "$GITHUB_REF" == refs/tags/v* ]]; then', step)
        self.assertIn("tag_args=(--version-must-match-tag)", step)
        self.assertIn('--tag "${{ github.ref_name }}"', step)
        self.assertIn('"${tag_args[@]}"', step)
        self.assertIn(
            "if: always() && startsWith(github.ref, 'refs/tags/v')",
            RELEASE_WORKFLOW.read_text(encoding="utf-8"),
        )

    def test_release_workflow_binds_and_verifies_artifact_identity(self) -> None:
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("scripts/release_artifact_manifest.py write", text)
        self.assertIn("steps.upload_artifact.outputs.artifact-id", text)
        self.assertIn("steps.upload_artifact.outputs.artifact-digest", text)
        self.assertIn("scripts/release_artifact_manifest.py aggregate", text)
        self.assertIn("shipyard-release-manifest.json", text)
        self.assertIn("! -name release-manifest.json", text)

    def test_release_workflow_attests_every_executable_release_asset(self) -> None:
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        dist_dir = package_release.DEFAULT_DIST_DIR.relative_to(ROOT).as_posix()
        self.assertIn("attestations: write", text)
        self.assertIn("id-token: write", text)
        # Two subjects, three bounded attempts each.
        self.assertEqual(text.count(ATTEST), 6)
        self.assertIn("release/shipyard-linux-*", text)
        self.assertIn("release/shipyard-windows-*.exe", text)
        self.assertIn("release/shipyard-workstream-provider-linux-*", text)
        self.assertIn("release/shipyard-workstream-provider-windows-*.exe", text)
        self.assertIn(
            f"{dist_dir}/${{{{ github.ref_name }}}}/shipyard-macos-arm64.dmg",
            text,
        )

    def _steps(self, job: str) -> list[str]:
        """The text of each step in `job`, in order (no YAML dependency)."""
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        start = text.index(f"\n  {job}:\n")
        following = re.search(r"\n  [A-Za-z0-9_-]+:\n", text[start + 1 :])
        body = text[start : start + 1 + following.start()] if following else text[start:]
        return re.split(r"\n      - ", body)[1:]

    def _job_permissions(self, job: str) -> dict[str, str]:
        """The job-level `permissions:` block of `job` (empty when absent)."""
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        start = text.index(f"\n  {job}:\n")
        header = text[start:].split("\n    steps:\n", 1)[0]
        block = re.search(r"\n    permissions:\n((?:      \S.*\n?)+)", header)
        if not block:
            return {}
        return dict(
            line.strip().split(": ", 1) for line in block.group(1).splitlines()
        )

    def test_release_workflow_grants_no_permissions_by_default(self) -> None:
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("\npermissions: {}\n", text)
        top = text.split("\njobs:\n", 1)[0]
        self.assertNotIn("write", top)

    def test_release_jobs_get_only_the_permissions_they_use(self) -> None:
        signing = {"attestations": "write", "contents": "write", "id-token": "write"}
        expected = {
            "resolve-runners": {"contents": "read"},
            "build": {"contents": "read"},
            "vendor-crates": {"contents": "read"},
            "live-smoke": {"contents": "read"},
            "release": signing,
            "sign-and-upload-macos": signing,
        }
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        jobs = re.findall(r"^  ([A-Za-z0-9_-]+):\n", text.split("\njobs:\n", 1)[1], re.M)
        self.assertEqual(sorted(jobs), sorted(expected))
        for job, permissions in expected.items():
            with self.subTest(job=job):
                self.assertEqual(self._job_permissions(job), permissions)

    def test_release_checkouts_do_not_persist_the_job_token(self) -> None:
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        checkouts = text.count(f"uses: {CHECKOUT}")
        self.assertGreater(checkouts, 0)
        self.assertEqual(
            text.count(
                f"uses: {CHECKOUT}\n        with:\n          persist-credentials: false\n"
            ),
            checkouts,
        )
        # Nothing after checkout reuses a persisted git credential.
        self.assertNotRegex(text, r"\bgit (push|fetch|pull|ls-remote)\b")

    def test_attestation_retries_only_after_a_failed_attempt(self) -> None:
        for job, prefix in (
            ("release", "attest_nonmac"),
            ("sign-and-upload-macos", "attest_macos"),
        ):
            with self.subTest(job=job):
                attests = [
                    step for step in self._steps(job)
                    if ATTEST in step
                ]
                self.assertEqual(len(attests), 3)
                first, second, third = attests
                self.assertNotIn("if:", first)
                self.assertIn("continue-on-error: true", first)
                self.assertIn(f"if: steps.{prefix}_1.outcome == 'failure'", second)
                self.assertIn("continue-on-error: true", second)
                self.assertIn(f"if: steps.{prefix}_2.outcome == 'failure'", third)
                # The last attempt must be able to fail the job.
                self.assertNotIn("continue-on-error", third)

    def test_macos_release_is_published_only_after_attestation(self) -> None:
        steps = self._steps("sign-and-upload-macos")
        upload = next(step for step in steps if "upload macOS DMG" in step)
        self.assertIn("--defer-publish", upload)
        self.assertNotIn("--publish-only", upload)
        publish_index = next(
            index for index, step in enumerate(steps)
            if step.startswith("name: Publish the attested release")
        )
        self.assertIn("--publish-only", steps[publish_index])
        self.assertNotIn("if:", steps[publish_index])
        last_attest = max(
            index for index, step in enumerate(steps)
            if ATTEST in step
        )
        self.assertGreater(publish_index, last_attest)

    def test_macos_release_disables_objcopy_strip_and_checks_failure_log(self) -> None:
        steps = self._steps("sign-and-upload-macos")
        build = next(step for step in steps if "scripts/package_release.py --target macos-arm64 --build-only" in step)
        self.assertIn('CARGO_PROFILE_RELEASE_STRIP: "false"', build)
        self.assertIn('CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_STRIP: "false"', build)
        source = (ROOT / "scripts" / "package_release.py").read_text(encoding="utf-8")
        self.assertIn("/usr/bin/strip", source)
        self.assertIn("stripping debug info with `rust-objcopy` failed", source)

    def test_macos_signing_job_reuses_a_fixed_pinned_toolchain(self) -> None:
        steps = self._steps("sign-and-upload-macos")
        names = [step.split("\n", 1)[0] for step in steps]
        install = names.index("name: Install pinned Rust toolchain at the fixed runner path")
        verify = names.index("name: Verify the release build uses the pinned toolchain")
        build = next(
            index for index, step in enumerate(steps)
            if "scripts/release-macos-local.sh" in step
        )
        # Installed and verified before every cargo invocation and before signing.
        self.assertLess(install, verify)
        self.assertLess(verify, build)
        self.assertLess(verify, names.index("name: Import Developer ID signing identity"))
        step = steps[install]
        self.assertNotIn("if:", step)
        self.assertNotIn("uses:", step)
        self.assertIn("python3 scripts/ci_macos_release_rust.py", step)
        # One fixed path per runner user, outside _work and RUNNER_TEMP, so the
        # outbound firewall approves its rustup and cargo once per host.
        self.assertIn('--root "${HOME:?}/.shipyard-release-rust"', step)
        # Crates stay per run; only the toolchain is shared.
        self.assertIn(
            '--run-cargo-home "${RUNNER_TEMP:?}/shipyard-cargo-${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT}"',
            step,
        )
        self.assertIn('--rustup-init-sha256 "$SHIPYARD_RELEASE_RUSTUP_INIT_SHA256"', step)
        self.assertNotIn("toolchain: stable", "\n".join(steps))
        self.assertIn('rustc --version | grep -q "^rustc ${SHIPYARD_RELEASE_RUST_TOOLCHAIN} "', steps[verify])
        self.assertIn('"$RUSTUP_HOME/toolchains/$RUSTUP_TOOLCHAIN/bin/cargo"', steps[verify])
        job = RELEASE_WORKFLOW.read_text(encoding="utf-8").split("\n  sign-and-upload-macos:\n", 1)[1]
        header = job.split("steps:", 1)[0]
        self.assertRegex(header, r'SHIPYARD_RELEASE_RUST_TOOLCHAIN: "\d+\.\d+\.\d+"')
        self.assertRegex(header, r'SHIPYARD_RELEASE_RUSTUP_VERSION: "\d+\.\d+\.\d+"')
        self.assertRegex(header, r'SHIPYARD_RELEASE_RUSTUP_INIT_SHA256: "[0-9a-f]{64}"')
        # Runner selection is unchanged.
        self.assertIn(
            "runs-on: ${{ fromJSON(needs.resolve-runners.outputs.macos_arm64_runs_on_json) }}",
            header,
        )

    def test_toolchain_pin_is_at_least_the_crate_msrv(self) -> None:
        msrv = re.search(
            r'^rust-version = "([0-9.]+)"$',
            (ROOT / "Cargo.toml").read_text(encoding="utf-8"),
            re.MULTILINE,
        ).group(1)
        job = RELEASE_WORKFLOW.read_text(encoding="utf-8").split("\n  sign-and-upload-macos:\n", 1)[1]
        pin = re.search(r'SHIPYARD_RELEASE_RUST_TOOLCHAIN: "([0-9.]+)"', job).group(1)
        as_tuple = lambda value: tuple(int(part) for part in value.split("."))
        self.assertGreaterEqual(as_tuple(pin)[:2], as_tuple(msrv)[:2])

    def test_rust_home_isolation_is_specific_to_the_signing_job(self) -> None:
        # Negative control: the unsigned build matrix keeps its runner homes.
        for job in ("build", "live-smoke", "release"):
            with self.subTest(job=job):
                self.assertFalse(any(
                    "CARGO_HOME" in step or "RUSTUP_HOME" in step
                    or "ci_macos_release_rust" in step or ".shipyard-release-rust" in step
                    for step in self._steps(job)
                ))

    def test_post_tag_sync_never_pushes_to_protected_main(self) -> None:
        # Main's ruleset requires checks only a pull request carries, so the
        # changelog bot hands one coalesced PR to the steward instead of
        # pushing, using a release App token (never the default or a PAT).
        text = POST_TAG_SYNC_WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("actions/create-github-app-token@", text)
        self.assertIn("secrets.SHIPYARD_APP_PRIVATE_KEY", text)
        self.assertNotIn("secrets.GITHUB_TOKEN", text)
        self.assertNotIn("RELEASE_BOT_TOKEN", text)
        self.assertIn("permissions:\n  contents: read\n", text)
        self.assertNotRegex(text, r"git push\b[^\n]*\bmain\b")
        config = (ROOT / ".shipyard" / "config.toml").read_text(encoding="utf-8")
        self.assertRegex(config, r'(?m)^push_mode\s*=\s*"handoff"')

    def test_release_path_actions_are_pinned_to_commit_shas(self) -> None:
        uses = re.compile(r"^\s*(?:- )?uses: ([^\s@]+)@(\S+)(.*)$")
        for workflow in (
            RELEASE_WORKFLOW,
            AUTO_RELEASE_WORKFLOW,
            VERSION_AT_LAND_WORKFLOW,
            POST_TAG_SYNC_WORKFLOW,
        ):
            text = workflow.read_text(encoding="utf-8")
            found = 0
            for line in text.splitlines():
                match = uses.match(line)
                if not match:
                    continue
                found += 1
                action, ref, comment = match.groups()
                with self.subTest(workflow=workflow.name, action=action):
                    self.assertRegex(ref, r"^[0-9a-f]{40}$")
                    self.assertRegex(comment, r"^ # \S")
            self.assertGreater(found, 0, workflow.name)

    def test_workflow_run_scripts_never_interpolate_inputs(self) -> None:
        # An `${{ inputs.* }}` inside `run:` becomes shell source; pass it via env.
        cloud = ROOT / ".github" / "workflows" / "cloud-live-smoke.yml"
        text = cloud.read_text(encoding="utf-8")
        self.assertIn("NOTE_INPUT: ${{ inputs.note }}", text)
        self.assertIn('echo "note=$NOTE_INPUT"', text)
        for workflow in sorted((ROOT / ".github" / "workflows").glob("*.yml")):
            with self.subTest(workflow=workflow.name):
                lines = workflow.read_text(encoding="utf-8").splitlines()
                in_run, indent = False, 0
                for line in lines:
                    stripped = line.lstrip()
                    current = len(line) - len(stripped)
                    if in_run and stripped and current <= indent:
                        in_run = False
                    if stripped.startswith(("run: |", "- run: |")):
                        in_run, indent = True, current
                        continue
                    if in_run or stripped.startswith(("run: ", "- run: ")):
                        self.assertNotRegex(line, r"\$\{\{\s*inputs\.", line)

    def test_macos_job_retries_rust_install_and_restore_tolerates_unprepared_keychain(self) -> None:
        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        job = text.split("  sign-and-upload-macos:", 1)[1]
        # Retries with backoff live in the install script (default 30s, 90s).
        self.assertNotIn("--backoff", job)
        script = (ROOT / "scripts" / "ci_macos_release_rust.py").read_text(encoding="utf-8")
        self.assertIn("default=[30.0, 90.0]", script)
        restore = job.split("name: Restore user keychains", 1)[1]
        self.assertLess(restore.index('[ ! -e "$KEYCHAIN_STATE" ]'),
                        restore.index("ci_macos_signing_keychain.py restore"))

    def _macos_job(self) -> dict:
        import yaml

        workflow = yaml.safe_load(RELEASE_WORKFLOW.read_text(encoding="utf-8"))
        return workflow["jobs"]["sign-and-upload-macos"]

    def test_macos_notarization_step_is_bounded_and_covers_its_retries(self) -> None:
        job = self._macos_job()
        step = next(
            s for s in job["steps"]
            if s.get("name") == "Sign, notarize, staple, and upload macOS DMG"
        )
        limit_secs = int(step["timeout-minutes"]) * 60
        worst_case = (
            package_release.NOTARY_CREDENTIAL_ATTEMPTS
            * package_release.NOTARY_CREDENTIAL_TIMEOUT_SECS
            + package_release.NOTARY_CREDENTIAL_BACKOFF_SECS
            + package_release.NOTARY_SUBMIT_ATTEMPTS
            * package_release.NOTARY_SUBMIT_TIMEOUT_SECS
            + sum(package_release.NOTARY_RETRY_BACKOFF_SECS)
            # The last status read may start just before the verdict deadline.
            + package_release.NOTARY_POLL_DEADLINE_SECS
            + package_release.NOTARY_INFO_TIMEOUT_SECS
            + package_release.NOTARY_AUX_TIMEOUT_SECS
            + 2 * package_release.STAPLER_TIMEOUT_SECS
        )
        # At most two upload retries. The first upload is capped near 10
        # minutes, so a stuck submission is retried long before the old 25.
        self.assertEqual(package_release.NOTARY_SUBMIT_ATTEMPTS, 3)
        self.assertEqual(len(package_release.NOTARY_RETRY_BACKOFF_SECS), 2)
        self.assertLessEqual(package_release.NOTARY_SUBMIT_TIMEOUT_SECS, 10 * 60)
        self.assertLessEqual(package_release.NOTARY_INFO_TIMEOUT_SECS, 2 * 60)
        # Apple usually answers within minutes; the deadline still allows a slow queue.
        self.assertGreaterEqual(package_release.NOTARY_POLL_DEADLINE_SECS, 30 * 60)
        # The Python retries must finish (and report the submission id) before
        # the runner kills the step: leave at least 8 minutes for signing, the
        # DMG smoke and upload. The build runs in its own bounded step.
        self.assertLessEqual(worst_case + 8 * 60, limit_secs)
        self.assertIn("--skip-build", step["run"])
        # ...yet the step must not be allowed to idle for hours.
        self.assertLessEqual(limit_secs, 2 * 60 * 60)

    # Minutes the job timeout must leave above every bounded step, for the
    # unbounded ones (runner set-up, checkout, the publication check) and so a
    # new step cannot silently use up that margin.
    MACOS_JOB_SLACK_MINUTES = 10

    def _macos_job_budget(self, job: dict) -> int:
        """Minutes the macOS job's bounded steps can take: each step limit plus
        3 per backoff sleep (each sleeps at most 90 s). Fails on a long-running
        step with no limit."""
        bounded = 0
        for step in job["steps"]:
            name = step.get("name", "")
            if "timeout-minutes" in step:
                bounded += int(step["timeout-minutes"])
            elif name.startswith("Back off before"):
                bounded += 3  # a fixed sleep of at most 90s
            elif name.startswith(
                ("Sign, notarize", "Install pinned Rust", "Publish the", "Attest", "Import Developer ID",
                 "Build release", "Use vendored", "Download vendored", "Upload the notarization", "Restore user keychains")
            ):
                self.fail(f"long-running step {name!r} has no timeout-minutes")
        return bounded

    def test_macos_job_has_a_timeout_covering_its_bounded_steps(self) -> None:
        job = self._macos_job()
        self.assertIn("timeout-minutes", job)
        job_limit = int(job["timeout-minutes"])
        self.assertLess(job_limit, 360, "the 6-hour default is what stranded drafts")
        self.assertLessEqual(self._macos_job_budget(job) + self.MACOS_JOB_SLACK_MINUTES, job_limit)
        # The always() keychain restore is bounded too, so it cannot be cut off by the job limit.
        restore = next(s for s in job["steps"] if s.get("name", "").startswith("Restore user keychains"))
        self.assertEqual(restore["if"], "always()")
        self.assertLessEqual(int(restore["timeout-minutes"]), 10)

    def test_macos_crates_come_from_this_runs_vendor_job_and_the_build_is_offline(self) -> None:
        job = self._macos_job()
        self.assertIn("vendor-crates", job["needs"])
        names = [s.get("name", "") for s in job["steps"]]
        download_index = names.index("Download vendored crate sources from this run")
        seed_index = names.index("Use vendored crate sources, else fetch with retries")
        build_index = names.index("Build release binaries under a hard time limit")
        # After the pinned toolchain is verified, directly before the build.
        self.assertLess(names.index("Verify the release build uses the pinned toolchain"), download_index)
        self.assertEqual([download_index + 1, seed_index + 1], [seed_index, build_index])
        download, seed, build = (job["steps"][i] for i in (download_index, seed_index, build_index))
        # Same run only, pinned to the producer's upload; a missing artifact falls through to the fetch.
        self.assertEqual(set(download["with"]), {"artifact-ids", "path"})
        self.assertEqual(download["with"]["artifact-ids"], "${{ needs.vendor-crates.outputs.artifact_id }}")
        self.assertIs(download["continue-on-error"], True)
        self.assertEqual(seed["env"]["VENDOR_SHA256"], "${{ needs.vendor-crates.outputs.sha256 }}")
        self.assertIn("--sha256 \"$VENDOR_SHA256\"", seed["run"])
        self.assertNotIn("secrets.", json.dumps(seed))
        self.assertEqual(build["env"]["CARGO_NET_OFFLINE"], "true")
        # Fetch logs land where the failure-only diagnostics upload looks.
        self.assertEqual(seed["env"]["SHIPYARD_RELEASE_BUILD_DIAGNOSTICS_DIR"],
                         build["env"]["SHIPYARD_RELEASE_BUILD_DIAGNOSTICS_DIR"])

    def test_vendor_job_is_github_hosted_and_records_the_archive_digest(self) -> None:
        import yaml

        job = yaml.safe_load(RELEASE_WORKFLOW.read_text(encoding="utf-8"))["jobs"]["vendor-crates"]
        self.assertEqual(job["runs-on"], "ubuntu-latest")
        self.assertEqual(job["outputs"]["sha256"], "${{ steps.vendor.outputs.sha256 }}")
        self.assertEqual(job["outputs"]["artifact_id"], "${{ steps.upload.outputs.artifact-id }}")
        self.assertNotIn("secrets.", json.dumps(job))
        upload = next(s for s in job["steps"] if s.get("id") == "upload")
        self.assertTrue(upload["with"]["path"].endswith("/crate-sources.tar.gz"))

    def test_notary_submission_record_is_uploaded_even_when_signing_fails(self) -> None:
        job = self._macos_job()
        names = [s.get("name", "") for s in job["steps"]]
        sign_index = names.index("Sign, notarize, staple, and upload macOS DMG")
        sign = job["steps"][sign_index]
        record = sign["env"][package_release.NOTARY_SUBMISSION_FILE_ENV]
        self.assertIn("${{ runner.temp }}", record)
        self.assertIn("${{ github.run_attempt }}", record)
        upload = job["steps"][sign_index + 1]
        self.assertEqual(upload["name"], "Upload the notarization submission record")
        self.assertTrue(upload["uses"].startswith("actions/upload-artifact@"))
        self.assertEqual(upload["if"], "always()")
        self.assertEqual(upload["with"]["path"], record)
        self.assertEqual(upload["with"]["if-no-files-found"], "ignore")
        self.assertNotIn("secrets.", json.dumps(upload))

    def test_macos_build_is_its_own_bounded_step_before_signing(self) -> None:
        import release_build_guard

        job = self._macos_job()
        names = [s.get("name", "") for s in job["steps"]]
        build_index = names.index("Build release binaries under a hard time limit")
        step = job["steps"][build_index]
        # Before any signing secret or keychain is in play.
        self.assertLess(build_index, names.index("Import Developer ID signing identity"))
        self.assertNotIn("secrets.", json.dumps(step))
        self.assertIn("--build-only", step["run"])
        cap_secs = float(step["env"]["SHIPYARD_RELEASE_BUILD_TIMEOUT_MINUTES"]) * 60
        self.assertLessEqual(cap_secs, 20 * 60)
        # GitHub must never kill the step before the diagnostics are written.
        self.assertGreaterEqual(
            int(step["timeout-minutes"]) * 60,
            cap_secs + release_build_guard.DIAGNOSTICS_BUDGET_SECS,
        )
        # The signing step checks the exact bytes the build step recorded.
        sign = next(s for s in job["steps"] if s.get("name") == "Sign, notarize, staple, and upload macOS DMG")
        self.assertEqual(step["env"]["SHIPYARD_RELEASE_BUILD_MANIFEST"],
                         sign["env"]["SHIPYARD_RELEASE_BUILD_MANIFEST"])
        diag_dir = step["env"]["SHIPYARD_RELEASE_BUILD_DIAGNOSTICS_DIR"]
        upload = job["steps"][build_index + 1]
        self.assertTrue(upload["uses"].startswith("actions/upload-artifact@"))
        self.assertEqual(upload["if"], "failure() || cancelled()")
        self.assertEqual(upload["with"]["path"], diag_dir)

    def test_heal_runs_often_enough_to_catch_a_stall(self) -> None:
        import yaml

        workflow = yaml.safe_load((ROOT / ".github" / "workflows" / "release-heal.yml").read_text(encoding="utf-8"))
        triggers = workflow.get(True) or workflow.get("on")
        minutes = sorted(int(m) for m in triggers["schedule"][0]["cron"].split()[0].split(","))
        gaps = [b - a for a, b in zip(minutes, minutes[1:])] + [60 - minutes[-1] + minutes[0]]
        self.assertLessEqual(max(gaps), 10)
        heal_env = workflow["jobs"]["heal"]["steps"][-1]["env"]
        self.assertEqual(heal_env["RELEASE_HEAL_CANCEL_STALLED"], "${{ vars.RELEASE_HEAL_CANCEL_STALLED }}")

    def test_a_failed_release_run_triggers_heal_at_once_without_grace(self) -> None:
        import yaml
        import release_draft_heal

        release = yaml.safe_load(RELEASE_WORKFLOW.read_text(encoding="utf-8"))
        workflow = yaml.safe_load((ROOT / ".github" / "workflows" / "release-heal.yml").read_text(encoding="utf-8"))
        triggers = workflow.get(True) or workflow.get("on")
        # workflow_run matches on the workflow's display name, not its file.
        self.assertEqual(triggers["workflow_run"], {"workflows": [release["name"]], "types": ["completed"]})
        heal = workflow["jobs"]["heal"]
        condition = heal["if"]
        self.assertIn("github.event_name != 'workflow_run'", condition)
        for conclusion in sorted(release_draft_heal.FAILED):
            self.assertIn(f'"{conclusion}"', condition)
        self.assertNotIn("success", condition)
        self.assertNotIn("cancelled", condition)

        def starts(event_name="workflow_run", run_event="push", head_repo="o/r", conclusion="failure"):
            return self._eval_actions_if(condition, {
                "github.event_name": event_name,
                "github.repository": "o/r",
                "github.event.workflow_run.event": run_event,
                "github.event.workflow_run.head_repository.full_name": head_repo,
                "github.event.workflow_run.conclusion": conclusion,
            })

        # Control: a failed tag-push Release run from this repository starts a pass.
        for conclusion in sorted(release_draft_heal.FAILED):
            self.assertTrue(starts(conclusion=conclusion), conclusion)
        # A hand-dispatched or foreign Release run never starts a zero-grace pass.
        self.assertFalse(starts(run_event="workflow_dispatch"))
        self.assertFalse(starts(head_repo="someone/fork"))
        self.assertFalse(starts(conclusion="success"))
        self.assertFalse(starts(conclusion="cancelled"))
        # Every other trigger is unaffected.
        for event_name in ("push", "schedule", "workflow_dispatch"):
            self.assertTrue(starts(event_name=event_name, run_event="", head_repo="", conclusion=""))
        env = heal["steps"][-1]["env"]
        self.assertEqual(
            env[release_draft_heal.GRACE_ENV],
            "${{ github.event_name == 'workflow_run' && '0' || '' }}",
        )
        # The pass runs main's own heal script, never the triggering run's code.
        checkout = heal["steps"][0]
        self.assertTrue(checkout["uses"].startswith("actions/checkout@"))
        self.assertNotIn("ref", checkout.get("with", {}))
        steps = json.dumps(heal["steps"])
        self.assertNotIn("github.event.workflow_run", steps.replace("github.event_name == 'workflow_run'", ""))
        for field in ("head_sha", "head_branch"):
            self.assertNotIn(field, json.dumps(workflow))

    @staticmethod
    def _eval_actions_if(expression: str, context: dict[str, str]) -> bool:
        """Evaluate the small GitHub expression subset heal's `if` uses."""
        source = re.sub(r"github(?:\.[A-Za-z_]+)+", lambda m: repr(context[m.group(0)]), expression)
        source = source.replace("&&", " and ").replace("||", " or ")
        return bool(eval(source, {"__builtins__": {}}, {  # noqa: S307 - fixed workflow text
            "contains": lambda haystack, needle: needle in haystack,
            "fromJSON": json.loads,
        }))

    def test_notary_record_upload_can_neither_fail_nor_hold_the_job(self) -> None:
        job = self._macos_job()
        upload = next(s for s in job["steps"] if s.get("name") == "Upload the notarization submission record")
        self.assertIs(upload["continue-on-error"], True)
        self.assertEqual(int(upload["timeout-minutes"]), 5)
        # Counted in the job budget like every bounded step, with the same slack.
        self.assertLessEqual(self._macos_job_budget(job) + self.MACOS_JOB_SLACK_MINUTES,
                             int(job["timeout-minutes"]))

    def test_heal_step_timeout_parser_matches_yaml_for_release_workflow(self) -> None:
        import yaml
        import release_draft_heal

        text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        expected: dict[str, int] = {}
        for job in yaml.safe_load(text)["jobs"].values():
            for step in job.get("steps", []):
                if "name" in step and "timeout-minutes" in step:
                    expected[step["name"]] = max(int(step["timeout-minutes"]), expected.get(step["name"], 0))
        self.assertTrue(expected)
        self.assertEqual(release_draft_heal.step_timeouts(text), expected)

    def test_heal_is_its_own_workflow_and_auto_release_is_untouched(self) -> None:
        import yaml

        auto = AUTO_RELEASE_WORKFLOW.read_text(encoding="utf-8")
        self.assertNotIn("schedule", auto)
        self.assertNotIn("heal", auto)
        self.assertNotIn("github.event_name", auto)
        workflow = yaml.safe_load((ROOT / ".github" / "workflows" / "release-heal.yml").read_text(encoding="utf-8"))
        triggers = workflow.get(True) or workflow.get("on")
        self.assertEqual(set(triggers), {"push", "schedule", "workflow_run", "workflow_dispatch"})
        self.assertEqual(workflow["concurrency"], {"group": "release-heal", "cancel-in-progress": False})
        self.assertEqual(workflow["permissions"], {})
        heal = workflow["jobs"]["heal"]
        self.assertEqual(heal["permissions"], {"actions": "write", "contents": "write", "issues": "write"})
        run_steps = [s["run"] for s in heal["steps"] if "run" in s]
        self.assertIn("python3 scripts/release_draft_heal.py", run_steps)

    def test_auto_release_workflow_supports_doctor_release_chain(self) -> None:
        text = AUTO_RELEASE_WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("workflow_dispatch:", text)
        self.assertNotIn("secrets.RELEASE_BOT_TOKEN", text)
        self.assertIn("secrets.SHIPYARD_APP_PRIVATE_KEY", text)
        self.assertIn("Shipyard release App credentials are required", text)
        self.assertIn("GH_TOKEN: ${{ steps.app-token.outputs.token }}", text)
        self.assertIn("gh auth setup-git", text)
        self.assertIn("persist-credentials: false", text)
        self.assertIn("permission-contents: write", text)
        self.assertNotIn("permission-pull-requests", text)
        self.assertNotIn("permission-workflows", text)
        self.assertNotIn("repositories:", text)
        self.assertIn("client-id: Iv23liTCzDQWqmMjkDTI", text)
        self.assertNotIn("secrets.GITHUB_TOKEN", text)
        self.assertNotIn("github.token", text)
        self.assertIn(CHECKOUT, text)
        self.assertIn("Cargo.toml", text)
        self.assertIn("version unchanged", text)
        self.assertIn("git tag -a", text)
        self.assertNotIn("pyproject.toml", text)


if __name__ == "__main__":
    unittest.main()
