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
        remote_url: Some("git@github.com:acme/widgets.git".into()),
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
        ("recent", |f| f.age_days = Some(0.1)),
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
        "?? build/\0?? target/x\0?? builder/\0?? build-notes/x\0?? build\0 M a.rs\0R  new\0old\0?? .DS_Store\0",
    )
    .expect("well formed");
    assert_eq!(builds, vec!["build", "target"]);
    assert_eq!(
        dirty,
        vec!["builder/", "build-notes/x", "build", "a.rs", "new"]
    );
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

#[test]
fn a_malformed_status_row_makes_the_status_unreadable() {
    for bad in ["M\0", "XYab\0", "?? \0", "R  new\0"] {
        assert!(parse_status(bad).is_none(), "{bad:?}");
    }
    let mut f = landed();
    f.status = Some("garbage\0".into());
    assert_eq!(run(&f, &Oracle::default(), None).1, "status unreadable");
}

#[test]
fn the_worktree_list_must_be_complete_and_unique_to_prove_registration() {
    let ok = "worktree /a\nHEAD abc\n\nworktree /b path\nHEAD def\nlocked why\n";
    let t = parse_worktree_list(ok).expect("parsed");
    assert_eq!((t["/a"], t["/b path"]), (false, true));
    for bad in [
        "",
        "worktree /a\n",
        "worktree /a\nHEAD x\n\nworktree /b\n",
        "worktree /a\nHEAD x\nlocked\nlocked\n",
        "worktree /a\nHEAD x\n\nworktree /a\nHEAD y\nlocked\n",
        "worktree /a\nworktree /b\nHEAD x\n",
    ] {
        assert!(parse_worktree_list(bad).is_none(), "{bad:?}");
    }
}

#[test]
fn an_unreadable_remote_or_pr_state_never_reaches_orphaned_or_safe() {
    let mut f = landed();
    f.remote_url = None;
    assert_eq!(run(&f, &Oracle::default(), None).1, "remote unreadable");
    let mut dirty = landed();
    dirty.status = Some(" M a.rs\0".into());
    let unknown = Oracle {
        states: HashMap::from([("feat".to_owned(), PrState::Unknown)]),
        ..Oracle::default()
    };
    assert_eq!(run(&dirty, &unknown, None).1, "PR state unreadable");
    let mut other = landed();
    other.remote_url = Some("https://example.com/x/y".into());
    other.status = Some(" M a.rs\0".into());
    assert_eq!(run(&other, &Oracle::default(), None).0, Class::Orphaned);
}

#[test]
fn a_landed_tree_needs_six_hours_but_orphaned_work_needs_two_days() {
    let o = Oracle::default();
    let mut f = landed();
    f.age_days = Some(0.3);
    assert_eq!(run(&f, &o, None).0, Class::Safe);
    f.age_days = Some(0.1);
    assert_eq!(run(&f, &o, None).0, Class::Active);
    let mut work = landed();
    work.status = Some(" M a.rs\0".into());
    work.age_days = Some(0.3);
    assert_eq!(run(&work, &o, None).0, Class::Active);
    work.age_days = Some(3.0);
    assert_eq!(run(&work, &o, None).0, Class::Orphaned);
}

#[test]
fn a_clone_is_judged_whole() {
    let o = Oracle::default();
    let mut f = landed();
    f.is_clone = true;
    f.registered = None;
    assert_eq!(run(&f, &o, None).0, Class::Active);
    f.branches_unpushed = Some(0);
    f.has_stash = Some(false);
    f.borrowed = Some(false);
    assert_eq!(run(&f, &o, None).0, Class::Safe);
    for tweak in [
        |f: &mut Facts| f.branches_unpushed = Some(2),
        |f: &mut Facts| f.has_stash = Some(true),
        |f: &mut Facts| f.borrowed = Some(true),
        |f: &mut Facts| f.borrowed = None,
    ] {
        let mut g = f.clone();
        tweak(&mut g);
        assert_eq!(run(&g, &o, None).0, Class::Active);
    }
}

#[test]
fn a_non_finite_or_negative_age_is_unreadable() {
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
        let mut f = landed();
        f.age_days = Some(bad);
        assert_eq!(
            run(&f, &Oracle::default(), None),
            (Class::Active, "age unreadable".to_owned()),
            "{bad}"
        );
    }
}
