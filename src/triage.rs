//! Fail-closed CI triage records.
//!
//! The local model may suggest a class, owner, and failing line, but it never
//! supplies evidence that permits an action. Deterministic evidence is
//! recorded beside the `ci.cause/v1` row as `ci.triage/v1`.

use serde::{Deserialize, Serialize};

/// Durable triage record schema.
pub const SCHEMA: &str = "ci.triage/v1";

/// Triage classes.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    /// A failure the pull request itself caused.
    Pr,
    /// The same job already failed on the base branch.
    MainBreak,
    /// A transient infrastructure failure.
    InfraFlaky,
    /// A runner or host problem.
    Host,
    /// A gate or policy refusal.
    GatePolicy,
    /// A job that ran out of time.
    Timeout,
}

/// Advisory actions. None is an authorization to mutate GitHub.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Send the failure to a repair lane.
    RouteRepair,
    /// Rerun the same head.
    SameHeadRerun,
    /// Re-enter the pull request.
    Reentry,
    /// Quarantine the pull request.
    Quarantine,
    /// Hand the failure to a human or the lead.
    Escalate,
}

/// Deterministic facts assembled from the job, runner, and bounded log tail.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Evidence {
    /// Runner that ran the job, when known.
    pub runner: Option<String>,
    /// Bounded tail of the job log.
    pub log_tail: String,
    /// The same job failed on the base branch recently.
    pub main_same_job_failed_recently: bool,
    /// Pull requests with this failure signature in the last 24 hours.
    pub same_signature_prs_24h: u32,
    /// The base tip is green.
    pub base_tip_green: bool,
}

/// Advisory model output. It cannot supply evidence or an action.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModelSuggestion {
    /// Suggested class.
    pub class: Option<Class>,
    /// Suggested owner.
    pub owner: Option<String>,
    /// Suggested failing line.
    pub failing_line: Option<String>,
}

/// Durable triage result.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Record {
    /// Schema identifier, always [`SCHEMA`].
    pub schema: String,
    /// Deterministic class.
    pub class: Class,
    /// Advisory action.
    pub action: Action,
    /// Owner suggested by the model.
    pub owner: Option<String>,
    /// Failing line suggested by the model.
    pub failing_line: Option<String>,
    /// Name of the deterministic rule that chose the class.
    pub deterministic_rule: String,
    /// A model suggestion was supplied.
    pub model_used: bool,
    /// Model endpoint used, or why none was.
    pub endpoint: String,
}

/// One class's rolling agreement numerator and denominator.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct Score {
    /// Class scored.
    pub class: Class,
    /// Predictions later confirmed.
    pub agreed: u32,
    /// Predictions made.
    pub total: u32,
}

/// Classify deterministic evidence. Unknown input remains a PR route.
#[must_use]
pub fn classify(evidence: &Evidence) -> (Class, &'static str) {
    let log = evidence.log_tail.to_ascii_lowercase();
    if evidence.main_same_job_failed_recently {
        (Class::MainBreak, "same_job_failed_on_main")
    } else if [
        "runner lost",
        "http 5",
        "502 bad gateway",
        "checkout 502",
        "timed out",
    ]
    .iter()
    .any(|marker| log.contains(marker))
    {
        (Class::InfraFlaky, "deterministic_infrastructure_signature")
    } else if ["host unhealthy", "disk pressure", "unsupported host"]
        .iter()
        .any(|marker| log.contains(marker))
    {
        (Class::Host, "deterministic_host_signature")
    } else {
        (Class::Pr, "default_pr_failure")
    }
}

/// Corroboration predicate exposed for flake requeue.
#[must_use]
pub fn has_reentry_corroboration(evidence: &Evidence) -> bool {
    evidence.main_same_job_failed_recently || evidence.same_signature_prs_24h >= 2
}

/// Count prediction agreement by class for the fleet scoreboard.
#[must_use]
pub fn scoreboard(rows: &[(Class, Class)]) -> Vec<Score> {
    [Class::Pr, Class::MainBreak, Class::InfraFlaky, Class::Host]
        .into_iter()
        .map(|class| {
            let matching: Vec<_> = rows
                .iter()
                .filter(|(predicted, _)| *predicted == class)
                .collect();
            Score {
                class,
                agreed: u32::try_from(matching.iter().filter(|(_, later)| *later == class).count())
                    .unwrap_or(u32::MAX),
                total: u32::try_from(matching.len()).unwrap_or(u32::MAX),
            }
        })
        .collect()
}

/// Build a record. Model output may add routing context only.
#[must_use]
pub fn build(evidence: &Evidence, suggestion: Option<&ModelSuggestion>) -> Record {
    let (class, rule) = classify(evidence);
    let model_conflicts = suggestion
        .and_then(|s| s.class)
        .is_some_and(|suggested| suggested != class);
    let action = if model_conflicts {
        Action::Escalate
    } else {
        match class {
            Class::Pr | Class::MainBreak | Class::GatePolicy | Class::Timeout => {
                Action::RouteRepair
            }
            Class::InfraFlaky | Class::Host
                if evidence.runner.is_none() && rule != "default_pr_failure" =>
            {
                Action::SameHeadRerun
            }
            Class::InfraFlaky | Class::Host if has_reentry_corroboration(evidence) => {
                Action::SameHeadRerun
            }
            Class::InfraFlaky | Class::Host => Action::Escalate,
        }
    };
    Record {
        schema: SCHEMA.to_owned(),
        class,
        action,
        owner: suggestion.and_then(|s| s.owner.clone()),
        failing_line: suggestion.and_then(|s| s.failing_line.clone()),
        deterministic_rule: rule.to_owned(),
        model_used: suggestion.is_some(),
        endpoint: "unavailable_or_not_configured".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn model_alone_cannot_turn_a_main_break_into_reentry() {
        let evidence = Evidence {
            log_tail: "test failed".into(),
            ..Evidence::default()
        };
        let model = ModelSuggestion {
            class: Some(Class::MainBreak),
            owner: Some("build".into()),
            ..ModelSuggestion::default()
        };
        let record = build(&evidence, Some(&model));
        assert_eq!(record.class, Class::Pr);
        assert_eq!(record.action, Action::Escalate);
        assert!(!has_reentry_corroboration(&evidence));
    }
    #[test]
    fn main_break_is_explicit_corroboration() {
        let evidence = Evidence {
            main_same_job_failed_recently: true,
            ..Evidence::default()
        };
        assert!(has_reentry_corroboration(&evidence));
        assert_eq!(build(&evidence, None).class, Class::MainBreak);
    }
    #[test]
    fn runnerless_infra_signature_can_rerun_without_model() {
        let evidence = Evidence {
            log_tail: "HTTP 503 from checkout".into(),
            ..Evidence::default()
        };
        let record = build(&evidence, None);
        assert_eq!(record.class, Class::InfraFlaky);
        assert_eq!(record.action, Action::SameHeadRerun);
    }
    #[test]
    fn scoreboard_counts_agreement_per_predicted_class() {
        let rows = [
            (Class::Pr, Class::Pr),
            (Class::Pr, Class::MainBreak),
            (Class::InfraFlaky, Class::InfraFlaky),
        ];
        let board = scoreboard(&rows);
        let pr = board.iter().find(|s| s.class == Class::Pr).unwrap();
        assert_eq!((pr.agreed, pr.total), (1, 2));
        let host = board.iter().find(|s| s.class == Class::Host).unwrap();
        assert_eq!((host.agreed, host.total), (0, 0));
    }
}
