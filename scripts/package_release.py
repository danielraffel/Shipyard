#!/usr/bin/env python3
"""Build and package Shipyard release artifacts."""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import os
import platform
import re
import secrets
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from dataclasses import dataclass
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_build_guard  # noqa: E402


ROOT = Path(__file__).resolve().parents[1]
DEFAULT_DIST_DIR = ROOT / "dist" / "release"
BIN_NAME = "shipyard"
COMPANION_BIN_NAME = "shipyard-workstream-provider"
SEMVER_RE = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?"
    r"(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$"
)
# Notarization is an upload (`notarytool submit`, no `--wait`) followed by
# polling `notarytool info <id>`. Every notarytool process has a hard
# wall-clock cap with stdin closed, because an upload or credential lookup can
# stall before notarytool prints anything (v0.480.0: three 25-minute attempts
# that never received an id). The upload cap is short, so a stuck attempt
# costs minutes, not half an hour; once Apple holds the whole upload the id is
# never uploaded again, only polled, until one overall verdict deadline. The
# release job's step timeout is sized from these numbers
# (scripts/test_release_workflow.py checks it).
NOTARY_SUBMIT_TIMEOUT_SECS = 10 * 60
NOTARY_SUBMIT_ATTEMPTS = 3
NOTARY_RETRY_BACKOFF_SECS = (60.0, 180.0)
NOTARY_INFO_TIMEOUT_SECS = 2 * 60
NOTARY_POLL_INTERVAL_SECS = 30.0
NOTARY_POLL_DEADLINE_SECS = 35 * 60
NOTARY_AUX_TIMEOUT_SECS = 5 * 60
# When set, the submission id and the SHA-256 of the submitted file are written
# here as soon as Apple holds the upload, so the id survives a killed job (the
# workflow uploads the file as an artifact) and a later call for the same bytes
# polls that submission instead of uploading again.
NOTARY_SUBMISSION_FILE_ENV = "SHIPYARD_NOTARY_SUBMISSION_FILE"
STAPLER_TIMEOUT_SECS = 3 * 60
NOTARY_ID_RE = re.compile(
    r"^\s*id:\s*([0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12})\s*$",
    re.MULTILINE,
)
NOTARY_STATUS_RE = re.compile(r"^\s*status:\s*(\S.*?)\s*$", re.MULTILINE)
NOTARY_REJECTED_STATUSES = {"Invalid", "Rejected"}
# notarytool prints the id before uploading. Only these lines show Apple holds
# the whole file, so only then may a retry wait on the id instead of re-upload.
NOTARY_UPLOAD_DONE_MARKERS = (
    "Successfully uploaded file",
    "Waiting for processing to complete",
    "Current status:",
)
# Authentication and account failures do not heal on retry.
NOTARY_FATAL_PATTERNS = (
    "HTTP status code: 401",
    "HTTP status code: 403",
    "No Keychain password item found",
)
NOTARY_CREDENTIAL_ATTEMPTS = 2
NOTARY_CREDENTIAL_BACKOFF_SECS = 30.0
NOTARY_CREDENTIAL_TIMEOUT_SECS = 3 * 60
SENSITIVE_FLAGS = {"--password", "-p", "-P", "-k"}
HEADER_FLAGS = {"-H", "--header"}
SENSITIVE_ENV_NAMES = (
    "SHIPYARD_NOTARIZE_APP_PASSWORD",
    "SHIPYARD_SIGNING_IDENTITY",
    "SHIPYARD_SIGNING_P12_PASSWORD",
    "SHIPYARD_GITHUB_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
)
# A credential carried in an argument, e.g. curl's `Authorization: Bearer <x>`.
AUTH_VALUE_RE = re.compile(r"\b(Bearer|token|Basic)\s+\S+", re.IGNORECASE)


@dataclass(frozen=True)
class ReleaseTarget:
    name: str
    os: str
    arch: str
    exe_suffix: str = ""

    @property
    def is_macos(self) -> bool:
        return self.os == "macos"


TARGETS: dict[str, ReleaseTarget] = {
    "macos-arm64": ReleaseTarget("macos-arm64", "macos", "arm64"),
    "linux-x64": ReleaseTarget("linux-x64", "linux", "x64"),
    "linux-arm64": ReleaseTarget("linux-arm64", "linux", "arm64"),
    "windows-x64": ReleaseTarget("windows-x64", "windows", "x64", ".exe"),
}

APPLE_ID_NOTARIZATION_ENV = (
    "SHIPYARD_NOTARIZE_APPLE_ID",
    "SHIPYARD_NOTARIZE_TEAM_ID",
    "SHIPYARD_NOTARIZE_APP_PASSWORD",
)
API_KEY_NOTARIZATION_ENV = (
    "SHIPYARD_NOTARIZE_KEY_PATH",
    "SHIPYARD_NOTARIZE_KEY_ID",
    "SHIPYARD_NOTARIZE_ISSUER_ID",
)


class CommandFailed(SystemExit):
    """Clean command failure that callers may handle without traceback noise."""


def redaction_values(extra_values: tuple[str, ...] = ()) -> tuple[str, ...]:
    values = [value for value in extra_values if value]
    values.extend(
        value
        for name in SENSITIVE_ENV_NAMES
        if (value := os.environ.get(name))
    )
    return tuple(sorted(set(values), key=len, reverse=True))


def redact_text(text: str, extra_values: tuple[str, ...] = ()) -> str:
    redacted = text
    for value in redaction_values(extra_values):
        redacted = redacted.replace(value, "<redacted>")
    return redacted


def _redact_header(value: str) -> str:
    name, sep, _ = value.partition(":")
    if sep and name.strip().lower() == "authorization":
        return f"{name}: <redacted>"
    return value


def redact_args(args: list[str], extra_values: tuple[str, ...] = ()) -> list[str]:
    redacted: list[str] = []
    redact_next = False
    header_next = False
    for arg in args:
        if redact_next:
            redacted.append("<redacted>")
            redact_next = False
            continue
        if header_next:
            arg = _redact_header(arg)
            header_next = False
        elif arg.startswith("--header="):
            arg = "--header=" + _redact_header(arg.removeprefix("--header="))
        arg = AUTH_VALUE_RE.sub(lambda match: f"{match.group(1)} <redacted>", arg)
        redacted.append(redact_text(arg, extra_values))
        if arg in SENSITIVE_FLAGS:
            redact_next = True
        elif arg in HEADER_FLAGS:
            header_next = True
    return redacted


def run(
    args: list[str],
    *,
    cwd: Path = ROOT,
    capture: bool = False,
    redact_values: tuple[str, ...] = (),
    env: dict[str, str] | None = None,
    timeout: float | None = None,
) -> str:
    try:
        result = subprocess.run(
            args,
            cwd=cwd,
            check=False,
            text=True,
            capture_output=capture,
            env=env,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired as error:
        raise CommandFailed(
            f"command timed out after {timeout:.0f}s: "
            f"{' '.join(redact_args(args, redact_values))}"
        ) from error
    if result.returncode != 0:
        detail = f"command failed ({result.returncode}): {' '.join(redact_args(args, redact_values))}"
        if capture and result.stderr:
            detail = f"{detail}\n{redact_text(result.stderr.strip(), redact_values)}"
        raise CommandFailed(detail)
    return result.stdout.strip() if capture else ""


def detect_host_target() -> str:
    system = platform.system().lower()
    machine = platform.machine().lower()
    if system == "darwin" and machine in {"arm64", "aarch64"}:
        return "macos-arm64"
    if system == "linux" and machine in {"x86_64", "amd64"}:
        return "linux-x64"
    if system == "linux" and machine in {"arm64", "aarch64"}:
        return "linux-arm64"
    if system == "windows" and machine in {"amd64", "x86_64"}:
        return "windows-x64"
    raise SystemExit(f"Unsupported host platform: {platform.system()} {platform.machine()}")


def artifact_filename(prefix: str, target: ReleaseTarget) -> str:
    return f"{prefix}-{target.name}{target.exe_suffix}"


def default_binary_path(
    target: ReleaseTarget, cargo_target: str | None, binary_name: str = BIN_NAME
) -> Path:
    release_dir = ROOT / "target"
    if cargo_target:
        release_dir = release_dir / cargo_target
    release_dir = release_dir / "release"
    return release_dir / f"{binary_name}{target.exe_suffix}"


def require_commands(names: list[str]) -> None:
    missing = [name for name in names if shutil.which(name) is None]
    if missing:
        raise SystemExit(f"Missing required command(s): {', '.join(missing)}")


def require_signing_env(*, notarize: bool) -> None:
    missing = [] if os.environ.get("SHIPYARD_SIGNING_IDENTITY") else ["SHIPYARD_SIGNING_IDENTITY"]
    if notarize:
        try:
            notarization_mode()
        except SystemExit as error:
            if missing:
                detail = ", ".join(missing)
                raise SystemExit(
                    f"Missing required environment variable(s): {detail}; {error}"
                ) from error
            raise
    if missing:
        raise SystemExit(f"Missing required environment variable(s): {', '.join(missing)}")


def notarization_mode() -> str:
    apple_present = [name for name in APPLE_ID_NOTARIZATION_ENV if os.environ.get(name)]
    api_present = [name for name in API_KEY_NOTARIZATION_ENV if os.environ.get(name)]
    if len(api_present) == len(API_KEY_NOTARIZATION_ENV):
        return "api-key"
    if len(apple_present) == len(APPLE_ID_NOTARIZATION_ENV):
        return "apple-id"
    expected = API_KEY_NOTARIZATION_ENV if api_present else APPLE_ID_NOTARIZATION_ENV
    missing = [name for name in expected if not os.environ.get(name)]
    raise SystemExit(
        "Missing required notarization environment variable(s): " + ", ".join(missing)
    )


def expanded_env_path(name: str) -> Path:
    return Path(os.path.expandvars(os.path.expanduser(os.environ[name]))).resolve()


def signing_security_env() -> dict[str, str] | None:
    """Use isolated keychain preferences for CI signing queries."""
    home = os.environ.get("SHIPYARD_SIGNING_HOME")
    if not home:
        return None
    env = os.environ.copy()
    env["HOME"] = home
    return env


@contextlib.contextmanager
def signing_keychain_first():
    configured = os.environ.get("SHIPYARD_SIGNING_KEYCHAIN")
    if not configured:
        yield
        return

    keychain = str(Path(os.path.expandvars(os.path.expanduser(configured))).resolve())
    if not Path(keychain).is_file():
        raise SystemExit(f"Configured signing keychain does not exist: {keychain}")
    original = shlex.split(
        run(
            ["security", "list-keychains", "-d", "user"],
            capture=True,
            env=signing_security_env(),
        )
    )
    if not original:
        raise SystemExit(
            "User keychain search list read empty; refusing to replace it for signing"
        )
    desired = [keychain, *(item for item in original if str(Path(item).resolve()) != keychain)]
    run(
        ["security", "list-keychains", "-d", "user", "-s", *desired],
        env=signing_security_env(),
    )
    try:
        yield
    finally:
        run(
            ["security", "list-keychains", "-d", "user", "-s", *original],
            env=signing_security_env(),
        )


def signing_keychain_is_listed(keychain: Path) -> bool:
    """Return whether a keychain is still referenced by the user search list.

    This check deliberately fails closed.  A disposable keychain must remain on
    disk if Shipyard cannot prove the search list was restored; deleting it
    would leave a dangling search-list entry and make the next signing attempt
    less predictable.
    """
    listed = shlex.split(
        run(
            ["security", "list-keychains", "-d", "user"],
            capture=True,
            env=signing_security_env(),
        )
    )
    resolved = keychain.resolve()
    return any(Path(item).resolve() == resolved for item in listed)


def verify_signing_probe() -> None:
    with tempfile.TemporaryDirectory(prefix="shipyard-signing-probe-") as temp:
        root = Path(temp)
        source = root / "probe.c"
        binary = root / "probe"
        source.write_text("int main(void) { return 0; }\n", encoding="utf-8")
        run(["clang", str(source), "-o", str(binary)])
        sign_binary(binary)
        run(
            ["codesign", "--verify", "--strict", "--verbose=2", str(binary)],
            capture=True,
        )


def build_release(cargo_target: str | None, target: ReleaseTarget | None = None) -> None:
    args = [
        "cargo",
        "build",
        "--release",
        "--locked",
        "--bin",
        BIN_NAME,
        "--bin",
        COMPANION_BIN_NAME,
    ]
    if cargo_target:
        args.extend(["--target", cargo_target])
    # A hard wall-clock limit, cargo network retries and closed stdin; a stall
    # writes diagnostics before the build is killed (scripts/release_build_guard.py).
    diagnostics = os.environ.get(release_build_guard.DIAGNOSTICS_ENV)
    env = release_build_guard.build_env()
    if target is not None and target.is_macos:
        # Rust 1.98+ ships aarch64-apple-darwin rust-objcopy with an rpath
        # that cannot reach rustup's libLLVM.dylib. Let Apple's strip handle
        # the final binaries instead.
        env["CARGO_PROFILE_RELEASE_STRIP"] = "false"
        env["CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_STRIP"] = "false"
    release_build_guard.run_bounded(
        release_build_guard.with_verbose(args),
        cwd=ROOT,
        timeout=release_build_guard.timeout_seconds(),
        diagnostics_dir=Path(diagnostics) if diagnostics else ROOT / "dist" / "build-diagnostics",
        redact=redact_text,
        env=env,
    )
    diagnostics_dir = Path(diagnostics) if diagnostics else ROOT / "dist" / "build-diagnostics"
    log = diagnostics_dir / "cargo-build.log"
    if log.is_file() and "stripping debug info with `rust-objcopy` failed" in log.read_text(
        encoding="utf-8", errors="replace"
    ):
        raise SystemExit(
            "release build used rust-objcopy stripping and failed; "
            f"see {log}"
        )


def strip_macos_binaries(binaries: list[Path]) -> None:
    """Strip release binaries with Apple's tool before signing."""
    for binary in binaries:
        before = binary.stat().st_size
        run(["/usr/bin/strip", "-S", str(binary)])
        after = binary.stat().st_size
        print(f"stripped {binary.name}: {before} -> {after} bytes")


class LaunchGateFailed(SystemExit):
    """A packaged binary failed to launch, or reported a version other than the tag."""


def smoke_binary(
    binary: Path, expected_name: str = BIN_NAME, *, expected_tag: str | None = None
) -> str:
    output = run([str(binary), "--version"], capture=True)
    if expected_tag is None:
        parse_binary_version(output, expected_name, source=str(binary))
    else:
        require_version_equals_tag(
            output, expected_name, expected_tag, source=str(binary)
        )
    return output


def parse_binary_version(output: str, expected_name: str, *, source: str) -> str:
    fields = output.split()
    if len(fields) != 2 or fields[0] != expected_name:
        raise SystemExit(f"Version smoke failed for {source}: {output!r}")
    version = fields[1].removeprefix("v")
    if not SEMVER_RE.fullmatch(version):
        raise SystemExit(f"Invalid semantic version from {source}: {output!r}")
    return version


def tag_version(tag: str) -> str:
    """Return the version a release tag names: `v<semver>` without the `v`."""
    version = tag.removeprefix("v")
    if version == tag or not SEMVER_RE.fullmatch(version):
        raise LaunchGateFailed(f"Release tag is not v<semver>: {tag!r}")
    return version


def require_version_equals_tag(
    output: str, expected_name: str, tag: str, *, source: str
) -> str:
    """Fail unless `<expected_name> <semver>` reports exactly the tag's version.

    The tag comes from Cargo.toml, but a build script or a hardcoded string can
    make the binary report something else, so the release checks what it runs.
    """
    expected = tag_version(tag)
    try:
        actual = parse_binary_version(output, expected_name, source=source)
    except SystemExit as error:
        raise LaunchGateFailed(error.code) from error
    if actual != expected:
        raise LaunchGateFailed(
            f"Release version mismatch: {expected_name} --version reports {actual}, "
            f"expected {expected} from tag {tag} ({source})"
        )
    return actual


def require_matching_pair_versions(
    primary_output: str, companion_output: str
) -> None:
    primary_version = parse_binary_version(
        primary_output, BIN_NAME, source=BIN_NAME
    )
    companion_version = parse_binary_version(
        companion_output, COMPANION_BIN_NAME, source=COMPANION_BIN_NAME
    )
    if primary_version != companion_version:
        raise SystemExit(
            "Release binary version mismatch: "
            f"{BIN_NAME}={primary_version} "
            f"{COMPANION_BIN_NAME}={companion_version}"
        )


def smoke_binary_pair(
    primary: Path,
    companion: Path,
    primary_name: str = BIN_NAME,
    companion_name: str = COMPANION_BIN_NAME,
    *,
    expected_tag: str | None = None,
) -> str:
    primary_output = smoke_binary(primary, primary_name, expected_tag=expected_tag)
    companion_output = smoke_binary(
        companion, companion_name, expected_tag=expected_tag
    )
    require_matching_pair_versions(primary_output, companion_output)
    return f"{primary_output}\n{companion_output}"


def sign_binary(path: Path) -> None:
    identity = os.environ["SHIPYARD_SIGNING_IDENTITY"]
    keychain = os.environ.get("SHIPYARD_SIGNING_KEYCHAIN")
    keychain_args = ["--keychain", keychain] if keychain else []
    signing_env = os.environ.copy()
    if signing_home := os.environ.get("SHIPYARD_SIGNING_HOME"):
        signing_env["HOME"] = signing_home
    run(
        [
            "codesign",
            "--force",
            "--options",
            "runtime",
            "--timestamp",
            "--sign",
            identity,
            *keychain_args,
            str(path),
        ],
        env=signing_env,
        capture=True,
    )


def create_dmg(stage_dir: Path, output_dmg: Path, *, volume_name: str) -> None:
    output_dmg.unlink(missing_ok=True)
    run(
        [
            "hdiutil",
            "create",
            "-volname",
            volume_name,
            "-srcfolder",
            str(stage_dir),
            "-ov",
            "-format",
            "UDZO",
            str(output_dmg),
        ]
    )


def sign_dmg(path: Path) -> None:
    identity = os.environ["SHIPYARD_SIGNING_IDENTITY"]
    keychain = os.environ.get("SHIPYARD_SIGNING_KEYCHAIN")
    keychain_args = ["--keychain", keychain] if keychain else []
    signing_env = os.environ.copy()
    if signing_home := os.environ.get("SHIPYARD_SIGNING_HOME"):
        signing_env["HOME"] = signing_home
    run(
        ["codesign", "--force", "--sign", identity, *keychain_args, str(path)],
        env=signing_env,
        capture=True,
    )


def create_notary_keychain(temp_dir: Path) -> tuple[Path, str]:
    keychain = temp_dir / "notary.keychain-db"
    password = secrets.token_urlsafe(32)
    redactions = (password,)
    run(
        ["security", "create-keychain", "-p", password, str(keychain)],
        redact_values=redactions,
    )
    run(["security", "set-keychain-settings", "-lut", "21600", str(keychain)])
    run(
        ["security", "unlock-keychain", "-p", password, str(keychain)],
        redact_values=redactions,
    )
    return keychain, password


def create_disposable_signing_keychain(temp_dir: Path) -> tuple[Path, str]:
    keychain = temp_dir / "shipyard-signing.keychain-db"
    password = secrets.token_urlsafe(32)
    p12 = expanded_env_path("SHIPYARD_SIGNING_P12")
    if not p12.is_file():
        raise SystemExit(f"Configured signing certificate does not exist: {p12}")
    p12_password = os.environ["SHIPYARD_SIGNING_P12_PASSWORD"]
    redactions = (password, p12_password)
    run(
        ["security", "create-keychain", "-p", password, str(keychain)],
        redact_values=redactions,
    )
    run(["security", "set-keychain-settings", "-lut", "21600", str(keychain)])
    run(
        ["security", "unlock-keychain", "-p", password, str(keychain)],
        redact_values=redactions,
    )
    run(
        [
            "security",
            "import",
            str(p12),
            "-k",
            str(keychain),
            "-P",
            p12_password,
            "-T",
            "/usr/bin/codesign",
            "-T",
            "/usr/bin/security",
        ],
        redact_values=redactions,
        capture=True,
    )
    run(
        [
            "security",
            "set-key-partition-list",
            "-S",
            "apple-tool:,apple:,codesign:",
            "-s",
            "-k",
            password,
            str(keychain),
        ],
        redact_values=redactions,
        capture=True,
    )
    return keychain, password


@contextlib.contextmanager
def prepared_signing_keychain():
    p12 = os.environ.get("SHIPYARD_SIGNING_P12")
    p12_password = os.environ.get("SHIPYARD_SIGNING_P12_PASSWORD")
    if bool(p12) != bool(p12_password):
        missing = (
            "SHIPYARD_SIGNING_P12_PASSWORD"
            if p12
            else "SHIPYARD_SIGNING_P12"
        )
        raise SystemExit(f"Missing required environment variable: {missing}")
    prepared = (
        os.environ.get("CI") == "true"
        and os.environ.get("SHIPYARD_SIGNING_KEYCHAIN_READY") == "1"
    )
    if os.environ.get("SHIPYARD_SIGNING_KEYCHAIN") and not p12 and not prepared:
        raise SystemExit(
            "An explicit signing keychain requires SHIPYARD_SIGNING_P12 and "
            "SHIPYARD_SIGNING_P12_PASSWORD so Shipyard can prepare a disposable, "
            "noninteractive keychain before codesign"
        )
    # A CI job that prepared its own keychain signs with the identity it
    # imported there. A P12 that also reached the environment (a self-hosted
    # runner's local release secrets) must not replace that keychain: its
    # certificate is not the one SHIPYARD_SIGNING_IDENTITY names, so codesign
    # would report "no identity found".
    if not p12 or prepared:
        with signing_keychain_first():
            yield
        return

    temp = Path(tempfile.mkdtemp(prefix="shipyard-signing-keychain-"))
    keychain, _password = create_disposable_signing_keychain(temp)
    previous = os.environ.get("SHIPYARD_SIGNING_KEYCHAIN")
    os.environ["SHIPYARD_SIGNING_KEYCHAIN"] = str(keychain)
    try:
        with signing_keychain_first():
            yield
    finally:
        if previous is None:
            os.environ.pop("SHIPYARD_SIGNING_KEYCHAIN", None)
        else:
            os.environ["SHIPYARD_SIGNING_KEYCHAIN"] = previous

        # Never delete a disposable keychain while it may still be in the
        # user's search list.  A restore/query failure propagates and leaves
        # the keychain intact for deterministic manual recovery.
        if not signing_keychain_is_listed(keychain):
            delete_notary_keychain(keychain)
            shutil.rmtree(temp, ignore_errors=True)


def delete_notary_keychain(keychain: Path) -> None:
    try:
        run(["security", "delete-keychain", str(keychain)])
    except CommandFailed:
        pass


def _stop_process_group(proc: subprocess.Popen, *, grace: float = 5.0) -> None:
    """SIGTERM the child's process group, then SIGKILL it after ``grace``.

    The grace period lets notarytool flush output it buffered for the pipe
    (a submission id among it) before it dies.
    """
    for sig, wait in ((signal.SIGTERM, grace), (signal.SIGKILL, 30.0)):
        with contextlib.suppress(ProcessLookupError, PermissionError):
            os.killpg(proc.pid, sig)
        with contextlib.suppress(ProcessLookupError):
            proc.send_signal(sig)
        try:
            proc.wait(timeout=wait)
            return
        except subprocess.TimeoutExpired:
            continue
    # Still alive after SIGKILL: stuck in the kernel. Do not block on it.


def run_streamed(
    args: list[str],
    *,
    timeout: float,
    redact_values: tuple[str, ...] = (),
) -> tuple[int | None, str]:
    """Run ``args``, echoing redacted output as it arrives, under a hard cap.

    Returns ``(returncode, output)``; the return code is ``None`` when the
    process was stopped at ``timeout``. Output is echoed live so a submission
    id reaches the job log even if the process later stalls. stdin is closed
    so a credential prompt fails instead of waiting forever. Any exception
    while waiting (Ctrl-C included) stops the process group before it
    propagates, so no notarytool outlives this call.
    """
    env = os.environ.copy()
    # Ask Foundation tools not to block-buffer output sent to a pipe.
    env["NSUnbufferedIO"] = "YES"
    proc = subprocess.Popen(
        args,
        cwd=ROOT,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
        start_new_session=True,
    )
    lines: list[str] = []

    def pump() -> None:
        assert proc.stdout is not None
        # Keep draining even if echoing fails, so a full pipe never blocks
        # the child.
        for line in proc.stdout:
            line = redact_text(line, redact_values)
            lines.append(line)
            with contextlib.suppress(Exception):
                sys.stdout.write(line)
                sys.stdout.flush()

    reader = threading.Thread(target=pump, daemon=True)
    reader.start()
    returncode: int | None
    try:
        returncode = proc.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        returncode = None
        _stop_process_group(proc)
    except BaseException:
        _stop_process_group(proc, grace=1.0)
        raise
    reader.join(timeout=10)
    # A reader still blocked holds the pipe's buffer lock; closing under it
    # would hang, so leave that pipe to the (daemon) thread.
    if not reader.is_alive() and proc.stdout is not None:
        proc.stdout.close()
    return returncode, "".join(lines)


def notary_submission_id(output: str) -> str | None:
    match = NOTARY_ID_RE.search(output)
    return match.group(1) if match else None


def notary_final_status(output: str) -> str | None:
    statuses = NOTARY_STATUS_RE.findall(output)
    return statuses[-1] if statuses else None


def report_notary_submission(submission_id: str) -> None:
    message = (
        f"notarization submission id: {submission_id} "
        f"(diagnose with `xcrun notarytool info {submission_id}` and "
        f"`xcrun notarytool log {submission_id}`)"
    )
    print(message, flush=True)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with contextlib.suppress(OSError):
            with open(summary, "a", encoding="utf-8") as handle:
                handle.write(f"- {message}\n")


def notary_log(submission_id: str, auth_args: list[str]) -> str:
    returncode, output = run_streamed(
        ["xcrun", "notarytool", "log", submission_id, *auth_args],
        timeout=NOTARY_AUX_TIMEOUT_SECS,
    )
    if returncode is None:
        return f"(notarytool log timed out after {NOTARY_AUX_TIMEOUT_SECS}s)\n{output}"
    return output


NOTARY_UUID_RE = re.compile(
    r"[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}"
)


def record_notary_submission(file_sha: str | None, submission_id: str) -> None:
    """Write the uploaded submission id to ``SHIPYARD_NOTARY_SUBMISSION_FILE``.

    Best effort: a write failure must never fail notarization, since the id is
    also in the job log and the step summary.
    """
    target = os.environ.get(NOTARY_SUBMISSION_FILE_ENV)
    if not target or not file_sha:
        return
    record = {"submission_id": submission_id, "sha256": file_sha, "uploaded": True}
    with contextlib.suppress(OSError):
        path = Path(target)
        path.parent.mkdir(parents=True, exist_ok=True)
        temp = path.with_name(path.name + ".tmp")
        temp.write_text(json.dumps(record, sort_keys=True) + "\n", encoding="utf-8")
        os.replace(temp, path)


def recorded_notary_submission(file_sha: str | None) -> str | None:
    """The recorded uploaded submission id for exactly these bytes, if any.

    A record for other bytes (a rebuilt or re-signed DMG) is ignored: its
    ticket would not staple onto this file.
    """
    target = os.environ.get(NOTARY_SUBMISSION_FILE_ENV)
    if not target or not file_sha:
        return None
    try:
        record = json.loads(Path(target).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if not isinstance(record, dict):
        return None
    submission_id = record.get("submission_id")
    if (
        record.get("sha256") != file_sha
        or record.get("uploaded") is not True
        or not isinstance(submission_id, str)
        or not NOTARY_UUID_RE.fullmatch(submission_id)
    ):
        print(
            f"notarization: ignoring the record in ${NOTARY_SUBMISSION_FILE_ENV}; "
            "it is not an uploaded submission of these exact bytes",
            flush=True,
        )
        return None
    return submission_id


def submit_for_notarization(
    path: Path,
    auth_args: list[str],
    *,
    attempts: int = NOTARY_SUBMIT_ATTEMPTS,
    backoff: tuple[float, ...] = NOTARY_RETRY_BACKOFF_SECS,
    submit_timeout: float = NOTARY_SUBMIT_TIMEOUT_SECS,
    poll_interval: float = NOTARY_POLL_INTERVAL_SECS,
    poll_deadline: float = NOTARY_POLL_DEADLINE_SECS,
    sleep=time.sleep,
    clock=time.monotonic,
) -> str:
    """Upload ``path`` for notarization, then poll for Apple's verdict.

    The upload is ``notarytool submit`` without ``--wait``, one process per
    attempt under ``submit_timeout``; a stalled or transiently failed upload is
    retried with ``backoff``. The id is reported the moment notarytool prints
    it. Once Apple holds the whole upload the id is recorded and never
    uploaded again: ``notarytool info <id>`` is polled every ``poll_interval``
    until a verdict or ``poll_deadline`` after the upload. A recorded upload of
    the same bytes is resumed without uploading. Returns the accepted
    submission id. An Invalid or Rejected verdict, or an authentication
    failure, is final.
    """
    file_sha = sha256(path) if os.environ.get(NOTARY_SUBMISSION_FILE_ENV) else None
    submission_id: str | None = None  # latest id seen, for logs and errors
    uploaded_id = recorded_notary_submission(file_sha)  # an id Apple holds the file for
    if uploaded_id:
        submission_id = uploaded_id
        print(
            f"notarization: resuming recorded submission {uploaded_id} for these exact bytes",
            flush=True,
        )
        report_notary_submission(uploaded_id)
    failures: list[str] = []
    attempt = 0
    while uploaded_id is None:
        attempt += 1
        print(f"notarization upload attempt {attempt}/{attempts}", flush=True)
        returncode, output = run_streamed(
            ["xcrun", "notarytool", "submit", str(path), *auth_args],
            timeout=submit_timeout,
        )
        found = notary_submission_id(output)
        if found and found != submission_id:
            submission_id = found
            report_notary_submission(found)
        fatal = next((p for p in NOTARY_FATAL_PATTERNS if p in output), None)
        if fatal and returncode is not None:
            raise SystemExit(
                f"::error::Notarization of {path.name} failed with a non-retryable "
                f"error ({fatal!r}); notarytool exited {returncode}:\n{output}"
            )
        if found and (
            returncode == 0 or any(marker in output for marker in NOTARY_UPLOAD_DONE_MARKERS)
        ):
            uploaded_id = found
            record_notary_submission(file_sha, found)
            break
        if found:
            print(
                f"notarization: upload for {found} did not complete; "
                "the next attempt uploads again",
                flush=True,
            )
        if returncode is None:
            failures.append(
                f"upload attempt {attempt}: notarytool killed after {submit_timeout:.0f}s"
            )
        else:
            failures.append(f"upload attempt {attempt}: notarytool exited {returncode}")
        print(f"notarization {failures[-1]}", flush=True)
        if attempt >= attempts:
            raise SystemExit(
                f"::error::Notarization of {path.name} did not upload after {attempts} attempts "
                f"(submission id {submission_id or 'never received'}):\n  "
                + "\n  ".join(failures)
            )
        delay = backoff[min(attempt - 1, len(backoff) - 1)] if backoff else 0.0
        print(f"retrying the notarization upload in {delay:.0f}s", flush=True)
        sleep(delay)

    deadline = clock() + poll_deadline
    while True:
        returncode, output = run_streamed(
            ["xcrun", "notarytool", "info", uploaded_id, *auth_args],
            timeout=NOTARY_INFO_TIMEOUT_SECS,
        )
        status = notary_final_status(output)
        # Accepted counts only from a notarytool that exited 0: a nonzero or
        # killed `info` whose output merely contains the string is no verdict.
        if status == "Accepted" and returncode == 0:
            return uploaded_id
        if status in NOTARY_REJECTED_STATUSES:
            log = notary_log(uploaded_id, auth_args)
            raise SystemExit(
                f"::error::Notarization {status} for {path.name} "
                f"(submission id {uploaded_id}). notarytool log:\n{log}"
            )
        fatal = next((p for p in NOTARY_FATAL_PATTERNS if p in output), None)
        if fatal and returncode is not None:
            raise SystemExit(
                f"::error::Notarization status of {uploaded_id} could not be read: "
                f"non-retryable error ({fatal!r}); notarytool exited {returncode}:\n{output}"
            )
        if status and returncode == 0:
            last = f"status {status}"
        elif status:
            last = (
                f"status {status} ignored: notarytool info "
                + ("was killed" if returncode is None else f"exited {returncode}")
            )
        elif returncode is None:
            last = f"notarytool info killed after {NOTARY_INFO_TIMEOUT_SECS:.0f}s"
        else:
            last = f"notarytool info exited {returncode}"
        if clock() + poll_interval > deadline:
            raise SystemExit(
                f"::error::Notarization of {path.name} has no verdict "
                f"{poll_deadline / 60:.0f} min after its upload (submission id {uploaded_id}, "
                f"last: {last}). It was not uploaded again; check it with "
                f"`xcrun notarytool info {uploaded_id}`."
            )
        print(f"notarization {uploaded_id}: {last}; checking again in {poll_interval:.0f}s", flush=True)
        sleep(poll_interval)


def store_notary_credentials(
    profile: str, keychain: Path, *, sleep=time.sleep
) -> None:
    """Create the temporary keychain profile, bounded and retried once.

    store-credentials validates the password with Apple over the network, so
    it gets the same stdin-closed, process-group-killed cap as submit.
    """
    args = [
        "xcrun",
        "notarytool",
        "store-credentials",
        profile,
        "--apple-id",
        os.environ["SHIPYARD_NOTARIZE_APPLE_ID"],
        "--team-id",
        os.environ["SHIPYARD_NOTARIZE_TEAM_ID"],
        "--password",
        os.environ["SHIPYARD_NOTARIZE_APP_PASSWORD"],
        "--keychain",
        str(keychain),
    ]
    detail = ""
    for attempt in range(1, NOTARY_CREDENTIAL_ATTEMPTS + 1):
        returncode, output = run_streamed(args, timeout=NOTARY_CREDENTIAL_TIMEOUT_SECS)
        if returncode == 0:
            return
        detail = (
            f"killed after {NOTARY_CREDENTIAL_TIMEOUT_SECS}s"
            if returncode is None
            else f"exited {returncode}"
        )
        fatal = any(p in output for p in NOTARY_FATAL_PATTERNS)
        if fatal or attempt == NOTARY_CREDENTIAL_ATTEMPTS:
            break
        print(f"notarytool store-credentials {detail}; retrying", flush=True)
        sleep(NOTARY_CREDENTIAL_BACKOFF_SECS)
    raise SystemExit(f"::error::notarytool store-credentials {detail}:\n{output}")


def staple(path: Path) -> None:
    run(["xcrun", "stapler", "staple", str(path)], timeout=STAPLER_TIMEOUT_SECS)
    run(["xcrun", "stapler", "validate", str(path)], timeout=STAPLER_TIMEOUT_SECS)


def notarize_and_staple(path: Path) -> None:
    if notarization_mode() == "api-key":
        submit_for_notarization(
            path,
            [
                "--key",
                str(expanded_env_path("SHIPYARD_NOTARIZE_KEY_PATH")),
                "--key-id",
                os.environ["SHIPYARD_NOTARIZE_KEY_ID"],
                "--issuer",
                os.environ["SHIPYARD_NOTARIZE_ISSUER_ID"],
            ],
        )
        staple(path)
        return

    # Keep the notarytool submit and info processes free of the app-specific
    # password. The password is used only to create a temporary keychain
    # profile; the upload and every status poll use that profile.
    with tempfile.TemporaryDirectory(prefix="shipyard-notary-") as temp:
        keychain, _password = create_notary_keychain(Path(temp))
        profile = f"shipyard-notary-{os.getpid()}-{secrets.token_hex(4)}"
        try:
            store_notary_credentials(profile, keychain)
            submit_for_notarization(
                path,
                ["--keychain-profile", profile, "--keychain", str(keychain)],
            )
        finally:
            delete_notary_keychain(keychain)
    staple(path)


def smoke_dmg(
    path: Path,
    binary_names: tuple[str, ...],
    *,
    ci_mode: bool,
    expected_tag: str | None = None,
) -> str:
    require_commands(["hdiutil"])
    temp = Path(tempfile.mkdtemp(prefix="shipyard-dmg-"))
    mount = temp / "mnt"
    mount.mkdir()
    try:
        try:
            run(
                [
                    "hdiutil",
                    "attach",
                    "-nobrowse",
                    "-readonly",
                    "-mountpoint",
                    str(mount),
                    str(path),
                ]
            )
        except CommandFailed as error:
            if ci_mode:
                return f"DMG mount skipped in CI mode: {error}"
            raise
        try:
            if len(binary_names) != 2:
                raise SystemExit("DMG smoke requires the Shipyard binary pair")
            return smoke_binary_pair(
                mount / binary_names[0],
                mount / binary_names[1],
                expected_tag=expected_tag,
            )
        finally:
            detach_dmg(mount)
    finally:
        # Never walk into a volume that is still mounted: removing its
        # read-only files fails and hides the real error.
        if not os.path.ismount(mount):
            shutil.rmtree(temp, ignore_errors=True)


DETACH_ATTEMPTS = 5
DETACH_BACKOFF_SECONDS = 1.0


def detach_dmg(
    mount: Path,
    *,
    attempts: int = DETACH_ATTEMPTS,
    backoff: float = DETACH_BACKOFF_SECONDS,
    sleep=time.sleep,
    is_mounted=os.path.ismount,
) -> None:
    """Detach the image at ``mount``, retrying while the volume is busy and
    forcing the last attempt. Raises when it is still mounted afterwards."""
    stderr = ""
    for attempt in range(1, attempts + 1):
        args = ["hdiutil", "detach", str(mount)]
        if attempt == attempts:
            args.append("-force")
        result = subprocess.run(args, check=False, capture_output=True, text=True)
        if not is_mounted(mount):
            return
        stderr = (result.stderr or result.stdout or "").strip()
        if attempt < attempts:
            sleep(backoff * attempt)
    raise CommandFailed(f"could not detach {mount} after {attempts} attempts: {stderr}")


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


BUILD_MANIFEST_ENV = "SHIPYARD_RELEASE_BUILD_MANIFEST"


def write_build_manifest(manifest: Path, binaries: list[Path]) -> None:
    """Record the SHA-256 of each built binary, keyed by file name."""
    manifest.parent.mkdir(parents=True, exist_ok=True)
    lines = [f"{sha256(path)}  {path.name}" for path in binaries]
    manifest.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"build manifest={manifest}")


def verify_build_manifest(manifest: Path, binaries: list[Path]) -> None:
    """Refuse to package a binary that is not byte-for-byte the one the build step recorded."""
    if not manifest.is_file():
        raise SystemExit(f"{BUILD_MANIFEST_ENV} is set but {manifest} does not exist; refusing to sign")
    recorded: dict[str, str] = {}
    for line in manifest.read_text(encoding="utf-8").splitlines():
        digest, _, name = line.partition("  ")
        if digest and name:
            recorded[name] = digest
    for path in binaries:
        expected = recorded.get(path.name)
        actual = sha256(path)
        if expected != actual:
            raise SystemExit(
                f"{path} sha256 {actual} does not match the build step's "
                f"{expected or 'missing entry'} in {manifest}; refusing to sign"
            )
        print(f"verified {path.name} sha256={actual} matches the build step")


def write_checksums(output_dir: Path, artifact: Path) -> Path:
    checksums = output_dir / "checksums.sha256"
    existing = []
    if checksums.exists():
        existing = [
            line
            for line in checksums.read_text(encoding="utf-8").splitlines()
            if not line.endswith(f"  {artifact.name}")
        ]
    existing.append(f"{sha256(artifact)}  {artifact.name}")
    checksums.write_text("\n".join(sorted(existing)) + "\n", encoding="utf-8")
    return checksums


def package(args: argparse.Namespace) -> list[Path]:
    target = TARGETS[args.target or detect_host_target()]
    if args.dmg and not target.is_macos:
        raise SystemExit("--dmg is only supported for macOS targets")
    if args.notarize:
        args.sign_macos = True
        args.dmg = True
    if args.sign_macos:
        if not target.is_macos:
            raise SystemExit("--sign-macos is only supported for macOS targets")
        require_commands(["codesign", "clang"])
        require_signing_env(notarize=args.notarize)
    if args.dmg:
        require_commands(["hdiutil"])
    if args.notarize:
        require_commands(["security", "xcrun"])

    if getattr(args, "build_only", False):
        if args.skip_build or args.binary or args.companion_binary:
            raise SystemExit("--build-only cannot be combined with --skip-build or --binary")
        build_release(args.cargo_target, target)
        built = [
            default_binary_path(target, args.cargo_target),
            default_binary_path(target, args.cargo_target, COMPANION_BIN_NAME),
        ]
        if target.is_macos:
            strip_macos_binaries(built)
        for path in built:
            print(f"built {path} sha256={sha256(path)}")
        if manifest := os.environ.get(BUILD_MANIFEST_ENV):
            write_build_manifest(Path(manifest), built)
        return []

    if not args.skip_build:
        build_release(args.cargo_target, target)

    if target.is_macos and not args.skip_build:
        strip_macos_binaries([
            default_binary_path(target, args.cargo_target),
            default_binary_path(target, args.cargo_target, COMPANION_BIN_NAME),
        ])

    binary = args.binary or default_binary_path(target, args.cargo_target)
    companion_binary = args.companion_binary or default_binary_path(
        target, args.cargo_target, COMPANION_BIN_NAME
    )
    if not binary.exists():
        raise SystemExit(f"Built binary not found: {binary}")
    if not companion_binary.exists():
        raise SystemExit(f"Built companion binary not found: {companion_binary}")
    if args.skip_build and (manifest := os.environ.get(BUILD_MANIFEST_ENV)):
        # The binaries were built in an earlier CI step: sign exactly those.
        verify_build_manifest(Path(manifest), [binary, companion_binary])
    expected_tag = None
    if args.version_must_match_tag:
        if args.no_smoke:
            raise SystemExit("--version-must-match-tag cannot be combined with --no-smoke")
        expected_tag = args.tag or ""
        tag_version(expected_tag)
    smoke = smoke_binary_pair(binary, companion_binary, expected_tag=expected_tag)

    tag = args.tag or "dev"
    output_dir = args.dist_dir / tag
    output_dir.mkdir(parents=True, exist_ok=True)

    artifact_base = artifact_filename(args.artifact_prefix, target)
    artifacts: list[Path] = []

    if args.dmg:
        with tempfile.TemporaryDirectory(prefix="shipyard-stage-") as temp:
            stage = Path(temp) / "stage"
            stage.mkdir()
            staged_binary = stage / args.artifact_prefix
            staged_companion = stage / args.companion_artifact_prefix
            shutil.copy2(binary, staged_binary)
            shutil.copy2(companion_binary, staged_companion)
            dmg = output_dir / f"{artifact_base}.dmg"
            if args.sign_macos:
                with prepared_signing_keychain():
                    verify_signing_probe()
                    sign_binary(staged_binary)
                    sign_binary(staged_companion)
                    create_dmg(stage, dmg, volume_name="Shipyard")
                    sign_dmg(dmg)
            else:
                create_dmg(stage, dmg, volume_name="Shipyard")
            if args.notarize:
                notarize_and_staple(dmg)
            if not args.no_smoke:
                try:
                    smoke = smoke_dmg(
                        dmg,
                        (args.artifact_prefix, args.companion_artifact_prefix),
                        ci_mode=args.ci_mode,
                        expected_tag=expected_tag,
                    )
                except LaunchGateFailed:
                    raise
                except SystemExit as error:
                    raise LaunchGateFailed(error.code) from error
            artifacts.append(dmg)
    else:
        artifact = output_dir / artifact_base
        shutil.copy2(binary, artifact)
        if args.sign_macos:
            with prepared_signing_keychain():
                verify_signing_probe()
                sign_binary(artifact)
        if not args.no_smoke:
            primary_smoke = smoke_binary(artifact, expected_tag=expected_tag)
        artifacts.append(artifact)
        companion_artifact = output_dir / artifact_filename(
            args.companion_artifact_prefix, target
        )
        shutil.copy2(companion_binary, companion_artifact)
        if args.sign_macos:
            with prepared_signing_keychain():
                sign_binary(companion_artifact)
        if not args.no_smoke:
            companion_smoke = smoke_binary(
                companion_artifact, COMPANION_BIN_NAME, expected_tag=expected_tag
            )
            require_matching_pair_versions(primary_smoke, companion_smoke)
            smoke = f"{primary_smoke}\n{companion_smoke}"
        artifacts.append(companion_artifact)

    for artifact in artifacts:
        write_checksums(output_dir, artifact)

    print(f"packaged target={target.name} tag={tag}")
    print(f"smoke={smoke}")
    for artifact in artifacts:
        print(f"artifact={artifact}")
    print(f"checksums={output_dir / 'checksums.sha256'}")
    return artifacts


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", choices=sorted(TARGETS), help="Release target; defaults to host")
    parser.add_argument("--cargo-target", help="Optional Rust target triple for cross builds")
    parser.add_argument("--binary", type=Path, help="Use an already-built binary")
    parser.add_argument(
        "--companion-binary", type=Path, help="Use an already-built provider binary"
    )
    parser.add_argument("--skip-build", action="store_true", help="Do not run cargo build")
    parser.add_argument(
        "--build-only",
        action="store_true",
        help="Run only the bounded release build, so CI can time it apart from signing",
    )
    parser.add_argument("--tag", help="Release tag label for output layout")
    parser.add_argument("--dist-dir", type=Path, default=DEFAULT_DIST_DIR)
    parser.add_argument("--artifact-prefix", default=BIN_NAME)
    parser.add_argument("--companion-artifact-prefix", default=COMPANION_BIN_NAME)
    parser.add_argument("--dmg", action="store_true", help="Package macOS target as a DMG")
    parser.add_argument("--sign-macos", action="store_true", help="Developer-ID sign macOS artifact")
    parser.add_argument("--notarize", action="store_true", help="Notarize and staple the macOS DMG")
    parser.add_argument("--ci-mode", action="store_true", help="Treat DMG mount failure as non-fatal")
    parser.add_argument("--no-smoke", action="store_true", help="Skip packaged artifact launch smoke")
    parser.add_argument(
        "--version-must-match-tag",
        action="store_true",
        help="Fail unless every binary's --version equals --tag without its leading v",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    package(parse_args(argv or sys.argv[1:]))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
