use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

use super::*;

const SLUG: &str = "acme/widgets";

pub(super) fn sh(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub(super) fn s(p: &Path) -> &str {
    p.to_str().expect("utf8 path")
}

#[derive(Default)]
pub(super) struct FakeOracle {
    pub(super) open: HashSet<String>,
    pub(super) states: HashMap<String, PrState>,
    pub(super) unreadable: bool,
}

impl PrOracle for FakeOracle {
    fn open_heads(&self, _slug: &str) -> Option<HashSet<String>> {
        (!self.unreadable).then(|| self.open.clone())
    }
    fn branch_state(&self, _slug: &str, branch: &str) -> PrState {
        self.states.get(branch).cloned().unwrap_or(PrState::NoPr)
    }
}

pub(super) struct Fixture {
    pub(super) _tmp: TempDir,
    pub(super) root: PathBuf,
    pub(super) bare: PathBuf,
    pub(super) primary: PathBuf,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let top = fs::canonicalize(tmp.path()).expect("canonical");
        let root = top.join("agent-worktrees");
        fs::create_dir(&root).expect("root");
        let bare = top.join("origin.git");
        sh(&top, &["init", "-q", "--bare", "-b", "main", s(&bare)]);
        let primary = top.join("primary");
        sh(&top, &["clone", "-q", s(&bare), s(&primary)]);
        let url = format!("git@github.com:{SLUG}.git");
        sh(
            &primary,
            &["config", &format!("url.{}.insteadOf", bare.display()), &url],
        );
        sh(&primary, &["remote", "set-url", "origin", &url]);
        fs::write(primary.join("a.txt"), "a\n").expect("write");
        sh(&primary, &["add", "a.txt"]);
        sh(&primary, &["commit", "-q", "-m", "init"]);
        sh(&primary, &["push", "-q", "origin", "HEAD:main"]);
        sh(&primary, &["fetch", "-q", "origin"]);
        Self {
            _tmp: tmp,
            root,
            bare,
            primary,
        }
    }

    pub(super) fn worktree(&self, name: &str) -> PathBuf {
        let path = self.root.join(name);
        sh(
            &self.primary,
            &["worktree", "add", "-q", "-b", name, s(&path), "origin/main"],
        );
        path
    }

    pub(super) fn commit(path: &Path, file: &str) -> String {
        fs::write(path.join(file), "x\n").expect("write");
        sh(path, &["add", file]);
        sh(path, &["commit", "-q", "-m", file]);
        sh(path, &["rev-parse", "HEAD"]).trim().to_owned()
    }

    pub(super) fn opts() -> Options {
        Options {
            min_age_days: 0.0,
            cwds: Some(HashSet::new()),
            ..Options::default()
        }
    }

    pub(super) fn classify(path: &Path, opts: &Options, oracle: &FakeOracle) -> Entry {
        let mut e = Entry::standalone(path.to_path_buf());
        e.name = file_name(path);
        classify(&mut e, opts, oracle);
        e
    }
}

#[test]
fn head_in_default_branch_is_safe() {
    let f = Fixture::new();
    let p = f.worktree("done");
    let e = Fixture::classify(&p, &Fixture::opts(), &FakeOracle::default());
    assert_eq!(
        (e.class, e.reason.as_str()),
        (Class::Safe, "HEAD in origin/main")
    );
}

#[test]
fn recent_change_is_active() {
    let f = Fixture::new();
    let p = f.worktree("fresh");
    let opts = Options {
        min_age_days: 2.0,
        ..Fixture::opts()
    };
    let e = Fixture::classify(&p, &opts, &FakeOracle::default());
    assert_eq!(e.class, Class::Active);
    assert!(e.reason.contains("days ago"), "{}", e.reason);
}

#[test]
fn live_process_cwd_keeps_the_tree() {
    let f = Fixture::new();
    let p = f.worktree("busy");
    let mut opts = Fixture::opts();
    opts.cwds = Some(HashSet::from([fs::canonicalize(&p)
        .expect("real")
        .join("sub")]));
    let e = Fixture::classify(&p, &opts, &FakeOracle::default());
    assert_eq!(
        (e.class, e.reason.as_str()),
        (Class::Active, "live process cwd inside")
    );
    opts.cwds = None;
    assert_eq!(
        Fixture::classify(&p, &opts, &FakeOracle::default()).reason,
        "process list unavailable"
    );
}

#[test]
fn named_and_marked_trees_are_kept() {
    let f = Fixture::new();
    let p = f.worktree("vd-1133");
    let mut opts = Fixture::opts();
    opts.keep = vec!["vd-1133".into()];
    assert_eq!(
        Fixture::classify(&p, &opts, &FakeOracle::default()).reason,
        "named live worktree"
    );
    let q = f.worktree("marked");
    fs::write(q.join(KEEP_MARKER), "").expect("marker");
    assert_eq!(
        Fixture::classify(&q, &Fixture::opts(), &FakeOracle::default()).reason,
        ".reaper-keep marker"
    );
}

#[test]
fn open_pr_keeps_even_a_dirty_tree() {
    let f = Fixture::new();
    let p = f.worktree("openpr");
    fs::write(p.join("a.txt"), "changed\n").expect("write");
    let oracle = FakeOracle {
        open: HashSet::from(["openpr".to_owned()]),
        ..FakeOracle::default()
    };
    let e = Fixture::classify(&p, &Fixture::opts(), &oracle);
    assert_eq!((e.class, e.reason.as_str()), (Class::Active, "open PR"));
}

#[test]
fn untracked_build_dirs_are_not_work_but_other_untracked_files_are() {
    let f = Fixture::new();
    let p = f.worktree("build");
    fs::create_dir(p.join("build")).expect("dir");
    fs::write(p.join("build/x.o"), "x").expect("write");
    let e = Fixture::classify(&p, &Fixture::opts(), &FakeOracle::default());
    assert_eq!(e.class, Class::Safe);
    fs::write(p.join("notes.md"), "keep me").expect("write");
    assert_eq!(
        Fixture::classify(&p, &Fixture::opts(), &FakeOracle::default()).class,
        Class::Orphaned
    );
}

#[test]
fn unreadable_github_keeps_the_tree() {
    let f = Fixture::new();
    let p = f.worktree("blind");
    let oracle = FakeOracle {
        unreadable: true,
        ..FakeOracle::default()
    };
    assert_eq!(
        Fixture::classify(&p, &Fixture::opts(), &oracle).reason,
        "PR list unreadable"
    );
}

#[test]
fn parsers() {
    assert_eq!(slug_of("git@github.com:a/b.git").as_deref(), Some("a/b"));
    assert_eq!(slug_of("https://github.com/a/b").as_deref(), Some("a/b"));
    assert_eq!(slug_of("/tmp/local/repo"), None);
    let (dirty, builds) = parse_status(" M a.rs\0?? build/\0?? notes.md\0R  new\0old\0");
    assert_eq!(dirty, vec!["a.rs", "notes.md", "new"]);
    assert_eq!(builds, vec!["build"]);
}

#[test]
fn dirty_tree_without_a_pr_is_orphaned() {
    let f = Fixture::new();
    let p = f.worktree("dirty");
    fs::write(p.join("a.txt"), "changed\n").expect("write");
    let e = Fixture::classify(&p, &Fixture::opts(), &FakeOracle::default());
    assert_eq!(e.class, Class::Orphaned);
}

#[test]
fn unpushed_commit_without_a_pr_is_orphaned() {
    let f = Fixture::new();
    let p = f.worktree("ahead");
    Fixture::commit(&p, "b.txt");
    // The commit exists only locally: the remote still holds just the first commit.
    assert_eq!(sh(&f.bare, &["rev-list", "--count", "main"]).trim(), "1");
    let e = Fixture::classify(&p, &Fixture::opts(), &FakeOracle::default());
    assert_eq!(e.class, Class::Orphaned);
    assert_eq!(e.unpushed, Some(1));
}

#[test]
fn work_pushed_after_a_pr_merged_is_not_safe() {
    let f = Fixture::new();
    let p = f.worktree("after");
    let pr_head = Fixture::commit(&p, "b.txt");
    sh(&p, &["push", "-q", "origin", "after"]);
    Fixture::commit(&p, "c.txt");
    sh(&p, &["push", "-q", "origin", "after"]);
    sh(&f.primary, &["fetch", "-q", "origin"]);
    let oracle = FakeOracle {
        states: HashMap::from([("after".to_owned(), PrState::Merged(Some(pr_head)))]),
        ..FakeOracle::default()
    };
    let e = Fixture::classify(&p, &Fixture::opts(), &oracle);
    assert_eq!(e.unpushed, Some(0));
    assert_eq!(e.class, Class::Active, "{}", e.reason);
}

#[test]
fn merged_or_closed_pr_with_an_unknown_head_is_not_safe() {
    let f = Fixture::new();
    let p = f.worktree("nohead");
    Fixture::commit(&p, "b.txt");
    sh(&p, &["push", "-q", "origin", "nohead"]);
    sh(&f.primary, &["fetch", "-q", "origin"]);
    for state in [PrState::Merged(None), PrState::Closed(None)] {
        let oracle = FakeOracle {
            states: HashMap::from([("nohead".to_owned(), state)]),
            ..FakeOracle::default()
        };
        assert_eq!(
            Fixture::classify(&p, &Fixture::opts(), &oracle).class,
            Class::Active
        );
    }
}

#[test]
fn a_pushed_branch_exactly_at_the_merged_pr_head_is_safe() {
    let f = Fixture::new();
    let p = f.worktree("exact");
    let pr_head = Fixture::commit(&p, "b.txt");
    sh(&p, &["push", "-q", "origin", "exact"]);
    sh(&f.primary, &["fetch", "-q", "origin"]);
    let oracle = FakeOracle {
        states: HashMap::from([("exact".to_owned(), PrState::Merged(Some(pr_head)))]),
        ..FakeOracle::default()
    };
    assert_eq!(
        Fixture::classify(&p, &Fixture::opts(), &oracle).class,
        Class::Safe
    );
}

#[test]
fn untracked_directories_that_only_start_with_build_are_work() {
    let f = Fixture::new();
    for name in ["builder", "build-notes", "cmake-build-mine", "build2"] {
        let p = f.worktree(name);
        fs::create_dir(p.join(name)).expect("dir");
        fs::write(p.join(name).join("keep.txt"), "mine").expect("write");
        let e = Fixture::classify(&p, &Fixture::opts(), &FakeOracle::default());
        assert_eq!(e.class, Class::Orphaned, "{name}: {}", e.reason);
    }
    let (dirty, builds) = parse_status("?? builder/\0?? build/\0?? build-notes/x\0");
    assert_eq!(dirty, vec!["builder/", "build-notes/x"]);
    assert_eq!(builds, vec!["build"]);
}
