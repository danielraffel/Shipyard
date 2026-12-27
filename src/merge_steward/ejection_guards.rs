//! The steward's merge-queue ejection guards, and the base config that
//! switches them.
//!
//! A merge-queue ejection is expensive twice: the batch it breaks rebuilds,
//! and the ejected pull request waits hours for a new head. Measured on
//! Generous-Corp/pulp over one week, an ejected pull request took a median of
//! 231 minutes to merge against 31 for one that merged first time. The three
//! guards here stop the steward admitting what it can already tell will be
//! ejected:
//!
//! * **Generated-path batch guard** ([`EjectionGuards::batch_guard`]): a pull
//!   request that changes a *generated path* (a file regenerated from the
//!   tree, such as a ctest inputs manifest) waits while another queued entry
//!   changes the same path. Two such heads in one batch conflict textually or
//!   drift the generated output, and neither is fixed by a same-head retry.
//! * **A red required check outranks a pending one**
//!   ([`EjectionGuards::red_outranks_pending`]): a head with a failed
//!   required check reports `blocked_on=required_failed` even while another
//!   required check is still running, instead of `required_pending`. The
//!   admission decision is unchanged (it waits, and never admits a red head);
//!   recovery still waits for a settled head before it asks an agent.
//! * **Retry discipline** ([`EjectionGuards::infra_only_retry`]): the one free
//!   same-head re-enqueue after an ejection is spent only on a known
//!   infrastructure signature (runner lost, cancelled, timed out, HTTP 5xx,
//!   rate limit, download failure), never on a failure that merely passed on
//!   the head; and `invalid_merge_commit` is never re-enqueued on the same
//!   head (it is refused like `merge_conflict`).
//!
//! All three are read from the base branch's tracked `.shipyard/config.toml`
//! `[auto_merge]` table, never from a head, and each defaults **on** for a
//! base that has a merge queue and off otherwise:
//!
//! ```toml
//! [auto_merge]
//! generated_paths = ["test/ctest_script_inputs.json", "test/ctest_script_inputs/**"]
//! generated_path_batch_guard = true   # default: on when the base has a merge queue
//! red_check_outranks_pending = true   # default: on when the base has a merge queue
//! infra_only_same_head_retry = true   # default: on when the base has a merge queue
//! known_flaky_tests = ["ui-script-plugin-editor-au"]  # names or `*` globs
//! red_everywhere = "shadow"           # off | shadow (default) | enforce
//! flake_requeue = "shadow"            # off | shadow | apply (see `flake_requeue`)
//! unstable_advisory_checks = ["zizmor (report only)"]  # default: unset
//! mq_stall_recover = "off"            # off (default) | shadow, report only (see `mq_stall`)
//! adopt_bot_authors = ["dependabot"]  # default: none (see below)
//! structured_holds = "shadow"         # off | shadow (default) | enforce (see below)
//! ```
//!
//! `structured_holds` is not an ejection guard either. It says what the
//! steward does with a `shipyard:hold` label whose `shipyard-hold:` marker
//! names a condition that is now met: `shadow` reports `would_lift` or
//! `would_close` on the row, `enforce` lifts the hold or closes the pull
//! request, and `off` reads nothing. A value that does not parse keeps
//! `shadow` and is reported in [`EjectionGuards::structured_holds_error`].
//! See [`crate::structured_hold`] and `docs/structured-holds.md`.
//!
//! `red_everywhere` is not an ejection guard but lives in the same table: it
//! reports (and under `enforce` holds) pull requests that fail a required
//! check the same way as two or more others, a base-level cause.
//!
//! The batch guard needs `generated_paths`; with none listed it never defers.
//!
//! `unstable_advisory_checks` is not an ejection guard either. It matters only
//! on a base with no merge queue, where the steward merges an approved head
//! itself. GitHub's `UNSTABLE` merge state means only checks that are not
//! required are red or pending; the steward admits such a head only when
//! every one of those is named here (exact, case-sensitive name), so an unknown,
//! renamed or new check holds it. Unset, a value that is not an array of
//! non-empty strings, an `auto_merge` that is not a table, or a config that
//! cannot be read all leave the list unknown, and then only `CLEAN` is
//! admitted (see [`super::merge_state_wait`]).
//!
//! `adopt_bot_authors` is not an ejection guard either. It names GitHub App
//! bots (`dependabot`, `renovate`) whose pull requests the steward adopts
//! without a `steward-handoff`, and only at a head that is already
//! admissible: the approval context is a required check bound to an app,
//! every required check is green at that exact head, and nothing else holds
//! it (see [`super::classify_pr`]). A head that is not admissible stays
//! `Unmanaged`, so the steward never reruns, repairs or wakes an agent for
//! a bot's pull request. The admission itself needs an `Approved` exact-head
//! gate. Adoption is keyed on who opened the pull request, not who wrote its
//! head commit, so never list a shared identity such as `github-actions`,
//! which any workflow with `pull-requests: write` can open one as. Unset means none; a value that is not an array of
//! bot logins is ignored whole and reported in
//! [`EjectionGuards::adopt_bot_authors_error`].

use serde::Serialize;

/// The base config table the keys live in.
pub const CONFIG_TABLE: &str = "auto_merge";
/// Globs (`**` whole segments, `*` within a segment) naming generated paths.
pub const GENERATED_PATHS_KEY: &str = "generated_paths";
/// Switch for [`EjectionGuards::batch_guard`].
pub const BATCH_GUARD_KEY: &str = "generated_path_batch_guard";
/// Switch for [`EjectionGuards::red_outranks_pending`].
pub const RED_OUTRANKS_PENDING_KEY: &str = "red_check_outranks_pending";
/// Switch for [`EjectionGuards::infra_only_retry`].
pub const INFRA_ONLY_RETRY_KEY: &str = "infra_only_same_head_retry";
/// Test or check names (or `*` globs) whose failure earns the retry under
/// the discipline ([`EjectionGuards::known_flaky_tests`]).
pub const KNOWN_FLAKY_TESTS_KEY: &str = "known_flaky_tests";
/// The red-everywhere mode: `off`, `shadow` (default) or `enforce`.
pub const RED_EVERYWHERE_KEY: &str = "red_everywhere";
/// Checks that are not required and may be red or pending on an `UNSTABLE`
/// head the steward still merges ([`EjectionGuards::unstable_advisory_checks`]).
pub const UNSTABLE_ADVISORY_CHECKS_KEY: &str = "unstable_advisory_checks";
/// `[auto_merge]` key selecting [`EjectionGuards::repair_unstable_reds`].
pub const REPAIR_UNSTABLE_REDS_KEY: &str = "repair_unstable_reds";
/// `[auto_merge]` key naming the bots in [`EjectionGuards::adopt_bot_authors`].
pub const ADOPT_BOT_AUTHORS_KEY: &str = "adopt_bot_authors";

/// What the steward does when the same required check fails the same way on
/// many open pull requests (`[auto_merge] red_everywhere`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RedEverywhereMode {
    /// Nothing.
    Off,
    /// Report episodes and mark member rows. The default.
    #[default]
    Shadow,
    /// As shadow, and hold a member's unchanged head from the queue.
    Enforce,
}

impl RedEverywhereMode {
    /// Parse `off`, `shadow` or `enforce`; anything else is `None`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "off" => Some(Self::Off),
            "shadow" => Some(Self::Shadow),
            "enforce" => Some(Self::Enforce),
            _ => None,
        }
    }

    /// The config value.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shadow => "shadow",
            Self::Enforce => "enforce",
        }
    }
}

/// The ejection guards one base runs under.
///
/// [`Default`] is every guard off: what a library caller or a test that does
/// not ask for them gets. The steward builds its value with
/// [`Self::from_config`], whose defaults follow the merge queue.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each bool is one independent [auto_merge] switch read from the base config"
)]
pub struct EjectionGuards {
    /// Generated-path globs from the base config.
    pub generated_paths: Vec<String>,
    /// Defer an admission that shares a generated path with a queued entry.
    pub batch_guard: bool,
    /// A failed required check outranks a pending one in `blocked_on`.
    pub red_outranks_pending: bool,
    /// Spend the free same-head retry only on infrastructure signatures, and
    /// never re-enqueue an `invalid_merge_commit` head.
    pub infra_only_retry: bool,
    /// Known flaky tests or checks: under the discipline, an ejection whose
    /// failing steps name only these tests (or whose check is one), and whose
    /// check passed on the head, still earns the one same-head retry.
    pub known_flaky_tests: Vec<String>,
    /// What the steward does when the same required check fails the same way
    /// on many open pull requests (`[auto_merge] red_everywhere`). Shadow
    /// unless the base config says otherwise; an unknown value keeps shadow.
    pub red_everywhere: RedEverywhereMode,
    /// The base-poison admission hold and fix fast-track, from the base
    /// config's `[base_health]` table ([`crate::base_health::BasePoisonPolicy`]).
    pub base_poison: crate::base_health::BasePoisonPolicy,
    /// `[merge_queue] dequeue_doomed_groups`: whether the steward removes a
    /// queue entry whose merge group can never finish (every run done, a
    /// required context absent, and its producing run failed). `dry-run` on
    /// a merge-queue base unless the base config says otherwise; a value that
    /// does not parse keeps `dry-run` and is reported in
    /// [`Self::dequeue_doomed_groups_error`].
    pub dequeue_doomed_groups: crate::base_health::PoisonHold,
    /// Why `dequeue_doomed_groups` did not parse, when it did not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dequeue_doomed_groups_error: Option<String>,
    /// The flake class: re-enqueue once a head the same failing test
    /// ejected along with another pull request's
    /// ([`super::flake_requeue::FlakePolicy`]).
    pub flake_requeue: super::flake_requeue::FlakePolicy,
    /// What the steward reports when GitHub never gives the queue head's
    /// merge-group job a runner (`[auto_merge] mq_stall_recover`, default
    /// off; report only). See [`super::mq_stall`].
    pub mq_stall: super::mq_stall::MqStallPolicy,
    /// On a base with no merge queue, the checks that are not required and
    /// may be red or pending on a head GitHub reports `UNSTABLE` that the
    /// steward still merges (`[auto_merge] unstable_advisory_checks`). `None`
    /// (unset, malformed, or the config unreadable) admits only `CLEAN`. See
    /// [`super::merge_state_wait`].
    pub unstable_advisory_checks: Option<Vec<String>>,
    /// Why `unstable_advisory_checks` did not parse, when it did not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unstable_advisory_checks_error: Option<String>,
    /// On a base with no merge queue, whether an approved head GitHub holds
    /// `UNSTABLE` on a red check that is neither required nor advisory reads
    /// `unstable_failed:<checks>` for the repair lane instead of waiting on
    /// the coordinator (`[auto_merge] repair_unstable_reds`, default off).
    /// It routes; it never admits anything.
    pub repair_unstable_reds: bool,
    /// Checks that are not required but must not be red when a head is
    /// enqueued (`[auto_merge] must_not_be_red`, default none). See
    /// [`super::must_not_be_red`].
    pub must_not_be_red: super::must_not_be_red::MustNotBeRed,
    /// The base config's `[derived_files]` table: which drift reds
    /// `shipyard apply-derived` can fix ([`crate::apply_derived`]). The
    /// default is unconfigured, and then the steward never names the command.
    pub derived_files: crate::apply_derived::DerivedFilesConfig,
    /// GitHub App bot logins, normalized to the bare login (`dependabot`),
    /// whose admissible pull requests the steward adopts without a handoff
    /// (`[auto_merge] adopt_bot_authors`, default none).
    pub adopt_bot_authors: Vec<String>,
    /// Why `adopt_bot_authors` did not parse, when it did not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adopt_bot_authors_error: Option<String>,
    /// What the steward does with a structured hold whose condition is met
    /// (`[auto_merge] structured_holds`, default shadow). See
    /// [`crate::structured_hold`].
    pub structured_holds: crate::structured_hold::Mode,
    /// Why `structured_holds` did not parse, when it did not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured_holds_error: Option<String>,
    /// Why the base config could not be read, when it could not. The guards
    /// then keep their merge-queue defaults (on) with no generated paths.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_error: Option<String>,
    /// A host autonomy clamp forces `[queue.environment_requeue]` off for
    /// this pass, whatever the base says ([`crate::autonomy::clamp`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub environment_requeue_clamped: bool,
}

/// `[auto_merge] structured_holds`: the mode and, for a value that does not
/// parse, why (shadow is kept).
fn structured_holds_mode(section: &toml::Table) -> (crate::structured_hold::Mode, Option<String>) {
    let shadow = crate::structured_hold::Mode::Shadow;
    let Some(value) = section.get(crate::structured_hold::MODE_KEY) else {
        return (shadow, None);
    };
    match value.as_str().and_then(crate::structured_hold::Mode::parse) {
        Some(mode) => (mode, None),
        None => (
            shadow,
            Some(format!(
                "{CONFIG_TABLE}.{} must be \"off\", \"shadow\" or \"enforce\"; shadow is used",
                crate::structured_hold::MODE_KEY
            )),
        ),
    }
}

/// `[merge_queue]` key selecting [`EjectionGuards::dequeue_doomed_groups`].
pub const DEQUEUE_DOOMED_KEY: &str = "dequeue_doomed_groups";

impl EjectionGuards {
    /// The guards of a base with no config: on exactly when it has a merge
    /// queue.
    #[must_use]
    pub fn for_base(merge_queue: bool) -> Self {
        Self {
            generated_paths: Vec::new(),
            batch_guard: merge_queue,
            red_outranks_pending: merge_queue,
            infra_only_retry: merge_queue,
            known_flaky_tests: Vec::new(),
            red_everywhere: RedEverywhereMode::Shadow,
            base_poison: crate::base_health::BasePoisonPolicy::for_base(merge_queue),
            dequeue_doomed_groups: if merge_queue {
                crate::base_health::PoisonHold::DryRun
            } else {
                crate::base_health::PoisonHold::Off
            },
            dequeue_doomed_groups_error: None,
            flake_requeue: super::flake_requeue::FlakePolicy::for_base(merge_queue),
            mq_stall: super::mq_stall::MqStallPolicy::default(),
            unstable_advisory_checks: None,
            unstable_advisory_checks_error: None,
            repair_unstable_reds: false,
            must_not_be_red: super::must_not_be_red::MustNotBeRed::default(),
            derived_files: crate::apply_derived::DerivedFilesConfig::default(),
            adopt_bot_authors: Vec::new(),
            adopt_bot_authors_error: None,
            structured_holds: crate::structured_hold::Mode::Shadow,
            structured_holds_error: None,
            read_error: None,
            environment_requeue_clamped: false,
        }
    }

    /// The guards a parsed base config sets. An absent key keeps the
    /// merge-queue default; a key of the wrong type is ignored the same way.
    #[must_use]
    pub fn from_table(table: &toml::Table, merge_queue: bool) -> Self {
        let mut guards = Self::for_base(merge_queue);
        guards.base_poison = crate::base_health::BasePoisonPolicy::from_table(table, merge_queue);
        guards.flake_requeue = super::flake_requeue::FlakePolicy::from_table(table, merge_queue);
        guards.derived_files = crate::apply_derived::DerivedFilesConfig::from_table(table);
        if merge_queue {
            guards.mq_stall = super::mq_stall::MqStallPolicy::from_table(table);
        }
        if merge_queue {
            let value = table
                .get("merge_queue")
                .and_then(toml::Value::as_table)
                .and_then(|section| section.get(DEQUEUE_DOOMED_KEY))
                .and_then(toml::Value::as_str);
            match crate::base_health::PoisonHold::parse(value) {
                Ok(Some(mode)) => guards.dequeue_doomed_groups = mode,
                Ok(None) => {}
                Err(error) => {
                    guards.dequeue_doomed_groups_error = Some(error.replace(
                        crate::base_health::HOLD_CONFIG_KEY,
                        &format!("merge_queue.{DEQUEUE_DOOMED_KEY}"),
                    ));
                }
            }
        }
        let Some(section) = table.get(CONFIG_TABLE).and_then(toml::Value::as_table) else {
            return guards;
        };
        let flag = |key: &str, default: bool| {
            section
                .get(key)
                .and_then(toml::Value::as_bool)
                .unwrap_or(default)
        };
        if let Some(value) = section.get(UNSTABLE_ADVISORY_CHECKS_KEY) {
            guards.unstable_advisory_checks = parse_check_names(value);
            if guards.unstable_advisory_checks.is_none() {
                guards.unstable_advisory_checks_error = Some(format!(
                    "{CONFIG_TABLE}.{UNSTABLE_ADVISORY_CHECKS_KEY} must be an array of check \
                     names; only CLEAN heads are admitted"
                ));
            }
        }
        if let Some(value) = section.get(ADOPT_BOT_AUTHORS_KEY) {
            match parse_bot_logins(value) {
                Some(bots) => guards.adopt_bot_authors = bots,
                None => {
                    guards.adopt_bot_authors_error = Some(format!(
                        "{CONFIG_TABLE}.{ADOPT_BOT_AUTHORS_KEY} must be an array of bot logins \
                         such as \"dependabot\"; no bot pull request is adopted"
                    ));
                }
            }
        }
        (guards.structured_holds, guards.structured_holds_error) = structured_holds_mode(section);
        guards.must_not_be_red = super::must_not_be_red::MustNotBeRed::from_section(section);
        guards.batch_guard = flag(BATCH_GUARD_KEY, guards.batch_guard);
        guards.repair_unstable_reds = !merge_queue && flag(REPAIR_UNSTABLE_REDS_KEY, false);
        guards.red_outranks_pending = flag(RED_OUTRANKS_PENDING_KEY, guards.red_outranks_pending);
        guards.infra_only_retry = flag(INFRA_ONLY_RETRY_KEY, guards.infra_only_retry);
        if let Some(mode) = section
            .get(RED_EVERYWHERE_KEY)
            .and_then(toml::Value::as_str)
            .and_then(RedEverywhereMode::parse)
        {
            guards.red_everywhere = mode;
        }
        guards.known_flaky_tests = section
            .get(KNOWN_FLAKY_TESTS_KEY)
            .and_then(toml::Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .map(|name| name.trim().to_owned())
                    .filter(|name| !name.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        guards.generated_paths = section
            .get(GENERATED_PATHS_KEY)
            .and_then(toml::Value::as_array)
            .map(|paths| {
                paths
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .map(|path| path.trim().trim_start_matches("./").to_owned())
                    .filter(|path| !path.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        guards
    }

    /// Read the guards from `base`'s tracked `.shipyard/config.toml`.
    ///
    /// Never fails: a missing file is [`Self::for_base`], and an unreadable
    /// or unparsable one is [`Self::for_base`] with [`Self::read_error`] set.
    /// That leaves every guard on for a merge-queue base, but with no
    /// generated paths; the admission path's own approval read refuses an
    /// unreadable config before any enqueue
    /// ([`crate::head_approval::read_policy_required`]).
    ///
    /// The argv is the one every other base-config read uses, so a steward
    /// pass serves all of them from one GitHub call ([`crate::gh_pass`]).
    #[must_use]
    pub fn from_config(
        run_gh: &dyn Fn(&[String]) -> Result<String, String>,
        repo: &str,
        base: &str,
        merge_queue: bool,
    ) -> Self {
        Self::from_config_clamped(run_gh, repo, base, merge_queue, false)
    }

    /// [`Self::from_config`] under a host autonomy clamp when `clamped`: the
    /// mode's presets are dropped and every autonomous act is forced down
    /// ([`crate::autonomy::clamp_policies`]). Restrictions are untouched.
    #[must_use]
    pub fn from_config_clamped(
        run_gh: &dyn Fn(&[String]) -> Result<String, String>,
        repo: &str,
        base: &str,
        merge_queue: bool,
        clamped: bool,
    ) -> Self {
        let mut guards = Self::read_base(run_gh, repo, base, merge_queue, clamped);
        if clamped {
            crate::autonomy::clamp_policies(&mut guards, None);
        }
        guards
    }

    fn read_base(
        run_gh: &dyn Fn(&[String]) -> Result<String, String>,
        repo: &str,
        base: &str,
        merge_queue: bool,
        clamped: bool,
    ) -> Self {
        let raw = match run_gh(&[
            "api".to_owned(),
            "-H".to_owned(),
            "Accept: application/vnd.github.raw+json".to_owned(),
            format!("repos/{repo}/contents/.shipyard/config.toml?ref={base}"),
        ]) {
            Ok(raw) => raw,
            Err(detail) if detail.contains("404") || detail.contains("Not Found") => {
                return Self::for_base(merge_queue);
            }
            Err(detail) => {
                return Self {
                    read_error: Some(format!(".shipyard/config.toml on {base}: {detail}")),
                    ..Self::for_base(merge_queue)
                };
            }
        };
        match raw.parse::<toml::Table>() {
            // The base's `[autonomy]` mode expands into its presets first;
            // `off` (or no key) leaves the table as written.
            Ok(table) => Self::from_table(
                &crate::autonomy::expand_capped(&table, merge_queue, clamped),
                merge_queue,
            ),
            Err(error) => Self {
                read_error: Some(format!(
                    ".shipyard/config.toml on {base} does not parse: {error}"
                )),
                ..Self::for_base(merge_queue)
            },
        }
    }

    /// The paths in `changed` that match a configured generated path.
    #[must_use]
    pub fn generated_in<'a>(&self, changed: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        let mut hits = changed
            .into_iter()
            .filter(|path| {
                self.generated_paths
                    .iter()
                    .any(|glob| crate::head_approval::glob_match(glob, path))
            })
            .map(str::to_owned)
            .collect::<Vec<_>>();
        hits.sort();
        hits.dedup();
        hits
    }

    /// Whether the batch guard can defer anything on this base.
    #[must_use]
    pub fn batch_guard_active(&self) -> bool {
        self.batch_guard && !self.generated_paths.is_empty()
    }
}

/// A TOML array of non-empty check names, trimmed; `None` for any other
/// shape, so a malformed safety list is never read as an empty one.
pub(super) fn parse_check_names(value: &toml::Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|name| {
            name.as_str()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        })
        .collect()
}

/// A TOML array of GitHub App bot logins, each normalized to its bare login:
/// `dependabot`, `dependabot[bot]` and `app/dependabot` all name the same
/// App. `None` for any other shape or any entry that is not a login, so one
/// malformed entry never adopts on behalf of a list nobody wrote.
fn parse_bot_logins(value: &toml::Value) -> Option<Vec<String>> {
    let mut bots = value
        .as_array()?
        .iter()
        .map(|entry| normalize_bot_login(entry.as_str()?))
        .collect::<Option<Vec<_>>>()?;
    bots.sort();
    bots.dedup();
    Some(bots)
}

fn normalize_bot_login(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let login = trimmed.strip_prefix("app/").unwrap_or(trimmed);
    let login = login.strip_suffix("[bot]").unwrap_or(login);
    let valid = !login.is_empty()
        && !login.starts_with('-')
        && login
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-');
    valid.then(|| login.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PULP: &str = r#"
[auto_merge]
generated_paths = [
  "test/ctest_script_inputs.json",
  "test/ctest_script_inputs/**",
  "docs/status/agent-capability-surface.json",
  "tools/scripts/agent_capability_manifest.py",
  "tools/scripts/agent_capability_catalog_*.py",
  "tools/agent-capabilities/contract-history.json",
  "docs/status/consumption-profiles.json",
]
"#;

    fn table(raw: &str) -> toml::Table {
        raw.parse().expect("toml")
    }

    #[test]
    fn guards_default_on_only_for_a_merge_queue_base() {
        let queued = EjectionGuards::from_table(&toml::Table::new(), true);
        assert!(queued.batch_guard && queued.red_outranks_pending && queued.infra_only_retry);
        assert!(
            !queued.batch_guard_active(),
            "no generated paths, nothing to guard"
        );
        let direct = EjectionGuards::from_table(&toml::Table::new(), false);
        assert!(!direct.batch_guard && !direct.red_outranks_pending && !direct.infra_only_retry);
        // Default is every guard off; the steward's base default reads
        // structured holds in shadow.
        assert_eq!(
            EjectionGuards {
                structured_holds: crate::structured_hold::Mode::Shadow,
                ..EjectionGuards::default()
            },
            EjectionGuards::for_base(false)
        );
    }

    #[test]
    fn structured_holds_default_to_shadow_and_parse_the_three_modes() {
        use crate::structured_hold::Mode;
        assert_eq!(EjectionGuards::default().structured_holds, Mode::Off);
        for merge_queue in [false, true] {
            let unset = EjectionGuards::from_table(&toml::Table::new(), merge_queue);
            assert_eq!(unset.structured_holds, Mode::Shadow);
            for (raw, mode) in [
                ("off", Mode::Off),
                ("shadow", Mode::Shadow),
                ("enforce", Mode::Enforce),
            ] {
                let guards = EjectionGuards::from_table(
                    &table(&format!("[auto_merge]\nstructured_holds = \"{raw}\"\n")),
                    merge_queue,
                );
                assert_eq!(guards.structured_holds, mode);
                assert!(guards.structured_holds_error.is_none());
            }
            let bad = EjectionGuards::from_table(
                &table("[auto_merge]\nstructured_holds = \"apply\"\n"),
                merge_queue,
            );
            assert_eq!(bad.structured_holds, Mode::Shadow);
            assert!(bad.structured_holds_error.is_some());
        }
    }

    #[test]
    fn unstable_advisory_checks_are_unknown_unless_a_valid_list_is_set() {
        for merge_queue in [false, true] {
            for raw in [
                "",
                "[auto_merge]\n",
                "auto_merge = \"x\"\n",
                "[[auto_merge]]\nunstable_advisory_checks = [\"a\"]\n",
            ] {
                assert_eq!(
                    EjectionGuards::from_table(&table(raw), merge_queue).unstable_advisory_checks,
                    None,
                    "{raw:?}"
                );
            }
        }
        let listed = EjectionGuards::from_table(
            &table(
                "[auto_merge]\nunstable_advisory_checks = [\" zizmor (report only) \", \"lint\"]\n",
            ),
            false,
        );
        assert_eq!(
            listed.unstable_advisory_checks,
            Some(vec!["zizmor (report only)".to_owned(), "lint".to_owned()])
        );
        assert!(listed.unstable_advisory_checks_error.is_none());
        assert_eq!(
            EjectionGuards::from_table(
                &table("[auto_merge]\nunstable_advisory_checks = []\n"),
                false
            )
            .unstable_advisory_checks,
            Some(Vec::new())
        );
        for malformed in [
            "unstable_advisory_checks = \"zizmor\"",
            "unstable_advisory_checks = [\"zizmor\", 3]",
            "unstable_advisory_checks = [\"\"]",
            "unstable_advisory_checks = true",
        ] {
            let guards =
                EjectionGuards::from_table(&table(&format!("[auto_merge]\n{malformed}\n")), false);
            assert_eq!(guards.unstable_advisory_checks, None, "{malformed}");
            assert!(
                guards.unstable_advisory_checks_error.is_some(),
                "{malformed}"
            );
        }
    }

    /// The rule-only Shipyard base config does not opt into advisory checks.
    #[test]
    fn shipyards_config_does_not_enable_advisory_checks() {
        let raw = include_str!("../../.shipyard/config.toml");
        let guards = EjectionGuards::from_table(&table(raw), false);
        assert_eq!(guards.unstable_advisory_checks, None);
        assert!(guards.unstable_advisory_checks_error.is_none());
    }

    #[test]
    fn no_config_read_outcome_but_a_valid_list_makes_the_list_known() {
        let listed = "[auto_merge]\nunstable_advisory_checks = [\"zizmor\"]\n";
        let ok = |_: &[String]| Ok(listed.to_owned());
        assert_eq!(
            EjectionGuards::from_config(&ok, "o/r", "main", false).unstable_advisory_checks,
            Some(vec!["zizmor".to_owned()])
        );
        let outcomes: [Result<String, String>; 4] = [
            Err("HTTP 502: <html>404 Not Found upstream</html>".to_owned()),
            Err("HTTP 404: Not Found".to_owned()),
            Err("timed out".to_owned()),
            Ok("not = [toml".to_owned()),
        ];
        for outcome in outcomes {
            let read = |_: &[String]| outcome.clone();
            assert_eq!(
                EjectionGuards::from_config(&read, "o/r", "main", false).unstable_advisory_checks,
                None,
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn each_guard_has_its_own_switch() {
        let guards = EjectionGuards::from_table(
            &table(
                "[auto_merge]\ngenerated_path_batch_guard = false\n\
                 red_check_outranks_pending = false\ninfra_only_same_head_retry = false\n",
            ),
            true,
        );
        assert!(!guards.batch_guard && !guards.red_outranks_pending && !guards.infra_only_retry);
        // A repository without a queue can opt in explicitly.
        let opted = EjectionGuards::from_table(
            &table("[auto_merge]\ninfra_only_same_head_retry = true\n"),
            false,
        );
        assert!(opted.infra_only_retry && !opted.batch_guard);
    }

    #[test]
    fn pulp_generated_paths_match_the_hot_files_from_the_report() {
        let guards = EjectionGuards::from_table(&table(PULP), true);
        assert!(guards.batch_guard_active());
        let hits = guards.generated_in([
            "test/ctest_script_inputs.json",
            "test/ctest_script_inputs/shard_07.json",
            "tools/scripts/agent_capability_catalog_dsp.py",
            "docs/status/consumption-profiles.json",
            "core/view/src/widgets.cpp",
            "tools/scripts/agent_capability_manifest_test.py",
            "test/ctest_script_inputs.jsonl",
        ]);
        assert_eq!(
            hits,
            vec![
                "docs/status/consumption-profiles.json",
                "test/ctest_script_inputs.json",
                "test/ctest_script_inputs/shard_07.json",
                "tools/scripts/agent_capability_catalog_dsp.py",
            ]
        );
    }

    #[test]
    fn known_flaky_tests_are_read_from_the_base_config() {
        let guards = EjectionGuards::from_table(
            &table(
                "[auto_merge]\nknown_flaky_tests = [\"ui-script-plugin-editor-au\", \" \", \"a public WaveNet node runs its GPU path*\"]\n",
            ),
            true,
        );
        assert_eq!(
            guards.known_flaky_tests,
            vec![
                "ui-script-plugin-editor-au".to_owned(),
                "a public WaveNet node runs its GPU path*".to_owned()
            ]
        );
        assert!(EjectionGuards::for_base(true).known_flaky_tests.is_empty());
    }

    #[test]
    fn an_unreadable_config_keeps_the_queue_defaults_and_says_why() {
        let failing = |_: &[String]| Err("HTTP 502: Bad Gateway".to_owned());
        let guards = EjectionGuards::from_config(&failing, "o/r", "main", true);
        assert!(guards.infra_only_retry && guards.red_outranks_pending);
        assert!(
            guards
                .read_error
                .as_deref()
                .is_some_and(|e| e.contains("502"))
        );
        let missing = |_: &[String]| Err("HTTP 404: Not Found".to_owned());
        let guards = EjectionGuards::from_config(&missing, "o/r", "main", true);
        assert_eq!(guards, EjectionGuards::for_base(true));
        let served = |args: &[String]| {
            assert!(args[3].ends_with("contents/.shipyard/config.toml?ref=main"));
            Ok(PULP.to_owned())
        };
        let guards = EjectionGuards::from_config(&served, "o/r", "main", true);
        assert_eq!(guards.generated_paths.len(), 7);
    }

    #[test]
    fn adopt_bot_authors_is_empty_unless_a_valid_list_is_set() {
        for raw in ["", "[auto_merge]\n", "auto_merge = \"x\"\n"] {
            let guards = EjectionGuards::from_table(&table(raw), false);
            assert!(guards.adopt_bot_authors.is_empty(), "{raw:?}");
            assert!(guards.adopt_bot_authors_error.is_none(), "{raw:?}");
        }
        let listed = EjectionGuards::from_table(
            &table(
                "[auto_merge]\nadopt_bot_authors = [\" Dependabot \", \"renovate[bot]\", \"app/dependabot\"]\n",
            ),
            false,
        );
        assert_eq!(
            listed.adopt_bot_authors,
            vec!["dependabot".to_owned(), "renovate".to_owned()]
        );
        assert!(listed.adopt_bot_authors_error.is_none());
        // One bad entry voids the whole list rather than adopting part of it.
        for raw in [
            "[auto_merge]\nadopt_bot_authors = \"dependabot\"\n",
            "[auto_merge]\nadopt_bot_authors = [\"dependabot\", 7]\n",
            "[auto_merge]\nadopt_bot_authors = [\"dependabot\", \"\"]\n",
            "[auto_merge]\nadopt_bot_authors = [\"dependabot\", \"evil/../x\"]\n",
            "[auto_merge]\nadopt_bot_authors = [\"dependabot\", \"*\"]\n",
        ] {
            let guards = EjectionGuards::from_table(&table(raw), false);
            assert!(guards.adopt_bot_authors.is_empty(), "{raw:?}");
            assert!(guards.adopt_bot_authors_error.is_some(), "{raw:?}");
        }
    }

    #[test]
    fn adopt_bot_authors_is_read_from_the_base_and_lost_when_unreadable() {
        let asked = std::cell::RefCell::new(Vec::new());
        let served = |argv: &[String]| {
            asked.borrow_mut().push(argv.join(" "));
            Ok("[auto_merge]\nadopt_bot_authors = [\"dependabot\"]\n".to_owned())
        };
        let guards = EjectionGuards::from_config(&served, "o/r", "main", false);
        assert_eq!(guards.adopt_bot_authors, vec!["dependabot".to_owned()]);
        assert!(
            asked
                .borrow()
                .iter()
                .all(|argv| argv.contains("contents/.shipyard/config.toml?ref=main")),
            "the list comes from the base ref only: {:?}",
            asked.borrow()
        );
        let failing = |_: &[String]| Err("HTTP 502: Bad Gateway".to_owned());
        assert!(
            EjectionGuards::from_config(&failing, "o/r", "main", false)
                .adopt_bot_authors
                .is_empty()
        );
        let malformed = |_: &[String]| Ok("[auto_merge\nadopt_bot_authors = [".to_owned());
        assert!(
            EjectionGuards::from_config(&malformed, "o/r", "main", false)
                .adopt_bot_authors
                .is_empty()
        );
    }
}
