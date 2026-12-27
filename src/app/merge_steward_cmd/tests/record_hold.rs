use super::*;
use crate::app::merge_steward_cmd::{
    blocked_on::{self as row_state, GateRead, RowFacts},
    record_hold::{self, Outcome},
    scheduling_loop::state_for,
};
use chrono::Duration;

const CONFIG: &str = r#"
[merge_steward.record_hold."acme/app"]
enabled = true
branches = ["automation/ledger"]
paths = ["records/ledger/"]
release_branches = ["automation/version-bump"]
max_wait_minutes = 360
"#;
const FILES: &str = r#"[{"filename":"records/ledger/x","status":"modified"}]"#;
const QUEUE: &str = r#"[{"position":1,"enqueuedAt":"2026-11-23T00:59:00Z","headCommit":{"oid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"},"pullRequest":{"number":7}}]"#;
const HELD: &str = "held_record_pr:queue_has:#7:until:2026-11-23T07:00:00+00:00";

fn now() -> DateTime<Utc> {
    "2026-11-23T01:00:00Z".parse().unwrap()
}

struct Fixture {
    temp: tempfile::TempDir,
    observation: RepoObservation,
    ledger: StewardLedger,
    files: String,
    queue: Value,
    releases: &'static str,
    detail: Value,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("config.toml"), CONFIG).unwrap();
        let mut pr = ready_pr();
        pr.fact.head_branch = "automation/ledger".to_owned();
        pr.fact.cross_repository = Some(false);
        let mut observation = observation_for(pr, true);
        observation.repo = "acme/app".to_owned();
        let detail = serde_json::json!({
            "head": {"sha": observation.prs[0].fact.head_sha},
            "state": "open",
            "changed_files": 1,
            "labels": []
        });
        Self {
            temp,
            observation,
            ledger: StewardLedger::default(),
            files: FILES.to_owned(),
            queue: serde_json::json!({
                "data": {"repository": {"mergeQueue": {"entries": {
                    "nodes": serde_json::from_str::<Value>(QUEUE).unwrap(),
                    "pageInfo": {"hasNextPage": false}
                }}}}
            }),
            releases: r#"[{"number":42,"state":"open","head":{"ref":"other" ,"repo":{"full_name":"acme/app"}},"base":{"ref":"main"}}]"#,
            detail,
        }
    }

    fn provider(&self) -> GitHubActions {
        let Self {
            temp,
            files,
            queue,
            releases,
            detail,
            ..
        } = self;
        fake_gh(
            temp,
            &format!(
                r#"case "$*" in
  *"/pulls/42/files?"*) {files} ;;
  *"/pulls/42") printf '%s' '{detail}' ;;
  *"/pulls?state=open"*) printf '%s' '{releases}' ;;
  *mergeQueue*) printf '%s' '{queue}' ;;
  *) exit 90 ;;
esac"#,
                files = if files == "unavailable" {
                    "exit 1".to_owned()
                } else {
                    format!("printf '%s' '{files}'")
                }
            ),
        )
    }

    fn ledger_path(&self) -> PathBuf {
        self.temp.path().join("ledger.json")
    }

    fn check(&mut self, time: DateTime<Utc>, apply: bool) -> Outcome {
        let actions = self.provider();
        let ledger_path = self.ledger_path();
        record_hold::check(
            &actions,
            &self.observation,
            &self.observation.prs[0],
            &mut self.ledger,
            self.temp.path(),
            apply.then_some(ledger_path.as_path()),
            time,
        )
    }

    fn assert_notice(&mut self, reason: &str) {
        assert_eq!(self.check(now(), true), notice(reason));
    }

    fn held(&mut self) -> String {
        match self.check(now(), true) {
            Outcome::Hold(reason) => reason,
            Outcome::Admit(notice) => panic!("expected held row, got {notice:?}"),
        }
    }
}

fn notice(reason: &str) -> Outcome {
    Outcome::Admit(Some(reason.to_owned()))
}

#[test]
fn ledger_only_with_another_entry_has_a_held_row() {
    let mut f = Fixture::new();
    let mut other = f.observation.prs[0].clone();
    other.fact.number = 7;
    f.observation.prs.push(other);
    assert_eq!(f.held(), HELD);
}

#[test]
fn absent_configuration_admits() {
    let mut f = Fixture::new();
    fs::remove_file(f.temp.path().join("config.toml")).unwrap();
    assert_eq!(f.check(now(), true), Outcome::Admit(None));
    assert!(!f.ledger_path().exists());
}

#[test]
fn disabled_configuration_admits() {
    let mut f = Fixture::new();
    fs::write(
        f.temp.path().join("config.toml"),
        CONFIG.replace("true", "false"),
    )
    .unwrap();
    assert_eq!(f.check(now(), true), Outcome::Admit(None));
    assert!(!f.ledger_path().exists());
}

type Alter = fn(&mut Fixture);

fn check_with(alter: Alter) -> Outcome {
    let mut f = Fixture::new();
    alter(&mut f);
    f.check(now(), true)
}

#[test]
fn a_pull_request_that_is_not_ledger_only_or_has_no_company_is_admitted() {
    let cases: [(&str, Alter); 8] = [
        ("empty queue", |f| {
            f.queue["data"]["repository"]["mergeQueue"]["entries"]["nodes"] = serde_json::json!([]);
        }),
        ("only its own entry", |f| {
            f.queue["data"]["repository"]["mergeQueue"]["entries"]["nodes"][0]["pullRequest"]["number"] =
                42.into();
        }),
        ("one file outside", |f| {
            f.files = r#"[{"filename":"records/ledger/x","status":"modified"},{"filename":"src/lib.rs","status":"modified"}]"#.to_owned();
            f.detail["changed_files"] = 2.into();
        }),
        ("rename from outside", |f| {
            f.files = r#"[{"filename":"records/ledger/x","status":"renamed","previous_filename":"src/x"}]"#.to_owned();
        }),
        ("look-alike path", |f| {
            f.files = FILES.replace("records/ledger/x", "records/ledger-old/x");
        }),
        ("parent component", |f| {
            f.files = FILES.replace("records/ledger/x", "records/ledger/../x");
        }),
        ("empty diff", |f| {
            f.files = "[]".to_owned();
            f.detail["changed_files"] = 0.into();
        }),
        ("fork with the same branch name", |f| {
            f.observation.prs[0].fact.cross_repository = Some(true);
        }),
    ];
    for (name, alter) in cases {
        assert_eq!(check_with(alter), Outcome::Admit(None), "{name}");
    }
}

#[test]
fn only_an_open_release_on_this_base_and_repository_admits() {
    let release = notice("record_hold_release");
    let held = Outcome::Hold(HELD.to_owned());
    let cases: [(&str, &Outcome, Alter); 5] = [
        ("label", &release, |f| {
            f.detail["labels"] = serde_json::json!([{"name": "release-needs-records"}]);
        }),
        ("open release", &release, |f| {
            f.releases = r#"[{"head":{"ref":"automation/version-bump","repo":{"full_name":"acme/app"}},"base":{"ref":"main"}}]"#;
        }),
        ("fork", &held, |f| {
            f.releases = r#"[{"head":{"ref":"automation/version-bump","repo":{"full_name":"other/app"}},"base":{"ref":"main"}}]"#;
        }),
        ("another base", &held, |f| {
            f.releases = r#"[{"head":{"ref":"automation/version-bump","repo":{"full_name":"acme/app"}},"base":{"ref":"develop"}}]"#;
        }),
        ("deleted fork", &held, |f| {
            f.releases =
                r#"[{"head":{"ref":"automation/version-bump","repo":null},"base":{"ref":"main"}}]"#;
        }),
    ];
    for (name, expected, alter) in cases {
        assert_eq!(&check_with(alter), expected, "{name}");
    }
}

#[test]
fn max_wait_configuration_accepts_six_hours_and_rejects_longer() {
    let mut f = Fixture::new();
    assert!(matches!(f.check(now(), true), Outcome::Hold(_)));
    fs::write(
        f.temp.path().join("config.toml"),
        CONFIG.replace("max_wait_minutes = 360", "max_wait_minutes = 361"),
    )
    .unwrap();
    f.assert_notice("record_hold_unreadable:config");
}

#[test]
fn max_wait_admits_even_after_another_pass() {
    let mut f = Fixture::new();
    assert_eq!(f.held(), HELD);
    for minutes in [360, 361] {
        f.ledger = load_ledger(&f.ledger_path()).unwrap();
        assert_eq!(
            f.check(now() + Duration::minutes(minutes), true),
            notice("record_hold_max_wait")
        );
    }
    assert_eq!(f.ledger.wake_records.len(), 1);
}

#[test]
fn one_minute_before_limit_still_holds() {
    let mut f = Fixture::new();
    assert_eq!(f.held(), HELD);
    assert_eq!(
        f.check(now() + Duration::minutes(359), true),
        Outcome::Hold(HELD.to_owned())
    );
}

#[test]
fn new_head_keeps_the_persisted_first_time() {
    let mut f = Fixture::new();
    assert_eq!(f.held(), HELD);
    f.ledger = load_ledger(&f.ledger_path()).unwrap();
    let head = "c".repeat(40);
    f.detail["head"]["sha"] = head.clone().into();
    f.observation.prs[0].fact.head_sha = head;
    assert_eq!(
        f.check(now() + Duration::minutes(359), true),
        Outcome::Hold(HELD.to_owned())
    );
}

#[test]
fn dry_run_reports_hold_without_writing_first_time() {
    let mut f = Fixture::new();
    assert_eq!(f.check(now(), false), Outcome::Hold(HELD.to_owned()));
    assert!(f.ledger.wake_records.is_empty());
    assert!(!f.ledger_path().exists());
}

#[test]
fn an_unreadable_input_admits_and_is_named() {
    let cases: [(&str, Alter); 11] = [
        ("config", |f| {
            fs::write(f.temp.path().join("config.toml"), "[").unwrap();
        }),
        ("config", |f| {
            let text = CONFIG.replace("true", "1");
            fs::write(f.temp.path().join("config.toml"), text).unwrap();
        }),
        ("labels", |f| f.detail["labels"] = Value::Null),
        ("files", |f| f.files = "unavailable".to_owned()),
        ("files", |f| f.detail["changed_files"] = 2.into()),
        ("files", |f| f.files = FILES.replace("modified", "renamed")),
        ("queue", |f| f.queue = serde_json::json!({})),
        ("releases", |f| f.releases = "[{}]"),
        ("head_branch", |f| {
            f.observation.prs[0].fact.head_branch.clear();
        }),
        ("head_repository", |f| {
            f.observation.prs[0].fact.cross_repository = None;
        }),
        ("pull_request", |f| {
            f.detail["head"]["sha"] = "b".repeat(40).into();
        }),
    ];
    for (index, (input, alter)) in cases.into_iter().enumerate() {
        let expected = notice(&format!("record_hold_unreadable:{input}"));
        assert_eq!(check_with(alter), expected, "case {index}");
    }
}

#[test]
fn malformed_first_time_admits() {
    let mut f = Fixture::new();
    f.held();
    *f.ledger.wake_records.values_mut().next().unwrap() = "invalid".to_owned();
    assert_eq!(f.check(now(), true), notice("record_hold_unreadable:state"));
}

#[test]
fn unwritable_state_admits_without_starting_clock() {
    let mut f = Fixture::new();
    fs::create_dir(f.ledger_path()).unwrap();
    assert_eq!(f.check(now(), true), notice("record_hold_unreadable:state"));
    assert!(f.ledger.wake_records.is_empty());
}

#[test]
fn cleanup_requires_a_terminal_pull_request_read() {
    let mut f = Fixture::new();
    f.held();
    f.observation.prs.clear();
    record_hold::prune(&f.provider(), &f.observation, &mut f.ledger, None);
    assert_eq!(f.ledger.wake_records.len(), 1);
    f.detail["state"] = Value::Null;
    record_hold::prune(&f.provider(), &f.observation, &mut f.ledger, None);
    assert_eq!(f.ledger.wake_records.len(), 1);
    f.detail["state"] = "closed".into();
    f.detail["merged"] = true.into();
    record_hold::prune(&f.provider(), &f.observation, &mut f.ledger, None);
    assert!(f.ledger.wake_records.is_empty());
}

#[test]
fn held_row_has_no_scheduling_escalation() {
    let mut f = Fixture::new();
    let reason = f.held();
    let decision = StewardDecision::ArmMergeQueue;
    let (row, _) = row_state::classify(
        &RowFacts {
            pr: &f.observation.prs[0].fact,
            decision: &decision,
            mutation: Some(&reason),
            error: None,
            approval: GateRead::Admits,
            enqueued_at: None,
            ejection: None,
        },
        &queue_policy(),
    );
    assert_eq!(row.blocked_on, HELD);
    assert!(state_for(&row.blocked_on, &decision, false).is_none());
}

#[test]
fn unapproved_record_retains_the_approval_refusal() {
    let f = Fixture::new();
    let log = f.temp.path().join("calls");
    let approval = r#"printf '%s\n' '[auto_merge]' 'arm_requires_head_approval = true' 'reviewer_identities = ["reviewer"]'"#;
    let actions = fake_gh(&f.temp, &super::review_774::script(&log, approval, ""));
    let control = mutation_control(&f.temp, "steward", "steward");
    fs::write(
        control.global_dir.join("config.toml"),
        format!("[merge_queue]\nmutation_machine = \"steward\"\n{CONFIG}"),
    )
    .unwrap();
    let path = f.ledger_path();
    let context = mutation_apply_context(&actions, &f.observation, &path, &control);
    let (mutation, _) = crate::app::merge_steward_cmd::pr_mutations::mutate_pr(
        &context,
        &f.observation.prs[0],
        &queue_policy(),
        &StewardDecision::ArmMergeQueue,
        &mut StewardLedger::default(),
    );
    assert_eq!(mutation.as_deref(), Some("waiting_head_approval"));
    let calls = fs::read_to_string(log).unwrap();
    assert!(
        !calls.contains("/files?") && !calls.contains("enqueuePullRequest"),
        "{calls}"
    );
    assert!(!path.exists());
}

#[test]
fn a_named_base_fix_is_not_held_even_when_it_may_not_jump() {
    use super::fix_first::{poison, streak, tip_red};
    use crate::app::merge_steward_cmd::{base_poison, pr_mutations::enqueue_pull_request};
    let f = Fixture::new();
    let actions = f.provider();
    let control = mutation_control(&f.temp, "steward", "steward");
    fs::write(control.global_dir.join("config.toml"), CONFIG).unwrap();
    let path = f.ledger_path();
    let mut fix = poison(crate::base_health::PoisonHold::On, &[], streak(), tip_red());
    fix.policy.auto_jump = crate::base_health::AutoJump::Off;
    fix.fixes.insert(42, vec!["named".to_owned()]);
    fix.covering.insert(42);
    assert_eq!(
        base_poison::admission(Some(&fix), 42),
        base_poison::Admission::FastTrack { jump: false }
    );
    let mut context = mutation_apply_context(&actions, &f.observation, &path, &control);
    for (poison, held) in [(None, true), (Some(&fix), false)] {
        context.base_poison = poison;
        let (mutation, error) = enqueue_pull_request(
            &context,
            &f.observation.prs[0],
            &queue_policy(),
            &mut StewardLedger::default(),
        );
        let text = format!("{mutation:?} {error:?}");
        assert_eq!(text.contains(record_hold::HELD_PREFIX), held, "{text}");
    }
}
