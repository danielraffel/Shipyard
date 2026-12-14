//! Explicit, expiring version pins for fleet hosts.
//!
//! A host that must stay on a release (for example one a steward manages by
//! hand) is declared in the controller's machine-global config:
//!
//! ```toml
//! [fleet_pin.m3]
//! tag = "v0.497.0"
//! reason = "steward-managed until the queue drains"
//! expires = "2026-12-20T00:00:00Z"
//! ```
//!
//! A pin always carries a reason and an expiry, so a forgotten pin turns into
//! a failing `doctor --fleet` row instead of a silently stale host.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use toml::{Table, Value};

use super::fleet_state::{self, HostVersion, PublishedRelease};
use crate::doctor::DoctorEntry;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct FleetPin {
    pub(super) tag: String,
    pub(super) reason: String,
    pub(super) expires: DateTime<Utc>,
}

impl FleetPin {
    pub(super) fn active(&self, now: DateTime<Utc>) -> bool {
        now < self.expires
    }
}

pub(super) fn parse_fleet_pins(data: &Table) -> Result<BTreeMap<String, FleetPin>, String> {
    let Some(value) = data.get("fleet_pin") else {
        return Ok(BTreeMap::new());
    };
    let pins = value
        .as_table()
        .ok_or_else(|| "fleet_pin must be a table".to_owned())?;
    let mut out = BTreeMap::new();
    for (class, value) in pins {
        let table = value
            .as_table()
            .ok_or_else(|| format!("fleet_pin.{class} must be a table"))?;
        let text = |key: &str| -> Result<String, String> {
            match table.get(key) {
                Some(Value::String(s)) if !s.trim().is_empty() => Ok(s.trim().to_owned()),
                _ => Err(format!(
                    "fleet_pin.{class}.{key} is required and must be text"
                )),
            }
        };
        let tag = text("tag")?;
        if fleet_state::parse_version(&tag).is_none() || !tag.starts_with('v') {
            return Err(format!("fleet_pin.{class}.tag must look like v1.2.3"));
        }
        let reason = text("reason")?;
        let expires = DateTime::parse_from_rfc3339(&text("expires")?)
            .map_err(|error| format!("fleet_pin.{class}.expires is not RFC 3339: {error}"))?
            .with_timezone(&Utc);
        out.insert(
            class.clone(),
            FleetPin {
                tag,
                reason,
                expires,
            },
        );
    }
    Ok(out)
}

/// Reject pins that cannot affect any configured host. A typo here would
/// otherwise be accepted and silently ignored by both fleet-update and doctor.
pub(super) fn validate_fleet_pin_classes(
    pins: &BTreeMap<String, FleetPin>,
    configured_classes: &[String],
) -> Result<(), String> {
    let configured = configured_classes.iter().collect::<BTreeSet<_>>();
    if let Some(class) = pins.keys().find(|class| !configured.contains(class)) {
        return Err(format!(
            "fleet_pin.{class} references unknown host class; configure [host_class.{class}] first"
        ));
    }
    Ok(())
}

/// Doctor row for a pinned host: ok while the pin is live and the host runs
/// the pinned tag; failed once the pin expired or the host drifted off it.
pub(super) fn pinned_row(
    host: &HostVersion,
    pin: &FleetPin,
    latest: Option<&PublishedRelease>,
    now: DateTime<Utc>,
) -> DoctorEntry {
    let pin_text = format!(
        "pinned at {} ({}), expires {}",
        pin.tag,
        pin.reason,
        pin.expires.to_rfc3339()
    );
    let runs_pin = host
        .version
        .as_deref()
        .and_then(fleet_state::parse_version)
        .zip(fleet_state::parse_version(&pin.tag))
        .map(|(installed, pinned)| installed == pinned);
    let (ok, detail, error) = if pin.active(now) {
        match runs_pin {
            Some(true) => (true, Some(pin_text), None),
            Some(false) => (
                false,
                Some(pin_text),
                Some(format!(
                    "pinned to {} but runs {}",
                    pin.tag,
                    host.version.as_deref().unwrap_or("?")
                )),
            ),
            None => (
                false,
                Some(pin_text),
                Some(format!(
                    "UNKNOWN: {}",
                    host.error
                        .as_deref()
                        .unwrap_or("installed version unreadable")
                )),
            ),
        }
    } else {
        (
            false,
            Some(format!(
                "{pin_text}; the pin has expired, so the host must follow {} again",
                latest.map_or("the latest release", |l| l.tag.as_str())
            )),
            Some("pin expired".to_owned()),
        )
    };
    DoctorEntry {
        ok,
        version: host.version.clone(),
        detail,
        error,
    }
}
