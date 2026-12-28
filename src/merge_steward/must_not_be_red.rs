//! Checks that are not required but must not be red when the steward enqueues
//! a head (`[auto_merge] must_not_be_red`, default none).
//!
//! A path-filtered check cannot be a required check: on a pull request its
//! filter does not match it never reports, and a required check that never
//! reports blocks the pull request for good. So such a check stays optional,
//! and an optional red is easy to overlook: a head it had already shown to be
//! broken enters the merge queue, fails there, and takes the entries built on
//! it along. A base names these checks here instead.
//!
//! For each named check the newest observation on the exact head decides:
//!
//! * no observation: no effect, since the path filter did not match;
//! * success, neutral or skipped: no effect, so a passing rerun clears a red;
//! * a failure: the head is not enqueued and goes to the repair lane. It stays
//!   red until a rerun has passed: one that is queued, running or cancelled
//!   has no result yet;
//! * anything else (queued, running, cancelled) with no failure before it: the
//!   head waits, up to `must_not_be_red_wait_minutes`. After that it is
//!   enqueued and the mutation says so, so a runner that never comes cannot
//!   stop the queue.
//!
//! GitHub lists only the latest attempt of a job, so a failure that was rerun
//! in the same workflow run is not among the checks judged here. The steward
//! reads the earlier attempts before it lets a wait run out.
//!
//! This only ever holds a head back or lets it go on to the ordinary
//! admission. It decides nothing about required checks or approval.

use super::{StewardCheck, StewardPullRequest, check_is_green, latest_observation};

/// `[auto_merge]` key naming the checks.
pub const CHECKS_KEY: &str = "must_not_be_red";
/// `[auto_merge]` key for how long an unfinished named check holds a head.
pub const WAIT_KEY: &str = "must_not_be_red_wait_minutes";
/// Default for [`WAIT_KEY`].
pub const DEFAULT_WAIT_MINUTES: u32 = 30;
/// Largest accepted [`WAIT_KEY`]: one day.
pub const MAX_WAIT_MINUTES: u32 = 24 * 60;

/// The setting of one base.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct MustNotBeRed {
    /// Check names, compared exactly after trimming.
    pub checks: Vec<String>,
    /// Minutes an unfinished named check holds a head.
    pub wait_minutes: u32,
    /// The list did not parse, so which checks matter is unknown: a caller
    /// must refuse the head, never read this as "no check is named".
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub checks_unreadable: bool,
    /// Why the setting did not parse, when it did not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Default for MustNotBeRed {
    fn default() -> Self {
        Self {
            checks: Vec::new(),
            wait_minutes: DEFAULT_WAIT_MINUTES,
            checks_unreadable: false,
            error: None,
        }
    }
}

impl MustNotBeRed {
    /// Read the setting from the base's `[auto_merge]` table. A list that
    /// does not parse sets [`Self::checks_unreadable`] and [`Self::error`]; a
    /// wait that does not parse keeps the default and sets only the error.
    #[must_use]
    pub fn from_section(section: &toml::Table) -> Self {
        let mut setting = Self::default();
        let mut errors = Vec::new();
        if let Some(value) = section.get(CHECKS_KEY) {
            if let Some(checks) = super::ejection_guards::parse_check_names(value) {
                setting.checks = checks;
            } else {
                setting.checks_unreadable = true;
                errors.push(format!(
                    "auto_merge.{CHECKS_KEY} must be an array of check names; nothing is enqueued \
                     until it is"
                ));
            }
        }
        if let Some(value) = section.get(WAIT_KEY) {
            match value
                .as_integer()
                .and_then(|minutes| u32::try_from(minutes).ok())
                .filter(|minutes| (1..=MAX_WAIT_MINUTES).contains(minutes))
            {
                Some(minutes) => setting.wait_minutes = minutes,
                None => errors.push(format!(
                    "auto_merge.{WAIT_KEY} must be a whole number from 1 to {MAX_WAIT_MINUTES}; \
                     {DEFAULT_WAIT_MINUTES} is used"
                )),
            }
        }
        if !errors.is_empty() {
            setting.error = Some(errors.join("; "));
        }
        setting
    }
}

/// One named check as last observed on the head.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NamedCheck {
    /// The check or status context name.
    pub name: String,
    /// The observation's id; a rerun has a new one.
    pub check_id: Option<u64>,
    /// The workflow run, for a link.
    pub run_id: Option<u64>,
    /// When GitHub last timed the observation.
    pub observed_at: Option<String>,
}

impl NamedCheck {
    fn new(name: &str, check: &StewardCheck) -> Self {
        Self {
            name: name.to_owned(),
            check_id: check.check_id,
            run_id: check.run_id,
            observed_at: check.observed_at.clone(),
        }
    }

    /// The name, with the run it was read from when there is one.
    #[must_use]
    pub fn describe(&self) -> String {
        self.run_id.map_or_else(
            || self.name.clone(),
            |run| format!("{} (run {run})", self.name),
        )
    }

    /// The name, with the job or run link when the observation has one.
    #[must_use]
    pub fn link(&self, repo: &str) -> String {
        match (self.run_id, self.check_id) {
            (Some(run), Some(job)) => format!(
                "{} (https://github.com/{repo}/actions/runs/{run}/job/{job})",
                self.name
            ),
            (Some(run), None) => format!(
                "{} (https://github.com/{repo}/actions/runs/{run})",
                self.name
            ),
            _ => self.name.clone(),
        }
    }
}

/// What the named checks say about one head.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Judgement {
    /// Named checks whose newest result is a failure.
    pub red: Vec<NamedCheck>,
    /// Named checks with a newest observation that is neither a pass nor a
    /// failure, and no failure as their newest result.
    pub unfinished: Vec<NamedCheck>,
}

/// Whether a check or job ended in a failure.
#[must_use]
pub fn is_failure(status: &str, conclusion: Option<&str>) -> bool {
    status.eq_ignore_ascii_case("COMPLETED")
        && matches!(
            conclusion.unwrap_or_default().to_ascii_uppercase().as_str(),
            "FAILURE" | "TIMED_OUT" | "ERROR" | "ACTION_REQUIRED" | "STARTUP_FAILURE"
        )
}

/// Judge every named check on `pr`'s head. Pure.
#[must_use]
pub fn judge(pr: &StewardPullRequest, setting: &MustNotBeRed) -> Judgement {
    let mut names = setting
        .checks
        .iter()
        .map(|name| name.trim())
        .collect::<Vec<_>>();
    names.sort_unstable();
    names.dedup();
    let mut judgement = Judgement::default();
    for name in names {
        let observed = || pr.checks.iter().filter(|check| check.name.trim() == name);
        let failed = |check: &StewardCheck| is_failure(&check.status, check.conclusion.as_deref());
        let Some(newest) = latest_observation(observed()) else {
            continue;
        };
        if check_is_green(newest) {
            continue;
        }
        let result =
            latest_observation(observed().filter(|check| failed(check) || check_is_green(check)));
        match result.filter(|check| failed(check)) {
            Some(red) => judgement.red.push(NamedCheck::new(name, red)),
            None => judgement.unfinished.push(NamedCheck::new(name, newest)),
        }
    }
    judgement
}

#[cfg(test)]
mod tests {
    use super::super::ejection_guards::EjectionGuards;
    use super::*;

    #[test]
    fn the_setting_is_read_from_the_base_branch() {
        let asked = std::cell::RefCell::new(Vec::new());
        let guards = EjectionGuards::from_config(
            &|argv| {
                asked.borrow_mut().push(argv.join(" "));
                Ok("[auto_merge]\nmust_not_be_red = [\" web \", \"ios\"]\n\
                    must_not_be_red_wait_minutes = 12\n"
                    .to_owned())
            },
            "o/r",
            "main",
            true,
        );
        assert_eq!(guards.must_not_be_red.checks, ["web", "ios"]);
        assert_eq!(guards.must_not_be_red.wait_minutes, 12);
        assert_eq!(guards.must_not_be_red.error, None);
        assert_eq!(asked.borrow().len(), 1);
        assert!(asked.borrow()[0].ends_with("contents/.shipyard/config.toml?ref=main"));
    }

    #[test]
    fn the_newest_run_of_a_named_check_decides() {
        let check = |name: &str, id: u64, status: &str, conclusion: Option<&str>| StewardCheck {
            name: name.to_owned(),
            source: crate::merge_steward::StewardCheckSource::CheckRun,
            app_id: None,
            status: status.to_owned(),
            conclusion: conclusion.map(str::to_owned),
            run_id: Some(5),
            observed_at: None,
            check_id: Some(id),
            description: None,
        };
        let failed = check("web", 1, "COMPLETED", Some("FAILURE"));
        let named = |checks: Vec<StewardCheck>| {
            let pr = StewardPullRequest {
                number: 1,
                changed_files: None,
                commit_count: None,
                head_sha: "a".repeat(40),
                author: None,
                head_branch: "feature".to_owned(),
                draft: false,
                merge_state: "CLEAN".to_owned(),
                auto_merge_active: false,
                queue_position: None,
                labels: Vec::new(),
                checks,
                created_at: None,
                cross_repository: None,
            };
            let setting = MustNotBeRed {
                checks: vec!["web".to_owned(), "ios".to_owned()],
                ..MustNotBeRed::default()
            };
            let ids = |checks: Vec<NamedCheck>| {
                checks
                    .into_iter()
                    .filter_map(|check| check.check_id)
                    .collect::<Vec<_>>()
            };
            let judgement = judge(&pr, &setting);
            (ids(judgement.red), ids(judgement.unfinished))
        };
        assert_eq!(named(vec![]), (vec![], vec![]));
        assert_eq!(named(vec![failed.clone()]), (vec![1], vec![]));
        let cancelled = check("web", 1, "COMPLETED", Some("CANCELLED"));
        assert_eq!(named(vec![cancelled]), (vec![], vec![1]));
        // Not named: no effect.
        let other = check("other", 3, "COMPLETED", Some("FAILURE"));
        assert_eq!(named(vec![other]), (vec![], vec![]));
        for (status, conclusion, want) in [
            ("COMPLETED", Some("SUCCESS"), (vec![], vec![])),
            ("COMPLETED", Some("SKIPPED"), (vec![], vec![])),
            // A cancelled rerun gives no result, so the failure stands.
            ("COMPLETED", Some("CANCELLED"), (vec![1], vec![])),
            // Nor does one that has not finished.
            ("QUEUED", None, (vec![1], vec![])),
            ("IN_PROGRESS", None, (vec![1], vec![])),
            ("COMPLETED", Some("TIMED_OUT"), (vec![2], vec![])),
        ] {
            // A rerun is a newer observation of the same name.
            let rerun = check("web", 2, status, conclusion);
            assert_eq!(
                named(vec![rerun, failed.clone()]),
                want,
                "{status} {conclusion:?}"
            );
        }
        // A failure that a pass has cleared does not come back with a rerun.
        let passed = check("web", 2, "COMPLETED", Some("SUCCESS"));
        let again = check("web", 3, "QUEUED", None);
        assert_eq!(named(vec![again, passed, failed]), (vec![], vec![3]));
    }

    #[test]
    fn a_setting_that_does_not_parse_is_named_and_never_guessed() {
        let read =
            |text: &str| MustNotBeRed::from_section(&text.parse::<toml::Table>().expect("section"));
        assert_eq!(read(""), MustNotBeRed::default());
        for list in ["\"web\"", "[\"web\", 3]", "[\"\"]", "true"] {
            let setting = read(&format!("must_not_be_red = {list}"));
            assert!(setting.checks.is_empty(), "{list}");
            assert!(setting.checks_unreadable, "{list}");
            assert!(
                setting
                    .error
                    .is_some_and(|error| error.contains(CHECKS_KEY)),
                "{list}"
            );
        }
        for wait in ["0", "-5", "1441", "\"30\"", "1.5"] {
            let setting = read(&format!("must_not_be_red = [\"web\"]\n{WAIT_KEY} = {wait}"));
            assert_eq!(setting.checks, ["web"], "{wait}");
            assert!(!setting.checks_unreadable, "{wait}");
            assert_eq!(setting.wait_minutes, DEFAULT_WAIT_MINUTES, "{wait}");
            assert!(
                setting.error.is_some_and(|error| error.contains(WAIT_KEY)),
                "{wait}"
            );
        }
    }
}
