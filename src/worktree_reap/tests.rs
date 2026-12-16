use std::collections::{HashMap, HashSet};

use super::*;

type Tweak = fn(&mut Facts);

#[derive(Default)]
struct Oracle {
    open: HashSet<String>,
    states: HashMap<String, PrState>,
    unreadable: bool,
}

impl PrOracle for Oracle {
    fn open_heads(&self, _slug: &str) -> Option<HashSet<String>> {
        (!self.unreadable).then(|| self.open.clone())
    }
    fn branch_state(&self, _slug: &str, branch: &str) -> PrState {
        self.states.get(branch).cloned().unwrap_or(PrState::NoPr)
    }
}

/// A clean, idle, registered worktree on `feat` whose HEAD is in the default branch.
fn landed() -> Facts {
    Facts {
        is_checkout: true,
        is_root: Some(true),
        registered: Some(false),
        age_days: Some(5.0),
        live_cwd: Some(false),
        status: Some(String::new()),
        unpushed: Some(0),
        in_default: Some(true),
        slug: Some("acme/widgets".into()),
        branch: Some("feat".into()),
        ..Facts::default()
    }
}

fn run(f: &Facts, o: &Oracle, anc: Option<bool>) -> (Class, String) {
    decide(f, o, &|_| anc)
}

#[test]
fn a_landed_idle_tree_is_safe_and_every_missing_fact_keeps_it() {
    let o = Oracle::default();
    assert_eq!(run(&landed(), &o, None).0, Class::Safe);
    let cases: [(&str, Tweak); 9] = [
        ("recent", |f| f.age_days = Some(0.5)),
        ("age", |f| f.age_days = None),
        ("cwd", |f| f.live_cwd = Some(true)),
        ("procs", |f| f.live_cwd = None),
        ("clone", |f| f.is_clone = true),
        ("root", |f| f.is_root = Some(false)),
        ("unregistered", |f| f.registered = None),
        ("locked", |f| f.registered = Some(true)),
        ("status", |f| f.status = None),
    ];
    for (name, tweak) in cases {
        let mut f = landed();
        tweak(&mut f);
        assert_eq!(run(&f, &o, None).0, Class::Active, "{name}");
    }
    let mut f = landed();
    f.in_default = None;
    assert_eq!(run(&f, &o, None).0, Class::Active);
}

#[test]
fn work_is_orphaned_unless_a_pr_is_open_or_unreadable() {
    let mut f = landed();
    f.status = Some(" M a.rs\0".into());
    let o = Oracle::default();
    assert_eq!(run(&f, &o, None).0, Class::Orphaned);
    let open = Oracle {
        open: HashSet::from(["feat".to_owned()]),
        ..Oracle::default()
    };
    assert_eq!(run(&f, &open, None), (Class::Active, "open PR".into()));
    let blind = Oracle {
        unreadable: true,
        ..Oracle::default()
    };
    assert_eq!(run(&f, &blind, None).1, "PR list unreadable");
}

#[test]
fn a_merged_or_closed_pr_vouches_only_for_commits_on_its_head() {
    let mut f = landed();
    f.in_default = Some(false);
    let with = |s: PrState| Oracle {
        states: HashMap::from([("feat".to_owned(), s)]),
        ..Oracle::default()
    };
    let merged = |h: Option<&str>| with(PrState::Merged(h.map(str::to_owned)));
    assert_eq!(run(&f, &merged(Some("abc")), Some(true)).0, Class::Safe);
    assert_eq!(
        run(&f, &with(PrState::Closed(Some("abc".into()))), Some(true)).0,
        Class::Safe
    );
    assert_eq!(run(&f, &merged(None), Some(true)).1, "PR head unknown");
    assert_eq!(run(&f, &merged(Some("abc")), None).0, Class::Active);
    assert_eq!(run(&f, &with(PrState::Unknown), None).0, Class::Active);
    assert_eq!(run(&f, &merged(Some("abc")), Some(false)).0, Class::Active);
    f.unpushed = Some(2);
    assert_eq!(
        run(&f, &merged(Some("abc")), Some(false)).0,
        Class::Orphaned
    );
    assert_eq!(run(&f, &merged(Some("abc")), None).0, Class::Active);
}

#[test]
fn build_output_is_not_work_but_lookalikes_and_plain_files_are() {
    let (dirty, builds) = parse_status(
        "?? build/\0?? target/x\0?? builder/\0?? build-notes/x\0?? build\0 M a.rs\0R  new\0old\0",
    );
    assert_eq!(builds, vec!["build", "target"]);
    assert_eq!(
        dirty,
        vec!["builder/", "build-notes/x", "build", "a.rs", "new"]
    );
}

#[test]
fn the_worktree_list_must_be_complete_to_prove_registration() {
    let ok =
        "worktree /a\nHEAD abc\nbranch refs/heads/x\n\nworktree /b path\nHEAD def\nlocked reason\n";
    let t = parse_worktree_list(ok).expect("parsed");
    assert_eq!((t["/a"], t["/b path"]), (false, true));
    for bad in [
        "",
        "worktree /a\n",
        "worktree /a\nHEAD abc\n\nworktree /b\n",
        "garbage",
    ] {
        assert!(parse_worktree_list(bad).is_none(), "{bad:?}");
    }
}

#[test]
fn slugs_come_from_github_urls_only() {
    for u in [
        "git@github.com:a/b.git",
        "https://github.com/a/b",
        "ssh://git@github.com/a/b.git",
    ] {
        assert_eq!(slug_of(u).as_deref(), Some("a/b"), "{u}");
    }
    assert_eq!(slug_of("https://example.com/a/b"), None);
}
