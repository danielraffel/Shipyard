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
        }
    }

    pub(super) fn classify(path: &Path, opts: &Options, oracle: &FakeOracle) -> Entry {
        let mut e = Entry::standalone(path.to_path_buf());
        e.name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        classify(&mut e, opts, oracle);
        e
    }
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
    let e = Fixture::classify(&p, &Fixture::opts(), &oracle);
    assert_eq!(e.reason, "PR list unreadable");
}

#[test]
fn slugs_come_from_github_urls_only() {
    assert_eq!(slug_of("git@github.com:a/b.git").as_deref(), Some("a/b"));
    assert_eq!(slug_of("https://github.com/a/b").as_deref(), Some("a/b"));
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

#[test]
fn a_repository_that_configures_a_filesystem_monitor_is_not_executed() {
    let f = Fixture::new();
    let p = f.worktree("hooked");
    let marker = f.root.join("hook-ran");
    sh(
        &p,
        &[
            "config",
            "core.fsmonitor",
            &format!("touch {}", marker.display()),
        ],
    );
    let e = Fixture::classify(&p, &Fixture::opts(), &FakeOracle::default());
    assert!(!marker.exists(), "the configured helper ran");
    assert_eq!(e.class, Class::Active, "{}", e.reason);
    assert!(e.reason.contains("core.fsmonitor"), "{}", e.reason);
}

#[test]
fn a_repository_that_configures_a_filter_or_hook_path_is_kept() {
    let f = Fixture::new();
    for (name, key) in [
        ("filt", "filter.x.clean"),
        ("hp", "core.hooksPath"),
        ("ssh", "core.sshCommand"),
        ("drv", "diff.x.textconv"),
    ] {
        let p = f.worktree(name);
        sh(&p, &["config", key, "true"]);
        let e = Fixture::classify(&p, &Fixture::opts(), &FakeOracle::default());
        assert_eq!(e.class, Class::Active, "{key}: {}", e.reason);
    }
}

#[test]
fn ancestry_distinguishes_yes_no_and_could_not_tell() {
    let f = Fixture::new();
    let p = f.worktree("anc");
    let head = sh(&p, &["rev-parse", "HEAD"]).trim().to_owned();
    let next = Fixture::commit(&p, "b.txt");
    assert_eq!(is_ancestor(&p, &head, &next), Some(true));
    assert_eq!(is_ancestor(&p, &next, &head), Some(false));
    assert_eq!(is_ancestor(&p, &"0".repeat(40), &next), None);
}

#[test]
fn a_clone_is_never_safe_in_this_stage() {
    let f = Fixture::new();
    let dir = f.root.join("whole-clone");
    sh(&f.root, &["clone", "-q", s(&f.bare), s(&dir)]);
    let e = Fixture::classify(&dir, &Fixture::opts(), &FakeOracle::default());
    assert_eq!(e.reason, "clone: not classified yet");
}

#[test]
fn a_merged_or_closed_pr_vouches_only_for_commits_on_its_head() {
    // (name, leave the PR commit unpushed, push a later commit, PR state, expected)
    type Case = (&'static str, bool, bool, fn(&str) -> PrState, Class);
    let cases: [Case; 6] = [
        (
            "exact",
            false,
            false,
            |h| PrState::Merged(Some(h.into())),
            Class::Safe,
        ),
        (
            "after",
            false,
            true,
            |h| PrState::Merged(Some(h.into())),
            Class::Active,
        ),
        (
            "nohead-m",
            true,
            false,
            |_| PrState::Merged(None),
            Class::Active,
        ),
        (
            "nohead-c",
            false,
            false,
            |_| PrState::Closed(None),
            Class::Active,
        ),
        (
            "badhead",
            true,
            false,
            |_| PrState::Merged(Some("0".repeat(40))),
            Class::Active,
        ),
        (
            "diverged",
            true,
            false,
            |_| PrState::Closed(Some("0".repeat(40))),
            Class::Active,
        ),
    ];
    let f = Fixture::new();
    for (name, unpushed, later, state, want) in cases {
        let p = f.worktree(name);
        let pr_head = Fixture::commit(&p, "b.txt");
        if !unpushed {
            sh(&p, &["push", "-q", "origin", name]);
        }
        if later {
            Fixture::commit(&p, "c.txt");
            sh(&p, &["push", "-q", "origin", name]);
        }
        sh(&f.primary, &["fetch", "-q", "origin"]);
        let oracle = FakeOracle {
            states: HashMap::from([(name.to_owned(), state(&pr_head))]),
            ..FakeOracle::default()
        };
        let e = Fixture::classify(&p, &Fixture::opts(), &oracle);
        assert_eq!(e.class, want, "{name}: {}", e.reason);
    }
}

#[test]
fn only_the_exact_checkout_root_can_be_safe() {
    let f = Fixture::new();
    let p = f.worktree("enclosing");
    let sub = p.join("deep");
    fs::create_dir(&sub).expect("subdir");
    let e = Fixture::classify(&sub, &Fixture::opts(), &FakeOracle::default());
    assert_eq!(e.class, Class::Active, "{}", e.reason);
    assert_eq!(e.reason, "not the root of a checkout");
    let e = Fixture::classify(&p, &Fixture::opts(), &FakeOracle::default());
    assert_eq!(
        (e.class, e.reason.as_str()),
        (Class::Safe, "HEAD in origin/main")
    );
}

#[test]
fn probes_run_offline_and_never_enter_a_submodule() {
    let f = Fixture::new();
    let cmd = git_command();
    let args: Vec<_> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(
        args.contains(&"protocol.allow=never".to_owned()),
        "{args:?}"
    );
    assert!(
        cmd.get_envs()
            .any(|(k, v)| k == "GIT_NO_LAZY_FETCH" && v.is_some_and(|v| v == "1"))
    );
    // A submodule whose own config runs a clean filter must not be entered by
    // the parent's `git status`.
    let sub = f.root.join("sub-src");
    sh(&f.root, &["init", "-q", "-b", "main", s(&sub)]);
    fs::write(sub.join(".gitattributes"), "a.txt filter=x\n").expect("attrs");
    fs::write(sub.join("a.txt"), "1\n").expect("a");
    sh(&sub, &["add", "."]);
    sh(&sub, &["commit", "-q", "-m", "s"]);
    let p = f.worktree("with-sub");
    sh(
        &p,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            s(&sub),
            "mod",
        ],
    );
    sh(&p, &["commit", "-q", "-m", "add submodule"]);
    let marker = f.root.join("filter-ran");
    sh(
        &p.join("mod"),
        &[
            "config",
            "filter.x.clean",
            &format!("touch {}; cat", marker.display()),
        ],
    );
    fs::write(p.join("mod/a.txt"), "2\n").expect("edit");
    let _ = Fixture::classify(&p, &Fixture::opts(), &FakeOracle::default());
    assert!(!marker.exists(), "the submodule's filter ran");
}
