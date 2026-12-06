//! Admission brake for repeated merge-group failures.
//!
//! This policy consumes only GitHub-owned identities: required check names,
//! check conclusions, merge-group refs and PR numbers.  It deliberately has
//! no field for logs, job output, or a test name supplied by a pull request.

#![allow(missing_docs)]

use std::collections::BTreeSet;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

/// The configuration mode for the queue brake.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Off,
    Shadow,
    Apply,
}

impl Mode {
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "off" => Some(Self::Off),
            "shadow" => Some(Self::Shadow),
            "apply" => Some(Self::Apply),
            _ => None,
        }
    }
}

/// Parse `[auto_merge.queue_brake] mode`, defaulting to off.
#[must_use]
pub fn mode_from_table(table: &toml::Table) -> Mode {
    table
        .get("auto_merge")
        .and_then(toml::Value::as_table)
        .and_then(|section| section.get("queue_brake"))
        .and_then(toml::Value::as_table)
        .and_then(|section| section.get("mode"))
        .and_then(toml::Value::as_str)
        .and_then(Mode::parse)
        .unwrap_or_default()
}

/// A completed merge group, identified without inspecting its jobs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FailedGroup {
    pub pr_number: u64,
    pub merge_group_ref: String,
    pub required_check: String,
    pub concluded_at: DateTime<Utc>,
}

/// Durable engagement state. `engagement_id` is stable for release-marker
/// fencing and changes on every new engagement.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub engagement_id: u64,
    pub required_check: String,
    pub groups: Vec<FailedGroup>,
    pub engaged_at: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Observation {
    Ignored,
    Recorded,
    Engaged,
    Released,
}

/// Admission result. `would_*` is used in shadow mode and never authorizes a
/// mutation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Allowed,
    Held,
    WouldHold,
    WouldRefuseReadmit,
    RefuseReadmit,
}

impl State {
    /// Observe a failed required check. A second distinct PR in the 60-minute
    /// window engages the brake; repeated groups for one PR do not.
    pub fn observe_failure(
        &mut self,
        required_checks: &BTreeSet<String>,
        failure: FailedGroup,
        next_id: u64,
    ) -> Observation {
        if !required_checks.contains(&failure.required_check) || failure.merge_group_ref.is_empty()
        {
            return Observation::Ignored;
        }
        if let Some(current) = self
            .groups
            .iter_mut()
            .find(|group| group.pr_number == failure.pr_number)
        {
            if current.merge_group_ref == failure.merge_group_ref {
                return Observation::Ignored;
            }
            current.merge_group_ref = failure.merge_group_ref;
            current.concluded_at = failure.concluded_at;
            return Observation::Recorded;
        }
        if self.groups.is_empty() || self.required_check != failure.required_check {
            self.required_check.clone_from(&failure.required_check);
            self.groups.clear();
        }
        self.groups.push(failure.clone());
        self.groups.retain(|group| {
            failure
                .concluded_at
                .signed_duration_since(group.concluded_at)
                <= Duration::minutes(60)
                && group.concluded_at <= failure.concluded_at
        });
        let distinct = self
            .groups
            .iter()
            .map(|group| group.pr_number)
            .collect::<BTreeSet<_>>();
        if distinct.len() >= 2 {
            self.engagement_id = next_id;
            self.engaged_at = failure.concluded_at;
            return Observation::Engaged;
        }
        Observation::Recorded
    }

    #[must_use]
    pub fn release_success(&mut self, required_check: &str, concluded_at: DateTime<Utc>) -> bool {
        if self.groups.is_empty()
            || self.required_check != required_check
            || concluded_at < self.engaged_at
        {
            return false;
        }
        self.groups.clear();
        true
    }

    #[must_use]
    pub fn release_marker(&mut self, engagement_id: u64, marker: &str) -> bool {
        if self.groups.is_empty() || engagement_id != self.engagement_id {
            return false;
        }
        if marker.trim() != engagement_id.to_string() {
            return false;
        }
        self.groups.clear();
        true
    }

    #[must_use]
    pub fn engaged(&self) -> bool {
        // One failed group is only a record; the brake needs two distinct
        // pull requests' groups.
        self.groups
            .iter()
            .map(|group| group.pr_number)
            .collect::<BTreeSet<_>>()
            .len()
            >= 2
    }

    /// Decide admission. The caller supplies the steward's authoritative
    /// compare result; no branch text or job output is accepted here.
    #[must_use]
    pub fn admission(
        &self,
        mode: Mode,
        pr_number: u64,
        previous_ejected_head: bool,
        compare_is_merge_only: bool,
    ) -> Admission {
        if !self.engaged() || mode == Mode::Off {
            return Admission::Allowed;
        }
        if previous_ejected_head && compare_is_merge_only {
            return match mode {
                Mode::Shadow => Admission::WouldRefuseReadmit,
                Mode::Apply => Admission::RefuseReadmit,
                Mode::Off => Admission::Allowed,
            };
        }
        let _ = pr_number;
        match mode {
            Mode::Shadow => Admission::WouldHold,
            Mode::Apply => Admission::Held,
            Mode::Off => Admission::Allowed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(pr: u64, check: &str, minute: i64) -> FailedGroup {
        FailedGroup {
            pr_number: pr,
            merge_group_ref: format!("refs/heads/gh-readonly-queue/main/pr-{pr}-{minute}"),
            required_check: check.to_owned(),
            concluded_at: DateTime::parse_from_rfc3339("2026-12-05T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
                + Duration::minutes(minute),
        }
    }

    fn required() -> BTreeSet<String> {
        ["macos".to_owned()].into_iter().collect()
    }

    #[test]
    fn two_distinct_groups_same_required_check_engage_within_hour() {
        let mut state = State {
            engagement_id: 0,
            required_check: String::new(),
            groups: vec![],
            engaged_at: DateTime::UNIX_EPOCH,
        };
        assert_eq!(
            state.observe_failure(&required(), group(1, "macos", 1), 7),
            Observation::Recorded
        );
        assert_eq!(
            state.observe_failure(&required(), group(2, "macos", 30), 7),
            Observation::Engaged
        );
        assert!(state.engaged());
    }

    #[test]
    fn one_group_different_check_or_sixty_one_minutes_does_not_engage() {
        let mut state = State {
            engagement_id: 0,
            required_check: String::new(),
            groups: vec![],
            engaged_at: DateTime::UNIX_EPOCH,
        };
        state.observe_failure(&required(), group(1, "macos", 1), 1);
        assert_ne!(
            state.observe_failure(&required(), group(2, "linux", 2), 2),
            Observation::Engaged
        );
        let mut later = State {
            engagement_id: 0,
            required_check: String::new(),
            groups: vec![],
            engaged_at: DateTime::UNIX_EPOCH,
        };
        later.observe_failure(&required(), group(1, "macos", 1), 1);
        assert_ne!(
            later.observe_failure(&required(), group(2, "macos", 62), 2),
            Observation::Engaged
        );
    }

    #[test]
    fn non_required_checks_and_duplicate_group_are_ignored() {
        let mut state = State {
            engagement_id: 0,
            required_check: String::new(),
            groups: vec![],
            engaged_at: DateTime::UNIX_EPOCH,
        };
        assert_eq!(
            state.observe_failure(&required(), group(1, "tests", 1), 1),
            Observation::Ignored
        );
        assert_eq!(
            state.observe_failure(&required(), group(1, "macos", 1), 1),
            Observation::Recorded
        );
        assert_eq!(
            state.observe_failure(&required(), group(1, "macos", 1), 2),
            Observation::Ignored
        );
    }

    #[test]
    fn engaged_brake_holds_admission_and_refuses_merge_only_readmit() {
        let state = State {
            engagement_id: 9,
            required_check: "macos".into(),
            groups: vec![group(1, "macos", 1), group(2, "macos", 2)],
            engaged_at: group(1, "macos", 1).concluded_at,
        };
        assert_eq!(
            state.admission(Mode::Apply, 3, false, false),
            Admission::Held
        );
        assert_eq!(
            state.admission(Mode::Apply, 1, true, true),
            Admission::RefuseReadmit
        );
        assert_eq!(
            state.admission(Mode::Apply, 1, true, false),
            Admission::Held
        );
        assert_eq!(
            state.admission(Mode::Shadow, 3, false, false),
            Admission::WouldHold
        );
        assert_eq!(
            state.admission(Mode::Shadow, 1, true, true),
            Admission::WouldRefuseReadmit
        );
    }

    #[test]
    fn success_and_exact_lead_marker_release_but_stale_marker_does_not() {
        let mut state = State {
            engagement_id: 9,
            required_check: "macos".into(),
            groups: vec![group(1, "macos", 1), group(2, "macos", 2)],
            engaged_at: group(2, "macos", 2).concluded_at,
        };
        assert!(!state.release_marker(8, "8"));
        assert!(state.engaged());
        assert!(state.release_marker(9, "9"));
        assert!(!state.engaged());
        state.groups = vec![group(1, "macos", 1), group(2, "macos", 2)];
        assert!(state.release_success("macos", group(3, "macos", 3).concluded_at));
    }

    #[test]
    fn config_mode_defaults_off_and_accepts_modes() {
        assert_eq!(mode_from_table(&toml::Table::new()), Mode::Off);
        let table: toml::Table = "[auto_merge.queue_brake]\nmode=\"shadow\"".parse().unwrap();
        assert_eq!(mode_from_table(&table), Mode::Shadow);
    }
}
