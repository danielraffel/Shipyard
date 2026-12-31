//! What a gate host checks before it finishes a kept repair: whether the commit
//! may be pushed to the pull request now, and whether that is a job for a host
//! at all (docs/claim-fence.md, "Finishing a kept repair on a gate host").

use std::collections::BTreeMap;

use fs2::FileExt as _;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    Blocker, CliFailure, ExitCode, FenceIo, Instant, PUSH_HOOKS, Path, PathBuf, Record, Utc, Write,
    check_bundle, failed, fetch_prerequisites, git_here, git_until, github_remote, is_ancestor,
    read_github, read_pull,
};
use crate::app::cli::CanFinishArgs;
use crate::claim_fence::MAX_POST_HOURS;
use crate::config::LoadedConfig;
use crate::identity::RuntimeMode;
use crate::kept_repair::{Pull, check_fence, clock, refuse_approved};
use crate::pr::{PrSizeStatus, SizeComparison, pre_gate_size_check_at};

/// Git config key that marks a clone as this command's own to reset.
const OWN_CLONE: &str = "shipyard.keptRepairClone";
/// The settings of that clone that describe the repository itself. Every run drops the others:
/// what ran in the clone before could have left a hook folder or another address there.
const OWN_SETTINGS: [&str; 9] = [
    "core.repositoryformatversion",
    "core.bare",
    "core.filemode",
    "core.ignorecase",
    "core.logallrefupdates",
    "core.precomposeunicode",
    "extensions.objectformat",
    "extensions.refstorage",
    "shipyard.keptrepairclone",
];
/// Paths that decide what a push has to pass. A repair of one of them is for a lane.
const ALWAYS_SENSITIVE: [&str; 3] = [".githooks/**", ".husky/**", ".github/workflows/**"];
/// What the operator of a gate host decides for one repository.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    pub(super) repository: String,
    /// A clone that only this command uses. It is made when it is missing.
    pub(super) clone_dir: PathBuf,
    pub(super) gate: Vec<String>,
    /// Exits 0 when it has no finding. Without it a commit that still needs a review is refused.
    #[serde(default)]
    pub(super) review: Vec<String>,
    pub(super) sensitive_paths: Vec<String>,
    pub(super) review_minutes: u32,
    pub(super) gate_minutes: u32,
    pub(super) push_minutes: u32,
}

impl Policy {
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let policy: Self = toml::from_str(text).map_err(|error| error.to_string())?;
        if policy.gate.is_empty() {
            return Err("gate is empty".to_owned());
        }
        if policy.claim_minutes() > MAX_POST_HOURS * 60 {
            return Err(format!("the limits add up to more than {MAX_POST_HOURS}h"));
        }
        for pattern in &policy.sensitive_paths {
            glob::Pattern::new(pattern).map_err(|error| format!("{pattern:?}: {error}"))?;
        }
        Ok(policy)
    }

    /// The claim covers every step, and some minutes for the reads between them.
    fn claim_minutes(&self) -> i64 {
        i64::from(self.review_minutes)
            + i64::from(self.gate_minutes)
            + i64::from(self.push_minutes)
            + 15
    }

    fn is_sensitive(&self, path: &str) -> bool {
        let own = self.sensitive_paths.iter().map(String::as_str);
        ALWAYS_SENSITIVE
            .into_iter()
            .chain(own)
            .any(|pattern| glob::Pattern::new(pattern).is_ok_and(|glob| glob.matches(path)))
    }
}

/// Why a repair is left to a lane.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Code {
    Sensitive,
    TooLarge,
    NoReview,
}

/// Why a repair is left to a lane, with the detail for the operator.
type Stop = (Code, String);

/// One gate host's work on kept repairs.
pub(super) struct Finisher<'a> {
    /// State of this host.
    pub(super) dir: PathBuf,
    pub(super) policy: &'a Policy,
    pub(super) config: &'a LoadedConfig,
    pub(super) io: &'a FenceIo<'a>,
    pub(super) remote: &'a dyn Fn(&str) -> String,
}

impl Finisher<'_> {
    /// One run at a time on this host: they share the clone.
    pub(super) fn lock(&self) -> Result<std::fs::File, String> {
        let failed = |error: std::io::Error| format!("{}: {error}", self.dir.display());
        std::fs::create_dir_all(&self.dir).map_err(failed)?;
        let file = std::fs::File::create(self.dir.join(".lock")).map_err(failed)?;
        file.try_lock_exclusive()
            .map_err(|_| "another kept repair is being finished on this host".to_owned())?;
        Ok(file)
    }

    /// Whether this commit may be pushed to the pull request now, and where to.
    fn allowed(&self, record: &Record) -> Result<Pull, String> {
        let pull = read_pull(self.io.read, &record.repo, record.pr)?;
        if pull.head != record.base_head {
            return Err(format!(
                "the pull request is at {}, and the repair was made on {}",
                pull.head, record.base_head
            ));
        }
        if pull.closed_at.is_some() || pull.draft {
            return Err("the pull request is closed or a draft".to_owned());
        }
        if !pull.head_repo.eq_ignore_ascii_case(&record.repo) {
            return Err(format!("the head branch is in {:?}", pull.head_repo));
        }
        refuse_approved(self.io.read, record, &pull)?;
        // Claims are judged by the time now: this run may have begun hours ago.
        let start = (self.io.elapsed)();
        let io = FenceIo {
            read: self.io.read,
            sleep: self.io.sleep,
            elapsed: &|| (self.io.elapsed)().saturating_sub(start),
            now: clock(self.io),
        };
        check_fence(&io, record, &pull.branch)?;
        Ok(pull)
    }

    fn git(&self, args: &[&str], what: &str) -> Result<String, String> {
        git_until(git_here(&self.policy.clone_dir).args(args), what)
    }

    /// Give the clone the settings of a new one.
    fn reset_settings(&self) -> Result<(), String> {
        let listed = self.git(&["config", "--local", "--list", "-z"], "git config")?;
        let folder = self.git(&["rev-parse", "--absolute-git-dir"], "git rev-parse")?;
        let (fresh, settings) = ("config.shipyard", PathBuf::from(folder));
        let failed = |error: std::io::Error| format!("{}: {error}", settings.display());
        let gone = |name: &str| match std::fs::remove_file(settings.join(name)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(failed(error)),
            _ => Ok(()),
        };
        gone(fresh)?;
        let path = settings.join(fresh);
        for row in listed.split('\0') {
            if let Some((key, value)) = row.split_once('\n')
                && OWN_SETTINGS.contains(&key)
            {
                let file = path.to_string_lossy();
                self.git(
                    &["config", "--file", &file, "--add", key, value],
                    "git config",
                )?;
            }
        }
        gone("config.worktree")?;
        std::fs::rename(&path, settings.join("config")).map_err(failed)
    }

    /// Bring the commit and its base into the clone, without checking anything out.
    fn fetch(&self, record: &Record, bundle: &Path, pull: &Pull) -> Result<(), String> {
        check_bundle(record, bundle)?;
        let dir = &self.policy.clone_dir;
        let remote = (self.remote)(&record.repo);
        if !dir.exists() {
            std::fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
            self.git(&["init", "--quiet"], "git init")?;
            self.git(&["config", OWN_CLONE, &record.repo], "git config")?;
        }
        let owned = self.git(&["config", "--local", "--get", OWN_CLONE], "git config");
        if !owned.is_ok_and(|repo| repo.eq_ignore_ascii_case(&record.repo)) {
            return Err(format!(
                "{} is not a clone that this command made for {}",
                dir.display(),
                record.repo
            ));
        }
        self.reset_settings()?;
        self.git(&["remote", "add", "origin", &remote], "git remote add")?;
        let base = format!("+refs/heads/{0}:refs/remotes/origin/{0}", pull.base);
        let head = format!("+refs/heads/{}:refs/kept/base", pull.branch);
        self.git(
            &["fetch", "--quiet", "--no-tags", "origin", &base, &head],
            "git fetch the pull request",
        )?;
        fetch_prerequisites(dir, bundle, "origin")?;
        let bundle = bundle.to_string_lossy();
        self.git(
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                &bundle,
                "+HEAD:refs/kept/commit",
            ],
            "git fetch the kept bundle",
        )?;
        let at = self.git(&["rev-parse", "refs/kept/base"], "git rev-parse")?;
        let commit = self.git(&["rev-parse", "refs/kept/commit"], "git rev-parse")?;
        if at != record.base_head || commit != record.commit || !is_ancestor(dir, &at, &commit)? {
            return Err(format!(
                "the branch is at {at} and the bundle holds {commit}, which is not {} on top of {}",
                record.commit, record.base_head
            ));
        }
        Ok(())
    }

    /// Files of `rev` with their blobs, below `paths`.
    fn blobs(&self, rev: &str, paths: &[&str]) -> Result<BTreeMap<String, String>, String> {
        let args = [&["ls-tree", "-r", "-z", rev, "--"], paths].concat();
        let listed = self.git(&args, "git ls-tree")?;
        let rows = listed.split('\0').filter_map(|row| row.split_once('\t'));
        Ok(rows
            .map(|(blob, path)| (path.to_owned(), blob.to_owned()))
            .collect())
    }

    /// The sensitive files that the repair itself changes. What it merged from the base branch
    /// is already on that branch, so a file with the base's version does not count.
    fn sensitive(&self, record: &Record, base: &str) -> Result<Vec<String>, String> {
        let changed = self.git(
            &[
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                &record.base_head,
                &record.commit,
            ],
            "git diff",
        )?;
        let paths: Vec<_> = changed
            .split('\0')
            .filter(|path| !path.is_empty() && self.policy.is_sensitive(path))
            .collect();
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let base = format!("refs/remotes/origin/{base}");
        let shared = self.git(&["merge-base", &base, &record.commit], "git merge-base")?;
        let (new, old) = (
            self.blobs(&record.commit, &paths)?,
            self.blobs(&shared, &paths)?,
        );
        let differs = |path: &&&str| new.get(**path) != old.get(**path);
        Ok(paths
            .iter()
            .filter(differs)
            .map(|path| (*path).to_owned())
            .collect())
    }

    /// Point git at the tracked pre-push hook.
    fn use_tracked_hook(&self, record: &Record) -> Result<(), String> {
        let hooks = [&["ls-tree", record.commit.as_str(), "--"], &PUSH_HOOKS[..]].concat();
        let hooks = self.git(&hooks, "git ls-tree")?;
        for line in hooks.lines() {
            let path = line.split_once('\t').map_or("", |(_, path)| path);
            let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
            if !line.starts_with("100755 ") || folder.is_empty() {
                return Err(format!("git would not run the tracked hook {path:?}"));
            }
            self.git(
                &["config", "--replace-all", "core.hooksPath", folder],
                "git config",
            )?;
            let used = self.git(&["config", "core.hooksPath"], "git config")?;
            if used != folder {
                return Err(format!("git would run the hooks of {used:?}"));
            }
        }
        Ok(())
    }

    /// Check the commit out on the pull request's branch name.
    fn check_out(&self, record: &Record, branch: &str) -> Result<(), String> {
        let commit = record.commit.as_str();
        self.git(
            &["checkout", "--quiet", "--force", "--detach", commit],
            "git checkout",
        )?;
        // Ignored files too: a build that an earlier commit left is not this one's.
        self.git(&["clean", "--quiet", "-ffdx"], "git clean")?;
        // An old `fix` would be in the way of `fix/two`.
        let old = self.git(
            &["for-each-ref", "--format=%(refname)", "refs/heads"],
            "git for-each-ref",
        )?;
        for name in old.lines() {
            self.git(&["update-ref", "-d", name], "git update-ref")?;
        }
        self.git(&["checkout", "--quiet", "-b", branch], "git checkout")?;
        self.untouched(record)
    }

    fn untouched(&self, record: &Record) -> Result<(), String> {
        let head = self.git(&["rev-parse", "HEAD"], "git rev-parse")?;
        let args = [
            "status",
            "--porcelain",
            "--untracked-files=no",
            "--ignore-submodules=dirty",
        ];
        let changed = self.git(&args, "git status")?;
        if head == record.commit && changed.is_empty() {
            Ok(())
        } else {
            Err(format!("HEAD is {head}, changed files: {changed}"))
        }
    }

    fn sized(&self, base: &str) -> Result<Option<String>, String> {
        let refs = format!("+refs/heads/{base}:refs/remotes/origin/{base}");
        self.git(
            &["fetch", "--quiet", "--no-tags", "origin", &refs],
            "git fetch the base",
        )?;
        let dir = &self.policy.clone_dir;
        let status = SizeComparison::capture(dir, base, "HEAD")
            .and_then(|comparison| pre_gate_size_check_at(self.config, dir, &comparison))
            .map_err(|error| error.to_string())?;
        Ok(match status {
            PrSizeStatus::Pass { .. } => None,
            PrSizeStatus::NeedsSplit {
                count,
                refusal_threshold,
            } => Some(format!("{count} counted lines, limit {refusal_threshold}")),
            PrSizeStatus::TooManyFiles {
                files, file_limit, ..
            } => Some(format!("{files} files, limit {file_limit}")),
        })
    }

    /// The policy is for this repository, and the commit can name a file.
    fn belongs(&self, record: &Record) -> Result<(), String> {
        if !record.repo.eq_ignore_ascii_case(&self.policy.repository) {
            return Err(format!("the policy is for {}", self.policy.repository));
        }
        let commit = &record.commit;
        if commit.len() != 40 || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(format!("{commit:?} is no commit"));
        }
        Ok(())
    }

    /// Check the commit out in the clone, ready for its gates. `Err` means: try again later. A
    /// [`Stop`] is final for this commit.
    pub(super) fn prepare(
        &self,
        record: &Record,
        bundle: &Path,
    ) -> Result<(Pull, Option<Stop>), String> {
        self.belongs(record)?;
        let pull = self.allowed(record)?;
        self.fetch(record, bundle, &pull)?;
        let sensitive = self.sensitive(record, &pull.base)?;
        let stop = if !sensitive.is_empty() {
            Some((Code::Sensitive, sensitive.join("\n")))
        } else if record.blocker == Blocker::NeedsReceipt && self.policy.review.is_empty() {
            let why = "the policy has no review command".to_owned();
            Some((Code::NoReview, why))
        } else {
            self.use_tracked_hook(record)?;
            self.check_out(record, &pull.branch)?;
            self.sized(&pull.base)?.map(|why| (Code::TooLarge, why))
        };
        Ok((pull, stop))
    }
}

/// Give `act` this host's [`Finisher`] for a policy file, for as long as no other run has it.
fn on_this_host<T>(
    policy: &Path,
    state_dir: &Path,
    act: impl FnOnce(&Finisher<'_>) -> Result<T, CliFailure>,
) -> Result<T, CliFailure> {
    let policy = Policy::parse(&read_file(policy)?).map_err(|error| usage(policy, &error))?;
    let config = LoadedConfig::load_machine_global(RuntimeMode::Shipyard).map_err(failed)?;
    let started = Instant::now();
    let io = FenceIo {
        read: &read_github,
        sleep: &std::thread::sleep,
        elapsed: &|| started.elapsed(),
        now: Utc::now(),
    };
    let finisher = Finisher {
        dir: state_dir.join("kept-finishes"),
        policy: &policy,
        config: &config,
        io: &io,
        remote: &github_remote,
    };
    let _lock = finisher.lock().map_err(|error| not_now(&error))?;
    act(&finisher)
}

fn usage(path: &Path, error: &str) -> CliFailure {
    CliFailure::new(2, format!("{}: {error}", path.display()))
}

/// Nothing began, and another try may.
fn not_now(error: &str) -> CliFailure {
    CliFailure::new(3, format!("not now: {error}"))
}

fn read_file(path: &Path) -> Result<String, CliFailure> {
    std::fs::read_to_string(path).map_err(|error| usage(path, &error.to_string()))
}

fn read_record(path: &Path) -> Result<Record, CliFailure> {
    serde_json::from_str(&read_file(path)?).map_err(|error| usage(path, &error.to_string()))
}

pub(in crate::app::claim_cmd) fn can_finish_command<W: Write>(
    args: &CanFinishArgs,
    state_dir: &Path,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let record = read_record(&args.record)?;
    let stop = on_this_host(&args.policy, state_dir, |finisher| {
        let prepared = finisher.prepare(&record, &args.bundle);
        prepared.map_err(|error| not_now(&error))
    })?;
    let (code, detail) = stop.1.unzip();
    let line = json!({"commit": record.commit, "code": code, "detail": detail});
    writeln!(stdout, "{line}").map_err(failed)?;
    Ok(ExitCode::from(u8::from(code.is_some())))
}
