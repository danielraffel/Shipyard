use super::*;

struct Fixture {
    root: tempfile::TempDir,
    result: LaneResult,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "lane/test"]).unwrap();
        git(&repo, &["config", "user.name", "Test"]).unwrap();
        git(&repo, &["config", "user.email", "test@example.invalid"]).unwrap();
        git(
            &repo,
            &["remote", "add", "origin", "git@github.com:owner/repo.git"],
        )
        .unwrap();
        fs::write(repo.join("file"), "committed").unwrap();
        git(&repo, &["add", "file"]).unwrap();
        git(&repo, &["commit", "-qm", "test input"]).unwrap();
        git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();
        fs::write(root.path().join("body.md"), "A tested repair.\n").unwrap();
        let result = LaneResult {
            schema: 1,
            repo: "owner/repo".to_owned(),
            branch: "lane/test".to_owned(),
            base: "main".to_owned(),
            head_sha: git(&repo, &["rev-parse", "HEAD"]).unwrap(),
            pr_title: "Retain repair work".to_owned(),
            pr_body_file: "body.md".to_owned(),
            gate_command: "untrusted-command-must-not-run".to_owned(),
            claim_id: "test-lane".to_owned(),
            status: "needs-host".to_owned(),
            pr_number: None,
            pr_url: None,
        };
        let f = Self { root, result };
        f.write();
        f
    }

    fn write(&self) {
        fs::write(
            self.root.path().join("lane-result.json"),
            serde_json::to_vec(&self.result).unwrap(),
        )
        .unwrap();
    }

    fn store(&self) -> WorkItemStore {
        WorkItemStore::new(&self.root.path().join("state"))
    }

    fn submit(&self) -> Result<WorkItem, WorkItemError> {
        self.store().submit_lane(self.root.path(), Utc::now())
    }
}

#[test]
fn submission_survives_restart_and_retains_the_committed_head() {
    let f = Fixture::new();
    let item = f.submit().unwrap();
    assert_eq!(item.state, WorkState::Waiting);
    assert_eq!(item.owner.as_deref(), Some("lane-supervisor"));
    assert_eq!(item.attempt, 0);
    assert!(item.lease_expires_at.is_none());
    let input = item.lane.as_ref().unwrap();
    assert_eq!(
        git(
            &f.root.path().join("repo"),
            &["rev-parse", &input.pending_ref]
        )
        .unwrap(),
        f.result.head_sha
    );
    assert_eq!(f.submit().unwrap(), item);
    fs::remove_file(f.root.path().join("lane-result.json")).unwrap();
    fs::remove_file(f.root.path().join("body.md")).unwrap();
    assert_eq!(f.store().load(&item.id).unwrap().unwrap(), item);
    assert_eq!(input.body, "A tested repair.\n");
}

#[test]
fn restart_repairs_a_missing_pending_ref_without_registering_twice() {
    let f = Fixture::new();
    let item = f.submit().unwrap();
    let pending = &item.lane.as_ref().unwrap().pending_ref;
    git(&f.root.path().join("repo"), &["update-ref", "-d", pending]).unwrap();
    assert_eq!(f.submit().unwrap(), item);
    assert_eq!(f.store().list().unwrap().len(), 1);
    assert_eq!(
        git(&f.root.path().join("repo"), &["rev-parse", pending]).unwrap(),
        item.head_sha
    );
}

#[test]
fn concurrent_submissions_have_one_durable_identity() {
    let f = Fixture::new();
    std::thread::scope(|scope| {
        let a = scope.spawn(|| f.submit().unwrap());
        let b = scope.spawn(|| f.submit().unwrap());
        assert_eq!(a.join().unwrap(), b.join().unwrap());
    });
    assert_eq!(f.store().list().unwrap().len(), 1);
}

#[test]
fn changed_metadata_does_not_rewrite_accepted_work() {
    let mut f = Fixture::new();
    let original = f.submit().unwrap();
    f.result.pr_title = "Changed title".to_owned();
    f.write();
    assert!(f.submit().is_err());
    assert_eq!(f.store().load(&original.id).unwrap().unwrap(), original);
}

#[test]
fn generic_work_commands_cannot_release_or_complete_lane_custody() {
    let f = Fixture::new();
    let item = f.submit().unwrap();
    let store = f.store();
    let late = Utc::now() + Duration::days(2);
    assert!(store.claim(&item.id, "foreign", late).is_err());
    assert!(store.complete(&item.id, "lane-supervisor", late).is_err());
    assert!(
        store
            .transition(&item.id, WorkState::Succeeded, "claimed success", late)
            .is_err()
    );
    assert_eq!(store.load(&item.id).unwrap().unwrap(), item);
}

#[test]
fn dirty_moved_and_retired_inputs_never_enter_custody() {
    let f = Fixture::new();
    let repo = f.root.path().join("repo");
    fs::write(repo.join("file"), "dirty").unwrap();
    assert!(matches!(f.submit(), Err(WorkItemError::DirtyWorktree)));
    git(&repo, &["commit", "-qam", "new input"]).unwrap();
    assert!(matches!(f.submit(), Err(WorkItemError::HeadMoved { .. })));
    fs::write(f.root.path().join("RETIRED"), "retired").unwrap();
    assert!(f.submit().is_err());
    assert!(f.store().list().unwrap().is_empty());
}

#[test]
fn branch_and_origin_must_match_the_declared_input() {
    let f = Fixture::new();
    let repo = f.root.path().join("repo");
    git(&repo, &["checkout", "-qb", "lane/other"]).unwrap();
    assert!(f.submit().is_err());
    git(&repo, &["checkout", "-q", "lane/test"]).unwrap();
    git(
        &repo,
        &[
            "remote",
            "set-url",
            "origin",
            "git@github.com:other/repo.git",
        ],
    )
    .unwrap();
    assert!(f.submit().is_err());
    assert!(f.store().list().unwrap().is_empty());
}

#[test]
fn schema_and_duplicate_fields_fail_closed() {
    let f = Fixture::new();
    let mut value = serde_json::to_value(&f.result).unwrap();
    value["schema"] = serde_json::json!("1");
    assert!(serde_json::from_value::<LaneResult>(value.clone()).is_ok());
    for schema in [
        serde_json::json!(2),
        serde_json::json!(null),
        serde_json::json!(true),
    ] {
        value["schema"] = schema;
        assert!(serde_json::from_value::<LaneResult>(value.clone()).is_err());
    }
    let text = serde_json::to_string(&f.result).unwrap();
    let duplicate = text.replacen('{', "{\"branch\":\"lane/other\",", 1);
    fs::write(f.root.path().join("lane-result.json"), duplicate).unwrap();
    assert!(f.submit().is_err());
    assert!(f.store().list().unwrap().is_empty());
}

#[test]
fn executable_local_config_is_rejected_before_status() {
    let f = Fixture::new();
    let repo = f.root.path().join("repo");
    let marker = f.root.path().join("executed");
    git(
        &repo,
        &[
            "config",
            "core.fsmonitor",
            &format!("touch {}", marker.display()),
        ],
    )
    .unwrap();
    assert!(f.submit().is_err());
    assert!(!marker.exists());
}

#[cfg(unix)]
#[test]
fn body_symlink_cannot_escape_the_lane() {
    let mut f = Fixture::new();
    let outside = tempfile::NamedTempFile::new().unwrap();
    std::os::unix::fs::symlink(outside.path(), f.root.path().join("escape.md")).unwrap();
    f.result.pr_body_file = "escape.md".to_owned();
    f.write();
    assert!(f.submit().is_err());
}

#[test]
fn reference_transaction_hooks_are_not_executed_by_intake() {
    let f = Fixture::new();
    let hook = f.root.path().join("repo/.git/hooks/reference-transaction");
    fs::write(hook, "#!/bin/sh\nexit 0\n").unwrap();
    assert!(f.submit().is_err());
    assert!(f.store().list().unwrap().is_empty());
}

#[test]
fn pending_ref_conflict_is_preserved() {
    let f = Fixture::new();
    let item = f.submit().unwrap();
    let repo = f.root.path().join("repo");
    git(&repo, &["commit", "--allow-empty", "-qm", "another head"]).unwrap();
    let other = git(&repo, &["rev-parse", "HEAD"]).unwrap();
    let pending = &item.lane.as_ref().unwrap().pending_ref;
    git(&repo, &["update-ref", pending, &other]).unwrap();
    assert!(retain_head(item.lane.as_ref().unwrap()).is_err());
    assert_eq!(git(&repo, &["rev-parse", pending]).unwrap(), other);
}
