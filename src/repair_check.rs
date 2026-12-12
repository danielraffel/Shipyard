//! Deterministic evaluation of the latest reviewer HOLD against a repair diff.

use regex::Regex;
use serde::Serialize;
use std::collections::BTreeMap;

pub(crate) const VERDICT_BOT: &str = "shipyard-local[bot]";

pub(crate) fn verdict_trailer(body: &str) -> Option<(&str, &str)> {
    let last = body.lines().rev().find(|line| !line.trim().is_empty())?;
    let rest = last.trim().strip_prefix("verdict: ")?;
    let (verdict, head) = rest.split_once(" head:")?;
    Some((verdict.trim(), head.split_whitespace().next()?))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Finding {
    pub id: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub problem: String,
    pub blocking: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChangedFile {
    pub name: String,
    pub hunks: Vec<Hunk>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hunk {
    /// Start and length on the held side. Findings cite lines of the held
    /// commit, and compare patches start there, so coverage uses these.
    pub old_start: u32,
    pub old_count: u32,
    pub new_start: u32,
    pub new_count: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct FindingResult {
    pub id: String,
    pub file: String,
    pub line: Option<u32>,
    pub status: Status,
    pub evidence: String,
    pub blocking: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub(crate) enum Status {
    Addressed,
    Answered,
    Open,
}

pub(crate) fn parse_findings(body: &str) -> Vec<Finding> {
    let structured =
        Regex::new(r"^\s*-\s*([^|\s]+)\s*\|\s*(?:(.+?):(\d+)\s*\|\s*(.*)|([^|]+)\|\s*(.*))\s*$")
            .expect("structured finding regex");
    let free = Regex::new(r"(?i)^\s*[-*]\s+(?:\[[^\]]*\]\s+)?`?([^`\s:]+(?:/[^`\s:]*)?)`?[:\s]+(\d+)\b\s*[-–—:]?\s*(.*)$")
        .expect("free finding regex");
    let id_re = Regex::new(r"\b\d+-r\d+-f\d+\b").expect("finding id regex");
    let mut findings = Vec::new();
    let mut in_structured = false;
    for line in body.lines() {
        if line.trim().eq_ignore_ascii_case("FINDINGS:") {
            in_structured = true;
            continue;
        }
        if in_structured {
            if let Some(c) = structured.captures(line) {
                let (file, line_no, problem) = if let (Some(file), Some(line_no), Some(problem)) =
                    (c.get(2), c.get(3), c.get(4))
                {
                    (
                        Some(file.as_str().trim().to_owned()),
                        line_no.as_str().parse().ok(),
                        problem.as_str().trim().to_owned(),
                    )
                } else {
                    (
                        None,
                        None,
                        c.get(6).map_or("", |m| m.as_str()).trim().to_owned(),
                    )
                };
                findings.push(Finding {
                    id: c[1].to_owned(),
                    file,
                    line: line_no,
                    problem,
                    blocking: !line
                        .trim_start()
                        .to_ascii_lowercase()
                        .starts_with("- [note]"),
                });
                continue;
            }
            // Only the trailer closes the block: wrapped continuation lines of a
            // finding are non-bullets and must not disable the unparsed-bullet rule.
            let lower = line.trim_start().to_ascii_lowercase();
            if ["reviewer:", "session:", "verdict:", "<!--"]
                .iter()
                .any(|marker| lower.starts_with(marker))
            {
                in_structured = false;
            }
        }
        if in_structured && !free.is_match(line) && line.trim_start().starts_with(['-', '*']) {
            // A bullet under the findings header that no format recognizes must
            // stay visible as an open, unlocated finding rather than vanish.
            findings.push(Finding {
                id: format!("unparsed-{}", findings.len() + 1),
                file: None,
                line: None,
                problem: line.trim().to_owned(),
                blocking: !line.to_ascii_lowercase().contains("[note]"),
            });
            continue;
        }
        if let Some(c) = free.captures(line) {
            let file = c[1].trim().to_owned();
            let line_no = c[2].parse().ok();
            let problem = c[3].trim().to_owned();
            let id = id_re.find(&problem).map_or_else(
                || format!("{file}:{}", c[2].trim()),
                |m| m.as_str().to_owned(),
            );
            findings.push(Finding {
                id,
                file: Some(file),
                line: line_no,
                problem,
                blocking: !line.to_ascii_lowercase().contains("[note]"),
            });
        }
    }
    findings
}

/// Parse a unified patch, requiring every hunk body to match its header
/// counts. An incomplete or truncated patch returns `None` so the caller treats
/// the evidence as unreadable instead of claiming coverage from it.
pub(crate) fn parse_hunks(patch: &str) -> Option<Vec<Hunk>> {
    let re = Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@").expect("hunk regex");
    let mut hunks = Vec::new();
    // (old lines still expected, new lines still expected)
    let mut remaining: Option<(u32, u32)> = None;
    for line in patch.lines() {
        // `\ No newline at end of file` follows the body line it qualifies,
        // including the line that completes a hunk.
        if line.starts_with('\\') && remaining.is_some() {
            continue;
        }
        if let Some((old, new)) = remaining.as_mut()
            && (*old > 0 || *new > 0)
        {
            match line.chars().next() {
                Some('\\') => {}
                Some('-') if *old > 0 => *old -= 1,
                Some('+') if *new > 0 => *new -= 1,
                Some(' ') | None if *old > 0 && *new > 0 => {
                    *old -= 1;
                    *new -= 1;
                }
                _ => return None,
            }
            continue;
        }
        if remaining.is_some_and(|(old, new)| old > 0 || new > 0) {
            return None;
        }
        let c = re.captures(line)?;
        let num = |i: usize, default: u32| -> Option<u32> {
            c.get(i).map_or(Some(default), |m| m.as_str().parse().ok())
        };
        let hunk = Hunk {
            old_start: num(1, 0)?,
            old_count: num(2, 1)?,
            new_start: num(3, 0)?,
            new_count: num(4, 1)?,
        };
        remaining = Some((hunk.old_count, hunk.new_count));
        hunks.push(hunk);
    }
    if remaining.is_some_and(|(old, new)| old > 0 || new > 0) {
        return None;
    }
    Some(hunks)
}

pub(crate) fn evaluate(
    findings: &[Finding],
    changed: &[ChangedFile],
    answers: &BTreeMap<String, String>,
) -> Vec<FindingResult> {
    findings
        .iter()
        .map(|finding| {
            if let Some(answer) = answers.get(&finding.id) {
                return FindingResult {
                    id: finding.id.clone(),
                    file: display_file(finding),
                    line: finding.line,
                    status: Status::Answered,
                    evidence: answer.clone(),
                    blocking: finding.blocking,
                };
            }
            let touched = finding
                .file
                .as_ref()
                .and_then(|file| changed.iter().find(|item| item.name == *file));
            let addressed = match (finding.file.as_ref(), touched) {
                // Without a file and line, a changed file proves nothing about
                // this finding: it needs an explicit --answer.
                (Some(_), Some(item)) => match finding.line {
                    Some(line) => item.hunks.iter().any(|h| {
                        let end = h.old_start.saturating_add(h.old_count.saturating_sub(1));
                        line.saturating_add(30) >= h.old_start && line.saturating_sub(30) <= end
                    }),
                    None => true,
                },
                (None, _) | (Some(_), None) => false,
            };
            let evidence = if addressed {
                let matched = touched.and_then(|item| match finding.line {
                    Some(line) => item.hunks.iter().find(|h| {
                        let end = h.old_start.saturating_add(h.old_count.saturating_sub(1));
                        line.saturating_add(30) >= h.old_start && line.saturating_sub(30) <= end
                    }),
                    None => item.hunks.first(),
                });
                matched.map_or_else(
                    || "changed file".to_owned(),
                    |h| {
                        format!(
                            "@@ -{},{} +{},{} @@",
                            h.old_start, h.old_count, h.new_start, h.new_count
                        )
                    },
                )
            } else {
                "no matching changed hunk".to_owned()
            };
            FindingResult {
                id: finding.id.clone(),
                file: display_file(finding),
                line: finding.line,
                status: if addressed {
                    Status::Addressed
                } else {
                    Status::Open
                },
                evidence,
                blocking: finding.blocking,
            }
        })
        .collect()
}

fn display_file(finding: &Finding) -> String {
    finding
        .file
        .clone()
        .unwrap_or_else(|| "unlocated".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_block_is_parsed_first() {
        let findings = parse_findings(
            "FINDINGS:\n- f-1 | src/a.rs:10 | fix this\n- f-2 | unlocated | explain",
        );
        assert_eq!(findings[0].id, "f-1");
        assert_eq!(findings[0].file.as_deref(), Some("src/a.rs"));
        assert_eq!(findings[1].line, None);
    }

    #[test]
    fn free_text_fixture_formats_are_parsed() {
        let findings = parse_findings(
            "Findings:\n- [blocking] Dockerfile 12 bad\n- Makefile:3 other\n- src/a.rs 20 id 7-r1-f1",
        );
        assert_eq!(findings.len(), 3);
        assert_eq!(findings[2].id, "7-r1-f1");
    }

    #[test]
    fn hunk_near_line_is_addressed_and_far_line_is_open() {
        let changed = vec![ChangedFile {
            name: "src/a.rs".to_owned(),
            hunks: vec![Hunk {
                old_start: 100,
                old_count: 1,
                new_start: 100,
                new_count: 1,
            }],
        }];
        let near = Finding {
            id: "near".to_owned(),
            file: Some("src/a.rs".to_owned()),
            line: Some(125),
            problem: "x".to_owned(),
            blocking: true,
        };
        let far = Finding {
            id: "far".to_owned(),
            file: Some("src/a.rs".to_owned()),
            line: Some(200),
            problem: "x".to_owned(),
            blocking: true,
        };
        let results = evaluate(&[near, far], &changed, &BTreeMap::new());
        assert_eq!(results[0].status, Status::Addressed);
        assert_eq!(results[1].status, Status::Open);
    }

    fn proximity_status(distance_below_hunk: u32) -> Status {
        let changed = vec![ChangedFile {
            name: "src/a.rs".to_owned(),
            hunks: vec![Hunk {
                old_start: 100,
                old_count: 1,
                new_start: 100,
                new_count: 1,
            }],
        }];
        let finding = Finding {
            id: "d".to_owned(),
            file: Some("src/a.rs".to_owned()),
            line: Some(100 + distance_below_hunk),
            problem: "x".to_owned(),
            blocking: true,
        };
        evaluate(&[finding], &changed, &BTreeMap::new())[0]
            .status
            .clone()
    }

    #[test]
    fn proximity_below_hunk_is_bounded_at_thirty_lines() {
        assert_eq!(proximity_status(30), Status::Addressed);
        assert_eq!(proximity_status(31), Status::Open);
        assert_eq!(proximity_status(60), Status::Open);
    }

    #[test]
    fn unrecognized_bullet_under_findings_is_kept_open() {
        let findings = parse_findings(
            "FINDINGS:\n- f-1 | src/a.rs:10 | ok\n- totally unrecognizable bullet\n* another odd one",
        );
        assert_eq!(findings.len(), 3);
        assert_eq!(findings[1].file, None);
        let results = evaluate(&findings, &[], &BTreeMap::new());
        assert_eq!(results[1].status, Status::Open);
        assert_eq!(results[2].status, Status::Open);
    }

    #[test]
    fn wrapped_continuation_does_not_hide_a_later_unmatched_bullet() {
        let body = "FINDINGS:\n- [blocking] src/a.rs 10 first problem that wraps\n  onto a continuation line\n- [blocking] a bullet with no file or line\nreviewer: x\nverdict: HOLD head:abc";
        let findings = parse_findings(body);
        assert!(
            findings
                .iter()
                .any(|f| f.problem.contains("no file or line")),
            "{findings:?}"
        );
    }

    #[test]
    fn notes_do_not_keep_a_repaired_blocker_open() {
        let findings = parse_findings(
            "FINDINGS:\n- [blocking] src/a.rs:10 | fixed\n- [note] src/a.rs:100 | follow up",
        );
        let changed = vec![ChangedFile {
            name: "src/a.rs".to_owned(),
            hunks: vec![Hunk {
                old_start: 1,
                old_count: 10,
                new_start: 1,
                new_count: 10,
            }],
        }];
        let results = evaluate(&findings, &changed, &BTreeMap::new());
        assert!(results[0].blocking);
        assert!(!results[1].blocking);
        assert_eq!(results[0].status, Status::Addressed);
        assert_eq!(results[1].status, Status::Open);
    }

    #[test]
    fn trailer_closes_the_findings_block() {
        let body = "FINDINGS:\n- garbled\nreviewer: x\n- bullet after trailer";
        assert_eq!(parse_findings(body).len(), 1);
    }

    #[test]
    fn body_with_no_findings_parses_empty() {
        assert!(parse_findings("HOLD but no recognizable list\nverdict: HOLD head:x").is_empty());
    }

    #[test]
    fn answers_and_unlocated_findings() {
        let findings = vec![Finding {
            id: "u".to_owned(),
            file: None,
            line: None,
            problem: "x".to_owned(),
            blocking: true,
        }];
        assert_eq!(
            evaluate(&findings, &[], &BTreeMap::new())[0].status,
            Status::Open
        );
        let mut answers = BTreeMap::new();
        answers.insert("u".to_owned(), "explained".to_owned());
        assert_eq!(
            evaluate(&findings, &[], &answers)[0].status,
            Status::Answered
        );
        let changed = vec![ChangedFile {
            name: "src/any.rs".to_owned(),
            hunks: vec![Hunk {
                old_start: 1,
                old_count: 1,
                new_start: 1,
                new_count: 1,
            }],
        }];
        // A changed file does not answer an unlocated finding.
        assert_eq!(
            evaluate(&findings, &changed, &BTreeMap::new())[0].status,
            Status::Open
        );
    }

    #[test]
    fn captured_hold_fixtures_are_parseable() {
        let value: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/repair-check/recent-holds.json"
        ))
        .expect("fixture JSON");
        let comments = value.as_array().expect("fixture array");
        assert_eq!(comments.len(), 20);
        assert!(comments.iter().all(|entry| {
            !parse_findings(entry["comment"]["body"].as_str().unwrap_or_default()).is_empty()
        }));
    }

    #[test]
    fn hunks_use_held_side_coordinates() {
        // A preceding insertion shifts new-side lines by 50; the finding's
        // line 10 is in the held commit.
        let patch = "@@ -10,1 +60,1 @@\n-a\n+b\n";
        let hunks = parse_hunks(patch).expect("complete patch");
        let changed = vec![ChangedFile {
            name: "src/a.rs".to_owned(),
            hunks,
        }];
        let finding = |line| Finding {
            id: "f".to_owned(),
            file: Some("src/a.rs".to_owned()),
            line: Some(line),
            problem: "x".to_owned(),
            blocking: true,
        };
        let at_held = evaluate(&[finding(10)], &changed, &BTreeMap::new());
        assert_eq!(at_held[0].status, Status::Addressed);
        assert!(at_held[0].evidence.starts_with("@@ -10,1 +60,1 @@"));
        // Line 60 matches only if new-side coordinates were used.
        assert_eq!(
            evaluate(&[finding(60)], &changed, &BTreeMap::new())[0].status,
            Status::Open
        );
    }

    #[test]
    fn no_newline_marker_after_the_last_body_line_is_valid() {
        let patch = "@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+c\n\\ No newline at end of file";
        assert_eq!(parse_hunks(patch).expect("valid patch").len(), 1);
    }

    #[test]
    fn incomplete_patch_bodies_are_unreadable() {
        assert!(parse_hunks("").expect("empty patch").is_empty());
        assert!(parse_hunks("@@ -1,2 +1,2 @@\n a\n-b\n+c").is_some());
        assert!(parse_hunks("@@ -1,4 +1,4 @@\n a\n-b\n+c").is_none());
        assert!(parse_hunks("@@ -1,2 +1,2 @@\n a\n-b\n+c\n@@ -9,3 +9,3 @@\n x").is_none());
        assert!(parse_hunks("not a hunk header").is_none());
    }
}
