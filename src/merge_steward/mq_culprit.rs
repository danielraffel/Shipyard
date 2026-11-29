//! The merge-queue culprit hold: what the steward does when one pull request
//! is the cause of several failed merge groups.
//!
//! A merge-queue entry is stacked on every entry ahead of it, so one broken
//! head fails its own merge group and every group built on top of it. After
//! the queue ejects it, a merge of the base gives it a new head SHA, and the
//! same-head re-enqueue refusal no longer recognises it: on 2026-11-29
//! Generous-Corp/vellum#792 failed four merge groups in a row on
//! `vellum.mirror-install-consumer`, and after each ejection a merge of
//! `origin/main` made it look new again. The steward's `mq_culprit` module
//! names such a pull request from the failed groups' membership and holds it
//! until its own diff changes.
//!
//! Read from the base branch's `.shipyard/config.toml`, never a head:
//!
//! ```toml
//! [auto_merge]
//! mq_culprit_hold = "off"   # off (default) | shadow | apply
//! ```
//!
//! `off` makes no reads. `shadow` attributes and reports (`would_hold`) and
//! refuses nothing. `apply` also refuses admission to a held pull request with
//! `held_mq_culprit:<test>:<groups>`. Any other value keeps `off` and is
//! reported in [`MqCulpritPolicy::error`].

use serde::Serialize;

/// `[auto_merge]` key selecting [`MqCulpritPolicy::mode`].
pub const MODE_KEY: &str = "mq_culprit_hold";
/// How far back failed merge groups are read.
pub const WINDOW_HOURS: u32 = 24;

/// Whether the culprit hold attributes, and whether it refuses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MqCulpritMode {
    /// Nothing is read or reported. The default.
    #[default]
    Off,
    /// Culprits are attributed and reported (`would_hold`); nothing is held.
    Shadow,
    /// As shadow, and a held pull request is not admitted.
    Apply,
}

impl MqCulpritMode {
    /// Parse `off`, `shadow` or `apply`; anything else is `None`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "off" => Some(Self::Off),
            "shadow" => Some(Self::Shadow),
            "apply" => Some(Self::Apply),
            _ => None,
        }
    }

    /// The config value.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shadow => "shadow",
            Self::Apply => "apply",
        }
    }
}

/// The culprit hold one base runs under.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct MqCulpritPolicy {
    /// Off, shadow or apply.
    pub mode: MqCulpritMode,
    /// Why the key did not parse, when it did not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl MqCulpritPolicy {
    /// The policy a parsed base config sets. Only a merge-queue base can
    /// have failed merge groups; any other base stays `off`.
    #[must_use]
    pub fn from_table(table: &toml::Table, merge_queue: bool) -> Self {
        let mut policy = Self::default();
        let Some(value) = table
            .get(super::ejection_guards::CONFIG_TABLE)
            .and_then(toml::Value::as_table)
            .and_then(|section| section.get(MODE_KEY))
        else {
            return policy;
        };
        match value.as_str().and_then(MqCulpritMode::parse) {
            Some(mode) if merge_queue => policy.mode = mode,
            Some(_) => {}
            None => {
                policy.error = Some(format!(
                    "{}.{MODE_KEY} must be \"off\", \"shadow\" or \"apply\"; kept off",
                    super::ejection_guards::CONFIG_TABLE
                ));
            }
        }
        policy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(raw: &str) -> toml::Table {
        raw.parse().expect("toml")
    }

    #[test]
    fn defaults_off_and_an_explicit_mode_wins_on_a_merge_queue_base() {
        assert_eq!(
            MqCulpritPolicy::from_table(&toml::Table::new(), true).mode,
            MqCulpritMode::Off
        );
        for (raw, mode) in [
            ("off", MqCulpritMode::Off),
            ("shadow", MqCulpritMode::Shadow),
            ("apply", MqCulpritMode::Apply),
        ] {
            let policy = MqCulpritPolicy::from_table(
                &table(&format!("[auto_merge]\nmq_culprit_hold = \"{raw}\"\n")),
                true,
            );
            assert_eq!(policy.mode, mode);
            assert_eq!(policy.error, None);
        }
        // No queue, no merge groups: apply does not switch it on.
        assert_eq!(
            MqCulpritPolicy::from_table(
                &table("[auto_merge]\nmq_culprit_hold = \"apply\"\n"),
                false
            )
            .mode,
            MqCulpritMode::Off
        );
    }

    #[test]
    fn an_unknown_value_keeps_off_and_says_so() {
        let policy =
            MqCulpritPolicy::from_table(&table("[auto_merge]\nmq_culprit_hold = \"yes\"\n"), true);
        assert_eq!(policy.mode, MqCulpritMode::Off);
        assert!(policy.error.is_some());
        let policy =
            MqCulpritPolicy::from_table(&table("[auto_merge]\nmq_culprit_hold = true\n"), true);
        assert_eq!(policy.mode, MqCulpritMode::Off);
        assert!(policy.error.is_some());
    }
}
