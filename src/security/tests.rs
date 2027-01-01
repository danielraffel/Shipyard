//! Every repository, alert and advisory here is invented.

use std::cell::RefCell;
use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::gather::{Options, repository};
use super::scans::{ScanStatus, classify};
use super::transport::{GitHubRead, OsvQuery, Page, ReadError, github_read_args, parse_response};
use super::{
    EXIT_SECURITY_OPEN, EXIT_SECURITY_UNKNOWN, PinStatus, RepoReport, Report, SourceState, render,
};

const REPO: &str = "example/widget";
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn now() -> DateTime<Utc> {
    "2030-06-30T12:00:00Z".parse().expect("timestamp")
}

fn options() -> Options {
    Options {
        now: now(),
        stale_days: 7,
        history_days: 14,
        max_alert_pages: 3,
        max_analysis_pages: 2,
    }
}

/// Answers by exact path; an unlisted path is a 404.
#[derive(Default)]
struct FakeGitHub(
    BTreeMap<String, Result<Page, ReadError>>,
    RefCell<BTreeMap<String, bool>>,
);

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
    fn get(&self, path: &str, raw: bool) -> Result<Page, ReadError> {
        self.1.borrow_mut().insert(path.to_owned(), raw);
        self.0.get(path).cloned().unwrap_or_else(|| {
            Err(ReadError {
                status: Some(404),
                message: "Not Found".to_owned(),
            })
        })
    }
}

struct FakeOsv<F: Fn(&Value) -> Result<Value, String>> {
    answer: F,
    asked: RefCell<Vec<Value>>,
}

impl<F: Fn(&Value) -> Result<Value, String>> FakeOsv<F> {
    fn new(answer: F) -> Self {
        Self {
            answer,
            asked: RefCell::new(Vec::new()),
        }
    }
}

impl<F: Fn(&Value) -> Result<Value, String>> OsvQuery for FakeOsv<F> {
    fn query(&self, body: &Value) -> Result<Value, String> {
        self.asked.borrow_mut().push(body.clone());
        (self.answer)(body)
    }
}

type Answer = fn(&Value) -> Result<Value, String>;

fn silent_osv() -> FakeOsv<Answer> {
    FakeOsv::new(|_| Ok(json!({})))
}

const META: &str = "repos/example/widget";
const DEPENDABOT: &str = "repos/example/widget/dependabot/alerts?state=open&per_page=100";
const ALERTS: &str = "repos/example/widget/code-scanning/alerts?state=open&per_page=100";
const ANALYSES: &str = "repos/example/widget/code-scanning/analyses?ref=refs%2Fheads%2Fmain&sort=created&direction=desc&per_page=100";
const MANIFEST: &str = "repos/example/widget/contents/tools/deps/manifest.json?ref=main";

fn analysis(category: &str, created_at: &str, error: &str) -> Value {
    json!({
        "tool": {"name": "Scanner"},
        "analysis_key": "scan.yml:analyze",
        "category": category,
        "environment": "{}",
        "created_at": created_at,
        "commit_sha": COMMIT,
        "error": error,
        "warning": "",
    })
}

/// A repository with every source readable and nothing open.
fn quiet() -> FakeGitHub {
    FakeGitHub::default()
        .ok(META, &json!({"default_branch": "main"}))
        .ok(DEPENDABOT, &json!([]))
        .ok(ALERTS, &json!([]))
        .ok(
            ANALYSES,
            &json!([analysis("/language:a", "2030-06-30T00:00:00Z", "")]),
        )
}

fn read(github: &FakeGitHub, osv: &dyn OsvQuery) -> RepoReport {
    repository(github, osv, REPO, &options())
}

fn report(repo: RepoReport) -> Report {
    Report::new(now(), 7, vec![repo])
}

fn human(report: &Report) -> String {
    let mut out = Vec::new();
    render::write_human(&mut out, report).expect("render");
    String::from_utf8(out).expect("utf-8")
}

#[test]
fn a_quiet_repository_exits_zero() {
    let report = report(read(&quiet(), &silent_osv()));
    assert!(report.complete, "{}", human(&report));
    assert_eq!(report.open, 0);
    assert_eq!(report.exit_code(), 0);
}

#[test]
fn an_unreadable_source_is_not_reported_as_zero() {
    let github = quiet().fail(
        DEPENDABOT,
        403,
        "Dependabot alerts are disabled for this repository.",
    );
    let report = report(read(&github, &silent_osv()));
    let source = &report.repos[0].dependabot;
    assert_eq!(source.state, SourceState::Unavailable);
    assert!(source.items.is_none());
    assert!(!report.complete);
    assert_eq!(report.exit_code(), EXIT_SECURITY_UNKNOWN);
    let json = serde_json::to_value(&report).expect("json");
    assert_eq!(json["repos"][0]["dependabot"]["items"], Value::Null);
    let page = human(&report);
    assert!(
        page.contains("Dependabot alerts [UNAVAILABLE] HTTP 403"),
        "{page}"
    );
    assert!(!page.contains("Dependabot alerts [ok]"), "{page}");
}

#[test]
fn an_unreadable_repository_checks_nothing() {
    let report = report(read(&FakeGitHub::default(), &silent_osv()));
    assert_eq!(report.exit_code(), EXIT_SECURITY_UNKNOWN);
    assert_eq!(
        report.repos[0].known_vulnerabilities.state,
        SourceState::Unavailable
    );
}

#[test]
fn open_findings_win_over_an_unreadable_source() {
    let github = quiet().fail(ALERTS, 404, "no analysis found").ok(
        DEPENDABOT,
        &json!([{
            "number": 4,
            "dependency": {"package": {"name": "leftpad"}, "manifest_path": "package.json"},
            "security_advisory": {"severity": "high"},
            "security_vulnerability": {"first_patched_version": {"identifier": "2.0.0"}},
            "html_url": "https://example.invalid/4",
        }]),
    );
    let report = report(read(&github, &silent_osv()));
    assert_eq!(report.exit_code(), EXIT_SECURITY_OPEN);
    assert!(!report.complete);
    let alert = &report.repos[0].dependabot.items.as_ref().expect("read")[0];
    assert_eq!(alert.package, "leftpad");
    assert_eq!(alert.first_patched_version.as_deref(), Some("2.0.0"));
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
    let report = report(read(&github, &silent_osv()));
    let groups = report.repos[0].code_scanning.items.as_ref().expect("read");
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].alerts.len(), 2);
    assert_eq!(groups[0].alerts[0].path, "src/a.c:3");
    assert_eq!(groups[0].alerts[0].age_days, Some(10));
    assert_eq!(report.open, 3);
}

#[test]
fn a_page_limit_is_reported_and_is_not_complete() {
    let github = quiet()
        .page(
            ANALYSES,
            &json!([analysis("/language:a", "2030-06-30T00:00:00Z", "")]),
            "second",
        )
        .page(
            "second",
            &json!([analysis("/language:a", "2030-06-29T00:00:00Z", "")]),
            "third",
        );
    let report = report(read(&github, &silent_osv()));
    let scans = &report.repos[0].scans;
    assert_eq!(scans.state, SourceState::Partial);
    let detail = scans.detail.as_deref().expect("detail");
    assert!(
        detail.contains("page limit reached after 2 pages"),
        "{detail}"
    );
    assert!(detail.contains("2030-06-29"), "{detail}");
    assert_eq!(report.exit_code(), EXIT_SECURITY_UNKNOWN);
}

#[test]
fn a_failed_later_page_keeps_what_was_read_as_partial() {
    let github = quiet()
        .page(DEPENDABOT, &json!([{"number": 1}]), "second")
        .fail("second", 500, "boom");
    let report = report(read(&github, &silent_osv()));
    let source = &report.repos[0].dependabot;
    assert_eq!(source.state, SourceState::Partial);
    assert_eq!(source.items.as_ref().map(Vec::len), Some(1));
    // The open finding wins the exit code, and the report is still not whole.
    assert_eq!(report.exit_code(), EXIT_SECURITY_OPEN);
    assert!(!report.complete);
}

#[test]
fn only_the_newest_record_of_a_configuration_counts() {
    let (configs, unreadable) = classify(
        &[
            analysis("/language:a", "2030-06-28T00:00:00Z", "old failure"),
            analysis("/language:a", "2030-06-30T00:00:00Z", ""),
            analysis("/language:b", "2030-06-30T00:00:00Z", "fresh failure"),
            analysis("/language:b", "2030-06-28T00:00:00Z", ""),
        ],
        now(),
        7,
    );
    assert_eq!(unreadable, 0);
    assert_eq!(configs.len(), 2);
    assert_eq!(configs[0].status, ScanStatus::Ok);
    assert_eq!(configs[1].status, ScanStatus::Broken);
}

#[test]
fn stale_and_retired_are_told_apart() {
    let only = classify(
        &[analysis("/language:a", "2030-06-01T00:00:00Z", "")],
        now(),
        7,
    )
    .0;
    assert_eq!(only[0].status, ScanStatus::Stale);

    let with_live_sibling = classify(
        &[
            analysis("/language:a", "2030-06-01T00:00:00Z", "gone"),
            analysis("/language:b", "2030-06-30T00:00:00Z", ""),
        ],
        now(),
        7,
    )
    .0;
    assert_eq!(with_live_sibling[0].status, ScanStatus::RetiredOrStale);
    assert_eq!(with_live_sibling[1].status, ScanStatus::Ok);
}

#[test]
fn a_leg_that_failed_minutes_before_its_sibling_is_broken_not_retired() {
    let configs = classify(
        &[
            analysis("/language:a", "2030-06-30T00:00:00Z", "exit 1"),
            analysis("/language:b", "2030-06-30T00:05:00Z", ""),
        ],
        now(),
        7,
    )
    .0;
    assert_eq!(configs[0].status, ScanStatus::Broken);
}

#[test]
fn no_analysis_is_unavailable() {
    let empty = read(&quiet().ok(ANALYSES, &json!([])), &silent_osv());
    assert_eq!(empty.scans.state, SourceState::Unavailable);
    let missing = read(
        &quiet().fail(ANALYSES, 404, "no analysis found"),
        &silent_osv(),
    );
    assert_eq!(missing.scans.state, SourceState::Unavailable);
}

fn manifest(rows: &Value) -> FakeGitHub {
    quiet().ok(MANIFEST, &json!({"dependencies": rows}))
}

fn row(name: &str, repository: &str, upstream: &Value) -> Value {
    json!({"name": name, "version": "1.0", "repository": repository, "upstream": upstream})
}

#[test]
fn pins_are_looked_up_by_commit_or_tag_and_first_party_never_leaves() {
    let github = manifest(&json!([
        row(
            "by-commit",
            "https://github.com/other/c.git",
            &json!({"kind": "git-commit", "ref": COMMIT})
        ),
        row(
            "by-tag",
            "https://github.com/other/t.git",
            &json!({"kind": "git-tag", "ref": "v1.0"})
        ),
        row(
            "release",
            "https://github.com/other/r.git/",
            &json!({"kind": "github_release", "tag": "v2.0"})
        ),
        row(
            "floating",
            "https://github.com/other/f.git",
            &json!({"kind": "git-branch", "ref": "main"})
        ),
        row(
            "ours",
            "https://github.com/Generous-Corp/x.git",
            &json!({"kind": "git-tag", "ref": "v1"})
        ),
        row(
            "mine",
            "https://github.com/danielraffel/y",
            &json!({"kind": "git-commit", "ref": COMMIT})
        ),
    ]));
    let osv = FakeOsv::new(|_| Ok(json!({"vulns": []})));
    let report = report(read(&github, &osv));
    let pins = report.repos[0]
        .known_vulnerabilities
        .items
        .as_ref()
        .expect("read");
    let status: Vec<_> = pins.iter().map(|pin| pin.status).collect();
    assert_eq!(
        status,
        [
            PinStatus::NoAdvisoryFound,
            PinStatus::NoAdvisoryFound,
            PinStatus::NoAdvisoryFound,
            PinStatus::NotChecked,
            PinStatus::SkippedFirstParty,
            PinStatus::SkippedFirstParty,
        ]
    );
    assert_eq!(
        *osv.asked.borrow(),
        [
            json!({"commit": COMMIT}),
            json!({"version": "v1.0", "package": {"name": "https://github.com/other/t", "ecosystem": "GIT"}}),
            json!({"version": "v2.0", "package": {"name": "https://github.com/other/r", "ecosystem": "GIT"}}),
        ]
    );
    let page = human(&report).to_lowercase();
    assert!(page.contains("no advisory found"));
    assert!(page.contains("not checked (1): floating 1.0\n"), "{page}");
    assert!(!page.contains("clean") && !page.contains(" safe"), "{page}");
}

#[test]
fn a_reviewed_advisory_is_shown_but_not_open() {
    let mut reviewed = row(
        "lib",
        "https://github.com/other/c.git",
        &json!({"kind": "git-commit", "ref": COMMIT}),
    );
    reviewed["advisories_reviewed"] = json!([
        {"id": "CVE-2030-1", "reason": "feature not built"},
        {"id": "OSV-2", "reason": "  "},
    ]);
    let github = manifest(&json!([reviewed]));
    // The first is matched through an alias; the second has no reason.
    let osv = FakeOsv::new(|body| {
        Ok(if body.get("page_token").is_none() {
            json!({"vulns": [{"id": "OSV-1", "aliases": ["CVE-2030-1"]}], "next_page_token": "p2"})
        } else {
            json!({"vulns": [
                {"id": "OSV-2", "summary": "Open advisory"},
                {"id": "OSV-3", "withdrawn": "2030-06-30T00:00:00Z"},
            ]})
        })
    });
    let report = report(read(&github, &osv));
    let pin = &report.repos[0]
        .known_vulnerabilities
        .items
        .as_ref()
        .expect("read")[0];
    assert_eq!(pin.reviewed.len(), 1);
    assert_eq!(pin.reviewed[0].id, "OSV-1");
    assert_eq!(pin.open.len(), 1);
    assert_eq!(pin.open[0].id, "OSV-2");
    assert_eq!(report.open, 1);
    let page = human(&report);
    assert!(page.contains("    lib 1.0: OSV-2 Open advisory\n"));
    assert!(page.contains("    lib 1.0: OSV-1 reviewed: feature not built\n"));
    assert!(!page.contains("OSV-3"));
}

#[test]
fn manifest_uses_raw_accept_only_for_contents() {
    const RAW: &str = "Accept: application/vnd.github.raw+json";
    let github = manifest(&json!([]));
    let repo = read(&github, &silent_osv());
    assert_eq!(repo.known_vulnerabilities.state, SourceState::Ok);
    for path in [META, DEPENDABOT, ALERTS, ANALYSES, MANIFEST] {
        assert_eq!(
            github.1.borrow().get(path),
            Some(&(path == MANIFEST)),
            "{path}"
        );
    }
    assert_eq!(
        github_read_args(MANIFEST, true),
        ["api", "-i", "-H", RAW, MANIFEST]
    );
    assert_eq!(github_read_args(META, false), ["api", "-i", META]);
}

#[test]
fn ambiguous_repository_never_sends_a_commit() {
    let osv = silent_osv();
    for repository in [
        None,
        Some(""),
        Some("owner/lib"),
        Some("https://github.com"),
        Some("https://github.com.:443/Generous-Corp/lib"),
    ] {
        let mut pin =
            json!({"name": "lib", "upstream": {"kind": "git-tag", "ref": "v1", "commit": COMMIT}});
        if let Some(repository) = repository {
            pin["repository"] = json!(repository);
        }
        let repo = read(&manifest(&json!([pin])), &osv);
        assert_eq!(
            repo.known_vulnerabilities.items.expect("pins")[0].status,
            PinStatus::NotChecked
        );
    }
    assert!(osv.asked.borrow().is_empty());
}

#[test]
fn security_usage_includes_the_history_window() {
    let reference = include_str!("../../docs/cli-reference.md");
    assert!(
        reference
            .lines()
            .any(|line| line.starts_with("shipyard security ")
                && line.contains("[--history-days N]"))
    );
}

#[test]
fn a_failed_lookup_is_partial_and_never_no_advisory_found() {
    let github = manifest(&json!([row(
        "lib",
        "https://github.com/other/c.git",
        &json!({"kind": "git-commit", "ref": COMMIT}),
    )]));
    let endless = json!({"next_page_token": "more"});
    for answer in [
        Err("timed out".to_owned()),
        Ok(json!([])),
        Ok(json!({"vulns": null})),
        Ok(endless.clone()),
    ] {
        let requests = if answer.as_ref() == Ok(&endless) {
            20
        } else {
            1
        };
        let osv = FakeOsv::new(|_| answer.clone());
        let report = report(read(&github, &osv));
        let source = &report.repos[0].known_vulnerabilities;
        assert_eq!(source.state, SourceState::Partial, "{answer:?}");
        assert_eq!(
            source.items.as_ref().expect("read")[0].status,
            PinStatus::LookupFailed
        );
        assert_eq!(report.exit_code(), EXIT_SECURITY_UNKNOWN);
        assert_eq!(osv.asked.borrow().len(), requests);
    }
}

#[test]
fn an_unreadable_manifest_is_unavailable_but_an_absent_one_is_not() {
    let absent = read(&quiet(), &silent_osv());
    assert_eq!(absent.known_vulnerabilities.state, SourceState::Ok);
    let forbidden = read(&quiet().fail(MANIFEST, 403, "denied"), &silent_osv());
    assert_eq!(
        forbidden.known_vulnerabilities.state,
        SourceState::Unavailable
    );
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
        DEPENDABOT,
        401,
        "bad token ghs_abcdefghijklmnopqrstuvwxyz \u{1b}[2J",
    );
    let page = human(&report(read(&github, &silent_osv())));
    assert!(!page.contains("ghs_"), "{page}");
    assert!(!page.contains('\u{1b}'), "{page}");
}

#[test]
fn a_branch_pin_is_looked_up_only_when_its_version_is_a_commit() {
    let mut pinned = row(
        "pinned",
        "https://github.com/other/p.git",
        &json!({"kind": "git-branch", "ref": "dev"}),
    );
    pinned["version"] = json!(COMMIT);
    let mut archive = row(
        "archive",
        "https://github.com/other/a.git",
        &json!({"kind": "url-snapshot", "ref": "https://example.invalid/a.tgz"}),
    );
    archive["version"] = json!(COMMIT);
    let osv = silent_osv();
    let report = report(read(&manifest(&json!([pinned, archive])), &osv));
    let pins = report.repos[0]
        .known_vulnerabilities
        .items
        .as_ref()
        .expect("read");
    assert_eq!(pins[0].status, PinStatus::NoAdvisoryFound);
    assert_eq!(pins[1].status, PinStatus::NotChecked);
    assert_eq!(*osv.asked.borrow(), [json!({"commit": COMMIT})]);
}

#[test]
fn a_failed_second_lookup_is_named_even_when_the_first_found_something() {
    let github = manifest(&json!([row(
        "lib",
        "https://github.com/other/t.git",
        &json!({"kind": "git-tag", "ref": "v1.0", "commit": COMMIT}),
    )]));
    let osv = FakeOsv::new(|body| {
        if body.get("commit").is_some() {
            Ok(json!({"vulns": [{"id": "OSV-9"}]}))
        } else {
            Err("timed out".to_owned())
        }
    });
    let report = report(read(&github, &osv));
    assert_eq!(
        report.repos[0].known_vulnerabilities.state,
        SourceState::Partial
    );
    let page = human(&report);
    assert!(page.contains("lib 1.0: lookup failed: timed out"), "{page}");
}

#[test]
fn a_covered_history_window_is_complete_although_more_pages_exist() {
    // "third" is not listed by the fake, so asking for it would fail.
    let github = quiet()
        .page(
            ANALYSES,
            &json!([analysis("/language:a", "2030-06-30T00:00:00Z", "")]),
            "second",
        )
        .page(
            "second",
            &json!([
                analysis("/language:a", "2030-06-20T00:00:00Z", ""),
                analysis("/language:a", "2030-06-01T00:00:00Z", ""),
            ]),
            "third",
        );
    let report = report(read(&github, &silent_osv()));
    let scans = &report.repos[0].scans;
    assert_eq!(scans.state, SourceState::Ok, "{:?}", scans.detail);
    assert_eq!(
        scans.detail.as_deref(),
        Some("configurations silent for longer than 14 days are not listed")
    );
    assert_eq!(report.exit_code(), 0);
}

#[test]
fn a_configuration_silent_inside_the_window_still_shows() {
    let github = quiet().page(
        ANALYSES,
        &json!([
            analysis("/language:a", "2030-06-30T00:00:00Z", ""),
            analysis("/language:b", "2030-06-20T00:00:00Z", ""),
            analysis("/language:c", "2030-05-01T00:00:00Z", ""),
        ]),
        "second",
    );
    let report = report(read(&github, &silent_osv()));
    let configs = report.repos[0].scans.items.as_ref().expect("read");
    let status: Vec<_> = configs.iter().map(|scan| scan.status).collect();
    // The record older than the window was read, so it is judged too.
    assert_eq!(
        status,
        [
            ScanStatus::Ok,
            ScanStatus::RetiredOrStale,
            ScanStatus::RetiredOrStale
        ]
    );
}

#[test]
fn many_unchecked_pins_are_counted_and_only_some_named() {
    let rows: Vec<Value> = (1..=8)
        .map(|n| {
            row(
                &format!("pin{n}"),
                "https://example.invalid/x",
                &json!({"kind": "none"}),
            )
        })
        .collect();
    let report = report(read(&manifest(&json!(rows)), &silent_osv()));
    let page = human(&report);
    assert!(page.contains("not checked (8): pin1 1.0;"), "{page}");
    assert!(page.contains("and 3 more"), "{page}");
    assert!(!page.contains("pin6"), "{page}");
    let json = serde_json::to_string(&report).expect("json");
    assert!(json.contains("pin8"));
}

#[test]
fn the_json_names_what_is_and_is_not_covered() {
    let json = serde_json::to_value(report(read(&quiet(), &silent_osv()))).expect("json");
    assert_eq!(
        json["covers"],
        json!([
            "code-scanning alerts",
            "scan health",
            "Dependabot alerts",
            "pinned sources"
        ])
    );
    assert_eq!(json["not_covered"], json!([]));
}

#[test]
fn remote_text_loses_every_directional_mark() {
    let marks = [
        '\u{061c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202e}', '\u{2066}', '\u{2069}',
    ];
    for mark in marks {
        assert_eq!(super::clean(&format!("a{mark}b")), "a b", "{mark:?}");
    }
}

#[test]
fn legs_that_differ_past_the_display_limit_stay_apart() {
    let leg = |name: &str, created: &str, error: &str| {
        json!({
            "tool": {"name": "CodeQL"},
            "analysis_key": "ci.yml:analyze",
            "category": "cpp",
            "environment": format!("{{\"pad\":\"{}\",\"os\":\"{name}\"}}", "x".repeat(400)),
            "created_at": created,
            "error": error,
        })
    };
    let records = [
        leg("linux", "2030-06-30T10:00:00Z", ""),
        leg("macos", "2030-06-29T10:00:00Z", "build failed"),
    ];
    let (configs, _) = classify(&records, now(), 7);
    let statuses: Vec<ScanStatus> = configs.iter().map(|scan| scan.status).collect();
    assert_eq!(configs.len(), 2, "{statuses:?}");
    assert!(statuses.contains(&ScanStatus::Broken), "{statuses:?}");
    assert_eq!(configs[0].environment, configs[1].environment);
    assert_ne!(configs[0].identity, configs[1].identity);
    let printed = serde_json::to_value(&configs).expect("json");
    assert!(printed[0].get("identity").is_none(), "{printed}");
}

#[test]
fn the_page_prints_each_dependabot_alert_with_its_fix_or_none() {
    let alert = |number: u64, package: &str, fix: Value| {
        json!({
            "number": number,
            "dependency": {"package": {"name": package}, "manifest_path": "web/package.json"},
            "security_advisory": {"severity": "high"},
            "security_vulnerability": {"first_patched_version": fix},
            "html_url": format!("https://example.invalid/{number}"),
        })
    };
    let github = quiet().ok(
        DEPENDABOT,
        &json!([
            alert(4, "leftpad", json!({"identifier": "2.0.0"})),
            alert(5, "rightpad", Value::Null),
        ]),
    );
    let page = human(&report(read(&github, &silent_osv())));
    for row in [
        "    2 open\n",
        "    #4 high leftpad (web/package.json); fixed in 2.0.0\n      https://example.invalid/4\n",
        "    #5 high rightpad (web/package.json); fixed in no release\n      https://example.invalid/5\n",
    ] {
        assert!(page.contains(row), "{row:?} missing from {page}");
    }
}

#[test]
fn lookups_stop_after_three_failures_in_a_row() {
    let rows: Vec<Value> = (0..6)
        .map(|n| {
            row(
                &format!("lib{n}"),
                "https://github.com/other/c",
                &json!({"kind": "git-commit", "ref": COMMIT}),
            )
        })
        .collect();
    let down = FakeOsv::new(|_| Err("timed out".to_owned()));
    let report = report(read(&manifest(&json!(rows)), &down));
    assert_eq!(down.asked.borrow().len(), 3);
    let pins = report.repos[0]
        .known_vulnerabilities
        .items
        .as_ref()
        .expect("read");
    assert!(pins.iter().all(|pin| pin.status == PinStatus::LookupFailed));
    let last = pins[5].note.as_deref().expect("note");
    assert!(last.contains("not asked"), "{last}");

    // An answer starts the count again.
    let calls = std::cell::Cell::new(0);
    let flaky = FakeOsv::new(|_| {
        calls.set(calls.get() + 1);
        if calls.get() % 3 == 0 {
            Ok(json!({}))
        } else {
            Err("timed out".to_owned())
        }
    });
    read(&manifest(&json!(rows)), &flaky);
    assert_eq!(flaky.asked.borrow().len(), 6);
}
