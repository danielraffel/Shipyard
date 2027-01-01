//! The human page.

use std::io::{self, Write};

use super::{RepoReport, Report, Source, SourceState};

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
    code_scanning(out, repo)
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

/// Write the report for a person.
///
/// # Errors
///
/// The writer's.
pub fn write_human(out: &mut dyn Write, report: &Report) -> io::Result<()> {
    writeln!(out, "{}", report.notice)?;
    writeln!(
        out,
        "Covers {} only. NOT checked: {}.",
        report.covers.join(", "),
        report.not_covered.join(", ")
    )?;
    for repo in &report.repos {
        repository(out, repo)?;
    }
    writeln!(
        out,
        "\n{} open finding(s); {}.",
        report.open,
        if report.complete {
            "every covered source was read"
        } else {
            "NOT every covered source was fully read, so there may be more"
        }
    )
}
