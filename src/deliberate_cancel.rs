//! The marker of a deliberate cancel: "these runs were cancelled on purpose,
//! leave them alone".
//!
//! `shipyard cancel-runs` writes one commit status per cancelled workflow run
//! on the pull request's head, context `shipyard/deliberate-cancel/<run id>`.
//! While it is active, a required check that this run left `cancelled` is a
//! wait: the steward does not re-run it, does not count it red and starts no
//! repair pass for it. It is still not a pass, so the head cannot land. A
//! status belongs to one commit, so a new head has no marker.
//!
//! The status is always `success`, whether active or lifted: any other state
//! would hold a base without a merge queue at `UNSTABLE`. The description says
//! which it is:
//!
//! ```text
//! active until=2026-12-25T10:00:00Z attempt=1 owner=lead: the release needs a Mac
//! lifted until=2026-12-25T10:00:00Z attempt=1 owner=lead: the release needs a Mac
//! ```
//!
//! Only a status the fleet App wrote counts ([`description_counts`]). An
//! active marker stays in force past `until`: the steward then lifts it, which
//! re-runs the run, so no reader needs a clock and a cancel is never forgotten.

use std::collections::BTreeMap;

use chrono::{DateTime, SecondsFormat, Utc};

use crate::merge_steward::{StewardCheck, StewardCheckSource, cmp_recency};

/// The context of a run's marker, before its run id.
pub const CONTEXT_PREFIX: &str = "shipyard/deliberate-cancel/";
/// The login every fleet write is posted as (through `ghapp`).
pub const WRITER: &str = "shipyard-local[bot]";
/// How long a cancel holds when `--for` is not given.
pub const DEFAULT_HOURS: u32 = 6;
/// The longest a cancel may hold.
pub const MAX_HOURS: u32 = 72;
/// GitHub's limit on a status description.
const MAX_DESCRIPTION: usize = 140;
/// The longest owner that leaves room for a reason.
const MAX_OWNER: usize = 40;

/// One run's marker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Marker {
    /// Whether the cancel still holds.
    pub active: bool,
    /// When the steward lifts it.
    pub until: DateTime<Utc>,
    /// The run's attempt when it was cancelled. A higher one was re-run since.
    pub attempt: u64,
    /// Who cancelled it.
    pub owner: String,
    /// Why, cut to what fits the description.
    pub reason: String,
}

/// The status context of `run_id`'s marker.
#[must_use]
pub fn context(run_id: u64) -> String {
    format!("{CONTEXT_PREFIX}{run_id}")
}

/// Whether a status of `context` by `creator` may be read as a marker. The
/// description of any other marker-named status is dropped where statuses are
/// parsed, and a marker with no description does not count.
#[must_use]
pub fn description_counts(context: &str, creator: Option<&str>) -> bool {
    !context.starts_with(CONTEXT_PREFIX) || creator == Some(WRITER)
}

/// Why `owner` cannot go in a marker, if it cannot.
///
/// # Errors
///
/// When it is empty, longer than 40 characters or has other characters than
/// letters, digits and `._-/@`.
pub fn validate_owner(owner: &str) -> Result<(), String> {
    crate::structured_hold::validate_placer(owner)?;
    if owner.len() > MAX_OWNER {
        return Err(format!(
            "the owner is longer than {MAX_OWNER} characters: {owner:?}"
        ));
    }
    Ok(())
}

impl Marker {
    /// The status description. The fields every reader needs come first; only
    /// the reason is cut.
    #[must_use]
    pub fn render(&self) -> String {
        let line = format!(
            "{} until={} attempt={} owner={}: {}",
            if self.active { "active" } else { "lifted" },
            self.until.to_rfc3339_opts(SecondsFormat::Secs, true),
            self.attempt,
            self.owner,
            self.reason,
        );
        line.chars().take(MAX_DESCRIPTION).collect()
    }

    /// Parse a description [`Marker::render`] wrote.
    ///
    /// # Errors
    ///
    /// When a field is missing or malformed.
    pub fn parse(description: &str) -> Result<Self, String> {
        let bad = || format!("not a deliberate-cancel marker: {description:?}");
        let (fields, reason) = description.split_once(": ").ok_or_else(bad)?;
        let mut words = fields.split(' ');
        let active = match words.next() {
            Some("active") => true,
            Some("lifted") => false,
            _ => return Err(bad()),
        };
        let mut field = |name: &str| {
            words
                .next()
                .and_then(|word| word.strip_prefix(name))
                .and_then(|word| word.strip_prefix('='))
                .ok_or_else(bad)
        };
        let until = DateTime::parse_from_rfc3339(field("until")?)
            .map_err(|_| bad())?
            .with_timezone(&Utc);
        let attempt = field("attempt")?.parse().map_err(|_| bad())?;
        let owner = field("owner")?.to_owned();
        validate_owner(&owner).map_err(|_| bad())?;
        Ok(Self {
            active,
            until,
            attempt,
            owner,
            reason: reason.to_owned(),
        })
    }

    /// Whether the steward owes this marker a lift.
    #[must_use]
    pub fn expired(&self, now: DateTime<Utc>) -> bool {
        self.active && now >= self.until
    }

    /// One line for a report.
    #[must_use]
    pub fn describe(&self, run_id: u64) -> String {
        format!(
            "run {run_id} cancelled on purpose by {} until {}: {}",
            self.owner,
            self.until.to_rfc3339_opts(SecondsFormat::Secs, true),
            self.reason
        )
    }
}

/// The newest marker of every run at this head. `Err` is a marker the fleet
/// App wrote that does not parse: it still holds, because the run was
/// cancelled on purpose, and it is reported.
#[must_use]
pub fn markers(checks: &[StewardCheck]) -> BTreeMap<u64, Result<Marker, String>> {
    let mut newest: BTreeMap<u64, &StewardCheck> = BTreeMap::new();
    for check in checks {
        if check.source != StewardCheckSource::StatusContext || check.description.is_none() {
            continue;
        }
        let Some(run_id) = check
            .name
            .strip_prefix(CONTEXT_PREFIX)
            .and_then(|id| id.parse().ok())
        else {
            continue;
        };
        let slot = newest.entry(run_id).or_insert(check);
        if cmp_recency(check, slot).is_gt() {
            *slot = check;
        }
    }
    newest
        .into_iter()
        .map(|(run_id, check)| {
            let text = check.description.as_deref().unwrap_or_default();
            (run_id, Marker::parse(text))
        })
        .collect()
}

/// Whether `run_id` is cancelled on purpose at this head.
#[must_use]
pub fn holds(markers: &BTreeMap<u64, Result<Marker, String>>, run_id: Option<u64>) -> bool {
    run_id
        .and_then(|run_id| markers.get(&run_id))
        .is_some_and(|marker| marker.as_ref().map_or(true, |marker| marker.active))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker(active: bool) -> Marker {
        Marker {
            active,
            until: "2026-12-25T10:00:00Z".parse().expect("time"),
            attempt: 2,
            owner: "lead".to_owned(),
            reason: "the release: it needs a Mac".to_owned(),
        }
    }

    fn status(run_id: u64, id: u64, description: Option<String>) -> StewardCheck {
        StewardCheck {
            name: context(run_id),
            source: StewardCheckSource::StatusContext,
            app_id: None,
            status: "COMPLETED".to_owned(),
            conclusion: Some("SUCCESS".to_owned()),
            run_id: None,
            observed_at: None,
            check_id: Some(id),
            description,
        }
    }

    #[test]
    fn a_marker_survives_the_round_trip_and_only_the_reason_is_cut() {
        for active in [true, false] {
            assert_eq!(Marker::parse(&marker(active).render()), Ok(marker(active)));
        }
        let long = Marker {
            owner: "o".repeat(MAX_OWNER),
            reason: "ü".repeat(200),
            attempt: 99,
            ..marker(true)
        };
        validate_owner(&long.owner).expect("owner");
        let text = long.render();
        assert_eq!(text.chars().count(), MAX_DESCRIPTION);
        let read = Marker::parse(&text).expect("marker");
        assert_eq!((read.until, read.attempt), (long.until, 99));
        assert_eq!(read.owner, long.owner);
        assert!(read.reason.chars().count() > 20);
        assert!(validate_owner(&"o".repeat(MAX_OWNER + 1)).is_err());
        assert!(validate_owner("a b").is_err());
    }

    #[test]
    fn a_malformed_description_is_not_a_marker() {
        for text in [
            "",
            "active",
            "held until=2026-12-25T10:00:00Z attempt=1 owner=lead: x",
            "active until=soon attempt=1 owner=lead: x",
            "active until=2026-12-25T10:00:00Z attempt=x owner=lead: x",
            "active until=2026-12-25T10:00:00Z attempt=1 owner=: x",
            "active attempt=1 until=2026-12-25T10:00:00Z owner=lead: x",
        ] {
            assert!(Marker::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn the_newest_marker_of_a_run_decides_and_an_unreadable_one_holds() {
        let checks = [
            status(1, 5, Some(marker(false).render())),
            status(1, 4, Some(marker(true).render())),
            status(2, 1, Some(marker(false).render())),
            status(2, 2, Some(marker(true).render())),
            status(3, 1, Some("garbled".to_owned())),
            // Someone else's status: its description was dropped when parsed.
            status(4, 1, None),
        ];
        let markers = markers(&checks);
        assert!(!holds(&markers, Some(1)));
        assert!(holds(&markers, Some(2)));
        assert!(holds(&markers, Some(3)));
        assert!(!holds(&markers, Some(4)));
        assert!(!holds(&markers, Some(5)));
        assert!(!holds(&markers, None));
    }

    #[test]
    fn only_the_fleet_app_writes_markers() {
        let name = context(1);
        assert!(description_counts(&name, Some(WRITER)));
        for creator in [None, Some("github-actions[bot]"), Some("shipyard-local")] {
            assert!(!description_counts(&name, creator));
        }
        assert!(description_counts("review-verdict", None));
    }

    #[test]
    fn only_an_active_marker_expires() {
        let at = marker(true).until;
        assert!(marker(true).expired(at));
        assert!(!marker(true).expired(at - chrono::Duration::seconds(1)));
        assert!(!marker(false).expired(at + chrono::Duration::days(1)));
    }
}
