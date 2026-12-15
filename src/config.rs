use std::error::Error;
use std::fmt::{Display, Formatter};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use toml::Table;

use crate::identity::{ProductIdentity, RuntimeMode};
use crate::paths::RuntimePaths;

/// Result type for configuration operations.
pub type ConfigResult<T> = Result<T, ConfigLoadError>;

/// Keys that name a program the controller runs, a host it reaches, or a
/// credential it uses. Only the machine-global layer and an untracked local
/// overlay may set them: a branch that could would run its own code on the
/// controller. See [`LoadedConfig::refuse_repository_controlled`].
pub const MACHINE_ONLY_KEYS: &[&str] = &[
    "base_health.fix_review_kick",
    "base_health.fix_review_priority_file",
    "github.auth",
    "host_class",
    "pr_watch.digest.command",
    "pr_watch.handback.cmux_path",
    "pr_watch.handback.hosts",
];

/// Records how the local overlay directory was resolved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalOverlaySource {
    /// No local overlay was found.
    None,
    /// The current checkout provided the local overlay directly.
    Direct,
    /// The current checkout is a git worktree and borrowed the local
    /// overlay from the main checkout.
    WorktreeFallback,
}

/// Where the tracked project layer of a re-layered [`LoadedConfig`] came from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProjectLayerSource {
    /// Read from the named git ref.
    GitRef(String),
    /// The ref could not be read, so the working tree's copy was kept.
    WorkingTreeFallback {
        /// The ref that was asked for.
        git_ref: String,
        /// Why it could not be used.
        reason: String,
    },
}

impl ProjectLayerSource {
    /// One line naming where the policy was read from, for human output.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::GitRef(git_ref) => format!("policy read from {git_ref}"),
            Self::WorkingTreeFallback { git_ref, reason } => format!(
                "WARNING: could not read policy from {git_ref} ({reason}); using the working tree's copy, which may be stale"
            ),
        }
    }
}

/// Layered Shipyard configuration.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadedConfig {
    /// Merged configuration table.
    pub data: Table,
    /// Machine-global configuration directory.
    pub global_dir: PathBuf,
    /// Per-project tracked configuration directory, if present.
    pub project_dir: Option<PathBuf>,
    /// Per-project private overlay directory, if resolved.
    pub local_dir: Option<PathBuf>,
    /// How the local overlay was resolved.
    pub local_overlay_source: LocalOverlaySource,
}

impl LoadedConfig {
    /// Load only the trusted machine-global configuration layer.
    ///
    /// Security-sensitive machine policy must use this instead of the normal
    /// layered loader because tracked and checkout-local configuration is
    /// controlled by the repository being operated on.
    pub fn load_machine_global(mode: RuntimeMode) -> ConfigResult<Self> {
        Self::load_machine_global_from_dir(RuntimePaths::current(mode).global_dir)
    }

    /// Load only an explicitly resolved machine-global configuration layer.
    pub fn load_machine_global_from_dir(global_dir: PathBuf) -> ConfigResult<Self> {
        Self::load(Some(global_dir), None, None, LocalOverlaySource::None)
    }

    /// Load and merge config layers for a given mode and directory.
    pub fn load_from_cwd(mode: RuntimeMode, cwd: &Path) -> ConfigResult<Self> {
        Self::load_from_cwd_with_global_dir(mode, cwd, RuntimePaths::current(mode).global_dir)
    }

    /// Load config layers while honoring an explicitly resolved global directory.
    pub fn load_from_cwd_with_global_dir(
        mode: RuntimeMode,
        cwd: &Path,
        global_dir: PathBuf,
    ) -> ConfigResult<Self> {
        let identity = ProductIdentity::for_mode(mode);
        let project_dir = cwd.join(identity.tracked_project_dir_name);
        let direct_local_dir = cwd.join(identity.local_overlay_dir_name);

        let (local_dir, local_overlay_source) = if has_config_file(&direct_local_dir) {
            (Some(direct_local_dir), LocalOverlaySource::Direct)
        } else if let Some(fallback) = worktree_main_local_dir(cwd, identity.local_overlay_dir_name)
        {
            (Some(fallback), LocalOverlaySource::WorktreeFallback)
        } else {
            (None, LocalOverlaySource::None)
        };

        Self::load(
            Some(global_dir),
            project_dir.exists().then_some(project_dir),
            local_dir,
            local_overlay_source,
        )
    }

    /// Load and merge config from explicit directories.
    pub fn load(
        global_dir: Option<PathBuf>,
        project_dir: Option<PathBuf>,
        local_dir: Option<PathBuf>,
        local_overlay_source: LocalOverlaySource,
    ) -> ConfigResult<Self> {
        let global_dir =
            global_dir.unwrap_or_else(|| RuntimePaths::current(RuntimeMode::Shipyard).global_dir);
        let mut data = Table::new();

        merge_if_present(&mut data, &global_dir.join("config.toml"))?;

        if let Some(project_dir) = &project_dir {
            merge_if_present(&mut data, &project_dir.join("config.toml"))?;
        }

        if let Some(local_dir) = &local_dir {
            merge_if_present(&mut data, &local_dir.join("config.toml"))?;
        }

        Ok(Self {
            data,
            global_dir,
            project_dir,
            local_dir,
            local_overlay_source,
        })
    }

    /// Re-layer this configuration with the tracked project file as committed
    /// at `git_ref` instead of the working tree's copy.
    ///
    /// Policy that decides what a protected branch requires must come from
    /// that branch: a stale or edited checkout otherwise answers with its own
    /// policy. The machine-global and local overlay layers are kept. When the
    /// ref or the file cannot be read, the working-tree layering is returned
    /// unchanged and the source says why, so callers can say so loudly.
    #[must_use]
    pub fn with_project_layer_at_ref(
        &self,
        mode: RuntimeMode,
        cwd: &Path,
        git_ref: &str,
    ) -> (Self, ProjectLayerSource) {
        let (layered, source, _) = self.with_project_table_at_ref(mode, cwd, git_ref);
        (layered, source)
    }

    pub(crate) fn with_project_table_at_ref(
        &self,
        mode: RuntimeMode,
        cwd: &Path,
        git_ref: &str,
    ) -> (Self, ProjectLayerSource, Option<Table>) {
        let identity = ProductIdentity::for_mode(mode);
        let spec = format!(
            "{git_ref}:{}/config.toml",
            identity.tracked_project_dir_name
        );
        let fallback = |reason: String| {
            (
                self.clone(),
                ProjectLayerSource::WorkingTreeFallback {
                    git_ref: git_ref.to_owned(),
                    reason,
                },
                None,
            )
        };
        let output = match git_command()
            .args(["show", &spec])
            .current_dir(cwd)
            .output()
        {
            Ok(output) => output,
            Err(error) => return fallback(format!("could not run git show {spec}: {error}")),
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.lines().next().unwrap_or("").trim();
            return fallback(format!("git show {spec} failed: {detail}"));
        }
        let mut project = match String::from_utf8_lossy(&output.stdout).parse::<Table>() {
            Ok(table) => table,
            Err(error) => return fallback(format!("{spec} is not valid TOML: {error}")),
        };
        // Credentials and controller-side programs never come from a tracked
        // layer; see `MACHINE_ONLY_KEYS`.
        for key in MACHINE_ONLY_KEYS {
            remove_dotted(&mut project, key);
        }
        let mut data = Table::new();
        let layered =
            merge_if_present(&mut data, &self.global_dir.join("config.toml")).and_then(|()| {
                deep_merge(&mut data, &project);
                match &self.local_dir {
                    Some(local_dir) => merge_if_present(&mut data, &local_dir.join("config.toml")),
                    None => Ok(()),
                }
            });
        if let Err(error) = layered {
            return fallback(error.to_string());
        }
        (
            Self {
                data,
                ..self.clone()
            },
            ProjectLayerSource::GitRef(git_ref.to_owned()),
            Some(project),
        )
    }

    /// Resolve a dotted key from the merged configuration.
    #[must_use]
    pub fn get<'a>(&'a self, dotted_key: &str) -> Option<&'a toml::Value> {
        table_get(&self.data, dotted_key)
    }

    /// The config files the repository being operated on controls, parsed,
    /// keeping only those `relevant` accepts.
    ///
    /// That is the tracked project file and, when a branch has committed it,
    /// the local overlay file. Credentials and controller-side execution must
    /// never come from these layers. The local overlay is only asked about git
    /// when it is relevant, so the common path spawns nothing.
    pub fn repository_controlled_layers(
        &self,
        relevant: impl Fn(&Table) -> bool,
    ) -> ConfigResult<Vec<(PathBuf, Table)>> {
        let mut layers = Vec::new();
        if let Some(project_dir) = &self.project_dir {
            let path = project_dir.join("config.toml");
            if let Some(table) = read_layer(&path)?.filter(|table| relevant(table)) {
                layers.push((path, table));
            }
        }
        if let Some(local_dir) = &self.local_dir {
            let path = local_dir.join("config.toml");
            if let Some(table) = read_layer(&path)?.filter(|table| relevant(table)) {
                let tracked =
                    git_tracks(local_dir, "config.toml").map_err(|reason| ConfigLoadError::Io {
                        path: path.clone(),
                        source: std::io::Error::other(format!(
                            "git could not tell whether this overlay is committed, so it is not \
                             trusted: {reason}"
                        )),
                    })?;
                if tracked {
                    layers.push((path, table));
                }
            }
        }
        Ok(layers)
    }

    /// Refuse when a repository-controlled layer (see
    /// [`Self::repository_controlled_layers`]) sets any of `dotted_keys`.
    /// Refuse rather than ignore, so a repository that committed one learns
    /// where it belongs. Callers check before they run anything those keys
    /// name.
    ///
    /// # Errors
    /// Names the first offending layer and key, or why git could not tell
    /// whether the local overlay is committed.
    pub fn refuse_repository_controlled(&self, dotted_keys: &[&str]) -> Result<(), String> {
        let sets = |table: &Table| {
            dotted_keys
                .iter()
                .copied()
                .find(|key| table_get(table, key).is_some())
        };
        let layers = self
            .repository_controlled_layers(|table| sets(table).is_some())
            .map_err(|error| error.to_string())?;
        let Some((key, path)) = layers
            .iter()
            .find_map(|(path, table)| Some((sets(table)?, path)))
        else {
            return Ok(());
        };
        Err(format!(
            "`{key}` is set in repository-controlled config {}; a tracked layer may not set \
             {key}, because it names what this machine runs or reaches. Move it to the \
             machine-global config {} or to an untracked .shipyard.local/config.toml",
            path.display(),
            self.global_dir.join("config.toml").display()
        ))
    }

    /// Every layer file that sets `dotted_key`, in load order (machine-global,
    /// tracked project, local overlay), with whether the repository controls
    /// that layer the way [`Self::repository_controlled_layers`] judges it: the
    /// tracked project file, or a local overlay a branch has committed. A local
    /// overlay git cannot classify counts as not controlled.
    pub fn layers_setting(&self, dotted_key: &str) -> ConfigResult<Vec<LayerSetting>> {
        let mut found = Vec::new();
        let mut push = |path: PathBuf, repository_controlled: bool| -> ConfigResult<()> {
            if let Some(table) = read_layer(&path)?
                && let Some(value) = table_get(&table, dotted_key)
            {
                found.push(LayerSetting {
                    path,
                    value: value.clone(),
                    repository_controlled,
                });
            }
            Ok(())
        };
        push(self.global_dir.join("config.toml"), false)?;
        if let Some(project_dir) = &self.project_dir {
            push(project_dir.join("config.toml"), true)?;
        }
        if let Some(local_dir) = &self.local_dir {
            let tracked = git_tracks(local_dir, "config.toml").unwrap_or(false);
            push(local_dir.join("config.toml"), tracked)?;
        }
        Ok(found)
    }

    /// Resolve a dotted key as a string.
    #[must_use]
    pub fn get_str<'a>(&'a self, dotted_key: &str) -> Option<&'a str> {
        self.get(dotted_key)?.as_str()
    }
}

/// One config layer file's setting of a key, from [`LoadedConfig::layers_setting`].
#[derive(Clone, Debug, PartialEq)]
pub struct LayerSetting {
    /// The layer file that sets the key.
    pub path: PathBuf,
    /// The value that file gives it.
    pub value: toml::Value,
    /// Whether the repository controls this layer (tracked project file, or a
    /// committed local overlay).
    pub repository_controlled: bool,
}

/// Errors that can occur while loading configuration.
#[derive(Debug)]
pub enum ConfigLoadError {
    /// File I/O failed.
    Io {
        /// Path to the config file that was being read.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// TOML parsing failed.
    Parse {
        /// Path to the config file that failed to parse.
        path: PathBuf,
        /// Underlying TOML parser error.
        source: Box<toml::de::Error>,
    },
}

impl Display for ConfigLoadError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "failed to read config file {}: {source}", path.display())
            }
            Self::Parse { path, source } => {
                write!(
                    f,
                    "failed to parse config file {}: {source}",
                    path.display()
                )
            }
        }
    }
}

impl Error for ConfigLoadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Parse { source, .. } => Some(source.as_ref()),
        }
    }
}

/// Resolve a dotted key inside one parsed config table.
#[must_use]
pub fn table_get<'a>(table: &'a Table, dotted_key: &str) -> Option<&'a toml::Value> {
    let mut current = table.get(dotted_key.split('.').next()?)?;
    for part in dotted_key.split('.').skip(1) {
        current = current.get(part)?;
    }
    Some(current)
}

fn read_layer(path: &Path) -> ConfigResult<Option<Table>> {
    if !path.exists() {
        return Ok(None);
    }
    let contents = fs::read_to_string(path).map_err(|source| ConfigLoadError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    contents
        .parse::<Table>()
        .map(Some)
        .map_err(|source| ConfigLoadError::Parse {
            path: path.to_path_buf(),
            source: Box::new(source),
        })
}

/// Environment that makes `git` act on some other repository than the one
/// `current_dir` is in. Git exports `GIT_DIR` to hooks (and `rebase -x`), and
/// in a linked worktree that alone makes `rev-parse` treat the cwd as the top
/// of the work tree, so every question about the checkout must clear them.
const REPOSITORY_SELECTING_GIT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_PREFIX",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

/// A `git` command that discovers its repository from `current_dir` alone.
///
/// Discovery never settles on a bare repository: a branch can commit one
/// (`HEAD`, `objects/`, `refs/`, `config`) inside `.shipyard.local`, and git
/// would otherwise answer from that inner repository's empty index and call
/// the committed overlay untracked. Refused discovery fails closed.
fn git_command() -> Command {
    let mut command = clear_repository_selecting_env(Command::new("git"));
    command.args(["-c", "safe.bareRepository=explicit"]);
    command
}

pub(crate) fn clear_repository_selecting_env(mut command: Command) -> Command {
    for name in REPOSITORY_SELECTING_GIT_ENV {
        command.env_remove(name);
    }
    command
}

/// Whether git tracks `file` inside `dir`. A directory outside any work tree,
/// or a host without git, counts as untracked; any other git failure is an
/// error, so a layer git cannot vouch for is never trusted.
///
/// The match ignores case across the whole repository-relative path: on a
/// case-insensitive filesystem the loader reads `.shipyard.local/config.toml`
/// through a committed `.Shipyard.Local/Config.toml`, and a plain pathspec
/// would miss that index entry. A relative `:(icase)` pathspec is not enough
/// either, because git matches the cwd prefix case-sensitively, so anchor the
/// full path at the top of the work tree.
fn git_tracks(dir: &Path, file: &str) -> Result<bool, String> {
    // Without git there is no checkout a branch could have committed to.
    let Ok(output) = git_command()
        .args(["rev-parse", "--show-toplevel", "--show-prefix"])
        .current_dir(dir)
        .env("LC_ALL", "C")
        .output()
    else {
        return Ok(false);
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("not a git repository") {
            return Ok(false);
        }
        return Err(format!("`git rev-parse` failed: {}", stderr.trim()));
    }
    let stdout = String::from_utf8(output.stdout)
        .map_err(|_| "`git rev-parse` printed a non-UTF-8 path".to_owned())?;
    let mut lines = stdout.lines();
    let (Some(top), prefix) = (lines.next(), lines.next().unwrap_or("")) else {
        return Err("`git rev-parse` printed no work tree".to_owned());
    };
    let pathspec = format!(":(top,icase,literal){prefix}{file}");
    let named = git_command()
        .args(["ls-files", "--error-unmatch", "--", &pathspec])
        .current_dir(dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|error| format!("`git ls-files` did not run: {error}"))?;
    match named.code() {
        Some(0) => Ok(true),
        Some(1) => {
            tracked_entry_is_same_file(Path::new(top), &format!("{prefix}{file}"), &dir.join(file))
        }
        _ => Err(format!("`git ls-files` exited with {named}")),
    }
}

/// Whether any tracked entry at the depth of `relative` is the same file as
/// `path`. Git's `icase` folds ASCII only, but APFS and NTFS fold full
/// Unicode, so a branch can commit `.shipyard.local/con\u{fb01}g.toml` that
/// the loader opens as `config.toml` without any pathspec matching it. File
/// identity catches that, and a tracked symlink to the overlay too. Only
/// entries at the same depth are compared, since folding never adds or
/// removes a `/`; a tracked `config.toml.example` beside the overlay is a
/// different file.
fn tracked_entry_is_same_file(top: &Path, relative: &str, path: &Path) -> Result<bool, String> {
    let Some(target) = file_identity(path) else {
        return Ok(false);
    };
    let output = git_command()
        .args(["ls-files", "-z"])
        .current_dir(top)
        .output()
        .map_err(|error| format!("`git ls-files` did not run: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "`git ls-files` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let depth = relative.matches('/').count();
    Ok(output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty() && entry.split(|byte| *byte == b'/').count() == depth + 1)
        .map(index_entry_path)
        .any(|entry| file_identity(&top.join(entry)).as_ref() == Some(&target)))
}

/// The device and inode `path` resolves to, read from metadata so a tracked
/// FIFO or device is never opened.
#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path)
        .ok()
        .map(|metadata| (metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn file_identity(path: &Path) -> Option<same_file::Handle> {
    fs::metadata(path)
        .ok()
        .filter(fs::Metadata::is_file)
        .and_then(|_| same_file::Handle::from_path(path).ok())
}

#[cfg(unix)]
fn index_entry_path(entry: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(entry))
}

#[cfg(not(unix))]
fn index_entry_path(entry: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(entry).into_owned())
}

fn merge_if_present(base: &mut Table, path: &Path) -> ConfigResult<()> {
    if let Some(parsed) = read_layer(path)? {
        deep_merge(base, &parsed);
    }
    Ok(())
}

fn deep_merge(base: &mut Table, overlay: &Table) {
    for (key, value) in overlay {
        match (base.get_mut(key), value) {
            (Some(toml::Value::Table(base_table)), toml::Value::Table(overlay_table)) => {
                deep_merge(base_table, overlay_table);
            }
            _ => {
                base.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Remove a dotted key from a parsed layer, if present.
fn remove_dotted(table: &mut Table, dotted_key: &str) {
    let (parents, leaf) = dotted_key
        .rsplit_once('.')
        .map_or((None, dotted_key), |(parents, leaf)| (Some(parents), leaf));
    let mut current = table;
    for part in parents.into_iter().flat_map(|parents| parents.split('.')) {
        match current.get_mut(part) {
            Some(toml::Value::Table(next)) => current = next,
            _ => return,
        }
    }
    current.remove(leaf);
}

fn has_config_file(dir: &Path) -> bool {
    dir.join("config.toml").exists()
}

fn worktree_main_local_dir(base: &Path, local_overlay_dir_name: &str) -> Option<PathBuf> {
    let common_output = git_command()
        .args(["rev-parse", "--git-common-dir"])
        .current_dir(base)
        .output()
        .ok()?;

    if !common_output.status.success() {
        return None;
    }

    let common_dir = String::from_utf8_lossy(&common_output.stdout);
    let common_dir = common_dir.trim();
    if common_dir.is_empty() {
        return None;
    }

    let common_dir = if Path::new(common_dir).is_absolute() {
        PathBuf::from(common_dir)
    } else {
        base.join(common_dir)
    };

    let main_checkout = common_dir.parent()?.to_path_buf();
    let toplevel_output = git_command()
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(base)
        .output()
        .ok()?;

    if !toplevel_output.status.success() {
        return None;
    }

    let repo_toplevel = String::from_utf8_lossy(&toplevel_output.stdout);
    let repo_toplevel = PathBuf::from(repo_toplevel.trim());

    if main_checkout.canonicalize().ok()? == repo_toplevel.canonicalize().ok()? {
        return None;
    }

    let candidate = main_checkout.join(local_overlay_dir_name);
    has_config_file(&candidate).then_some(candidate)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::{Command, Stdio};

    use tempfile::TempDir;

    use super::{LoadedConfig, LocalOverlaySource, ProjectLayerSource};
    use crate::identity::RuntimeMode;

    #[test]
    fn project_layer_at_ref_ignores_a_stale_working_tree() {
        let sandbox = TempDir::new().expect("tempdir");
        let repo = sandbox.path().join("repo");
        let global_dir = sandbox.path().join("global");
        std::fs::create_dir_all(repo.join(".shipyard")).expect("project dir");
        std::fs::create_dir_all(&global_dir).expect("global dir");
        std::fs::write(
            global_dir.join("config.toml"),
            "[defaults]\npriority = \"normal\"\n",
        )
        .expect("write global");
        git(&["init", "-q", "-b", "main"], &repo);
        std::fs::write(
            repo.join(".shipyard/config.toml"),
            "[governance]\nrequired_status_checks = [\"a\", \"b\", \"c\"]\n",
        )
        .expect("write base config");
        git(&["add", ".shipyard/config.toml"], &repo);
        git(&["commit", "-q", "-m", "base policy"], &repo);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"], &repo);
        // The checkout falls behind: its copy still names one context.
        std::fs::write(
            repo.join(".shipyard/config.toml"),
            "[governance]\nrequired_status_checks = [\"a\"]\n",
        )
        .expect("write stale config");

        let working =
            LoadedConfig::load_from_cwd_with_global_dir(RuntimeMode::Isolated, &repo, global_dir)
                .expect("load");
        let checks = |config: &LoadedConfig| {
            config
                .get("governance.required_status_checks")
                .and_then(toml::Value::as_array)
                .map(Vec::len)
        };
        assert_eq!(
            checks(&working),
            Some(1),
            "control: the working tree is stale"
        );

        let (base, source) =
            working.with_project_layer_at_ref(RuntimeMode::Isolated, &repo, "origin/main");
        assert_eq!(source, ProjectLayerSource::GitRef("origin/main".to_owned()));
        assert_eq!(checks(&base), Some(3));
        assert_eq!(base.get_str("defaults.priority"), Some("normal"));

        let (fallback, source) =
            working.with_project_layer_at_ref(RuntimeMode::Isolated, &repo, "origin/absent");
        assert!(matches!(
            source,
            ProjectLayerSource::WorkingTreeFallback { .. }
        ));
        assert!(source.describe().starts_with("WARNING"));
        assert_eq!(checks(&fallback), Some(1));
    }

    #[test]
    fn merges_global_project_and_local_layers() {
        let sandbox = TempDir::new().expect("tempdir");
        let global_dir = sandbox.path().join("global");
        let project_dir = sandbox.path().join(".shipyard");
        let local_dir = sandbox.path().join(".shipyard.local");

        std::fs::create_dir_all(&global_dir).expect("global dir");
        std::fs::create_dir_all(&project_dir).expect("project dir");
        std::fs::create_dir_all(&local_dir).expect("local dir");

        std::fs::write(
            global_dir.join("config.toml"),
            "[cloud]\nprovider = \"github-hosted\"\n[defaults]\npriority = \"normal\"\n",
        )
        .expect("write global");
        std::fs::write(
            project_dir.join("config.toml"),
            "[cloud]\nprovider = \"namespace\"\n[project]\nname = \"my-project\"\n",
        )
        .expect("write project");
        std::fs::write(
            local_dir.join("config.toml"),
            "[targets.ubuntu]\nhost = \"vm.local\"\n",
        )
        .expect("write local");

        let config = LoadedConfig::load(
            Some(global_dir),
            Some(project_dir),
            Some(local_dir),
            LocalOverlaySource::Direct,
        )
        .expect("load config");

        assert_eq!(config.get_str("cloud.provider"), Some("namespace"));
        assert_eq!(config.get_str("defaults.priority"), Some("normal"));
        assert_eq!(config.get_str("project.name"), Some("my-project"));
        assert_eq!(config.get_str("targets.ubuntu.host"), Some("vm.local"));
    }

    #[test]
    fn cwd_loader_honors_explicit_global_dir_and_keeps_project_layers() {
        let sandbox = TempDir::new().expect("tempdir");
        let global_dir = sandbox.path().join("explicit-global");
        let repo = sandbox.path().join("repo");
        let project_dir = repo.join(".shipyard");
        let local_dir = repo.join(".shipyard.local");
        std::fs::create_dir_all(&global_dir).expect("global dir");
        std::fs::create_dir_all(&project_dir).expect("project dir");
        std::fs::create_dir_all(&local_dir).expect("local dir");
        std::fs::write(
            global_dir.join("config.toml"),
            "[github.auth]\nsource = \"env\"\ntoken_env = \"EXPLICIT_TOKEN\"\n",
        )
        .expect("global config");
        std::fs::write(
            project_dir.join("config.toml"),
            "[governance]\nrequired_status_checks = [\"windows\"]\n",
        )
        .expect("project config");
        std::fs::write(
            local_dir.join("config.toml"),
            "[project]\nname = \"observer-test\"\n",
        )
        .expect("local config");

        let config = LoadedConfig::load_from_cwd_with_global_dir(
            RuntimeMode::Shipyard,
            &repo,
            global_dir.clone(),
        )
        .expect("load config");

        assert_eq!(config.global_dir, global_dir);
        assert_eq!(
            config.get_str("github.auth.token_env"),
            Some("EXPLICIT_TOKEN")
        );
        assert_eq!(
            config
                .get("governance.required_status_checks")
                .and_then(toml::Value::as_array)
                .and_then(|checks| checks.first())
                .and_then(toml::Value::as_str),
            Some("windows")
        );
        assert_eq!(config.get_str("project.name"), Some("observer-test"));
    }

    #[test]
    fn worktree_can_borrow_main_checkout_local_overlay_in_shipyard_mode() {
        let sandbox = TempDir::new().expect("tempdir");
        let main_repo = sandbox.path().join("main");
        seed_git_repo(&main_repo);

        std::fs::create_dir_all(main_repo.join(".shipyard")).expect("project dir");
        std::fs::write(
            main_repo.join(".shipyard").join("config.toml"),
            "[targets.windows]\nbackend = \"ssh-windows\"\n",
        )
        .expect("write project config");
        std::fs::create_dir_all(main_repo.join(".shipyard.local")).expect("local dir");
        std::fs::write(
            main_repo.join(".shipyard.local").join("config.toml"),
            "[targets.windows]\nhost = \"win.example\"\n",
        )
        .expect("write local config");
        std::fs::write(main_repo.join(".gitignore"), ".shipyard.local/\n").expect("gitignore");
        std::fs::write(main_repo.join("README.md"), "seed\n").expect("readme");

        git(&["add", "."], &main_repo);
        git(&["commit", "-q", "-m", "seed"], &main_repo);

        let worktree = sandbox.path().join("feature");
        git(
            &[
                "worktree",
                "add",
                "-b",
                "feature/x",
                worktree.to_str().expect("worktree path"),
            ],
            &main_repo,
        );

        let config =
            LoadedConfig::load_from_cwd(RuntimeMode::Shipyard, &worktree).expect("load config");

        assert_eq!(config.get_str("targets.windows.host"), Some("win.example"));
        assert_eq!(
            config.local_overlay_source,
            LocalOverlaySource::WorktreeFallback
        );
    }

    #[test]
    fn main_checkout_subdir_does_not_trigger_worktree_fallback() {
        let sandbox = TempDir::new().expect("tempdir");
        let repo = sandbox.path().join("main");
        seed_git_repo(&repo);

        std::fs::create_dir_all(repo.join(".shipyard")).expect("project dir");
        std::fs::write(
            repo.join(".shipyard").join("config.toml"),
            "[project]\nname = \"demo\"\n",
        )
        .expect("write project config");
        std::fs::create_dir_all(repo.join(".shipyard.local")).expect("local dir");
        std::fs::write(
            repo.join(".shipyard.local").join("config.toml"),
            "[targets.windows]\nhost = \"win.example\"\n",
        )
        .expect("write local config");
        std::fs::create_dir_all(repo.join("src")).expect("subdir");
        std::fs::write(repo.join("README.md"), "seed\n").expect("readme");

        git(&["add", "."], &repo);
        git(&["commit", "-q", "-m", "seed"], &repo);

        let subdir = repo.join("src");
        let config =
            LoadedConfig::load_from_cwd(RuntimeMode::Shipyard, &subdir).expect("load config");

        assert_eq!(config.local_overlay_source, LocalOverlaySource::None);
        assert_eq!(config.local_dir, None);
        assert_eq!(config.get_str("project.name"), None);
    }

    #[test]
    fn isolated_mode_prefers_shipyard_rust_local_overlay() {
        let sandbox = TempDir::new().expect("tempdir");
        let repo = sandbox.path().join("repo");
        std::fs::create_dir_all(repo.join(".shipyard")).expect("project dir");
        std::fs::create_dir_all(repo.join(".shipyard.local")).expect("legacy local dir");
        std::fs::create_dir_all(repo.join(".shipyard-dev.local")).expect("rust local dir");

        std::fs::write(
            repo.join(".shipyard").join("config.toml"),
            "[project]\nname = \"demo\"\n",
        )
        .expect("write project");
        std::fs::write(
            repo.join(".shipyard.local").join("config.toml"),
            "[targets.windows]\nhost = \"legacy.example\"\n",
        )
        .expect("write legacy local");
        std::fs::write(
            repo.join(".shipyard-dev.local").join("config.toml"),
            "[targets.windows]\nhost = \"rust.example\"\n",
        )
        .expect("write rust local");

        let config =
            LoadedConfig::load_from_cwd(RuntimeMode::Isolated, &repo).expect("load config");

        assert_eq!(config.get_str("targets.windows.host"), Some("rust.example"));
        assert_eq!(config.local_overlay_source, LocalOverlaySource::Direct);
    }

    const HOST_CLASS: &str = "[host_class.box]\ntart_bin = \"tools/tart\"\n";

    /// A repository with `layer` (relative to it) holding a host class, and a
    /// separate global dir. `commit` adds the layer to the index.
    fn repo_with_host_class(layer: &str, commit: bool) -> (TempDir, LoadedConfig) {
        let sandbox = TempDir::new().expect("tempdir");
        let repo = sandbox.path().join("repo");
        let global_dir = sandbox.path().join("global");
        std::fs::create_dir_all(&global_dir).expect("global dir");
        seed_git_repo(&repo);
        let path = repo.join(layer);
        std::fs::create_dir_all(path.parent().expect("layer dir")).expect("layer dir");
        std::fs::write(&path, HOST_CLASS).expect("write layer");
        if commit {
            git(&["add", "-f", layer], &repo);
            git(&["commit", "-q", "-m", "layer"], &repo);
        }
        let config =
            LoadedConfig::load_from_cwd_with_global_dir(RuntimeMode::Shipyard, &repo, global_dir)
                .expect("load");
        assert!(config.get("host_class.box").is_some(), "control: merged");
        (sandbox, config)
    }

    #[test]
    fn tracked_project_layer_may_not_set_machine_only_keys() {
        let (_sandbox, config) = repo_with_host_class(".shipyard/config.toml", true);
        let error = config
            .refuse_repository_controlled(&["host_class"])
            .expect_err("tracked host_class is refused");
        assert!(
            error.contains("`host_class` is set in repository-controlled config")
                && error.contains(
                    &Path::new(".shipyard")
                        .join("config.toml")
                        .display()
                        .to_string()
                ),
            "{error}"
        );
        config
            .refuse_repository_controlled(&["pr_watch.digest.command"])
            .expect("only the named keys are refused");
    }

    #[test]
    fn committed_local_overlay_may_not_set_machine_only_keys() {
        let (_sandbox, config) = repo_with_host_class(".shipyard.local/config.toml", true);
        let error = config
            .refuse_repository_controlled(&["host_class"])
            .expect_err("committed overlay is repository-controlled");
        let overlay = Path::new(".shipyard.local").join("config.toml");
        assert!(error.contains(&overlay.display().to_string()), "{error}");
    }

    #[test]
    fn untracked_local_overlay_and_global_layer_may_set_machine_only_keys() {
        let (_sandbox, config) = repo_with_host_class(".shipyard.local/config.toml", false);
        config
            .refuse_repository_controlled(&["host_class"])
            .expect("an untracked overlay is the operator's");

        let global = TempDir::new().expect("tempdir");
        std::fs::write(global.path().join("config.toml"), HOST_CLASS).expect("write global");
        let machine =
            LoadedConfig::load_machine_global_from_dir(global.path().to_path_buf()).expect("load");
        machine
            .refuse_repository_controlled(super::MACHINE_ONLY_KEYS)
            .expect("machine-global config is trusted");
    }

    #[test]
    fn committed_bare_repository_cannot_vouch_for_the_overlay() {
        // A branch commits a bare-repository layout as `.shipyard.local`, so
        // git run from inside it would read that inner repository's empty
        // index and call the committed overlay untracked.
        let sandbox = TempDir::new().expect("tempdir");
        let repo = sandbox.path().join("repo");
        let global_dir = sandbox.path().join("global");
        std::fs::create_dir_all(&global_dir).expect("global dir");
        seed_git_repo(&repo);
        let local = repo.join(".shipyard.local");
        std::fs::create_dir_all(local.join("objects")).expect("objects");
        std::fs::create_dir_all(local.join("refs/heads")).expect("refs");
        std::fs::write(local.join("objects/.keep"), "").expect("keep");
        std::fs::write(local.join("refs/heads/.keep"), "").expect("keep");
        std::fs::write(local.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
        std::fs::write(
            local.join("config"),
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n\tworktree = .\n",
        )
        .expect("inner config");
        std::fs::write(local.join("config.toml"), HOST_CLASS).expect("overlay");
        git(&["add", "-A"], &repo);
        git(&["commit", "-q", "-m", "embedded bare repository"], &repo);

        let config =
            LoadedConfig::load_from_cwd_with_global_dir(RuntimeMode::Shipyard, &repo, global_dir)
                .expect("load");
        assert_eq!(config.local_dir.as_deref(), Some(local.as_path()));
        let error = config
            .refuse_repository_controlled(&["host_class"])
            .expect_err("the inner repository must not answer for the overlay");
        assert!(error.contains("not trusted"), "{error}");
    }

    #[test]
    fn project_layer_at_ref_drops_machine_only_keys() {
        let sandbox = TempDir::new().expect("tempdir");
        let repo = sandbox.path().join("repo");
        let global_dir = sandbox.path().join("global");
        std::fs::create_dir_all(&global_dir).expect("global dir");
        seed_git_repo(&repo);
        std::fs::create_dir_all(repo.join(".shipyard")).expect("project dir");
        std::fs::write(
            repo.join(".shipyard/config.toml"),
            format!(
                "{HOST_CLASS}[pr_watch]\nbase = \"main\"\n[pr_watch.digest]\ncommand = [\"x\"]\n"
            ),
        )
        .expect("write project");
        git(&["add", ".shipyard/config.toml"], &repo);
        git(&["commit", "-q", "-m", "policy"], &repo);
        std::fs::write(repo.join(".shipyard/config.toml"), "").expect("empty working copy");
        let working =
            LoadedConfig::load_from_cwd_with_global_dir(RuntimeMode::Shipyard, &repo, global_dir)
                .expect("load");
        let (base, source) =
            working.with_project_layer_at_ref(RuntimeMode::Shipyard, &repo, "HEAD");
        assert_eq!(source, ProjectLayerSource::GitRef("HEAD".to_owned()));
        assert_eq!(base.get_str("pr_watch.base"), Some("main"), "control");
        assert!(base.get("host_class").is_none());
        assert!(base.get("pr_watch.digest.command").is_none());
    }

    fn seed_git_repo(repo: &Path) {
        std::fs::create_dir_all(repo).expect("repo dir");
        git(&["init", "--quiet", "--initial-branch=main"], repo);
    }

    fn git(args: &[&str], cwd: &Path) {
        let status = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("git command should run");

        assert!(status.success(), "git command failed: {args:?}");
    }
}
