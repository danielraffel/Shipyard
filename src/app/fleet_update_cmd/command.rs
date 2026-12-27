use super::evidence::{
    REMOTE_DAEMON_AUTH_PROBE_SHA_PREFIX, REMOTE_DAEMON_EXECUTABLE_PREFIX,
    REMOTE_DAEMON_EXECUTABLE_SHA_PREFIX, REMOTE_DAEMON_LAUNCH_PREFIX, REMOTE_DAEMON_PID_PREFIX,
    REMOTE_GENERATION_AUTHORITY_PREFIX, REMOTE_GENERATION_BINARY_SHA_PREFIX,
    REMOTE_GENERATION_CLOSE_GUARD_SHA_PREFIX, REMOTE_GENERATION_COMPANION_SHA_PREFIX,
    REMOTE_GENERATION_CONTEXT_SHA_PREFIX, REMOTE_GENERATION_CONTRACT_PREFIX,
    REMOTE_GENERATION_HELPER_SHA_PREFIX, REMOTE_GENERATION_ID_PREFIX,
    REMOTE_GENERATION_MANIFEST_SHA_PREFIX, REMOTE_GENERATION_PUBLIC_TRAMPOLINE_SHA_PREFIX,
    REMOTE_GENERATION_SELECTOR_PREFIX, REMOTE_GENERATION_SELECTOR_RECHECK_PREFIX,
    REMOTE_GENERATION_STAMPER_SHA_PREFIX, REMOTE_GENERATION_WRAPPER_SHA_PREFIX,
};
use super::{
    BTreeMap, COMPANION_BINARY_NAME, CliFailure, HostUpdateEvidence, HostUpdatePlan,
    MIN_PAIRED_BINARY_TARGET, Path, REMOTE_AFTER_COMPANION_SHA256_PREFIX,
    REMOTE_AFTER_COMPANION_VERSION_PREFIX, REMOTE_AFTER_PRIMARY_SHA256_PREFIX,
    REMOTE_AFTER_PRIMARY_VERSION_PREFIX, REMOTE_AFTER_STATUS_PREFIX, REMOTE_AUTHORITY_ID_PREFIX,
    REMOTE_BEFORE_COMPANION_SHA256_PREFIX, REMOTE_BEFORE_COMPANION_VERSION_PREFIX,
    REMOTE_BEFORE_PRIMARY_SHA256_PREFIX, REMOTE_BEFORE_PRIMARY_VERSION_PREFIX,
    REMOTE_BEFORE_STATUS_PREFIX, REMOTE_MINIMAL_PATH, REMOTE_REFRESH_PREFIX,
    REMOTE_RELEASE_ASSET_SHA256_PREFIX, REMOTE_SUPERVISOR, REMOTE_UPDATE_TIMEOUT, ReleaseAuthority,
    Value, Write, auth_support, shlex_quote, tag_requires_companion, tag_supports_auth_resolver,
    write_json_envelope,
};

/// Shell expression that names a `python3` which actually runs.
///
/// `/usr/bin/python3` on macOS is an Xcode shim: after an unattended Xcode
/// update it exits 69 ("You have not agreed to the Xcode license agreements")
/// without running anything. Naming it directly made every fleet-update to such
/// a host -- including a rollback, the emergency path -- exit 69 while a plain
/// `shipyard update` on the same host worked. Candidates are probed by
/// executing them, Homebrew first, the same order `ghapp` uses; when none runs
/// the expression names the cause on stderr and the step fails closed.
pub(super) const REMOTE_PYTHON: &str = r#""$(for shipyard_python_candidate in /opt/homebrew/bin/python3 /usr/local/bin/python3 /usr/bin/python3; do if test -x "$shipyard_python_candidate" && "$shipyard_python_candidate" -I -c '' >/dev/null 2>&1; then /usr/bin/printf '%s' "$shipyard_python_candidate"; exit 0; fi; done; /usr/bin/printf '%s\n' 'shipyard fleet: no runnable python3 (an Xcode license shim at /usr/bin/python3 exits 69 until sudo xcodebuild -license accept)' >&2; exit 1)""#;

// ghapp v0.525.0 uses a fixed private parent under TMPDIR. The shared /tmp
// fallback can already belong to a different user on a multi-user Mac.
const FLEET_USER_TMPDIR: &str = r#"if [ "$(/usr/bin/uname -s)" = Darwin ]; then
  if ! TMPDIR="$(/usr/bin/getconf DARWIN_USER_TEMP_DIR)" ||
     [ "${TMPDIR#/}" = "$TMPDIR" ] || [ -L "${TMPDIR%/}" ] ||
     [ ! -d "$TMPDIR" ] || [ ! -O "$TMPDIR" ] || [ ! -w "$TMPDIR" ] ||
     [ "$(/usr/bin/stat -f '%Lp' "$TMPDIR")" != 700 ]; then
    /usr/bin/printf '%s\n' 'shipyard fleet: macOS did not provide a private writable user temporary directory' >&2
    exit 1
  fi
  export TMPDIR
fi"#;

const REMOTE_UPDATE_CLEANUP: &str = r#"installer='' staging_dir=''
fleet_update_cleanup() {
  local status=$?
  if [ "$status" -ne 0 ]; then
    /usr/bin/printf 'shipyard fleet: failed while %s\n' "$fleet_step" >&2
  fi
  if [ -n "$installer" ]; then /bin/rm -f "$installer"; fi
  if [ -n "$staging_dir" ]; then /bin/rm -rf "$staging_dir"; fi
}
trap fleet_update_cleanup EXIT"#;

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) fn remote_update_command(
    binary: &Path,
    companion_binary: &Path,
    target: &str,
    authority: &ReleaseAuthority,
    auth_wrapper: &Path,
    auth_helper: &Path,
    mode: &str,
    global_dir: &Path,
    state_dir: &Path,
) -> String {
    let version = target.strip_prefix('v').unwrap_or(target);
    let installer_url = format!(
        "https://raw.githubusercontent.com/{}/{}/{}",
        authority.repository, authority.commit_oid, authority.installer.path
    );
    let release_asset_url = format!(
        "https://api.github.com/repos/{}/releases/assets/{}",
        authority.repository, authority.platform_asset.id
    );
    let (auth_helper_url, auth_wrapper_url, close_guard_url) = auth_support::source_urls(authority);
    let before_auth = auth_support::probe(auth_helper, auth_wrapper, "before");
    let after_auth = auth_support::probe(auth_helper, auth_wrapper, "after");
    let generation_probe = remote_generation_probe(
        auth_wrapper,
        mode,
        global_dir,
        tag_requires_companion(target),
        tag_supports_auth_resolver(target),
    );
    let daemon_runtime_probe = remote_daemon_runtime_probe(
        mode,
        global_dir,
        state_dir,
        &authority.repository,
        auth_wrapper,
    );
    let auth_contract = auth_support::wrapper_helper_contract_probe(auth_helper);
    let binary_install_command = format!(
        "SHIPYARD_NO_ADHOC_FALLBACK=1 SHIPYARD_FLEET_ASSET_PATH=\"$release_asset\" SHIPYARD_GITHUB_TOKEN=\"$token\" SHIPYARD_VERSION={} SHIPYARD_INSTALL_DIR=\"$auth_generation_stage\" SHIPYARD_CURL_BIN=\"$curl_shim\" /bin/bash \"$installer\" >/dev/null",
        shlex_quote(version),
    );
    let auth_transaction = auth_support::install_transaction(
        auth_helper,
        auth_wrapper,
        binary,
        companion_binary,
        tag_requires_companion(target),
        tag_supports_auth_resolver(target),
        "\"$auth_helper_source\"",
        "\"$auth_wrapper_source\"",
        "\"$auth_close_guard_source\"",
        &binary_install_command,
        auth_support::TRANSACTION_CODESIGN,
        mode,
        global_dir,
        state_dir,
        &authority.repository,
        authority,
        REMOTE_REFRESH_PREFIX,
        false,
    );
    let before_pair = remote_pair_probe(binary, companion_binary, "before", None, false);
    let after_pair = remote_pair_probe(
        binary,
        companion_binary,
        "after",
        Some(version),
        tag_requires_companion(target),
    );
    let exact_asset_curl_shim = exact_asset_curl_shim(
        &authority.platform_asset.name,
        &authority.platform_asset.sha256,
    );
    let auth_token_command = if tag_supports_auth_resolver(target) {
        resolver_auth_token_command(
            binary,
            mode,
            global_dir,
            target,
            &authority.repository,
            auth_wrapper,
        )
    } else {
        auth_token_command(&authority.repository, auth_wrapper)
    };
    let auth_header_setup = github_api_auth_header_setup();
    let script = format!(
        "set -euo pipefail\nfleet_step='selecting a temporary directory'\n\
         {REMOTE_UPDATE_CLEANUP}\n{FLEET_USER_TMPDIR}\n\
         fleet_step='checking installed binaries'\n{}\n\
         fleet_step='checking installed auth support'\n{}\n{}\n\
         fleet_step='reading daemon status before update'\n\
         before_status=\"$({} --mode {} --global-dir {} --state-dir {} --json daemon status | /usr/bin/tr -d '\\n')\"\n\
         fleet_step='creating the release staging directory'\n\
         installer=\"$(/usr/bin/mktemp)\"; staging_dir=\"$(/usr/bin/mktemp -d)\"\n\
         fleet_step='resolving release download credentials'\n\
         token=\"$({})\"\n\
         {}\n\
         fleet_step='downloading and checking the release installer'\n\
         /usr/bin/curl -fsSL --output \"$installer\" {}\n\
         test \"$(/usr/bin/shasum -a 256 \"$installer\" | /usr/bin/awk '{{print $1}}')\" = {}\n\
         fleet_step='downloading and checking the release asset'\n\
         release_asset=\"$staging_dir/release-asset\"\n\
         /usr/bin/curl -fsSL -H \"@$auth_header\" -H 'Accept: application/octet-stream' --output \"$release_asset\" {}\n\
         release_asset_sha256=\"$(/usr/bin/shasum -a 256 \"$release_asset\" | /usr/bin/awk '{{print $1}}')\"; test \"$release_asset_sha256\" = {}\n\
         fleet_step='downloading and checking auth support'\n\
         auth_helper_source=\"$staging_dir/shipyard-github-app-token\"; auth_wrapper_source=\"$staging_dir/ghapp\"; auth_close_guard_source=\"$staging_dir/pr-close-guard\"\n\
         /usr/bin/curl -fsSL -H \"@$auth_header\" --output \"$auth_helper_source\" {}\n\
         /usr/bin/curl -fsSL -H \"@$auth_header\" --output \"$auth_wrapper_source\" {}\n\
         /usr/bin/curl -fsSL -H \"@$auth_header\" --output \"$auth_close_guard_source\" {}\n\
         test \"$(/usr/bin/shasum -a 256 \"$auth_helper_source\" | /usr/bin/awk '{{print $1}}')\" = {}\n\
         test \"$(/usr/bin/shasum -a 256 \"$auth_wrapper_source\" | /usr/bin/awk '{{print $1}}')\" = {}\n\
         test \"$(/usr/bin/shasum -a 256 \"$auth_close_guard_source\" | /usr/bin/awk '{{print $1}}')\" = {}\n\
         fleet_step='checking the staged release'\n\
         curl_shim=\"$staging_dir/curl-exact-asset\"; /usr/bin/printf '%s\\n' {} > \"$curl_shim\"; /bin/chmod 700 \"$curl_shim\"\n\
         SHIPYARD_NO_ADHOC_FALLBACK=1 SHIPYARD_FLEET_ASSET_PATH=\"$release_asset\" SHIPYARD_GITHUB_TOKEN=\"$token\" SHIPYARD_VERSION={} SHIPYARD_INSTALL_DIR=\"$staging_dir\" SHIPYARD_CURL_BIN=\"$curl_shim\" /bin/bash \"$installer\" >/dev/null\n\
         staged_binary=\"$staging_dir/shipyard\"; test \"$(\"$staged_binary\" --version)\" = {}\n\
         \"$staged_binary\" --mode {} --global-dir {} --state-dir {} update --to {} --check --unattended-fleet >/dev/null\n\
         fleet_step='installing and activating the release'\n\
         {}\nunset token\n\
         fleet_step='checking the installed release and auth generation'\n{}\n{}\n{}\n\
         {} --mode {} --global-dir {} --state-dir {} update --to {} --check --unattended-fleet >/dev/null\n\
         fleet_step='checking the refreshed daemon'\n\
         after_status=\"$({} --mode {} --global-dir {} --state-dir {} --json daemon status | /usr/bin/tr -d '\\n')\"\n{}\n\
         printf '%s%s\\n' {} \"$before_primary_sha256\"; printf '%s%s\\n' {} \"$before_primary_version\"\n\
         printf '%s%s\\n' {} \"$before_companion_sha256\"; printf '%s%s\\n' {} \"$before_companion_version\"\n\
         printf '%s%s\\n' {} \"$after_primary_sha256\"; printf '%s%s\\n' {} \"$after_primary_version\"\n\
         printf '%s%s\\n' {} \"$after_companion_sha256\"; printf '%s%s\\n' {} \"$after_companion_version\"\n\
         printf '%s%s\\n' {} \"$before_auth_helper_sha256\"; printf '%s%s\\n' {} \"$before_auth_helper_mode\"\n\
         printf '%s%s\\n' {} \"$before_auth_wrapper_sha256\"; printf '%s%s\\n' {} \"$before_auth_wrapper_mode\"\n\
         printf '%s%s\\n' {} \"$after_auth_helper_sha256\"; printf '%s%s\\n' {} \"$after_auth_helper_mode\"\n\
         printf '%s%s\\n' {} \"$after_auth_wrapper_sha256\"; printf '%s%s\\n' {} \"$after_auth_wrapper_mode\"\n\
         printf '%s%s\\n' {} \"$before_auth_helper_target\"; printf '%s%s\\n' {} \"$before_auth_wrapper_target\"\n\
         printf '%s%s\\n' {} \"$after_auth_helper_target\"; printf '%s%s\\n' {} \"$after_auth_wrapper_target\"\n\
         printf '%s%s\\n' {} \"$auth_generation_selector\"; printf '%s%s\\n' {} \"$auth_generation_selector_recheck\"\n\
         printf '%s%s\\n' {} \"$auth_generation_id\"; printf '%s%s\\n' {} \"$auth_generation_contract\"; printf '%s%s\\n' {} \"$auth_generation_authority\"\n\
         printf '%s%s\\n' {} \"$auth_generation_manifest_sha256\"; printf '%s%s\\n' {} \"$auth_generation_helper_sha256\"\n\
         printf '%s%s\\n' {} \"$auth_generation_wrapper_sha256\"; printf '%s%s\\n' {} \"$auth_generation_public_trampoline_sha256\"\n\
         printf '%s%s\\n' {} \"$auth_generation_close_guard_sha256\"; printf '%s%s\\n' {} \"$auth_generation_binary_sha256\"\n\
         printf '%s%s\\n' {} \"$auth_generation_stamper_sha256\"\n\
         printf '%s%s\\n' {} \"$auth_generation_companion_sha256\"; printf '%s%s\\n' {} \"$auth_generation_context_sha256\"\n\
         printf '%s%s\\n' {} \"$daemon_observed_pid\"; printf '%s%s\\n' {} \"$daemon_loaded_executable\"\n\
         printf '%s%s\\n' {} \"$daemon_loaded_executable_sha256\"; printf '%s%s\\n' {} \"$daemon_loaded_launch\"\n\
         printf '%s%s\\n' {} \"$daemon_auth_probe_sha256\"\n\
         printf '%s%s\\n' {} \"$before_status\"; printf '%s%s\\n' {} \"$after_status\"\n\
         printf '%s%s\\n' {} {}; printf '%s%s\\n' {} \"$release_asset_sha256\"",
        before_pair,
        before_auth,
        auth_contract,
        shlex_quote(&binary.display().to_string()),
        shlex_quote(mode),
        shlex_quote(&global_dir.display().to_string()),
        shlex_quote(&state_dir.display().to_string()),
        auth_token_command,
        auth_header_setup,
        shlex_quote(&installer_url),
        shlex_quote(&authority.installer.sha256),
        shlex_quote(&release_asset_url),
        shlex_quote(&authority.platform_asset.sha256),
        shlex_quote(&auth_helper_url),
        shlex_quote(&auth_wrapper_url),
        shlex_quote(&close_guard_url),
        shlex_quote(&authority.auth_helper.sha256),
        shlex_quote(&authority.auth_wrapper.sha256),
        shlex_quote(&authority.pr_close_guard.sha256),
        shlex_quote(&exact_asset_curl_shim),
        shlex_quote(version),
        shlex_quote(&format!("shipyard {version}")),
        shlex_quote(mode),
        shlex_quote(&global_dir.display().to_string()),
        shlex_quote(&state_dir.display().to_string()),
        shlex_quote(target),
        auth_transaction,
        after_pair,
        after_auth,
        generation_probe,
        shlex_quote(&binary.display().to_string()),
        shlex_quote(mode),
        shlex_quote(&global_dir.display().to_string()),
        shlex_quote(&state_dir.display().to_string()),
        shlex_quote(target),
        shlex_quote(&binary.display().to_string()),
        shlex_quote(mode),
        shlex_quote(&global_dir.display().to_string()),
        shlex_quote(&state_dir.display().to_string()),
        daemon_runtime_probe,
        shlex_quote(REMOTE_BEFORE_PRIMARY_SHA256_PREFIX),
        shlex_quote(REMOTE_BEFORE_PRIMARY_VERSION_PREFIX),
        shlex_quote(REMOTE_BEFORE_COMPANION_SHA256_PREFIX),
        shlex_quote(REMOTE_BEFORE_COMPANION_VERSION_PREFIX),
        shlex_quote(REMOTE_AFTER_PRIMARY_SHA256_PREFIX),
        shlex_quote(REMOTE_AFTER_PRIMARY_VERSION_PREFIX),
        shlex_quote(REMOTE_AFTER_COMPANION_SHA256_PREFIX),
        shlex_quote(REMOTE_AFTER_COMPANION_VERSION_PREFIX),
        shlex_quote(auth_support::BEFORE_HELPER_SHA_PREFIX),
        shlex_quote(auth_support::BEFORE_HELPER_MODE_PREFIX),
        shlex_quote(auth_support::BEFORE_WRAPPER_SHA_PREFIX),
        shlex_quote(auth_support::BEFORE_WRAPPER_MODE_PREFIX),
        shlex_quote(auth_support::AFTER_HELPER_SHA_PREFIX),
        shlex_quote(auth_support::AFTER_HELPER_MODE_PREFIX),
        shlex_quote(auth_support::AFTER_WRAPPER_SHA_PREFIX),
        shlex_quote(auth_support::AFTER_WRAPPER_MODE_PREFIX),
        shlex_quote(auth_support::BEFORE_HELPER_TARGET_PREFIX),
        shlex_quote(auth_support::BEFORE_WRAPPER_TARGET_PREFIX),
        shlex_quote(auth_support::AFTER_HELPER_TARGET_PREFIX),
        shlex_quote(auth_support::AFTER_WRAPPER_TARGET_PREFIX),
        shlex_quote(REMOTE_GENERATION_SELECTOR_PREFIX),
        shlex_quote(REMOTE_GENERATION_SELECTOR_RECHECK_PREFIX),
        shlex_quote(REMOTE_GENERATION_ID_PREFIX),
        shlex_quote(REMOTE_GENERATION_CONTRACT_PREFIX),
        shlex_quote(REMOTE_GENERATION_AUTHORITY_PREFIX),
        shlex_quote(REMOTE_GENERATION_MANIFEST_SHA_PREFIX),
        shlex_quote(REMOTE_GENERATION_HELPER_SHA_PREFIX),
        shlex_quote(REMOTE_GENERATION_WRAPPER_SHA_PREFIX),
        shlex_quote(REMOTE_GENERATION_PUBLIC_TRAMPOLINE_SHA_PREFIX),
        shlex_quote(REMOTE_GENERATION_CLOSE_GUARD_SHA_PREFIX),
        shlex_quote(REMOTE_GENERATION_BINARY_SHA_PREFIX),
        shlex_quote(REMOTE_GENERATION_STAMPER_SHA_PREFIX),
        shlex_quote(REMOTE_GENERATION_COMPANION_SHA_PREFIX),
        shlex_quote(REMOTE_GENERATION_CONTEXT_SHA_PREFIX),
        shlex_quote(REMOTE_DAEMON_PID_PREFIX),
        shlex_quote(REMOTE_DAEMON_EXECUTABLE_PREFIX),
        shlex_quote(REMOTE_DAEMON_EXECUTABLE_SHA_PREFIX),
        shlex_quote(REMOTE_DAEMON_LAUNCH_PREFIX),
        shlex_quote(REMOTE_DAEMON_AUTH_PROBE_SHA_PREFIX),
        shlex_quote(REMOTE_BEFORE_STATUS_PREFIX),
        shlex_quote(REMOTE_AFTER_STATUS_PREFIX),
        shlex_quote(REMOTE_AUTHORITY_ID_PREFIX),
        shlex_quote(&authority.identity_sha256),
        shlex_quote(REMOTE_RELEASE_ASSET_SHA256_PREFIX),
    );
    format!(
        "/usr/bin/env -i HOME=\"$HOME\" PATH={} /usr/bin/perl -e {} {} /bin/bash -c {}",
        REMOTE_MINIMAL_PATH,
        shlex_quote(REMOTE_SUPERVISOR),
        REMOTE_UPDATE_TIMEOUT.as_secs(),
        shlex_quote(&script),
    )
}

/// Materialize a GitHub API authorization header without ever putting the
/// token in a child process argv. The staging directory is private and removed
/// by the caller's trap; curl sees only this file's path.
pub(super) fn github_api_auth_header_setup() -> &'static str {
    r#"case "$token" in ''|*[![:graph:]]*) exit 1 ;; esac
auth_header="$staging_dir/github-api-header"
auth_prior_umask="$(umask)"
umask 077
if ! printf 'Authorization: Bearer %s\n' "$token" > "$auth_header"; then umask "$auth_prior_umask"; exit 1; fi
umask "$auth_prior_umask"
test -f "$auth_header"
test ! -L "$auth_header"
if /usr/bin/stat -f '%u' "$auth_header" >/dev/null 2>&1; then
  auth_header_uid="$(/usr/bin/stat -f '%u' "$auth_header")"
  auth_header_mode="$(/usr/bin/stat -f '%Lp' "$auth_header")"
else
  auth_header_uid="$(/usr/bin/stat -c '%u' "$auth_header")"
  auth_header_mode="$(/usr/bin/stat -c '%a' "$auth_header")"
fi
test "$auth_header_uid" = "$(/usr/bin/id -u)"
test "$auth_header_mode" = 600"#
}

fn remote_generation_probe(
    auth_wrapper: &Path,
    mode: &str,
    global_dir: &Path,
    companion_required: bool,
    context_required: bool,
) -> String {
    format!(
        r#"auth_generation_selector="$(/usr/bin/readlink {wrapper}.shipyard-generation)"
auth_generation_dir="${{auth_generation_selector%/ghapp}}"
test "$auth_generation_dir" != "$auth_generation_selector"
test -d "$auth_generation_dir"; test ! -L "$auth_generation_dir"
test "$(/usr/bin/stat -f '%u' "$auth_generation_dir")" = "$(/usr/bin/id -u)"
test "$(/usr/bin/stat -f '%Lp' "$auth_generation_dir")" = 700
auth_generation_root="${{auth_generation_dir%/*}}"
auth_generation_private_root="${{auth_generation_root%/*}}"
auth_generation_share="${{auth_generation_private_root%/*}}"
auth_generation_local="${{auth_generation_share%/*}}"
test "$auth_generation_private_root" = "$HOME/.local/share/shipyard"
test "$auth_generation_share" = "$HOME/.local/share"
test "$auth_generation_local" = "$HOME/.local"
for auth_generation_ancestor in "$HOME" "$auth_generation_local" "$auth_generation_share"; do
  test -d "$auth_generation_ancestor"; test ! -L "$auth_generation_ancestor"
  test "$(/usr/bin/stat -f '%u' "$auth_generation_ancestor")" = "$(/usr/bin/id -u)"
  auth_generation_ancestor_mode="$(/usr/bin/stat -f '%Lp' "$auth_generation_ancestor")"
  test $((8#$auth_generation_ancestor_mode & 8#22)) -eq 0
done
for auth_generation_parent in "$auth_generation_private_root" "$auth_generation_root"; do
  test -d "$auth_generation_parent"; test ! -L "$auth_generation_parent"
  test "$(/usr/bin/stat -f '%u' "$auth_generation_parent")" = "$(/usr/bin/id -u)"
  test "$(/usr/bin/stat -f '%Lp' "$auth_generation_parent")" = 700
done
auth_generation_manifest="$auth_generation_dir/generation.manifest"
test -f "$auth_generation_manifest"; test ! -L "$auth_generation_manifest"
auth_expected_keys=17
auth_generation_stamper_sha256=absent
if /usr/bin/grep -Fxq '# Shipyard-Sibling-Stamper-Contract: sibling-stamper-v1' "$auth_generation_dir/ghapp"; then
  auth_expected_keys=19
  auth_stamper="$auth_generation_dir/verdict-session-stamp"
  test -f "$auth_stamper"; test ! -L "$auth_stamper"
  test "$(/usr/bin/stat -f '%u' "$auth_stamper")" = "$(/usr/bin/id -u)"
  test "$(/usr/bin/stat -f '%Lp' "$auth_stamper")" = 700
  auth_generation_stamper_sha256="$(/usr/bin/shasum -a 256 "$auth_stamper" | /usr/bin/awk '{{print $1}}')"
else
  test ! -e "$auth_generation_dir/verdict-session-stamp"; test ! -L "$auth_generation_dir/verdict-session-stamp"
fi
test "$(/usr/bin/wc -l < "$auth_generation_manifest" | /usr/bin/tr -d ' ')" = "$auth_expected_keys"
auth_manifest_value() {{ /usr/bin/awk -F= -v key="$1" '$1 == key {{ if (++count > 1) exit 2; value=$2 }} END {{ if (count != 1 || value == "") exit 3; print value }}' "$auth_generation_manifest"; }}
auth_generation_id="$(auth_manifest_value generation_id)"
auth_generation_authority="$(auth_manifest_value authority_identity)"
auth_generation_context_template_sha256="$(auth_manifest_value context_template_sha256)"
test "$(auth_manifest_value schema_version)" = 1
auth_generation_contract="$(auth_manifest_value generation_contract)"
test "$auth_generation_contract" = auth-selector-v2
case "$auth_generation_id" in ''|*[!0-9a-f]*) exit 1 ;; esac
test "${{#auth_generation_id}}" = 64
case "$auth_generation_authority" in ''|*[!0-9a-f]*) exit 1 ;; esac
test "${{#auth_generation_authority}}" = 64
case "$auth_generation_context_template_sha256" in ''|*[!0-9a-f]*) exit 1 ;; esac
test "${{#auth_generation_context_template_sha256}}" = 64
test "$auth_generation_dir" = "${{auth_generation_selector%/$auth_generation_id/ghapp}}/$auth_generation_id"
auth_generation_manifest_sha256="$(/usr/bin/shasum -a 256 "$auth_generation_manifest" | /usr/bin/awk '{{print $1}}')"
auth_generation_helper_sha256="$(/usr/bin/shasum -a 256 "$auth_generation_dir/shipyard-github-app-token" | /usr/bin/awk '{{print $1}}')"
auth_generation_wrapper_sha256="$(/usr/bin/shasum -a 256 "$auth_generation_dir/ghapp" | /usr/bin/awk '{{print $1}}')"
auth_generation_public_trampoline_sha256="$(/usr/bin/shasum -a 256 "$auth_generation_dir/ghapp.public-trampoline" | /usr/bin/awk '{{print $1}}')"
auth_generation_close_guard_sha256="$(/usr/bin/shasum -a 256 "$auth_generation_dir/pr-close-guard" | /usr/bin/awk '{{print $1}}')"
auth_generation_binary_sha256="$(/usr/bin/shasum -a 256 "$auth_generation_dir/shipyard" | /usr/bin/awk '{{print $1}}')"
test "$(/usr/bin/stat -f '%Lp' "$auth_generation_manifest")" = 600
test "$(/usr/bin/stat -f '%Lp' "$auth_generation_dir/shipyard-github-app-token")" = 700
test "$(/usr/bin/stat -f '%Lp' "$auth_generation_dir/ghapp")" = 700
test "$(/usr/bin/stat -f '%Lp' "$auth_generation_dir/ghapp.public-trampoline")" = 700
test "$(/usr/bin/stat -f '%Lp' "$auth_generation_dir/pr-close-guard")" = 700
test "$(/usr/bin/stat -f '%Lp' "$auth_generation_dir/shipyard")" = 700
for auth_generation_member in "$auth_generation_manifest" "$auth_generation_dir/shipyard-github-app-token" "$auth_generation_dir/ghapp" "$auth_generation_dir/ghapp.public-trampoline" "$auth_generation_dir/pr-close-guard" "$auth_generation_dir/shipyard"; do
  test -f "$auth_generation_member"; test ! -L "$auth_generation_member"
  test "$(/usr/bin/stat -f '%u' "$auth_generation_member")" = "$(/usr/bin/id -u)"
done
test "$(auth_manifest_value helper_sha256)" = "$auth_generation_helper_sha256"
test "$(auth_manifest_value helper_mode)" = 700
test "$(auth_manifest_value wrapper_sha256)" = "$auth_generation_wrapper_sha256"
test "$(auth_manifest_value wrapper_mode)" = 700
test "$(auth_manifest_value public_trampoline_sha256)" = "$auth_generation_public_trampoline_sha256"
test "$(auth_manifest_value public_trampoline_mode)" = 700
test -f {wrapper}; test ! -L {wrapper}
test "$(/usr/bin/stat -f '%u' {wrapper})" = "$(/usr/bin/id -u)"
test "$(/usr/bin/stat -f '%Lp' {wrapper})" = 700
test "$(/usr/bin/shasum -a 256 {wrapper} | /usr/bin/awk '{{print $1}}')" = "$auth_generation_public_trampoline_sha256"
test "$(auth_manifest_value close_guard_sha256)" = "$auth_generation_close_guard_sha256"
test "$(auth_manifest_value close_guard_mode)" = 700
if [ "$auth_expected_keys" = 19 ]; then
  test "$(auth_manifest_value stamper_sha256)" = "$auth_generation_stamper_sha256"
  test "$(auth_manifest_value stamper_mode)" = 700
fi
test "$(auth_manifest_value binary_sha256)" = "$auth_generation_binary_sha256"
test "$(auth_manifest_value binary_mode)" = 700
if [ {companion_required} = 1 ]; then
  test -f "$auth_generation_dir/shipyard-workstream-provider"; test ! -L "$auth_generation_dir/shipyard-workstream-provider"
  test "$(/usr/bin/stat -f '%u' "$auth_generation_dir/shipyard-workstream-provider")" = "$(/usr/bin/id -u)"
  auth_generation_companion_sha256="$(/usr/bin/shasum -a 256 "$auth_generation_dir/shipyard-workstream-provider" | /usr/bin/awk '{{print $1}}')"
  test "$(/usr/bin/stat -f '%Lp' "$auth_generation_dir/shipyard-workstream-provider")" = 700
  test "$(auth_manifest_value companion_sha256)" = "$auth_generation_companion_sha256"
else
  auth_generation_companion_sha256=absent
  test "$(auth_manifest_value companion_sha256)" = absent
  test ! -e "$auth_generation_dir/shipyard-workstream-provider"; test ! -L "$auth_generation_dir/shipyard-workstream-provider"
fi
if [ {context_required} = 1 ]; then
  test -f "$auth_generation_dir/ghapp.shipyard-context.json"; test ! -L "$auth_generation_dir/ghapp.shipyard-context.json"
  test "$(/usr/bin/stat -f '%u' "$auth_generation_dir/ghapp.shipyard-context.json")" = "$(/usr/bin/id -u)"
  auth_generation_context_sha256="$(/usr/bin/shasum -a 256 "$auth_generation_dir/ghapp.shipyard-context.json" | /usr/bin/awk '{{print $1}}')"
  test "$(/usr/bin/stat -f '%Lp' "$auth_generation_dir/ghapp.shipyard-context.json")" = 600
  test "$(auth_manifest_value context_sha256)" = "$auth_generation_context_sha256"
  {python} - "$auth_generation_dir/ghapp.shipyard-context.json" {mode} {global_dir} "$auth_generation_id" "$auth_generation_authority" <<'PY'
import json, sys
path, expected_mode, expected_global_dir, expected_generation, expected_authority = sys.argv[1:]
try:
    with open(path, encoding="utf-8") as stream:
        value = json.load(stream)
except Exception:
    raise SystemExit(1)
expected = {{
    "schema_version": 2,
    "mode": expected_mode,
    "global_dir": expected_global_dir,
    "generation_id": expected_generation,
    "authority_identity": expected_authority,
}}
if value != expected:
    raise SystemExit(1)
PY
else
  auth_generation_context_sha256=absent
  test "$(auth_manifest_value context_sha256)" = absent
  test ! -e "$auth_generation_dir/ghapp.shipyard-context.json"; test ! -L "$auth_generation_dir/ghapp.shipyard-context.json"
fi
test "$(/usr/bin/shasum -a 256 "$auth_generation_manifest" | /usr/bin/awk '{{print $1}}')" = "$auth_generation_manifest_sha256"
test "$(/usr/bin/shasum -a 256 "$auth_generation_dir/shipyard-github-app-token" | /usr/bin/awk '{{print $1}}')" = "$auth_generation_helper_sha256"
test "$(/usr/bin/shasum -a 256 "$auth_generation_dir/ghapp" | /usr/bin/awk '{{print $1}}')" = "$auth_generation_wrapper_sha256"
test "$(/usr/bin/shasum -a 256 "$auth_generation_dir/ghapp.public-trampoline" | /usr/bin/awk '{{print $1}}')" = "$auth_generation_public_trampoline_sha256"
test "$(/usr/bin/shasum -a 256 "$auth_generation_dir/pr-close-guard" | /usr/bin/awk '{{print $1}}')" = "$auth_generation_close_guard_sha256"
if [ "$auth_expected_keys" = 19 ]; then test "$(/usr/bin/shasum -a 256 "$auth_generation_dir/verdict-session-stamp" | /usr/bin/awk '{{print $1}}')" = "$auth_generation_stamper_sha256"; else test ! -e "$auth_generation_dir/verdict-session-stamp"; test ! -L "$auth_generation_dir/verdict-session-stamp"; fi
test "$(/usr/bin/shasum -a 256 "$auth_generation_dir/shipyard" | /usr/bin/awk '{{print $1}}')" = "$auth_generation_binary_sha256"
if [ {companion_required} = 1 ]; then test "$(/usr/bin/shasum -a 256 "$auth_generation_dir/shipyard-workstream-provider" | /usr/bin/awk '{{print $1}}')" = "$auth_generation_companion_sha256"; fi
if [ {context_required} = 1 ]; then test "$(/usr/bin/shasum -a 256 "$auth_generation_dir/ghapp.shipyard-context.json" | /usr/bin/awk '{{print $1}}')" = "$auth_generation_context_sha256"; fi
auth_generation_selector_recheck="$(/usr/bin/readlink {wrapper}.shipyard-generation)"
test "$auth_generation_selector_recheck" = "$auth_generation_selector"
test "$(/usr/bin/shasum -a 256 {wrapper} | /usr/bin/awk '{{print $1}}')" = "$auth_generation_public_trampoline_sha256""#,
        wrapper = shlex_quote(&auth_wrapper.display().to_string()),
        mode = shlex_quote(mode),
        global_dir = shlex_quote(&global_dir.display().to_string()),
        companion_required = u8::from(companion_required),
        context_required = u8::from(context_required),
        python = REMOTE_PYTHON,
    )
}

fn remote_daemon_runtime_probe(
    mode: &str,
    global_dir: &Path,
    state_dir: &Path,
    repository: &str,
    auth_wrapper: &Path,
) -> String {
    format!(
        r#"daemon_observed_pid="$(/usr/bin/tr -d '[:space:]' < {state_dir}/daemon/daemon.pid)"
case "$daemon_observed_pid" in ''|*[!0-9]*) exit 1 ;; esac
test "$daemon_observed_pid" -gt 0
daemon_loaded_executable="$(/usr/sbin/lsof -a -p "$daemon_observed_pid" -d txt -Fn | /usr/bin/awk '$0 == "ftxt" {{ text=1; next }} text && substr($0,1,1) == "n" {{ print substr($0,2); exit }}')"
test "$daemon_loaded_executable" = "$auth_generation_dir/shipyard"
daemon_loaded_executable_sha256="$(/usr/bin/shasum -a 256 "$daemon_loaded_executable" | /usr/bin/awk '{{print $1}}')"
test "$daemon_loaded_executable_sha256" = "$auth_generation_binary_sha256"
daemon_loaded_launch="$(/bin/ps -ww -p "$daemon_observed_pid" -o command=)"
test -n "$daemon_loaded_launch"
daemon_auth_probe="$("$auth_generation_dir/shipyard" --mode {mode} --global-dir {global_dir} --state-dir {state_dir} auth helper-argv --wrapper {wrapper} --repo {repository})"
DAEMON_AUTH_PROBE="$daemon_auth_probe" {python} - {wrapper} {repository} <<'PY'
import json, os, sys, unicodedata
try:
    value = json.loads(os.environ["DAEMON_AUTH_PROBE"])
except Exception:
    raise SystemExit(1)
expected_wrapper, expected_repo = sys.argv[1:3]
if not isinstance(value, dict) or set(value) != {{"schema_version", "command", "wrapper", "repo", "credential_argv"}}:
    raise SystemExit(1)
argv = value.get("credential_argv")
if type(value.get("schema_version")) is not int or value.get("schema_version") != 1 or value.get("command") != "auth.helper-argv" or value.get("wrapper") != expected_wrapper or value.get("repo") != expected_repo:
    raise SystemExit(1)
if not isinstance(argv, list) or len(argv) != 4 or not all(isinstance(item, str) for item in argv):
    raise SystemExit(1)
app_id, private_key = argv[1], argv[3]
normalized_key = 2 <= len(private_key) <= 4096 and private_key.startswith("/") and all(part not in {{"", ".", ".."}} for part in private_key.split("/")[1:]) and not any(unicodedata.category(ch) == "Cc" for ch in private_key)
if argv[0] != "--app-id" or not 1 <= len(app_id) <= 20 or not app_id.isascii() or not app_id.isdecimal() or not 0 < int(app_id) <= 18446744073709551615 or argv[2] != "--private-key" or not normalized_key:
    raise SystemExit(1)
PY
daemon_auth_probe_sha256="$(/usr/bin/printf '%s' "$daemon_auth_probe" | /usr/bin/shasum -a 256 | /usr/bin/awk '{{print $1}}')"
test "$(/usr/bin/readlink {wrapper}.shipyard-generation)" = "$auth_generation_selector"
test "$(/usr/bin/tr -d '[:space:]' < {state_dir}/daemon/daemon.pid)" = "$daemon_observed_pid""#,
        mode = shlex_quote(mode),
        global_dir = shlex_quote(&global_dir.display().to_string()),
        state_dir = shlex_quote(&state_dir.display().to_string()),
        repository = shlex_quote(repository),
        wrapper = shlex_quote(&auth_wrapper.display().to_string()),
        python = REMOTE_PYTHON,
    )
}

pub(super) fn auth_token_command(repository: &str, auth_wrapper: &Path) -> String {
    format!(
        "GH_REPO={} {} auth token",
        shlex_quote(repository),
        shlex_quote(&auth_wrapper.display().to_string())
    )
}

pub(super) fn resolver_auth_token_command(
    binary: &Path,
    mode: &str,
    global_dir: &Path,
    target: &str,
    repository: &str,
    auth_wrapper: &Path,
) -> String {
    let resolver = format!(
        "{} --mode {} --global-dir {} auth helper-argv --wrapper {} --repo {}",
        shlex_quote(&binary.display().to_string()),
        shlex_quote(mode),
        shlex_quote(&global_dir.display().to_string()),
        shlex_quote(&auth_wrapper.display().to_string()),
        shlex_quote(repository),
    );
    let parser = r#"import json, os, subprocess, sys, unicodedata
def refuse(message):
    print(message, file=sys.stderr)
    raise SystemExit(1)
try:
    value = json.load(sys.stdin)
except Exception:
    refuse("shipyard fleet auth resolver returned malformed JSON")
expected_wrapper, expected_repo = sys.argv[1:3]
required = {"schema_version", "command", "wrapper", "repo", "credential_argv"}
if not isinstance(value, dict) or set(value) != required or type(value.get("schema_version")) is not int or value.get("schema_version") != 1 or value.get("command") != "auth.helper-argv":
    refuse("shipyard fleet auth resolver returned an unsupported contract")
if value.get("wrapper") != expected_wrapper or value.get("repo") != expected_repo:
    refuse("shipyard fleet auth resolver returned mismatched authority")
credential_argv = value.get("credential_argv")
if not isinstance(credential_argv, list) or len(credential_argv) != 4 or not all(isinstance(item, str) for item in credential_argv):
    refuse("shipyard fleet auth resolver returned malformed credential arguments")
app_id = credential_argv[1]
if credential_argv[0] != "--app-id" or not 1 <= len(app_id) <= 20 or not app_id.isascii() or not app_id.isdecimal() or not 0 < int(app_id) <= 18446744073709551615:
    refuse("shipyard fleet auth resolver returned an invalid app id")
private_key = credential_argv[3]
def normalized_absolute_path(item):
    return (
        isinstance(item, str)
        and 2 <= len(item) <= 4096
        and item.startswith("/")
        and all(part not in {"", ".", ".."} for part in item.split("/")[1:])
        and not any(unicodedata.category(character) == "Cc" for character in item)
    )
if credential_argv[2] != "--private-key" or not normalized_absolute_path(private_key) or any(not item or any(unicodedata.category(character) == "Cc" for character in item) for item in credential_argv):
    refuse("shipyard fleet auth resolver returned an invalid private-key path")
environment = {"HOME": os.environ["HOME"], "PATH": os.environ["PATH"]}
try:
    completed = subprocess.run(
        [expected_wrapper, "token", *credential_argv, "--repo", expected_repo],
        check=False, capture_output=True, text=True, timeout=30, env=environment,
    )
except Exception:
    refuse("shipyard fleet auth wrapper could not be executed")
if completed.returncode != 0:
    refuse("shipyard fleet auth wrapper refused the machine-global credential contract")
try:
    helper = json.loads(completed.stdout)
except json.JSONDecodeError:
    # A deployed pre-release-matched repository-routed wrapper printed one raw
    # cached installation token. Accept only that narrow legacy framing so the
    # transaction can replace the wrapper with the current JSON contract.
    legacy = completed.stdout
    if not legacy.endswith("\n") or "\n" in legacy[:-1] or "\r" in legacy:
        refuse("shipyard fleet auth wrapper returned malformed JSON or legacy token")
    token = legacy[:-1]
    if not token.startswith("ghs_") or not 40 <= len(token) <= 4096 or not token.isascii():
        refuse("shipyard fleet auth wrapper returned malformed JSON or legacy token")
else:
    token = helper.get("token") if isinstance(helper, dict) else None
if not isinstance(token, str) or not token or any(ord(character) <= 32 or ord(character) == 127 for character in token):
    refuse("shipyard fleet auth wrapper returned a malformed token")
sys.stdout.write(token)"#;
    format!(
        "resolver_json=\"$({resolver} | /usr/bin/head -c 16385; resolver_status=${{PIPESTATUS[0]}}; exit \"$resolver_status\")\" || {{ /usr/bin/printf '%s\\n' {} >&2; exit 1; }}; if test \"${{#resolver_json}}\" -gt 16384; then /usr/bin/printf '%s\\n' 'shipyard fleet auth resolver response exceeds 16384 bytes' >&2; exit 1; fi; /usr/bin/printf '%s' \"$resolver_json\" | {python} -I -c {} {} {}",
        shlex_quote(&format!(
            "shipyard fleet auth resolver unavailable; predeploy {target} with ordinary shipyard update and migrate machine-global github.auth.token_command to the exact ghapp token contract before fleet-update"
        )),
        shlex_quote(parser),
        shlex_quote(&auth_wrapper.display().to_string()),
        shlex_quote(repository),
        python = REMOTE_PYTHON,
    )
}

/// curl stand-in for the release's own install.sh. It answers the release
/// lookup with the controller-staged asset plus a `checksums.sha256` holding
/// the sha256 the controller already pinned against the release's manifest, so
/// install.sh verifies the staged bytes instead of refusing a release listing
/// that has no checksums asset. Every other request goes to the real curl
/// (install.sh downloads the `file://` URLs through it).
pub(super) fn exact_asset_curl_shim(asset_name: &str, asset_sha256: &str) -> String {
    format!(
        "#!/bin/bash\nset -euo pipefail\ncase \"$*\" in\n  *\"/releases/tags/\"*) checksums_dir=\"$SHIPYARD_FLEET_ASSET_PATH.checksums\"; /bin/mkdir -p \"$checksums_dir\"; /usr/bin/printf '%s  %s\\n' '{asset_sha256}' '{asset_name}' > \"$checksums_dir/checksums.sha256\"; /usr/bin/printf '{{\"assets\":[{{\"name\":\"{asset_name}\",\"url\":\"file://%s\",\"browser_download_url\":\"file://%s\"}},{{\"name\":\"checksums.sha256\",\"url\":\"file://%s\",\"browser_download_url\":\"file://%s\"}}]}}\\n200\\n' \"$SHIPYARD_FLEET_ASSET_PATH\" \"$SHIPYARD_FLEET_ASSET_PATH\" \"$checksums_dir/checksums.sha256\" \"$checksums_dir/checksums.sha256\" ;;\n  *) exec /usr/bin/curl \"$@\" ;;\nesac"
    )
}

pub(super) fn remote_pair_probe(
    binary: &Path,
    companion: &Path,
    prefix: &str,
    expected_version: Option<&str>,
    companion_required: bool,
) -> String {
    let binary = shlex_quote(&binary.display().to_string());
    let companion = shlex_quote(&companion.display().to_string());
    let [minimum_major, minimum_minor, minimum_patch] = MIN_PAIRED_BINARY_TARGET;
    let expected = expected_version.map_or_else(String::new, |version| {
        let primary = shlex_quote(&format!("shipyard {version}"));
        let provider = shlex_quote(&format!("{COMPANION_BINARY_NAME} {version}"));
        if companion_required {
            format!(
                "test \"${prefix}_primary_version\" = {primary}\n\
                 test \"${prefix}_companion_version\" = {provider}"
            )
        } else {
            format!(
                "test \"${prefix}_primary_version\" = {primary}\n\
                 test \"${prefix}_companion_version\" = absent"
            )
        }
    });
    let inferred = expected_version.map_or_else(
        || format!(
            "{prefix}_semver=\"${{{prefix}_primary_version#shipyard }}\"\n\
             test \"${prefix}_primary_version\" = \"shipyard ${{{prefix}_semver}}\"\n\
             case \"${{{prefix}_semver}}\" in *.*.*) ;; *) exit 1 ;; esac\n\
             case \"${{{prefix}_semver}}\" in *.*.*.*) exit 1 ;; esac\n\
             IFS=. read -r {prefix}_major {prefix}_minor {prefix}_patch <<EOF\n\
             ${{{prefix}_semver}}\n\
             EOF\n\
             for {prefix}_component in \"${{{prefix}_major}}\" \"${{{prefix}_minor}}\" \"${{{prefix}_patch}}\"; do\n\
               case \"${{{prefix}_component}}\" in *[!0-9]*|'') exit 1 ;; esac\n\
               case \"${{{prefix}_component}}\" in 0|[1-9]*) ;; *) exit 1 ;; esac\n\
               if [ \"${{#{prefix}_component}}\" -gt 20 ] || {{ [ \"${{#{prefix}_component}}\" -eq 20 ] && [ \"${{{prefix}_component}}\" \\> 18446744073709551615 ]; }}; then exit 1; fi\n\
             done\n\
             {prefix}_decimal_gt() {{\n\
               [ \"${{#1}}\" -gt \"${{#2}}\" ] || {{ [ \"${{#1}}\" -eq \"${{#2}}\" ] && [ \"$1\" \\> \"$2\" ]; }}\n\
             }}\n\
             {prefix}_requires=0\n\
             if {prefix}_decimal_gt \"${{{prefix}_major}}\" {minimum_major} || {{ [ \"${{{prefix}_major}}\" = {minimum_major} ] && {{ {prefix}_decimal_gt \"${{{prefix}_minor}}\" {minimum_minor} || {{ [ \"${{{prefix}_minor}}\" = {minimum_minor} ] && {{ [ \"${{{prefix}_patch}}\" = {minimum_patch} ] || {prefix}_decimal_gt \"${{{prefix}_patch}}\" {minimum_patch}; }}; }}; }}; }}; then {prefix}_requires=1; fi\n\
             if [ \"${{{prefix}_requires}}\" -eq 1 ]; then\n\
               test \"${prefix}_companion_version\" = \"{COMPANION_BINARY_NAME} ${{{prefix}_semver}}\"\n\
             else\n\
               test \"${prefix}_companion_version\" = absent\n\
             fi"
        ),
        |_| expected,
    );
    format!(
        "{prefix}_primary_sha256_before=\"$(/usr/bin/shasum -a 256 {binary} | /usr/bin/awk '{{print $1}}')\"\n\
         {prefix}_primary_version=\"$({binary} --version)\"\n\
         {prefix}_primary_sha256=\"$(/usr/bin/shasum -a 256 {binary} | /usr/bin/awk '{{print $1}}')\"\n\
         test \"${prefix}_primary_sha256_before\" = \"${prefix}_primary_sha256\"\n\
         if [ -e {companion} ] || [ -L {companion} ]; then\n\
           test -x {companion}\n\
           {prefix}_companion_sha256_before=\"$(/usr/bin/shasum -a 256 {companion} | /usr/bin/awk '{{print $1}}')\"\n\
           {prefix}_companion_version=\"$({companion} --version)\"\n\
           {prefix}_companion_sha256=\"$(/usr/bin/shasum -a 256 {companion} | /usr/bin/awk '{{print $1}}')\"\n\
           test \"${prefix}_companion_sha256_before\" = \"${prefix}_companion_sha256\"\n\
         else\n\
           {prefix}_companion_version=absent\n\
           {prefix}_companion_sha256=absent\n\
         fi\n\
         {inferred}"
    )
}

pub(super) fn local_update_command(plan: &HostUpdatePlan) -> String {
    let installer_url = format!(
        "https://raw.githubusercontent.com/{}/{}/{}",
        plan.release_authority.repository,
        plan.release_authority.commit_oid,
        plan.release_authority.installer.path
    );
    let release_asset_url = format!(
        "https://api.github.com/repos/{}/releases/assets/{}",
        plan.release_authority.repository, plan.release_authority.platform_asset.id
    );
    let (auth_helper_url, auth_wrapper_url, close_guard_url) =
        auth_support::source_urls(&plan.release_authority);
    let auth_contract = auth_support::wrapper_helper_contract_probe(&plan.auth_helper);
    let curl_shim = exact_asset_curl_shim(
        &plan.release_authority.platform_asset.name,
        &plan.release_authority.platform_asset.sha256,
    );
    let auth_token_command = if tag_supports_auth_resolver(&plan.target) {
        resolver_auth_token_command(
            &plan.binary,
            plan.runtime_mode.as_str(),
            &plan.global_dir,
            &plan.target,
            &plan.release_authority.repository,
            &plan.auth_wrapper,
        )
    } else {
        auth_token_command(&plan.release_authority.repository, &plan.auth_wrapper)
    };
    let auth_header_setup = github_api_auth_header_setup();
    let version = plan.target.strip_prefix('v').unwrap_or(&plan.target);
    let binary_install_command = format!(
        "SHIPYARD_NO_ADHOC_FALLBACK=1 SHIPYARD_FLEET_ASSET_PATH=\"$release_asset\" SHIPYARD_VERSION={} SHIPYARD_INSTALL_DIR=\"$auth_generation_stage\" SHIPYARD_CURL_BIN=\"$curl_shim\" /bin/bash \"$installer\" >/dev/null",
        shlex_quote(version),
    );
    let auth_transaction = auth_support::install_transaction(
        &plan.auth_helper,
        &plan.auth_wrapper,
        &plan.binary,
        &plan.companion_binary,
        plan.companion_required,
        tag_supports_auth_resolver(&plan.target),
        "\"$auth_helper_source\"",
        "\"$auth_wrapper_source\"",
        "\"$auth_close_guard_source\"",
        &binary_install_command,
        auth_support::TRANSACTION_CODESIGN,
        plan.runtime_mode.as_str(),
        &plan.global_dir,
        &plan.state_dir,
        &plan.release_authority.repository,
        &plan.release_authority,
        "",
        false,
    );
    format!(
        "set -euo pipefail\n{FLEET_USER_TMPDIR}\n{}; staging_dir=\"$(/usr/bin/mktemp -d)\"; installer=\"$staging_dir/install.sh\"; release_asset=\"$staging_dir/release-asset\"; auth_helper_source=\"$staging_dir/shipyard-github-app-token\"; auth_wrapper_source=\"$staging_dir/ghapp\"; auth_close_guard_source=\"$staging_dir/pr-close-guard\"; curl_shim=\"$staging_dir/curl-exact-asset\"; trap '/bin/rm -rf \"$staging_dir\"' EXIT; token=\"$({})\"; {}; /usr/bin/curl -fsSL --output \"$installer\" {}; test \"$(/usr/bin/shasum -a 256 \"$installer\" | /usr/bin/awk '{{print $1}}')\" = {}; /usr/bin/curl -fsSL -H \"@$auth_header\" -H 'Accept: application/octet-stream' --output \"$release_asset\" {}; test \"$(/usr/bin/shasum -a 256 \"$release_asset\" | /usr/bin/awk '{{print $1}}')\" = {}; /usr/bin/curl -fsSL -H \"@$auth_header\" --output \"$auth_helper_source\" {}; /usr/bin/curl -fsSL -H \"@$auth_header\" --output \"$auth_wrapper_source\" {}; /usr/bin/curl -fsSL -H \"@$auth_header\" --output \"$auth_close_guard_source\" {}; unset token; test \"$(/usr/bin/shasum -a 256 \"$auth_helper_source\" | /usr/bin/awk '{{print $1}}')\" = {}; test \"$(/usr/bin/shasum -a 256 \"$auth_wrapper_source\" | /usr/bin/awk '{{print $1}}')\" = {}; test \"$(/usr/bin/shasum -a 256 \"$auth_close_guard_source\" | /usr/bin/awk '{{print $1}}')\" = {}; /usr/bin/printf '%s\\n' {} > \"$curl_shim\"; /bin/chmod 700 \"$curl_shim\"; {}",
        auth_contract,
        auth_token_command,
        auth_header_setup,
        shlex_quote(&installer_url),
        shlex_quote(&plan.release_authority.installer.sha256),
        shlex_quote(&release_asset_url),
        shlex_quote(&plan.release_authority.platform_asset.sha256),
        shlex_quote(&auth_helper_url),
        shlex_quote(&auth_wrapper_url),
        shlex_quote(&close_guard_url),
        shlex_quote(&plan.release_authority.auth_helper.sha256),
        shlex_quote(&plan.release_authority.auth_wrapper.sha256),
        shlex_quote(&plan.release_authority.pr_close_guard.sha256),
        shlex_quote(&curl_shim),
        auth_transaction,
    )
}

#[cfg(test)]
pub(super) fn render_plan<W: Write>(
    stdout: &mut W,
    json: bool,
    target: &str,
    plans: &[HostUpdatePlan],
    all_hosts: bool,
) -> Result<(), CliFailure> {
    render_plan_with_pinned(stdout, json, target, plans, all_hosts, &[])
}

pub(super) fn render_plan_with_pinned<W: Write>(
    stdout: &mut W,
    json: bool,
    target: &str,
    plans: &[HostUpdatePlan],
    all_hosts: bool,
    skipped_pinned: &[String],
) -> Result<(), CliFailure> {
    if json {
        let mut data = BTreeMap::new();
        data.insert("event".to_owned(), Value::from("plan"));
        data.insert("target".to_owned(), Value::from(target));
        data.insert("apply".to_owned(), Value::Bool(false));
        data.insert("all_hosts".to_owned(), Value::Bool(all_hosts));
        data.insert(
            "skipped_pinned_hosts".to_owned(),
            Value::from(skipped_pinned.to_vec()),
        );
        data.insert(
            "selected_host_classes".to_owned(),
            serde_json::to_value(plans.iter().map(|plan| &plan.class).collect::<Vec<_>>())
                .map_err(|error| CliFailure::new(1, error.to_string()))?,
        );
        data.insert(
            "hosts".to_owned(),
            Value::Array(
                plans
                    .iter()
                    .map(|plan| {
                        serde_json::json!({
                            "class": plan.class,
                            "ssh": plan.ssh,
                            "binary": plan.binary,
                            "companion_binary": plan.companion_binary,
                            "auth_helper": plan.auth_helper,
                            "auth_wrapper": plan.auth_wrapper,
                            "source_identity": plan.source_identity,
                            "release_authority": plan.release_authority,
                            "companion_required": plan.companion_required,
                            "command": plan.command,
                        })
                    })
                    .collect(),
            ),
        );
        write_json_envelope(stdout, "runner.fleet-update", data)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    } else {
        writeln!(
            stdout,
            "Fleet update plan for {target} ({}):",
            if all_hosts {
                "explicit all-host selection"
            } else {
                "explicit host-class selection"
            }
        )
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
        for plan in plans {
            let route = plan.ssh.as_deref().unwrap_or("local");
            writeln!(stdout, "  {} ({route}): {}", plan.class, plan.command)
                .map_err(|error| CliFailure::new(1, error.to_string()))?;
        }
        if !skipped_pinned.is_empty() {
            writeln!(
                stdout,
                "Pinned hosts skipped: {}.",
                skipped_pinned.join(", ")
            )
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        }
        writeln!(stdout, "Re-run with --apply to execute.")
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    Ok(())
}

#[allow(clippy::too_many_lines)] // Human and JSON receipts intentionally share one field-complete boundary.
pub(super) fn render_host_result<W: Write>(
    stdout: &mut W,
    json: bool,
    target: &str,
    plan: &HostUpdatePlan,
    ok: bool,
    evidence: Option<&HostUpdateEvidence>,
    error: Option<&str>,
) -> Result<(), CliFailure> {
    if json {
        let mut data = BTreeMap::new();
        data.insert("event".to_owned(), Value::from("host_result"));
        data.insert("target".to_owned(), Value::from(target));
        data.insert("host_class".to_owned(), Value::from(plan.class.clone()));
        data.insert("ok".to_owned(), Value::Bool(ok));
        data.insert(
            "binary".to_owned(),
            Value::from(plan.binary.display().to_string()),
        );
        data.insert(
            "companion_binary".to_owned(),
            Value::from(plan.companion_binary.display().to_string()),
        );
        data.insert(
            "auth_helper".to_owned(),
            Value::from(plan.auth_helper.display().to_string()),
        );
        data.insert(
            "auth_wrapper".to_owned(),
            Value::from(plan.auth_wrapper.display().to_string()),
        );
        data.insert(
            "source_identity".to_owned(),
            Value::from(plan.source_identity.clone()),
        );
        data.insert(
            "release_authority".to_owned(),
            serde_json::to_value(&plan.release_authority)
                .map_err(|error| CliFailure::new(1, error.to_string()))?,
        );
        data.insert(
            "daemon_mode".to_owned(),
            Value::from(plan.runtime_mode.as_str()),
        );
        data.insert(
            "daemon_global_dir".to_owned(),
            Value::from(plan.global_dir.display().to_string()),
        );
        data.insert(
            "daemon_state_dir".to_owned(),
            Value::from(plan.state_dir.display().to_string()),
        );
        if let Some(evidence) = evidence {
            insert_binary_pair_evidence(&mut data, evidence)?;
            data.insert(
                "auth_support_before".to_owned(),
                serde_json::to_value(&evidence.auth_support_before)
                    .map_err(|error| CliFailure::new(1, error.to_string()))?,
            );
            data.insert(
                "auth_support_after".to_owned(),
                serde_json::to_value(&evidence.auth_support_after)
                    .map_err(|error| CliFailure::new(1, error.to_string()))?,
            );
            data.insert(
                "executable_sha256".to_owned(),
                Value::from(evidence.executable_sha256.clone()),
            );
            data.insert(
                "cli_version".to_owned(),
                Value::from(evidence.cli_version.clone()),
            );
            data.insert(
                "daemon_version".to_owned(),
                Value::from(evidence.daemon_version.clone()),
            );
            data.insert("daemon_pid".to_owned(), Value::from(evidence.daemon_pid));
            data.insert(
                "daemon_runtime".to_owned(),
                serde_json::to_value(&evidence.daemon_runtime)
                    .map_err(|error| CliFailure::new(1, error.to_string()))?,
            );
            data.insert(
                "configured_repos_before".to_owned(),
                serde_json::to_value(&evidence.configured_repos_before)
                    .map_err(|error| CliFailure::new(1, error.to_string()))?,
            );
            data.insert(
                "configured_repos_after".to_owned(),
                serde_json::to_value(&evidence.configured_repos_after)
                    .map_err(|error| CliFailure::new(1, error.to_string()))?,
            );
            data.insert(
                "configured_repos_preserved".to_owned(),
                serde_json::to_value(evidence.configured_repos_preserved)
                    .map_err(|error| CliFailure::new(1, error.to_string()))?,
            );
        }
        if let Some(error) = error {
            data.insert("error".to_owned(), Value::from(error));
        }
        write_json_envelope(stdout, "runner.fleet-update", data)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    } else if ok {
        writeln!(
            stdout,
            "{}: updated to {target}; primary sha256={}; companion sha256={}; source={}; daemon pid={} version={}; configured repos preserved={}",
            plan.class,
            evidence.map_or("unavailable", |value| value.executable_sha256.as_str()),
            evidence
                .and_then(|value| value.after_pair.companion.as_ref())
                .map_or("absent", |value| value.sha256.as_str()),
            evidence
                .and_then(|value| value.after_pair.primary.source_identity.as_deref())
                .unwrap_or("unavailable"),
            evidence.map_or(0, |value| value.daemon_pid),
            evidence.map_or("unavailable", |value| value.daemon_version.as_str()),
            evidence
                .and_then(|value| value.configured_repos_preserved)
                .map_or("not-applicable", |preserved| if preserved { "true" } else { "false" }),
        )
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    } else {
        writeln!(
            stdout,
            "{}: FAILED ({})",
            plan.class,
            error.unwrap_or("unknown error")
        )
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    Ok(())
}

fn insert_binary_pair_evidence(
    data: &mut BTreeMap<String, Value>,
    evidence: &HostUpdateEvidence,
) -> Result<(), CliFailure> {
    data.insert(
        "release_authority_identity".to_owned(),
        Value::from(evidence.release_authority_identity.clone()),
    );
    data.insert(
        "release_asset_sha256".to_owned(),
        Value::from(evidence.release_asset_sha256.clone()),
    );
    data.insert(
        "binary_pair_before".to_owned(),
        serde_json::to_value(&evidence.before_pair)
            .map_err(|error| CliFailure::new(1, error.to_string()))?,
    );
    data.insert(
        "binary_pair_after".to_owned(),
        serde_json::to_value(&evidence.after_pair)
            .map_err(|error| CliFailure::new(1, error.to_string()))?,
    );
    Ok(())
}
