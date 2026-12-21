//! Per-repository policy loaded from the layered Shipyard configuration.

use serde::{Deserialize, Serialize};

use crate::config::{LoadedConfig, table_get};

/// Merge behavior for a repository.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeStrategy {
    /// GitHub's native merge queue admits the approved head.
    MergeQueue,
    /// The steward merges the exact approved head directly.
    ExactHead,
}

/// Policy shared by steward, approval, and receipt paths.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RepoProfile {
    /// Required check contexts.
    pub required_checks: Vec<String>,
    /// Repository gate command.
    pub gate_command: String,
    /// How approved heads are admitted.
    pub merge_strategy: MergeStrategy,
    /// Reviewer identities accepted for the repository.
    pub reviewers: Vec<String>,
    /// Named budget values, such as `max_review_minutes`.
    pub budgets: std::collections::BTreeMap<String, u64>,
    /// Receipt policy name.
    pub receipt_policy: String,
    /// Preferred host classes, in order.
    pub host_preferences: Vec<String>,
    /// Whether exact-head review is required when the repository is silent.
    pub review_required: bool,
    /// Optional workflow used by stale pull-request wedge cleanup.
    pub stale_wedge_workflow: Option<String>,
    /// Labels that identify a local macOS job for wedge cleanup.
    pub stale_wedge_job_labels: Vec<String>,
}

impl RepoProfile {
    /// Generic profile used by a newly onboarded repository.
    #[must_use]
    pub fn generic() -> Self {
        Self {
            required_checks: Vec::new(),
            gate_command: "shipyard gate".to_owned(),
            merge_strategy: MergeStrategy::ExactHead,
            reviewers: Vec::new(),
            budgets: std::collections::BTreeMap::new(),
            receipt_policy: "exact_head".to_owned(),
            host_preferences: Vec::new(),
            review_required: false,
            stale_wedge_workflow: None,
            stale_wedge_job_labels: Vec::new(),
        }
    }

    /// Built-in compatibility profile for existing fleet repositories.
    #[must_use]
    pub fn for_repository(repo: &str) -> Self {
        let mut profile = Self::generic();
        if repo.eq_ignore_ascii_case("Generous-Corp/pulp") {
            profile.review_required = true;
            profile.required_checks = vec!["macos".to_owned()];
            profile.stale_wedge_workflow = Some("Build and Test".to_owned());
            profile.stale_wedge_job_labels = vec!["macos".to_owned()];
            profile.host_preferences = vec!["m1".to_owned(), "m3".to_owned()];
        } else if repo.eq_ignore_ascii_case("Generous-Corp/vellum")
            || repo.eq_ignore_ascii_case("danielraffel/fleet-handbook")
            || repo.eq_ignore_ascii_case("danielraffel/tartci")
            || repo.eq_ignore_ascii_case("danielraffel/Shipyard")
            || repo.eq_ignore_ascii_case("danielraffel/cmux-capacity-watchdog")
            || repo.eq_ignore_ascii_case("danielraffel/fleet-ssh")
            || repo.eq_ignore_ascii_case("danielraffel/spectr")
        {
            profile.review_required = true;
        }
        profile
    }

    /// Resolve a profile from `[repo_profiles]`, falling back to the generic
    /// profile and preserving the compatibility defaults for known repos.
    #[must_use]
    pub fn from_config(repo: &str, config: &LoadedConfig) -> Self {
        let mut profile = Self::for_repository(repo);
        let Some(table) = table_get(&config.data, &format!("repo_profiles.{repo}"))
            .and_then(toml::Value::as_table)
        else {
            return profile;
        };
        if let Some(value) = table.get("required_checks").and_then(toml::Value::as_array) {
            profile.required_checks = value
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned)
                .collect();
        }
        if let Some(value) = table.get("gate_command").and_then(toml::Value::as_str) {
            value.clone_into(&mut profile.gate_command);
        }
        if let Some(value) = table.get("merge_strategy").and_then(toml::Value::as_str) {
            profile.merge_strategy = if value == "merge_queue" {
                MergeStrategy::MergeQueue
            } else {
                MergeStrategy::ExactHead
            };
        }
        if let Some(value) = table.get("reviewers").and_then(toml::Value::as_array) {
            profile.reviewers = value
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned)
                .collect();
        }
        if let Some(value) = table.get("budgets").and_then(toml::Value::as_table) {
            profile.budgets = value
                .iter()
                .filter_map(|(key, value)| {
                    value
                        .as_integer()
                        .and_then(|n| u64::try_from(n).ok())
                        .map(|n| (key.clone(), n))
                })
                .collect();
        }
        if let Some(value) = table
            .get("host_preferences")
            .and_then(toml::Value::as_array)
        {
            profile.host_preferences = value
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned)
                .collect();
        }
        if let Some(value) = table.get("receipt_policy").and_then(toml::Value::as_str) {
            value.clone_into(&mut profile.receipt_policy);
        }
        if let Some(value) = table.get("review_required").and_then(toml::Value::as_bool) {
            profile.review_required = value;
        }
        if let Some(value) = table
            .get("stale_wedge_workflow")
            .and_then(toml::Value::as_str)
        {
            profile.stale_wedge_workflow = Some(value.to_owned());
        }
        profile
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn fresh_repository_uses_generic_profile() {
        let profile = RepoProfile::for_repository("example-org/widgets");
        assert!(!profile.review_required);
        assert_eq!(profile.gate_command, "shipyard gate");
        assert_eq!(profile.merge_strategy, MergeStrategy::ExactHead);
        assert!(!crate::head_approval::requires_review_by_default(
            "example-org/widgets"
        ));
        assert!(
            !crate::merge_steward::CapacityPreemptionPolicy::for_repository("example-org/widgets")
                .is_enabled()
        );
    }

    #[test]
    fn config_profile_overrides_generic_defaults() {
        let mut data = toml::Table::new();
        let mut profiles = toml::Table::new();
        profiles.insert(
            "example-org/widgets".to_owned(),
            "required_checks = [\"test\"]\ngate_command = \"./ci/gate\"\nmerge_strategy = \"merge_queue\"\nreview_required = true"
                .parse::<toml::Table>()
                .unwrap()
                .into(),
        );
        data.insert("repo_profiles".to_owned(), toml::Value::Table(profiles));
        let config = LoadedConfig {
            data,
            global_dir: PathBuf::new(),
            project_dir: None,
            local_dir: None,
            local_overlay_source: crate::config::LocalOverlaySource::None,
        };
        let profile = RepoProfile::from_config("example-org/widgets", &config);
        assert_eq!(profile.required_checks, ["test"]);
        assert_eq!(profile.gate_command, "./ci/gate");
        assert_eq!(profile.merge_strategy, MergeStrategy::MergeQueue);
        assert!(profile.review_required);
    }
}
