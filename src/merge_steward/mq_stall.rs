//! The merge-queue dispatch-stall report: what the steward says when GitHub
//! never hands the queue head's merge-group job to a runner.
//!
//! Under an `ALLGREEN` merge queue every entry behind the head is built on
//! the head's group, so one job that GitHub leaves `queued` with no runner
//! holds the whole queue until the ruleset's check timeout (360 minutes on
//! Generous-Corp/vellum). On 2026-11-28 Vellum run 46104476461 (#825, job
//! `gpu-macos-arm64` 140854026289) sat queued for 69 minutes while a newer
//! job with the same labels started on a runner; it was cancelled by hand.
//!
//! Read from the base branch's `.shipyard/config.toml`, never a head:
//!
//! ```toml
//! [auto_merge]
//! mq_stall_recover = "off"   # off (default) | shadow: the queue head
//! pr_stall_recover = "off"   # off (default) | shadow: approved PR heads
//! mq_stall_minutes = 20      # 5..=360: how long the job waits before it counts
//! ```
//!
//! This is detection and reporting only. `shadow` adds `would_cancel`;
//! nothing is ever cancelled. `apply` is read as `shadow` and reported in
//! [`MqStallPolicy::error`]: a recovery that acts is a follow-up, built from
//! at least 48 hours of shadow data compared with what actually happened.
//! Any other value keeps `off` and is reported the same way.

use serde::Serialize;

/// `[auto_merge]` key selecting [`MqStallPolicy::mode`].
pub const MODE_KEY: &str = "mq_stall_recover";
/// `[auto_merge]` key selecting [`MqStallPolicy::pr_mode`].
pub const PR_MODE_KEY: &str = "pr_stall_recover";
/// `[auto_merge]` key selecting [`MqStallPolicy::minutes`].
pub const MINUTES_KEY: &str = "mq_stall_minutes";
/// The default wait before a queued, runnerless job counts as stalled.
pub const DEFAULT_MINUTES: u32 = 20;

/// What the steward reports for a stall.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MqStallMode {
    /// Report the stall. The default.
    #[default]
    Off,
    /// As off, and report `would_cancel`.
    Shadow,
}

impl MqStallMode {
    /// The config value.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shadow => "shadow",
        }
    }
}

/// The dispatch-stall policy one base runs under.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MqStallPolicy {
    /// Off or shadow, for the queue head's merge-group jobs.
    pub mode: MqStallMode,
    /// Off or shadow, for the required-check jobs of approved pull request
    /// heads. Off also skips reading them.
    pub pr_mode: MqStallMode,
    /// Minutes a queued job with no runner waits before it counts.
    pub minutes: u32,
    /// Why a key did not parse, when one did not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Default for MqStallPolicy {
    fn default() -> Self {
        Self {
            mode: MqStallMode::Off,
            pr_mode: MqStallMode::Off,
            minutes: DEFAULT_MINUTES,
            error: None,
        }
    }
}

impl MqStallPolicy {
    /// The policy a parsed base config sets. Every key is optional; a value
    /// of the wrong type or out of range keeps its default and is named in
    /// [`Self::error`].
    #[must_use]
    pub fn from_table(table: &toml::Table) -> Self {
        let mut policy = Self::default();
        let Some(section) = table
            .get(super::ejection_guards::CONFIG_TABLE)
            .and_then(toml::Value::as_table)
        else {
            return policy;
        };
        let mut errors = Vec::new();
        for (key, slot) in [
            (MODE_KEY, &mut policy.mode),
            (PR_MODE_KEY, &mut policy.pr_mode),
        ] {
            let Some(value) = section.get(key) else {
                continue;
            };
            match value.as_str().map(str::trim) {
                Some("off") => *slot = MqStallMode::Off,
                Some("shadow") => *slot = MqStallMode::Shadow,
                Some("apply") => {
                    *slot = MqStallMode::Shadow;
                    errors.push(format!(
                        "auto_merge.{key} = \"apply\" is not supported: stall detection reports only; read as shadow"
                    ));
                }
                _ => errors.push(format!(
                    "auto_merge.{key} must be \"off\" or \"shadow\"; kept off"
                )),
            }
        }
        if let Some(value) = section.get(MINUTES_KEY) {
            match value
                .as_integer()
                .and_then(|number| u32::try_from(number).ok())
                .filter(|number| (5..=360).contains(number))
            {
                Some(number) => policy.minutes = number,
                None => errors.push(format!(
                    "auto_merge.{MINUTES_KEY} must be an integer in 5..=360; kept {}",
                    policy.minutes
                )),
            }
        }
        if !errors.is_empty() {
            policy.error = Some(errors.join("; "));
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
    fn the_default_is_off_with_twenty_minutes() {
        let policy = MqStallPolicy::from_table(&toml::Table::new());
        assert_eq!(policy, MqStallPolicy::default());
        assert_eq!(
            (policy.mode, policy.pr_mode),
            (MqStallMode::Off, MqStallMode::Off)
        );
        assert_eq!(policy.minutes, 20);
    }

    #[test]
    fn shadow_and_minutes_are_read() {
        let policy = MqStallPolicy::from_table(&table(
            "[auto_merge]\nmq_stall_recover = \"shadow\"\npr_stall_recover = \"off\"\nmq_stall_minutes = 30\n",
        ));
        assert_eq!(
            (policy.mode, policy.pr_mode),
            (MqStallMode::Shadow, MqStallMode::Off)
        );
        assert_eq!(policy.minutes, 30);
        assert!(policy.error.is_none());
    }

    /// Nothing acts: `apply` on either knob reads as shadow and says so.
    #[test]
    fn apply_reads_as_shadow_with_a_config_error() {
        let policy = MqStallPolicy::from_table(&table(
            "[auto_merge]\nmq_stall_recover = \"apply\"\npr_stall_recover = \"apply\"\n",
        ));
        assert_eq!(
            (policy.mode, policy.pr_mode),
            (MqStallMode::Shadow, MqStallMode::Shadow)
        );
        let error = policy.error.expect("error");
        assert!(
            error.contains(MODE_KEY) && error.contains(PR_MODE_KEY),
            "{error}"
        );
    }

    #[test]
    fn a_typo_or_out_of_range_value_keeps_the_default_and_says_so() {
        let policy = MqStallPolicy::from_table(&table(
            "[auto_merge]\nmq_stall_recover = \"on\"\nmq_stall_minutes = 1\n",
        ));
        assert_eq!(policy.mode, MqStallMode::Off);
        assert_eq!(policy.minutes, 20);
        let error = policy.error.expect("error");
        assert!(
            error.contains(MODE_KEY) && error.contains(MINUTES_KEY),
            "{error}"
        );
    }
}
