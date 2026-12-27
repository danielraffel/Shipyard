#![cfg(unix)]

use super::*;

/// A remote repository on disk and a cache that fetches from it.
struct Fixture {
    temp: tempfile::TempDir,
    cache: ReplayCache,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("temp");
        let origin = temp.path().join("origin");
        std::fs::create_dir_all(&origin).expect("origin");
        let mut cache =
            ReplayCache::new(&temp.path().join("state"), "owner/repo", None).expect("cache");
        cache.remote = format!("file://{}", origin.display());
        let fixture = Self { temp, cache };
        fixture.git(&["init", "--quiet"]);
        fixture.git(&["config", "uploadpack.allowFilter", "true"]);
        fixture.git(&["config", "uploadpack.allowAnySHA1InWant", "true"]);
        fixture
    }

    fn origin(&self) -> PathBuf {
        self.temp.path().join("origin")
    }

    fn git(&self, args: &[&str]) -> String {
        checked_git(&self.origin(), soon(), args).expect("origin git")
    }

    /// Commit `content` to `file` on top of `parent`.
    fn commit(&self, parent: Option<&str>, file: &str, content: &str) -> String {
        if let Some(parent) = parent {
            self.git(&["checkout", "--quiet", "--detach", parent]);
        }
        std::fs::write(self.origin().join(file), content).expect("write");
        self.git(&["add", file]);
        self.git(&["commit", "--quiet", "-m", content]);
        self.git(&["rev-parse", "HEAD"]).trim().to_owned()
    }

    fn clean(&self, base: &str, head: &str) -> Result<bool, String> {
        self.cache
            .replay(base, &[], head)
            .map(|answer| matches!(answer, BaseMergeability::Clean))
    }

    fn hide_origin(&self) {
        std::fs::rename(self.origin(), self.temp.path().join("hidden")).expect("hide");
    }

    fn pack_files(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.cache.clone_dir().join("objects/pack"))
            .expect("packs")
            .map(|entry| entry.expect("entry").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "pack"))
            .collect()
    }

    fn request(&self) -> Option<RepairRequest> {
        serde_json::from_slice(&std::fs::read(self.cache.request_path()).ok()?).ok()
    }
}

type Damage = fn(&Fixture);

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

#[test]
fn a_second_replay_fetches_only_the_new_commits() {
    let origin = Fixture::new();
    let mut tip = origin.commit(None, "a.txt", "0");
    for number in 1..40 {
        tip = origin.commit(None, "a.txt", &number.to_string());
    }
    let head = origin.commit(Some(&tip), "b.txt", "one");
    assert!(origin.clean(&tip, &head).expect("first"));
    let packed = || {
        let clone = origin.cache.clone_dir();
        let counts = checked_git(&clone, soon(), &["count-objects", "-v"]).expect("count");
        let line = counts
            .lines()
            .find_map(|line| line.strip_prefix("in-pack: "));
        line.expect("in-pack").parse::<usize>().expect("number")
    };
    let before = packed();

    let next_base = origin.commit(Some(&tip), "c.txt", "two");
    let next_head = origin.commit(Some(&tip), "d.txt", "three");
    assert!(origin.clean(&next_base, &next_head).expect("second"));
    // A commit and its tree, for the new base and for the new head.
    assert_eq!(packed() - before, 4);
}

#[test]
fn a_slow_fetch_keeps_the_clone_and_asks_for_a_repair() {
    let mut origin = Fixture::new();
    let base = origin.commit(None, "a.txt", "base");
    assert!(origin.clean(&base, &base).expect("first"));
    origin.cache.fetch_limits = (Duration::from_secs(1), Duration::from_secs(1));
    // Stands in for `git upload-pack` on a slow connection.
    let pack = "printf 'Receiving objects: 37%%\\r' >&2; sleep 30; false";
    let slow = ["config", "remote.origin.uploadpack", pack];
    checked_git(&origin.cache.clone_dir(), soon(), &slow).expect("slow remote");
    let head = origin.commit(Some(&base), "b.txt", "head");
    let error = origin.clean(&base, &head).expect_err("too slow");
    assert!(error.contains("timed out after"), "{error}");
    assert!(error.ends_with("Receiving objects: 37%"), "{error}");
    assert!(!origin.request().expect("request").fresh);
}

/// The answer is about the commits asked for, not the ones fetched last.
#[test]
fn a_cache_that_knows_an_older_base_still_reports_the_live_conflict() {
    let origin = Fixture::new();
    let old = origin.commit(None, "a.txt", "old");
    let head = origin.commit(Some(&old), "a.txt", "head");
    let live = origin.commit(Some(&old), "a.txt", "live");
    assert!(origin.clean(&old, &head).expect("old base"));
    assert!(!origin.clean(&live, &head).expect("live base"));
    assert!(origin.clean(&old, &head).expect("old base again"));
}

#[test]
fn a_commit_the_remote_does_not_have_is_an_error_and_keeps_the_clone() {
    let origin = Fixture::new();
    let base = origin.commit(None, "a.txt", "base");
    let head = origin.commit(Some(&base), "b.txt", "head");
    assert!(origin.clean(&base, &head).expect("first"));
    let error = origin
        .clean(&base, "1111111111111111111111111111111111111111")
        .expect_err("missing head");
    assert!(error.starts_with(NO_ANSWER), "{error}");
    assert!(error.contains("attempt 1"), "{error}");
    assert!(error.contains("attempt 2"), "{error}");
    // Git's own words and the time are in the report.
    assert!(error.contains("not our ref"), "{error}");
    assert!(error.contains(" after 0."), "{error}");
    assert!(origin.request().expect("request").fresh);
    // A tag object names a commit, but it is not that commit.
    origin.git(&["tag", "-a", "-m", "tag", "v1", &head]);
    let tag = origin.git(&["rev-parse", "v1"]);
    let error = origin.clean(&base, tag.trim()).expect_err("a tag");
    assert!(error.contains("exact commits"), "{error}");
    origin.hide_origin();
    assert!(origin.clean(&base, &head).expect("the old clone"));
}

#[test]
fn a_damaged_clone_is_replaced_within_the_same_replay() {
    let origin = Fixture::new();
    let base = origin.commit(None, "a.txt", "base");
    let head = origin.commit(Some(&base), "b.txt", "head");
    let damages: [(&str, Damage); 4] = [
        ("truncated packs", |origin| {
            // Under another name, so that a new fetch cannot replace them.
            for (number, pack) in origin.pack_files().iter().enumerate() {
                let other = pack.with_file_name(format!("pack-{number:040}.pack"));
                std::fs::remove_file(pack).expect("read-only pack");
                std::fs::write(&other, b"PACK").expect("truncate");
                std::fs::rename(pack.with_extension("idx"), other.with_extension("idx"))
                    .expect("index");
            }
        }),
        ("no objects", |origin| {
            std::fs::remove_dir_all(origin.cache.clone_dir().join("objects")).expect("objects");
        }),
        ("empty directory", |origin| {
            std::fs::remove_dir_all(origin.cache.clone_dir()).expect("clone");
            std::fs::create_dir(origin.cache.clone_dir()).expect("empty");
        }),
        ("another remote", |origin| {
            checked_git(
                &origin.cache.clone_dir(),
                soon(),
                &["config", "remote.origin.url", "file:///nonexistent"],
            )
            .expect("config");
        }),
    ];
    for (name, damage) in damages {
        assert!(origin.clean(&base, &head).expect(name));
        damage(&origin);
        assert!(origin.clean(&base, &head).expect(name), "{name}");
        // The replacement is whole, and nothing is left to repair.
        let clone = origin.cache.clone_dir();
        checked_git(&clone, soon(), &["fsck"]).expect(name);
        let url = ["config", "remote.origin.url"];
        let url = checked_git(&clone, soon(), &url).expect(name);
        assert_eq!(url.trim(), origin.cache.remote, "{name}");
        assert_eq!(origin.request(), None, "{name}");
        assert!(!origin.cache.parent.join("repo.new").exists(), "{name}");
    }
}

#[test]
fn what_a_killed_fetch_left_behind_does_not_stop_the_next_one() {
    let origin = Fixture::new();
    let base = origin.commit(None, "a.txt", "base");
    let head = origin.commit(Some(&base), "b.txt", "head");
    assert!(origin.clean(&base, &head).expect("first"));
    let clone = origin.cache.clone_dir();
    std::fs::write(clone.join("refs/shipyard/base.lock"), b"").expect("ref lock");
    let staging = origin.cache.parent.join("repo.new");
    std::fs::create_dir(&staging).expect("staging");
    let newer = origin.commit(Some(&base), "c.txt", "newer");
    assert!(origin.clean(&newer, &head).expect("second"));
    assert_eq!(origin.request(), None);
}

#[test]
fn two_passes_at_once_both_get_the_right_answer() {
    let origin = Fixture::new();
    let base = origin.commit(None, "a.txt", "base");
    let clean = origin.commit(Some(&base), "b.txt", "clean");
    let edit = origin.commit(Some(&base), "a.txt", "edit");
    let live = origin.commit(Some(&base), "a.txt", "live");
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| assert!(origin.clean(&live, &clean).expect("clean")));
            scope.spawn(|| assert!(!origin.clean(&live, &edit).expect("conflict")));
        }
    });
}

#[test]
fn a_clone_in_use_makes_the_other_pass_wait_and_then_give_up() {
    let origin = Fixture::new();
    let _held = origin.cache.lock(soon()).expect("held");
    let error = origin
        .cache
        .lock(Instant::now() + Duration::from_millis(120))
        .expect_err("busy");
    assert!(error.contains("in use by another pass"), "{error}");
}

#[test]
fn a_repair_fetches_the_commits_and_the_question_is_asked_again() {
    let origin = Fixture::new();
    let base = origin.commit(None, "a.txt", "base");
    let head = origin.commit(Some(&base), "b.txt", "head");
    let mut asked = 0;
    let answer = origin.cache.ask_with_repair(
        || {
            asked += 1;
            if asked == 1 {
                // What a replay that ran out of time leaves behind.
                std::fs::create_dir_all(&origin.cache.parent).expect("parent");
                origin
                    .cache
                    .request_repair(&base, std::slice::from_ref(&head), false, None);
                return (false, Some(format!("{NO_ANSWER}timed out")));
            }
            (origin.clean(&base, &head).expect("after the repair"), None)
        },
        |(_, error)| error.as_mut(),
    );
    assert_eq!(answer, (true, None));
    assert_eq!(asked, 2);
    assert_eq!(origin.request(), None);
}

#[test]
fn a_failed_repair_is_reported_once_and_not_repeated_at_once() {
    let origin = Fixture::new();
    let base = origin.commit(None, "a.txt", "base");
    origin.hide_origin();
    let ask = |asked: &mut u32| {
        *asked += 1;
        origin.clean(&base, &base).err()
    };
    let mut asked = 0;
    let first = origin
        .cache
        .ask_with_repair(|| ask(&mut asked), Option::as_mut)
        .expect("error");
    assert!(first.contains("; repair ("), "{first}");
    let second = origin
        .cache
        .ask_with_repair(|| ask(&mut asked), Option::as_mut)
        .expect("error");
    assert!(!second.contains("repair ("), "{second}");
    assert_eq!(asked, 2, "a failed repair does not ask again");
}

#[test]
fn a_repair_is_left_to_the_next_pass_when_this_one_is_nearly_over() {
    let mut origin = Fixture::new();
    let base = origin.commit(None, "a.txt", "base");
    std::fs::create_dir_all(&origin.cache.parent).expect("parent");
    origin.cache.request_repair(&base, &[], true, None);
    origin.cache.pass_deadline = Some(Instant::now() + Duration::from_secs(149));
    assert_eq!(origin.cache.repair(), Ok(false));
    assert!(origin.request().is_some());
    origin.cache.pass_deadline = Some(Instant::now() + Duration::from_secs(200));
    assert_eq!(origin.cache.repair(), Ok(true));
}

/// Any other error, for example an enqueue GitHub may have accepted, is never
/// asked again.
#[test]
fn an_error_that_is_not_a_failed_replay_is_never_asked_again() {
    let origin = Fixture::new();
    let base = origin.commit(None, "a.txt", "base");
    std::fs::create_dir_all(&origin.cache.parent).expect("parent");
    let mut asked = 0;
    let answer = origin.cache.ask_with_repair(
        || {
            asked += 1;
            origin.cache.request_repair(&base, &[], true, None);
            Some("enqueue outcome unknown".to_owned())
        },
        Option::as_mut,
    );
    assert_eq!(answer.as_deref(), Some("enqueue outcome unknown"));
    assert_eq!(asked, 1);
}

#[test]
fn a_slug_that_would_leave_the_state_directory_is_refused() {
    for slug in ["repo", "/repo", "owner/", "../repo", "owner/..", "a/b/c"] {
        assert!(
            ReplayCache::new(Path::new("/state"), slug, None).is_err(),
            "{slug}"
        );
    }
}
