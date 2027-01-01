//! Every repository and alert here is invented.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::gather::{Options, repository};
use super::transport::{GitHubRead, Page, ReadError, parse_response};
use super::{EXIT_SECURITY_OPEN, EXIT_SECURITY_UNKNOWN, RepoReport, Report, SourceState, render};

const REPO: &str = "example/widget";
fn now() -> DateTime<Utc> {
    "2030-06-30T12:00:00Z".parse().expect("timestamp")
}

fn options() -> Options {
    Options {
        now: now(),
        max_alert_pages: 3,
    }
}

/// Answers by exact path; an unlisted path is a 404.
#[derive(Default)]
struct FakeGitHub(BTreeMap<String, Result<Page, ReadError>>);

impl FakeGitHub {
    fn ok(mut self, path: &str, body: &Value) -> Self {
        self.0.insert(
            path.to_owned(),
            Ok(Page {
                body: body.to_string(),
                next: None,
            }),
        );
        self
    }

    fn page(mut self, path: &str, body: &Value, next: &str) -> Self {
        self.0.insert(
            path.to_owned(),
            Ok(Page {
                body: body.to_string(),
                next: Some(next.to_owned()),
            }),
        );
        self
    }

    fn fail(mut self, path: &str, status: u16, message: &str) -> Self {
        self.0.insert(
            path.to_owned(),
            Err(ReadError {
                status: Some(status),
                message: message.to_owned(),
            }),
        );
        self
    }
}

impl GitHubRead for FakeGitHub {
    fn get(&self, path: &str) -> Result<Page, ReadError> {
        self.0.get(path).cloned().unwrap_or_else(|| {
            Err(ReadError {
                status: Some(404),
                message: "Not Found".to_owned(),
            })
        })
    }
}

const ALERTS: &str = "repos/example/widget/code-scanning/alerts?state=open&per_page=100";
/// A repository with every covered source readable and nothing open.
fn quiet() -> FakeGitHub {
    FakeGitHub::default().ok(ALERTS, &json!([]))
}

fn read(github: &FakeGitHub) -> RepoReport {
    repository(github, REPO, &options())
}

fn report(repo: RepoReport) -> Report {
    Report::new(now(), vec![repo])
}

fn human(report: &Report) -> String {
    let mut out = Vec::new();
    render::write_human(&mut out, report).expect("render");
    String::from_utf8(out).expect("utf-8")
}

#[test]
fn a_quiet_repository_exits_zero() {
    let report = report(read(&quiet()));
    assert!(report.complete, "{}", human(&report));
    assert_eq!(report.open, 0);
    assert_eq!(report.exit_code(), 0);
}

#[test]
fn an_unreadable_source_is_not_reported_as_zero() {
    let github = quiet().fail(
        ALERTS,
        403,
        "Code scanning is not enabled for this repository.",
    );
    let report = report(read(&github));
    let source = &report.repos[0].code_scanning;
    assert_eq!(source.state, SourceState::Unavailable);
    assert!(source.items.is_none());
    assert!(!report.complete);
    assert_eq!(report.exit_code(), EXIT_SECURITY_UNKNOWN);
    let json = serde_json::to_value(&report).expect("json");
    assert_eq!(json["repos"][0]["code_scanning"]["items"], Value::Null);
    let page = human(&report);
    assert!(
        page.contains("Code-scanning alerts [UNAVAILABLE] HTTP 403"),
        "{page}"
    );
    assert!(!page.contains("Code-scanning alerts [ok]"), "{page}");
}

#[test]
fn an_unreadable_repository_checks_nothing() {
    let report = report(read(&FakeGitHub::default()));
    assert_eq!(report.exit_code(), EXIT_SECURITY_UNKNOWN);
    assert_eq!(
        report.repos[0].code_scanning.state,
        SourceState::Unavailable
    );
}

#[test]
fn code_alerts_are_grouped_by_rule_across_pages() {
    let alert = |number: u64, rule: &str| {
        json!({
            "number": number,
            "created_at": "2030-06-20T12:00:00Z",
            "tool": {"name": "Scanner"},
            "rule": {"id": rule, "severity": "warning"},
            "most_recent_instance": {"location": {"path": "src/a.c", "start_line": 3}},
        })
    };
    let github = quiet()
        .page(
            ALERTS,
            &json!([alert(1, "r/one"), alert(2, "r/two")]),
            "next",
        )
        .ok("next", &json!([alert(3, "r/one")]));
    let report = report(read(&github));
    let groups = report.repos[0].code_scanning.items.as_ref().expect("read");
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].alerts.len(), 2);
    assert_eq!(groups[0].alerts[0].path, "src/a.c:3");
    assert_eq!(groups[0].alerts[0].age_days, Some(10));
    assert_eq!(report.open, 3);
}

#[test]
fn a_response_is_split_into_status_next_page_and_body() {
    let page = parse_response(
        "HTTP/2.0 200 OK\r\nLink: <https://api.github.com/repositories/1/x?after=a>; rel=\"next\", \
         <https://api.github.com/repositories/1/x>; rel=\"first\"\r\n\r\n[]",
        None,
    )
    .expect("page");
    assert_eq!(page.next.as_deref(), Some("repositories/1/x?after=a"));
    assert_eq!(page.body, "[]");
    let error = parse_response(
        "HTTP/2.0 403 Forbidden\r\n\r\n{\"message\":\"disabled\"}",
        Some("gh failed".to_owned()),
    )
    .expect_err("403");
    assert_eq!(error.to_string(), "HTTP 403: disabled");
    assert!(parse_response("garbage", None).is_err());
    assert!(
        parse_response(
            "HTTP/2.0 200 OK\r\nLink: <https://elsewhere.invalid/x>; rel=\"next\"\r\n\r\n[]",
            None,
        )
        .is_err()
    );
}

#[test]
fn remote_text_cannot_carry_tokens_or_terminal_escapes() {
    let github = quiet().fail(
        ALERTS,
        401,
        "bad token ghs_abcdefghijklmnopqrstuvwxyz \u{1b}[2J",
    );
    let page = human(&report(read(&github)));
    assert!(!page.contains("ghs_"), "{page}");
    assert!(!page.contains('\u{1b}'), "{page}");
}

#[test]
fn open_findings_win_over_a_partial_source() {
    let github = quiet()
        .page(ALERTS, &json!([{"number": 1}]), "second")
        .fail("second", 500, "boom");
    let report = report(read(&github));
    let source = &report.repos[0].code_scanning;
    assert_eq!(source.state, SourceState::Partial);
    assert_eq!(source.items.as_ref().map(Vec::len), Some(1));
    assert_eq!(report.exit_code(), EXIT_SECURITY_OPEN);
    assert!(!report.complete);
}

#[test]
fn page_limit_and_sources_not_covered_are_said() {
    let github = quiet()
        .page(ALERTS, &json!([]), "second")
        .page("second", &json!([]), "third")
        .page("third", &json!([]), "fourth");
    let report = report(read(&github));
    assert_eq!(report.exit_code(), EXIT_SECURITY_UNKNOWN);
    let page = human(&report);
    assert!(page.contains("page limit reached after 3 pages"), "{page}");
    assert!(
        page.contains("NOT checked: scan health, Dependabot alerts, pinned sources."),
        "{page}"
    );
}
