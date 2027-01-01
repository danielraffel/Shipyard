//! The human page.

use std::io::{self, Write};

use super::scans::ScanStatus;
use super::{PinStatus, RepoReport, Report, Source, SourceState};

/// Unchecked pins named before the rest are only counted.
const NAMED_UNCHECKED: usize = 5;

fn heading<T>(out: &mut dyn Write, title: &str, source: &Source<T>) -> io::Result<()> {
    let state = match source.state {
        SourceState::Ok => "ok",
        SourceState::Partial => "PARTIAL",
        SourceState::Unavailable => "UNAVAILABLE",
    };
    write!(out, "  {title} [{state}]")?;
    if let Some(detail) = &source.detail {
        write!(out, " {detail}")?;
    }
    writeln!(out)
}

fn repository(out: &mut dyn Write, repo: &RepoReport) -> io::Result<()> {
    writeln!(out, "\n{}", repo.repo)?;
    dependabot(out, repo)?;
    code_scanning(out, repo)?;
    scan_health(out, repo)?;
    pinned_sources(out, repo)
}

fn dependabot(out: &mut dyn Write, repo: &RepoReport) -> io::Result<()> {
    heading(out, "Dependabot alerts", &repo.dependabot)?;
    if let Some(alerts) = &repo.dependabot.items {
        writeln!(out, "    {} open", alerts.len())?;
        for alert in alerts {
            writeln!(
                out,
                "    #{} {} {} ({}); fixed in {}\n      {}",
                alert.number,
                alert.severity,
                alert.package,
                alert.manifest,
                alert
                    .first_patched_version
                    .as_deref()
                    .unwrap_or("no release"),
                alert.url
            )?;
        }
    }
    Ok(())
}

fn code_scanning(out: &mut dyn Write, repo: &RepoReport) -> io::Result<()> {
    heading(out, "Code-scanning alerts", &repo.code_scanning)?;
    if let Some(groups) = &repo.code_scanning.items {
        let total: usize = groups.iter().map(|group| group.alerts.len()).sum();
        writeln!(out, "    {total} open in {} rules", groups.len())?;
        for group in groups {
            writeln!(
                out,
                "    {} {} {} x{}",
                group.severity,
                group.tool,
                group.rule,
                group.alerts.len()
            )?;
            for alert in &group.alerts {
                let age = alert
                    .age_days
                    .map_or_else(|| "?".to_owned(), |days| days.to_string());
                writeln!(
                    out,
                    "      #{} {} ({age}d) {}",
                    alert.number, alert.path, alert.url
                )?;
            }
        }
    }
    Ok(())
}

fn scan_health(out: &mut dyn Write, repo: &RepoReport) -> io::Result<()> {
    heading(out, "Scan health", &repo.scans)?;
    if let Some(configs) = &repo.scans.items {
        let unhealthy = configs.iter().filter(|scan| scan.status != ScanStatus::Ok);
        writeln!(
            out,
            "    {} configurations seen, {} need attention",
            configs.len(),
            unhealthy.clone().count()
        )?;
        for scan in unhealthy {
            let status = match scan.status {
                ScanStatus::Ok => "ok",
                ScanStatus::Broken => "BROKEN",
                ScanStatus::Stale => "STALE",
                ScanStatus::RetiredOrStale => "retired or stale",
            };
            let name = if scan.category.is_empty() {
                &scan.analysis_key
            } else {
                &scan.category
            };
            writeln!(
                out,
                "    {status}: {} {name} ({}) last result {}{}",
                scan.tool,
                scan.analysis_key,
                scan.last_result_at.format("%Y-%m-%d"),
                scan.error
                    .as_ref()
                    .map_or_else(String::new, |error| format!("; error: {error}"))
            )?;
        }
    }
    Ok(())
}

fn pinned_sources(out: &mut dyn Write, repo: &RepoReport) -> io::Result<()> {
    heading(out, "Pinned sources (OSV)", &repo.known_vulnerabilities)?;
    if let Some(pins) = &repo.known_vulnerabilities.items {
        let count = |status: PinStatus| pins.iter().filter(|pin| pin.status == status).count();
        writeln!(
            out,
            "    {} pins: {} with advisories, {} reviewed only, {} no advisory found, {} not \
             checked, {} lookup failed, {} first party skipped",
            pins.len(),
            count(PinStatus::AdvisoryFound),
            count(PinStatus::ReviewedOnly),
            count(PinStatus::NoAdvisoryFound),
            count(PinStatus::NotChecked),
            count(PinStatus::LookupFailed),
            count(PinStatus::SkippedFirstParty),
        )?;
        for pin in pins {
            for advisory in &pin.open {
                writeln!(
                    out,
                    "    {} {}: {} {}",
                    pin.name, pin.version, advisory.id, advisory.summary
                )?;
            }
            for advisory in &pin.reviewed {
                writeln!(
                    out,
                    "    {} {}: {} reviewed: {}",
                    pin.name,
                    pin.version,
                    advisory.id,
                    advisory.reviewed_reason.as_deref().unwrap_or_default()
                )?;
            }
            // A note on a checked pin is a failed lookup, even when another
            // lookup of the same pin found something.
            if let (Some(note), false) = (&pin.note, pin.status == PinStatus::NotChecked) {
                writeln!(
                    out,
                    "    {} {}: lookup failed: {}",
                    pin.name, pin.version, note
                )?;
            }
        }
        // One line: most are pin kinds OSV cannot answer for, and `--json`
        // carries the reason for each.
        let unchecked: Vec<String> = pins
            .iter()
            .filter(|pin| pin.status == PinStatus::NotChecked)
            .map(|pin| format!("{} {}", pin.name, pin.version))
            .collect();
        if !unchecked.is_empty() {
            let shown = &unchecked[..unchecked.len().min(NAMED_UNCHECKED)];
            let more = unchecked.len() - shown.len();
            let tail = if more > 0 {
                format!("; and {more} more (--json lists them)")
            } else {
                String::new()
            };
            writeln!(
                out,
                "    not checked ({}): {}{tail}",
                unchecked.len(),
                shown.join("; ")
            )?;
        }
    }
    Ok(())
}

/// Write the report for a person.
///
/// # Errors
///
/// The writer's.
pub fn write_human(out: &mut dyn Write, report: &Report) -> io::Result<()> {
    writeln!(out, "{}", report.notice)?;
    for repo in &report.repos {
        repository(out, repo)?;
    }
    writeln!(
        out,
        "\n{} open finding(s); {}. Scans are stale after {} days. OSV coverage is incomplete.",
        report.open,
        if report.complete {
            "every source was read"
        } else {
            "NOT every source was fully read, so there may be more"
        },
        report.stale_days
    )
}
