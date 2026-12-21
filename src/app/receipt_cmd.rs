//! Exact-tree CI receipt lookup used at the start of merge-group jobs.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::process::Command;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::CliFailure;
use super::cli::ReceiptCheckArgs;
use crate::cloud::GitHubActions;
use crate::config::LoadedConfig;

pub(crate) const RECEIPT_SCHEMA: &str = "shipyard-check-receipt/v1";
pub(crate) const DEFAULT_EXPIRY_SECONDS: i64 = 24 * 60 * 60;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct ReceiptKeyInput {
    pub tree_sha: String,
    pub check_name: String,
    pub suite_definition_sha256: String,
    pub toolchain_digest: String,
    pub arch: String,
    pub env: BTreeMap<String, String>,
}

/// Hash the complete, sorted receipt identity. Changing any input changes the key.
pub(crate) fn receipt_key(input: &ReceiptKeyInput) -> String {
    let bytes = serde_json::to_vec(input).expect("receipt key input is serializable");
    let mut digest = Sha256::new();
    digest.update(b"shipyard.check-receipt.key.v1\0");
    digest.update(bytes);
    hex::encode(digest.finalize())
}

#[derive(Clone, Debug, Deserialize)]
struct ReceiptRecord {
    schema: String,
    key: String,
    tree_sha: String,
    check_name: String,
    suite_definition_sha256: String,
    toolchain_digest: String,
    arch: String,
    env: BTreeMap<String, String>,
    outcome: String,
    duration_ms: u64,
    run_url: String,
    runner: String,
    completed_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    producer_app: String,
}

#[derive(Clone, Debug)]
struct ReceiptPolicy {
    producer_app: String,
    expiry_seconds: i64,
    env_allowlist: BTreeSet<String>,
}

fn policy_from_base(cwd: &Path, base: &str, path: &str) -> Result<ReceiptPolicy, String> {
    let spec = format!("{base}:{path}");
    let output = Command::new("git")
        .current_dir(cwd)
        .args(["show", &spec])
        .output()
        .map_err(|error| format!("read base receipt policy: {error}"))?;
    if !output.status.success() {
        return Err(format!("base branch does not provide {path}"));
    }
    let policy = String::from_utf8(output.stdout)
        .map_err(|error| format!("base receipt policy is not UTF-8: {error}"))?;
    parse_policy(&policy)
}

fn parse_policy(policy: &str) -> Result<ReceiptPolicy, String> {
    let table = policy
        .parse::<toml::Table>()
        .map_err(|error| format!("base receipt policy does not parse: {error}"))?;
    let producer_app = table
        .get("producer_app")
        .and_then(toml::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "base receipt policy must name producer_app".to_owned())?
        .trim()
        .to_owned();
    let expiry_seconds = table
        .get("expiry_seconds")
        .and_then(toml::Value::as_integer)
        .unwrap_or(DEFAULT_EXPIRY_SECONDS);
    if !(60..=7 * 24 * 60 * 60).contains(&expiry_seconds) {
        return Err("base receipt policy expiry_seconds is outside 60s..7d".to_owned());
    }
    let env_allowlist = table
        .get("env_allowlist")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| "base receipt policy must name env_allowlist".to_owned())?
        .iter()
        .map(|value| {
            value
                .as_str()
                .filter(|name| !name.is_empty())
                .map(ToOwned::to_owned)
                .ok_or_else(|| "base receipt policy env_allowlist must contain strings".to_owned())
        })
        .collect::<Result<BTreeSet<_>, _>>()?;
    Ok(ReceiptPolicy {
        producer_app,
        expiry_seconds,
        env_allowlist,
    })
}

fn receipt_json(run: &Value) -> Result<ReceiptRecord, String> {
    let output = run
        .get("output")
        .ok_or_else(|| "receipt check run has no output".to_owned())?;
    let text = output
        .get("text")
        .or_else(|| output.get("summary"))
        .and_then(Value::as_str)
        .ok_or_else(|| "receipt check run has no output text".to_owned())?;
    serde_json::from_str(text.trim())
        .map_err(|error| format!("receipt output is invalid JSON: {error}"))
}

fn app_matches(run: &Value, expected: &str) -> bool {
    let app = run.get("app");
    app.and_then(|value| value.get("slug"))
        .and_then(Value::as_str)
        .is_some_and(|slug| slug == expected)
}

fn valid_tree_sha(tree: &str) -> bool {
    (tree.len() == 40 || tree.len() == 64) && tree.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn checked_out_commit_for_tree(
    head_commit: &str,
    head_tree: &str,
    requested_tree: &str,
) -> Result<String, String> {
    if head_tree != requested_tree {
        return Err("checked-out HEAD tree does not match --tree".to_owned());
    }
    Ok(head_commit.to_owned())
}

fn resolve_checked_out_commit(cwd: &Path, requested_tree: &str) -> Result<String, String> {
    let head_commit = Command::new("git")
        .current_dir(cwd)
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .output()
        .map_err(|error| format!("resolve checked-out commit: {error}"))?;
    if !head_commit.status.success() {
        return Err("checked-out HEAD is not a commit".to_owned());
    }
    let head_tree = Command::new("git")
        .current_dir(cwd)
        .args(["rev-parse", "--verify", "HEAD^{tree}"])
        .output()
        .map_err(|error| format!("resolve checked-out tree: {error}"))?;
    if !head_tree.status.success() {
        return Err("checked-out HEAD has no tree".to_owned());
    }
    let commit = String::from_utf8(head_commit.stdout)
        .map_err(|error| format!("checked-out commit is not UTF-8: {error}"))?;
    let tree = String::from_utf8(head_tree.stdout)
        .map_err(|error| format!("checked-out tree is not UTF-8: {error}"))?;
    checked_out_commit_for_tree(commit.trim(), tree.trim(), requested_tree)
}

fn check_run_is_eligible(run: &Value, check_name: &str, expected_app: &str) -> bool {
    run.get("name").and_then(Value::as_str) == Some(check_name)
        && run.get("status").and_then(Value::as_str) == Some("completed")
        && run.get("conclusion").and_then(Value::as_str) == Some("success")
        && app_matches(run, expected_app)
}

fn parse_env_args(
    entries: &[String],
    allowlist: &BTreeSet<String>,
) -> Result<BTreeMap<String, String>, String> {
    entries
        .iter()
        .map(|entry| {
            let (name, value) = entry
                .split_once('=')
                .ok_or_else(|| format!("--env must be NAME=VALUE: {entry}"))?;
            if !allowlist.contains(name) {
                return Err(format!(
                    "environment name {name} is not in the base allowlist"
                ));
            }
            Ok((name.to_owned(), value.to_owned()))
        })
        .collect()
}

fn query_escape(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn all_runs(value: &Value) -> Result<Vec<&Value>, String> {
    let pages = value
        .as_array()
        .ok_or_else(|| "check-runs response is not an array".to_owned())?;
    let mut runs = Vec::new();
    for page in pages {
        let page_runs = page
            .get("check_runs")
            .and_then(Value::as_array)
            .ok_or_else(|| "check-runs page has no check_runs array".to_owned())?;
        runs.extend(page_runs);
    }
    Ok(runs)
}

fn receipt_matches(
    receipt: &ReceiptRecord,
    input: &ReceiptKeyInput,
    expected_app: &str,
    expiry_seconds: i64,
    now: DateTime<Utc>,
) -> bool {
    receipt.schema == RECEIPT_SCHEMA
        && receipt.key == receipt_key(input)
        && receipt.tree_sha == input.tree_sha
        && receipt.check_name == input.check_name
        && receipt.suite_definition_sha256 == input.suite_definition_sha256
        && receipt.toolchain_digest == input.toolchain_digest
        && receipt.arch == input.arch
        && receipt.env == input.env
        && receipt.outcome == "pass"
        && receipt.duration_ms > 0
        && !receipt.run_url.is_empty()
        && !receipt.runner.is_empty()
        && receipt.producer_app == expected_app
        && receipt.expires_at > now
        && receipt.completed_at + Duration::seconds(expiry_seconds) >= now
}

pub(super) fn check<W: Write>(
    args: &ReceiptCheckArgs,
    config: &LoadedConfig,
    cwd: &Path,
    json: bool,
    stdout: &mut W,
) -> Result<std::process::ExitCode, CliFailure> {
    if !valid_tree_sha(&args.tree) {
        return Err(CliFailure::new(
            2,
            "--tree must be a 40- or 64-character hexadecimal SHA",
        ));
    }
    let policy = policy_from_base(cwd, &args.base, &args.policy)
        .map_err(|error| CliFailure::new(2, error))?;
    let env = parse_env_args(&args.env, &policy.env_allowlist)
        .map_err(|error| CliFailure::new(2, error))?;
    let input = ReceiptKeyInput {
        tree_sha: args.tree.clone(),
        check_name: args.check.clone(),
        suite_definition_sha256: args.suite_definition_sha256.clone(),
        toolchain_digest: args.toolchain_digest.clone(),
        arch: args.arch.clone(),
        env,
    };
    let key = receipt_key(&input);
    let repository = args
        .repo
        .clone()
        .or_else(|| crate::landability::gate::resolve_repo(config, cwd))
        .ok_or_else(|| CliFailure::new(2, "No repo detected. Pass --repo OWNER/REPO."))?;
    let commit =
        resolve_checked_out_commit(cwd, &args.tree).map_err(|error| CliFailure::new(2, error))?;
    let actions = GitHubActions::from_loaded_config(cwd, config);
    let path = format!(
        "repos/{repository}/commits/{}/check-runs?check_name={}&per_page=100",
        commit,
        query_escape(&args.check)
    );
    let value = actions
        .run_gh(&[
            "api".to_owned(),
            path,
            "--paginate".to_owned(),
            "--slurp".to_owned(),
        ])
        .map_err(|error| CliFailure::new(2, format!("receipt lookup failed: {error}")))?;
    let value = serde_json::from_str::<Value>(&value).map_err(|error| {
        CliFailure::new(2, format!("receipt lookup returned invalid JSON: {error}"))
    })?;
    let now = Utc::now();
    let found = all_runs(&value)
        .map_err(|error| CliFailure::new(2, format!("receipt lookup failed: {error}")))?
        .into_iter()
        .filter(|run| check_run_is_eligible(run, &args.check, &policy.producer_app))
        .filter_map(|run| receipt_json(run).ok().map(|receipt| (run, receipt)))
        .find(|(_, receipt)| {
            receipt_matches(
                receipt,
                &input,
                &policy.producer_app,
                policy.expiry_seconds,
                now,
            )
        });
    let (reuse, url) = match found {
        Some((run, receipt)) => (
            true,
            receipt.run_url.if_empty_then(
                run.get("html_url")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
        ),
        None => (false, String::new()),
    };
    let payload = serde_json::json!({"schema": RECEIPT_SCHEMA, "reuse": reuse, "key": key, "run_url": url, "fallback": !reuse});
    if json {
        writeln!(stdout, "{payload}").map_err(|error| CliFailure::new(1, error.to_string()))?;
    } else if reuse {
        writeln!(stdout, "receipt match: reuse {url}")
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    } else {
        writeln!(stdout, "no matching receipt; run the suite")
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    Ok(if reuse {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::from(1)
    })
}

trait EmptyThen {
    fn if_empty_then(self, fallback: &str) -> String;
}
impl EmptyThen for String {
    fn if_empty_then(self, fallback: &str) -> String {
        if self.is_empty() {
            fallback.to_owned()
        } else {
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> ReceiptKeyInput {
        ReceiptKeyInput {
            tree_sha: "a".repeat(40),
            check_name: "macos".to_owned(),
            suite_definition_sha256: "b".repeat(64),
            toolchain_digest: "c".repeat(64),
            arch: "arm64".to_owned(),
            env: BTreeMap::from([("FOO".to_owned(), "bar".to_owned())]),
        }
    }

    #[test]
    fn app_binding_requires_the_exact_producer_slug() {
        let trusted = serde_json::json!({
            "app": {"slug": "shipyard-ci", "name": "Shipyard CI"}
        });
        assert!(app_matches(&trusted, "shipyard-ci"));

        let wrong_slug = serde_json::json!({
            "app": {"slug": "untrusted-app", "name": "shipyard-ci"}
        });
        assert!(!app_matches(&wrong_slug, "shipyard-ci"));

        let name_only = serde_json::json!({"app": {"name": "shipyard-ci"}});
        assert!(!app_matches(&name_only, "shipyard-ci"));
        assert!(!app_matches(&serde_json::json!({}), "shipyard-ci"));
    }

    #[test]
    fn check_run_filter_requires_completed_success_from_the_trusted_app() {
        let base = serde_json::json!({
            "name": "macos",
            "status": "completed",
            "conclusion": "success",
            "app": {"slug": "shipyard-ci"}
        });
        assert!(check_run_is_eligible(&base, "macos", "shipyard-ci"));

        for (field, value) in [
            ("name", serde_json::json!("other")),
            ("status", serde_json::json!("in_progress")),
            ("conclusion", serde_json::json!("failure")),
            ("app", serde_json::json!({"slug": "untrusted-app"})),
        ] {
            let mut run = base.clone();
            run[field] = value;
            assert!(
                !check_run_is_eligible(&run, "macos", "shipyard-ci"),
                "changed {field} must not remain eligible"
            );
        }
    }

    #[test]
    fn policy_parser_enforces_required_fields_and_expiry_bounds() {
        let valid = parse_policy(
            "producer_app = \"shipyard-ci\"\nexpiry_seconds = 3600\nenv_allowlist = [\"CI_PLATFORM\"]\n",
        )
        .unwrap();
        assert_eq!(valid.producer_app, "shipyard-ci");
        assert_eq!(valid.expiry_seconds, 3600);
        assert!(valid.env_allowlist.contains("CI_PLATFORM"));

        for policy in [
            "expiry_seconds = 3600\nenv_allowlist = [\"CI_PLATFORM\"]\n",
            "producer_app = \"shipyard-ci\"\nexpiry_seconds = 3600\n",
            "producer_app = \"shipyard-ci\"\nexpiry_seconds = 59\nenv_allowlist = []\n",
            "producer_app = \"shipyard-ci\"\nexpiry_seconds = 604801\nenv_allowlist = []\n",
            "producer_app = \"shipyard-ci\"\nexpiry_seconds = 3600\nenv_allowlist = [1]\n",
        ] {
            assert!(
                parse_policy(policy).is_err(),
                "accepted invalid policy: {policy}"
            );
        }
    }

    #[test]
    fn env_allowlist_rejects_unlisted_or_malformed_inputs() {
        let allowlist = BTreeSet::from(["CI_PLATFORM".to_owned()]);
        assert_eq!(
            parse_env_args(&["CI_PLATFORM=macos".to_owned()], &allowlist)
                .unwrap()
                .get("CI_PLATFORM"),
            Some(&"macos".to_owned())
        );
        assert!(parse_env_args(&["SECRET=value".to_owned()], &allowlist).is_err());
        assert!(parse_env_args(&["CI_PLATFORM".to_owned()], &allowlist).is_err());
    }

    #[test]
    fn tree_sha_must_be_a_40_or_64_character_hex_string() {
        assert!(valid_tree_sha(&"a".repeat(40)));
        assert!(valid_tree_sha(&"b".repeat(64)));
        assert!(!valid_tree_sha(&"a".repeat(39)));
        assert!(!valid_tree_sha(&format!("{}g", "a".repeat(39))));
        assert!(!valid_tree_sha("not-a-sha"));
    }

    #[test]
    fn check_run_lookup_requires_head_tree_to_match_requested_tree() {
        assert_eq!(
            checked_out_commit_for_tree("commit-sha", "tree-sha", "tree-sha").unwrap(),
            "commit-sha"
        );
        assert!(checked_out_commit_for_tree("commit-sha", "other-tree", "tree-sha").is_err());
    }

    #[test]
    fn key_is_stable_and_sensitive_to_each_input() {
        let base = receipt_key(&input());
        assert_eq!(base, receipt_key(&input()));
        for mutate in [
            "tree_sha",
            "check_name",
            "suite_definition_sha256",
            "toolchain_digest",
            "arch",
            "env",
        ] {
            let mut changed = input();
            match mutate {
                "tree_sha" => changed.tree_sha = "d".repeat(40),
                "check_name" => changed.check_name = "other".to_owned(),
                "suite_definition_sha256" => changed.suite_definition_sha256 = "e".repeat(64),
                "toolchain_digest" => changed.toolchain_digest = "f".repeat(64),
                "arch" => changed.arch = "x86_64".to_owned(),
                _ => {
                    changed.env.insert("BAR".to_owned(), "baz".to_owned());
                }
            }
            assert_ne!(base, receipt_key(&changed), "{mutate}");
        }
    }

    #[test]
    fn only_pass_and_unexpired_receipts_can_match() {
        let input = input();
        let now = Utc::now();
        let make = |outcome: &str, expires_at: DateTime<Utc>, tree: &str| ReceiptRecord {
            schema: RECEIPT_SCHEMA.to_owned(),
            key: receipt_key(&ReceiptKeyInput {
                tree_sha: tree.to_owned(),
                ..input.clone()
            }),
            tree_sha: tree.to_owned(),
            check_name: input.check_name.clone(),
            suite_definition_sha256: input.suite_definition_sha256.clone(),
            toolchain_digest: input.toolchain_digest.clone(),
            arch: input.arch.clone(),
            env: input.env.clone(),
            outcome: outcome.to_owned(),
            duration_ms: 1,
            run_url: "https://example/run".to_owned(),
            runner: "mac".to_owned(),
            completed_at: now - Duration::seconds(1),
            expires_at,
            producer_app: "ci".to_owned(),
        };
        assert!(receipt_matches(
            &make("pass", now + Duration::seconds(1), &input.tree_sha),
            &input,
            "ci",
            86_400,
            now
        ));
        assert!(!receipt_matches(
            &make("failure", now + Duration::seconds(1), &input.tree_sha),
            &input,
            "ci",
            86_400,
            now
        ));
        assert!(!receipt_matches(
            &make("pass", now - Duration::seconds(1), &input.tree_sha),
            &input,
            "ci",
            86_400,
            now
        ));
        assert!(!receipt_matches(
            &make("pass", now + Duration::seconds(1), &"d".repeat(40)),
            &input,
            "ci",
            86_400,
            now
        ));
    }

    #[test]
    fn lookup_borrows_check_runs_in_page_order() {
        let pages = serde_json::json!([
            {"total_count": 2, "check_runs": [{"name": "main_job", "status": "completed", "conclusion": "skipped"}]},
            {"total_count": 2, "check_runs": [{"name": "main_job", "status": "completed", "conclusion": "success"}]}
        ]);
        let runs = all_runs(&pages).unwrap();
        assert_eq!(
            runs,
            vec![&pages[0]["check_runs"][0], &pages[1]["check_runs"][0]]
        );
        assert!(std::ptr::eq(runs[0], &raw const pages[0]["check_runs"][0]));
    }

    #[test]
    fn malformed_lookup_is_an_error_and_cannot_skip_the_suite() {
        assert!(all_runs(&serde_json::json!({"check_runs": []})).is_err());
        assert!(all_runs(&serde_json::json!([{"wrong": []}])).is_err());
        assert!(all_runs(&serde_json::json!([{"check_runs": [{}]}, {"wrong": []}])).is_err());
    }
}
