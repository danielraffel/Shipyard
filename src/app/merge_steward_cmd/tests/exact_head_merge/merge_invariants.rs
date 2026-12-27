use super::*;
use sha2::{Digest, Sha256};
use std::process::Command;

const PR_FILE: &str = "must-review.py";
const VERIFIER: &str = r#"import hashlib
from pathlib import Path
import sys

root = Path(sys.argv[1])
source = root / "must-review.py"
digest = hashlib.sha256(source.read_bytes()).hexdigest()
expected = f"{digest}  must-review.py\n"
assert (root / "SHA256SUMS").read_text() == expected
record = root / "SHA256SUMS.d" / "must-review.py.sha256"
if record.parent.exists():
    assert record.read_text() == expected, "digest mismatch: must-review.py"
"#;
const CONFIG: &str = r#"[[merge_invariants]]
name = "pass-runner-digests"
command = ["python3", "-I", "verify.py", "{tree}"]
timeout_secs = 5

[[merge_invariants]]
name = "merged-worktree-clean"
command = ["git", "-C", "{tree}", "diff", "--quiet", "HEAD"]
timeout_secs = 5
"#;

fn command(cwd: &Path, program: &str, args: &[&str]) -> std::process::Output {
    Command::new(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("fixture command")
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = command(cwd, "git", args);
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn write(cwd: &Path, path: &str, contents: &str) {
    fs::write(cwd.join(path), contents).unwrap();
}

fn commit(cwd: &Path, message: &str) -> String {
    git(cwd, &["add", "."]);
    git(
        cwd,
        &[
            "-c",
            "color.ui=false",
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            message,
        ],
    );
    git(cwd, &["rev-parse", "HEAD"])
}

fn digest_row(contents: &str) -> String {
    format!("{:x}  {PR_FILE}\n", Sha256::digest(contents))
}

struct DigestFixture {
    temp: tempfile::TempDir,
    main: String,
    stale: String,
    repaired: String,
}

impl DigestFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        git(cwd, &["init", "-q", "-b", "main"]);
        write(cwd, "verify.py", VERIFIER);
        write(cwd, PR_FILE, "old\n");
        write(cwd, "SHA256SUMS", &digest_row("old\n"));
        let ancestor = commit(cwd, "Track aggregate digests");

        git(cwd, &["checkout", "-q", "--detach", &ancestor]);
        write(cwd, PR_FILE, "new\n");
        write(cwd, "SHA256SUMS", &digest_row("new\n"));
        let stale = commit(cwd, "Update source and aggregate");
        assert!(
            command(cwd, "python3", &["-I", "verify.py", "."])
                .status
                .success()
        );

        git(cwd, &["checkout", "-q", "main"]);
        fs::create_dir(cwd.join(".shipyard")).unwrap();
        fs::create_dir(cwd.join("SHA256SUMS.d")).unwrap();
        write(cwd, ".shipyard/config.toml", CONFIG);
        write(
            cwd,
            "SHA256SUMS.d/must-review.py.sha256",
            &digest_row("old\n"),
        );
        let main = commit(cwd, "Track per-file digests");
        assert!(
            command(cwd, "python3", &["-I", "verify.py", "."])
                .status
                .success()
        );
        git(cwd, &["merge-tree", "--write-tree", &main, &stale]);

        write(cwd, PR_FILE, "new\n");
        write(cwd, "SHA256SUMS", &digest_row("new\n"));
        write(
            cwd,
            "SHA256SUMS.d/must-review.py.sha256",
            &digest_row("new\n"),
        );
        let repaired = commit(cwd, "Update aggregate and per-file digests");
        git(cwd, &["checkout", "-q", "--detach", &main]);
        git(cwd, &["remote", "add", "origin", cwd.to_str().unwrap()]);
        Self {
            temp,
            main,
            stale,
            repaired,
        }
    }

    fn run(&self, head: &str, config: &str, last_base: &str) -> (PrReport, String) {
        let provider = self.temp.path();
        git(provider, &["update-ref", "refs/pull/42/head", head]);
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("calls");
        let script = Fixture::approved_clean().script(&log).replace(HEAD, head);
        let script = script.replace("case \"$*\" in", &format!(r#"
case "$*" in
  "api repos/owner/repo/git/ref/heads/main")
    sha={main}
    if [ -e '{log}.base-read' ]; then sha={last_base}; fi
    : > '{log}.base-read'
    printf '{{"ref":"refs/heads/main","object":{{"type":"commit","sha":"%s"}}}}' "$sha" ;;
  *"contents/.shipyard/config.toml?ref={main}"*) {config} ;;
  *"-X POST repos/owner/repo/issues/42/comments"*)
    for body do :; done
    python3 -c 'import json,sys; print(json.dumps([[{{"body":sys.argv[1]}}]]))' "${{body#body=}}" > '{provider}/notice'
    exit 42 ;;
  *"issues/42/comments?per_page=100 --paginate --slurp"*)
    if [ -f '{provider}/notice' ]; then cat '{provider}/notice'; else printf '[[]]'; fi ;;
"#,
            main = self.main, log = log.display(), provider = provider.display()
        ));
        let actions = fake_gh_at_head(&temp, &script, head);
        let mut pr = observed_pr(true, false);
        pr.fact.head_sha = head.to_owned();
        let observation = observation(pr);
        let args = crate::app::merge_steward_cmd::tests::autonomy::args();
        let policy = no_queue_policy(required(true));
        let mut ledger = StewardLedger::default();
        let mut control = mutation_control(&temp, "studio", "studio");
        control.cwd = provider.to_path_buf();
        let (mut reports, _) = apply_pr_plans(
            &actions,
            &args,
            &observation,
            &policy,
            &temp.path().join("ledger.json"),
            &mut ledger,
            Some(&control),
        );
        (reports.remove(0), fs::read_to_string(log).unwrap())
    }
}

fn configured() -> String {
    format!("printf '%s' '{CONFIG}'")
}

#[test]
fn stale_digest_head_is_held_and_routed_once_across_steward_restarts() {
    let fixture = DigestFixture::new();
    for posts in [1, 0] {
        let (report, calls) = fixture.run(&fixture.stale, &configured(), &fixture.main);
        assert!(report.error.is_none(), "{report:?}\n{calls}");
        assert_eq!(
            report.blocked.blocked_on,
            "merge_invariant_failed:pass-runner-digests"
        );
        assert_eq!(
            report.blocked.next_action.unwrap().actor,
            crate::app::merge_steward_cmd::next_action::Actor::Repair
        );
        assert_eq!(
            crate::app::merge_steward_cmd::scheduling_loop::state_for(
                &report.blocked.blocked_on,
                &report.decision,
                false,
            ),
            Some(crate::app::merge_steward_cmd::scheduling_loop::LoopState::Dirty)
        );
        assert!(!calls.contains("mergePullRequest("), "{calls}");
        assert_eq!(
            calls
                .matches("-X POST repos/owner/repo/issues/42/comments")
                .count(),
            posts
        );
        assert!(
            fs::read_to_string(fixture.temp.path().join("notice"))
                .unwrap()
                .contains("Invariant `pass-runner-digests` failed")
        );
    }
}

#[test]
fn matching_digests_merge_and_unconfigured_stale_head_keeps_previous_behavior() {
    let fixture = DigestFixture::new();
    for (head, config) in [
        (&fixture.repaired, configured()),
        (&fixture.stale, "printf '%s' ''".to_owned()),
        (
            &fixture.stale,
            "echo 'gh: Not Found (HTTP 404)' >&2; exit 1".to_owned(),
        ),
    ] {
        let (report, calls) = fixture.run(head, &config, &fixture.main);
        assert!(report.error.is_none(), "{report:?}\n{calls}");
        assert_eq!(report.mutation, Some(format!("merged_exact_head:{head}")));
        assert_eq!(calls.matches("mergePullRequest(").count(), 1);
        assert!(!calls.contains("-X POST repos/owner/repo/issues/42/comments"));
    }
}

#[test]
fn moved_base_refuses_a_passing_checkout() {
    let fixture = DigestFixture::new();
    let (report, calls) = fixture.run(&fixture.repaired, &configured(), MOVED);
    assert!(report.error.is_none(), "{report:?}\n{calls}");
    assert_eq!(
        report.mutation.as_deref(),
        Some("skipped_after_merge_invariant_base_moved")
    );
    assert!(!calls.contains("mergePullRequest("));
}

#[test]
fn candidate_cannot_replace_the_base_verifier() {
    let fixture = DigestFixture::new();
    let cwd = fixture.temp.path();
    git(cwd, &["checkout", "-q", "--detach", &fixture.stale]);
    write(cwd, "verify.py", "raise SystemExit(0)\n");
    let head = commit(cwd, "Replace verifier in candidate");
    let (report, calls) = fixture.run(&head, &configured(), &fixture.main);
    assert!(report.error.is_none(), "{report:?}\n{calls}");
    assert_eq!(
        report.blocked.blocked_on,
        "merge_invariant_failed:pass-runner-digests"
    );
    assert!(!calls.contains("mergePullRequest("));
}

#[test]
fn malformed_policy_is_a_read_failure_and_timeout_is_a_named_failure() {
    let fixture = DigestFixture::new();
    let (report, calls) = fixture.run(
        &fixture.repaired,
        "printf 'merge_invariants = true'",
        &fixture.main,
    );
    assert_eq!(report.blocked.blocked_on, "merge_invariant_unreadable");
    assert!(report.error.is_some());
    assert!(!calls.contains("mergePullRequest("));
    assert!(!calls.contains("-X POST"));

    let timeout = r#"printf '%s' '[[merge_invariants]]
name = "slow-verifier"
command = ["sh", "-c", "sleep 30", "{tree}"]
timeout_secs = 1
'"#;
    let (report, calls) = fixture.run(&fixture.repaired, timeout, &fixture.main);
    assert!(report.error.is_none(), "{report:?}\n{calls}");
    assert_eq!(
        report.blocked.blocked_on,
        "merge_invariant_failed:slow-verifier"
    );
    assert!(!calls.contains("mergePullRequest("));
    assert!(
        fs::read_to_string(fixture.temp.path().join("notice"))
            .unwrap()
            .contains("the command timed out")
    );
}
