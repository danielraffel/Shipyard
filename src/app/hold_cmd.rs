//! `shipyard hold <owner/repo>#<n> --until <cond> --reason "<text>"`: place
//! a structured hold. It adds the `shipyard:hold` label and posts one
//! `shipyard-hold:` marker comment through the same GitHub client the merge
//! steward uses; the steward lifts the hold once the condition is met
//! ([`crate::structured_hold`], `docs/structured-holds.md`).

use std::io::Write;

use serde::Serialize;
use serde_json::Value;

use super::CliFailure;
use crate::advance::Target;
use crate::cloud::GitHubActions;
use crate::config::LoadedConfig;
use crate::identity::RuntimeMode;
use crate::structured_hold::{Condition, HOLD_LABEL, Marker, validate_placer, validate_reason};

/// The pull request's live state the hold is placed on.
const PR_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){number state headRefOid labels(first:100){nodes{name}}}}}";

/// The arguments of `shipyard hold`.
#[derive(Clone, Debug)]
pub(super) struct HoldArgs {
    pub target: String,
    pub until: String,
    pub reason: String,
    pub placer: Option<String>,
    pub dry_run: bool,
    pub json: bool,
}

/// What the pull request looks like before the hold.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct PrState {
    pub open: bool,
    pub head: String,
    pub labelled: bool,
}

/// What `shipyard hold` did, or would do.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct Report {
    pub pr: String,
    pub label: &'static str,
    /// The label was already on the pull request.
    pub already_labelled: bool,
    pub marker: String,
    pub dry_run: bool,
    /// What was done (or, in a dry run, would be), in order.
    pub steps: Vec<String>,
}

/// The reads and writes `shipyard hold` makes.
pub(super) trait HoldGitHub {
    fn read(&self, target: &Target) -> Result<PrState, String>;
    fn add_label(&self, target: &Target) -> Result<(), String>;
    fn post_comment(&self, target: &Target, body: &str) -> Result<(), String>;
}

/// The condition `--until` names, with `head-changed` (no SHA) filled in
/// from the live head.
fn condition(until: &str, head: &str) -> Result<Condition, String> {
    let until = until.trim();
    if until == "head-changed" || until == "head-changed:" {
        return Condition::parse(&format!("head-changed:{head}"));
    }
    let condition = Condition::parse(until)?;
    // A SHA that is not the live head would read as already changed and
    // lift on the steward's next pass.
    if let Condition::HeadChanged(sha) = &condition
        && !head.to_ascii_lowercase().starts_with(sha.as_str())
    {
        return Err(format!(
            "head-changed:{sha} is not the live head {head}; omit the SHA to use the live head"
        ));
    }
    Ok(condition)
}

/// The placer id: `--placer`, else `$SHIPYARD_CLAIM_OWNER`, else
/// `<user>@<host>` with any character the grammar refuses replaced by `-`.
fn placer(given: Option<&str>, env: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    if let Some(given) = given {
        validate_placer(given)?;
        return Ok(given.to_owned());
    }
    if let Some(owner) = env("SHIPYARD_CLAIM_OWNER").filter(|owner| !owner.trim().is_empty()) {
        validate_placer(owner.trim())?;
        return Ok(owner.trim().to_owned());
    }
    let user = env("USER").unwrap_or_else(|| "unknown".to_owned());
    let host = env("HOSTNAME")
        .or_else(|| {
            std::process::Command::new("hostname")
                .arg("-s")
                .output()
                .ok()
                .and_then(|out| String::from_utf8(out.stdout).ok())
        })
        .unwrap_or_else(|| "host".to_owned());
    let host = host.trim().split('.').next().unwrap_or("host").to_owned();
    let id: String = format!("{user}@{host}")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-/@".contains(c) {
                c
            } else {
                '-'
            }
        })
        .take(100)
        .collect();
    validate_placer(&id)?;
    Ok(id)
}

/// Place the hold: read the pull request, then add the label (unless it is
/// there) and post the marker. The label goes first, so a failed comment
/// leaves a manual hold, the safe side. A dry run reads and writes nothing.
pub(super) fn place(
    github: &dyn HoldGitHub,
    target: &Target,
    until: &str,
    reason: &str,
    placer: &str,
    dry_run: bool,
) -> Result<Report, String> {
    validate_reason(reason)?;
    validate_placer(placer)?;
    let state = github.read(target)?;
    if !state.open {
        return Err(format!("{} is not open", target.label()));
    }
    let marker = Marker {
        condition: condition(until, &state.head)?,
        reason: reason.to_owned(),
        placer: placer.to_owned(),
    };
    let line = marker.render();
    let mut report = Report {
        pr: target.label(),
        label: HOLD_LABEL,
        already_labelled: state.labelled,
        marker: line.clone(),
        dry_run,
        steps: Vec::new(),
    };
    let prefix = if dry_run { "would " } else { "" };
    if state.labelled {
        report.steps.push(format!(
            "`{HOLD_LABEL}` already on it: the marker describes that hold"
        ));
    } else {
        if !dry_run {
            github.add_label(target)?;
        }
        report
            .steps
            .push(format!("{prefix}add label `{HOLD_LABEL}`"));
    }
    if !dry_run {
        let body = format!(
            "Structured hold: the merge steward lifts this once the condition is met \
             (docs/structured-holds.md).\n\n{line}"
        );
        github.post_comment(target, &body).map_err(|error| {
            format!(
                "the label is on, but the marker comment failed ({error}): it is a manual hold \
                 until a marker is posted"
            )
        })?;
    }
    report.steps.push(format!("{prefix}post marker: {line}"));
    Ok(report)
}

struct LiveGitHub {
    actions: GitHubActions,
}

impl HoldGitHub for LiveGitHub {
    fn read(&self, target: &Target) -> Result<PrState, String> {
        let (owner, name) = target
            .repo
            .split_once('/')
            .ok_or_else(|| format!("invalid repository {:?}", target.repo))?;
        let raw = self
            .actions
            .run_gh(&[
                "api".to_owned(),
                "graphql".to_owned(),
                "-f".to_owned(),
                format!("query={PR_QUERY}"),
                "-F".to_owned(),
                format!("owner={owner}"),
                "-F".to_owned(),
                format!("name={name}"),
                "-F".to_owned(),
                format!("number={}", target.pr),
            ])
            .map_err(|error| format!("{} unreadable: {error}", target.label()))?;
        parse_state(&raw, target.pr)
    }

    fn add_label(&self, target: &Target) -> Result<(), String> {
        self.actions
            .run_gh(&[
                "api".to_owned(),
                "-X".to_owned(),
                "POST".to_owned(),
                format!("repos/{}/issues/{}/labels", target.repo, target.pr),
                "-f".to_owned(),
                format!("labels[]={HOLD_LABEL}"),
            ])
            .map(|_| ())
            .map_err(|error| format!("could not add `{HOLD_LABEL}`: {error}"))
    }

    fn post_comment(&self, target: &Target, body: &str) -> Result<(), String> {
        self.actions
            .run_gh(&[
                "api".to_owned(),
                "-X".to_owned(),
                "POST".to_owned(),
                format!("repos/{}/issues/{}/comments", target.repo, target.pr),
                "-f".to_owned(),
                format!("body={body}"),
            ])
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

fn parse_state(raw: &str, number: u64) -> Result<PrState, String> {
    let value: Value =
        serde_json::from_str(raw).map_err(|error| format!("unreadable answer: {error}"))?;
    let pull = value
        .pointer("/data/repository/pullRequest")
        .filter(|pull| pull.is_object())
        .ok_or("no pull request in the answer")?;
    if pull.get("number").and_then(Value::as_u64) != Some(number) {
        return Err(format!(
            "the answer names another pull request than #{number}"
        ));
    }
    Ok(PrState {
        open: pull.get("state").and_then(Value::as_str) == Some("OPEN"),
        head: pull
            .get("headRefOid")
            .and_then(Value::as_str)
            .ok_or("no head in the answer")?
            .to_owned(),
        labelled: pull
            .pointer("/labels/nodes")
            .and_then(Value::as_array)
            .is_some_and(|nodes| {
                nodes.iter().any(|node| {
                    node.get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| name.eq_ignore_ascii_case(HOLD_LABEL))
                })
            }),
    })
}

/// `shipyard hold`.
pub(super) fn hold_command<W: Write>(
    args: &HoldArgs,
    mode: RuntimeMode,
    stdout: &mut W,
) -> Result<std::process::ExitCode, CliFailure> {
    let target = Target::parse(&args.target)
        .map_err(|error| CliFailure::new(2, format!("hold refused: {error}")))?;
    let placer = placer(args.placer.as_deref(), &|name| std::env::var(name).ok())
        .map_err(|error| CliFailure::new(2, format!("hold refused: {error}")))?;
    // Machine-global config only, as the steward reads it: a checkout's own
    // `.shipyard/` must not choose the `gh` binary or token helper.
    let config = LoadedConfig::load_machine_global(mode)
        .map_err(|error| CliFailure::new(2, format!("config error: {error}")))?;
    let actions = GitHubActions::from_loaded_config(std::env::temp_dir(), &config)
        .with_repo_override(&target.repo);
    let report = place(
        &LiveGitHub { actions },
        &target,
        &args.until,
        &args.reason,
        &placer,
        args.dry_run,
    )
    .map_err(|error| CliFailure::new(1, format!("hold refused: {error}")))?;
    render(&report, args.json, stdout).map_err(|error| CliFailure::new(1, error.to_string()))?;
    Ok(std::process::ExitCode::SUCCESS)
}

fn render<W: Write>(report: &Report, json: bool, stdout: &mut W) -> std::io::Result<()> {
    if json {
        let text = serde_json::to_string_pretty(report).map_err(std::io::Error::other)?;
        return writeln!(stdout, "{text}");
    }
    let mode = if report.dry_run { " (dry run)" } else { "" };
    writeln!(stdout, "hold {}{mode}", report.pr)?;
    for step in &report.steps {
        writeln!(stdout, "  {step}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    const HEAD: &str = "abcdef1234567890abcdef1234567890abcdef12";

    struct Fake {
        state: PrState,
        fail_comment: bool,
        writes: RefCell<Vec<String>>,
    }

    impl Fake {
        fn new(open: bool, labelled: bool) -> Self {
            Self {
                state: PrState {
                    open,
                    head: HEAD.to_owned(),
                    labelled,
                },
                fail_comment: false,
                writes: RefCell::default(),
            }
        }
    }

    impl HoldGitHub for Fake {
        fn read(&self, _: &Target) -> Result<PrState, String> {
            Ok(self.state.clone())
        }

        fn add_label(&self, target: &Target) -> Result<(), String> {
            self.writes
                .borrow_mut()
                .push(format!("label {}", target.label()));
            Ok(())
        }

        fn post_comment(&self, target: &Target, body: &str) -> Result<(), String> {
            self.writes
                .borrow_mut()
                .push(format!("comment {}: {body}", target.label()));
            if self.fail_comment {
                Err("HTTP 500".to_owned())
            } else {
                Ok(())
            }
        }
    }

    fn target() -> Target {
        Target::parse("o/r#7").expect("target")
    }

    #[test]
    fn places_the_label_then_the_marker() {
        let fake = Fake::new(true, false);
        let report =
            place(&fake, &target(), "merged:o/r#5", "base fix", "lead", false).expect("placed");
        let writes = fake.writes.borrow();
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0], "label o/r#7");
        assert!(
            writes[1]
                .ends_with("\nshipyard-hold: until=merged:o/r#5 reason=\"base fix\" placer=lead")
        );
        // The comment parses back to the marker it placed.
        let parsed = writes[1]
            .lines()
            .find_map(crate::structured_hold::parse_line)
            .expect("marker")
            .expect("valid");
        assert_eq!(parsed.render(), report.marker);
    }

    #[test]
    fn head_changed_without_a_sha_fills_in_the_live_head() {
        let fake = Fake::new(true, false);
        let report = place(
            &fake,
            &target(),
            "head-changed",
            "wait for a push",
            "lead",
            false,
        )
        .expect("ok");
        assert!(
            report
                .marker
                .contains(&format!("until=head-changed:{HEAD} "))
        );
    }

    #[test]
    fn head_changed_with_a_sha_must_name_the_live_head() {
        let fake = Fake::new(true, false);
        assert!(place(&fake, &target(), "head-changed:abcdef1", "x", "lead", false).is_ok());
        let fake = Fake::new(true, false);
        let error = place(&fake, &target(), "head-changed:1234567", "x", "lead", false)
            .expect_err("not the live head");
        assert!(error.contains("not the live head"), "{error}");
        assert!(fake.writes.borrow().is_empty());
    }

    #[test]
    fn a_dry_run_writes_nothing() {
        let fake = Fake::new(true, false);
        let report = place(&fake, &target(), "merged:o/r#5", "base fix", "lead", true).expect("ok");
        assert!(fake.writes.borrow().is_empty());
        assert!(report.dry_run);
        assert!(report.steps.iter().all(|step| step.starts_with("would ")));
    }

    #[test]
    fn an_already_labelled_pull_request_gets_only_the_marker() {
        let fake = Fake::new(true, true);
        let report =
            place(&fake, &target(), "merged:o/r#5", "base fix", "lead", false).expect("ok");
        assert!(report.already_labelled);
        let writes = fake.writes.borrow();
        assert_eq!(writes.len(), 1);
        assert!(writes[0].starts_with("comment "));
    }

    #[test]
    fn refuses_a_closed_pull_request_a_bad_condition_or_reason() {
        let closed = Fake::new(false, false);
        assert!(place(&closed, &target(), "merged:o/r#5", "x", "lead", false).is_err());
        let open = Fake::new(true, false);
        assert!(place(&open, &target(), "after:tomorrow", "x", "lead", false).is_err());
        assert!(
            place(
                &open,
                &target(),
                "merged:o/r#5",
                "a \"quote\"",
                "lead",
                false
            )
            .is_err()
        );
        assert!(place(&open, &target(), "merged:o/r#5", "x", "bad placer", false).is_err());
        assert!(open.writes.borrow().is_empty());
    }

    #[test]
    fn a_failed_marker_comment_says_the_hold_is_manual() {
        let mut fake = Fake::new(true, false);
        fake.fail_comment = true;
        let error = place(&fake, &target(), "merged:o/r#5", "x", "lead", false).expect_err("fails");
        assert!(error.contains("manual hold"), "{error}");
    }

    #[test]
    fn the_placer_defaults_to_the_claim_owner_then_user_at_host() {
        let env = |name: &str| match name {
            "SHIPYARD_CLAIM_OWNER" => Some("lane-a".to_owned()),
            _ => None,
        };
        assert_eq!(placer(None, &env).as_deref(), Ok("lane-a"));
        let env = |name: &str| match name {
            "USER" => Some("dan iel".to_owned()),
            "HOSTNAME" => Some("m5s.local".to_owned()),
            _ => None,
        };
        assert_eq!(placer(None, &env).as_deref(), Ok("dan-iel@m5s"));
        assert!(placer(Some("no spaces"), &env).is_err());
    }

    #[test]
    fn parses_the_live_state() {
        let raw = r#"{"data":{"repository":{"pullRequest":{"number":7,"state":"OPEN","headRefOid":"abc","labels":{"nodes":[{"name":"Shipyard:Hold"}]}}}}}"#;
        assert_eq!(
            parse_state(raw, 7),
            Ok(PrState {
                open: true,
                head: "abc".to_owned(),
                labelled: true,
            })
        );
        assert!(parse_state(raw, 8).is_err());
    }
}
