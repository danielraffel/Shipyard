use super::*;
use crate::config::LoadedConfig;
use crate::pr::{check_pr_size, has_generated_marker, load_base_policy};

#[test]
fn guidance_renders_the_configured_thresholds() {
    let policy = PrSizePolicy {
        warn_threshold: 50,
        refuse_threshold: 200,
        ..PrSizePolicy::default()
    };
    let text = size_guidance(
        &SizeCount {
            lines: 75,
            ..SizeCount::default()
        },
        &policy,
    );
    assert!(text.contains("Over 50 counted lines"), "{text}");
    assert!(text.contains("over 200 it is refused"), "{text}");
    assert!(!text.contains("400"), "{text}");
}

const FIRST: &str = "snapshots/a.json";
const SECOND: &str = "catalog/b.json";
const INPUT: &str = "tools/verify.py";
const CONFIG: &str = ".shipyard/config.toml";
const WORKFLOW: &str = ".github/workflows/proof.yml";

const THRESHOLDS: &str = "[pr.size]\nwarn_threshold = 5\nrefuse_threshold = 20\n";
const DECLARATIONS: &str = r#"
[[review.generated_paths]]
path = "snapshots/a.json"
proof_check = "check-a"
proof_step = "Compare snapshot"
proof_inputs = ["tools/verify.py"]

[[review.generated_paths]]
path = "catalog/b.json"
proof_check = "check-b"
proof_step = "Compare catalog"
proof_inputs = ["support/verify.py"]
"#;

struct Repo {
    dir: tempfile::TempDir,
    origin: tempfile::TempDir,
    config: LoadedConfig,
}

impl Repo {
    fn new(declarations: &str, first_exists: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = LoadedConfig {
            data: toml::Table::new(),
            global_dir: dir.path().join("local-machine"),
            project_dir: None,
            local_dir: None,
            local_overlay_source: crate::config::LocalOverlaySource::None,
        };
        let repo = Self {
            dir,
            origin: tempfile::tempdir().unwrap(),
            config,
        };
        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["config", "user.email", "test@example.com"]);
        repo.git(&["config", "user.name", "Test"]);
        repo.git(&["config", "commit.gpgsign", "false"]);
        repo.write(CONFIG, &format!("{THRESHOLDS}{declarations}"));
        if first_exists {
            repo.write(FIRST, "old\n");
        }
        for path in [SECOND, INPUT, WORKFLOW, "src/notes.txt"] {
            repo.write(path, "old\n");
        }
        repo.commit();
        let origin = repo.origin.path().to_str().unwrap();
        repo.git(&["clone", "-q", "--bare", ".", origin]);
        repo.git(&["remote", "add", "origin", origin]);
        repo.git(&["fetch", "-q", "origin", "main"]);
        repo.git(&["checkout", "-qb", "change"]);
        repo
    }

    fn git(&self, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(self.dir.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    fn write(&self, path: &str, contents: &str) {
        let path = self.dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn commit(&self) {
        self.git(&["add", "."]);
        self.git(&["commit", "-qm", "Record test content"]);
    }

    fn modify_declared(&self) {
        self.write(FIRST, &"updated a\n".repeat(7));
        self.write(SECOND, &"updated b\n".repeat(12));
        self.commit();
    }

    fn measure(&self) -> SizeCount {
        let (policy, declarations) =
            load_base_policy(&self.config, self.dir.path(), "main").unwrap();
        measure(self.dir.path(), "main", &policy, &declarations).unwrap()
    }

    fn assert_excludes_both(&self, counted: usize) {
        let count = self.measure();
        assert_eq!(count.lines, counted);
        assert_eq!(count.generated_lines, 21);
        assert_eq!(count.generated_paths, 2);
    }
}

#[test]
fn base_declared_modifications_drop_exact_lines_and_report_the_proof() {
    let repo = Repo::new(DECLARATIONS, true);
    repo.modify_declared();
    repo.assert_excludes_both(0);
    let count = repo.measure();
    let summary = "Excluded 21 lines in 2 base-declared generated paths (proof: check-a, check-b)";
    assert_eq!(count.generated_summary().as_deref(), Some(summary));
    assert!(size_guidance(&count, &PrSizePolicy::default()).contains(summary));
}

#[test]
fn branch_only_declarations_do_not_exempt_lines() {
    let repo = Repo::new("", true);
    repo.modify_declared();
    // An uncommitted branch copy and the effective working-tree policy are untrusted too.
    let branch_config = format!("{THRESHOLDS}{DECLARATIONS}");
    repo.write(CONFIG, &branch_config);
    assert_eq!(repo.measure().lines, 21);
    repo.commit();
    assert_eq!(repo.measure().lines, 21 + DECLARATIONS.lines().count());

    let base_declared = Repo::new(DECLARATIONS, true);
    base_declared.modify_declared();
    base_declared.assert_excludes_both(0);
}

#[test]
fn an_added_declared_file_counts() {
    let repo = Repo::new(DECLARATIONS, false);
    repo.modify_declared();
    assert_eq!(repo.measure().lines, 20);
    assert_eq!(repo.measure().generated_paths, 0);

    let existing = Repo::new(DECLARATIONS, true);
    existing.modify_declared();
    existing.assert_excludes_both(0);
}

#[test]
fn editing_one_proof_input_voids_all_declarations() {
    let repo = Repo::new(DECLARATIONS, true);
    repo.modify_declared();
    repo.assert_excludes_both(0);
    repo.write(INPUT, "new\n");
    repo.commit();
    assert_eq!(repo.measure().lines, 23);
    assert_eq!(repo.measure().generated_paths, 0);
}

#[test]
fn an_addition_beside_a_declaration_or_proof_input_voids_all_declarations() {
    for path in ["snapshots/subdir/new.json", "tools/new.py"] {
        let repo = Repo::new(DECLARATIONS, true);
        repo.modify_declared();
        repo.assert_excludes_both(0);
        repo.write(path, "new\n");
        repo.commit();
        assert_eq!(repo.measure().lines, 22, "{path}");
        assert_eq!(repo.measure().generated_paths, 0, "{path}");
    }
}

#[test]
fn a_config_or_actions_edit_voids_all_declarations() {
    for (path, content, added_lines) in [
        (CONFIG, format!("{THRESHOLDS}{DECLARATIONS}# changed\n"), 1),
        (WORKFLOW, "new\n".into(), 2),
        (".github/actions/verify.yml", "new\n".into(), 1),
    ] {
        let repo = Repo::new(DECLARATIONS, true);
        repo.modify_declared();
        repo.assert_excludes_both(0);
        repo.write(path, &content);
        repo.commit();
        assert_eq!(repo.measure().lines, 21 + added_lines, "{path}");
        assert_eq!(repo.measure().generated_paths, 0, "{path}");
    }
}

#[test]
fn a_missing_proof_check_disables_the_route_and_explains_why() {
    let declarations = DECLARATIONS.replace("proof_check = \"check-a\"\n", "");
    let repo = Repo::new(&declarations, true);
    repo.modify_declared();
    let count = repo.measure();
    assert_eq!(count.lines, 21);
    assert_eq!(count.generated_paths, 0);
    assert_eq!(
        count.generated_diagnostic.as_deref(),
        Some("entry 1 requires a non-empty proof_check")
    );
}

#[test]
fn undeclared_changes_still_count_in_a_pr_with_exemptions() {
    let repo = Repo::new(DECLARATIONS, true);
    repo.modify_declared();
    repo.write("src/notes.txt", "new\nexplanation\n");
    repo.commit();
    repo.assert_excludes_both(3);
}

#[test]
fn the_guard_refuses_above_threshold_when_the_exemption_is_void() {
    let repo = Repo::new(DECLARATIONS, true);
    repo.modify_declared();
    let check = || check_pr_size(&repo.config, repo.dir.path(), "main", None);
    assert_eq!(check().unwrap(), 0);
    repo.write(INPUT, "new\n");
    repo.commit();
    let error = check().unwrap_err().to_string();
    assert!(
        error.contains("23 counted changed lines, above the configured refusal threshold of 20")
    );
    assert!(error.ends_with("No pull request was created."));
}

#[test]
fn a_non_default_base_cannot_supply_generated_declarations() {
    let repo = Repo::new(DECLARATIONS, true);
    repo.modify_declared();
    repo.assert_excludes_both(0);
    repo.git(&["push", "-q", "origin", "main:parent"]);
    repo.git(&["fetch", "-q", "origin", "parent"]);
    let (policy, declarations) = load_base_policy(&repo.config, repo.dir.path(), "parent").unwrap();
    let count = measure(repo.dir.path(), "parent", &policy, &declarations).unwrap();
    assert_eq!(count.lines, 21);
    assert!(
        count
            .generated_diagnostic
            .unwrap()
            .contains("default branch")
    );
}

#[test]
fn machine_and_local_config_cannot_declare_generated_paths() {
    let mut repo = Repo::new("", true);
    repo.modify_declared();
    repo.write("local-machine/config.toml", DECLARATIONS);
    repo.write("local-overlay/config.toml", DECLARATIONS);
    repo.config.local_dir = Some(repo.dir.path().join("local-overlay"));
    repo.config.data = DECLARATIONS.parse().unwrap();
    assert_eq!(repo.measure().lines, 21);

    let base_declared = Repo::new(DECLARATIONS, true);
    base_declared.modify_declared();
    base_declared.assert_excludes_both(0);
}

#[test]
fn only_a_real_generated_marker_excludes_a_file() {
    assert!(has_generated_marker("// @generated by tool\nx\n"));
    assert!(has_generated_marker(
        "// Code generated by x. DO NOT EDIT.\n"
    ));
    assert!(!has_generated_marker(
        "// generated input is validated here\nx\n"
    ));
    assert!(!has_generated_marker("let s = \"@generated\";\n"));
    assert!(!has_generated_marker("x\ny\nz\n// @generated\n"));
}

/// The block of this repository's own `.shipyard/config.toml` that declares its
/// release changelog generated.
fn shipped_changelog_declaration() -> String {
    let config = include_str!("../../../.shipyard/config.toml");
    let start = config
        .find("[[review.generated_paths]]")
        .expect("the repository declares CHANGELOG.md generated");
    let end = config[start..]
        .find("\n[")
        .map_or(config.len(), |offset| start + offset + 1);
    let end = config[start..]
        .match_indices("\n[")
        .map(|(offset, _)| start + offset + 1)
        .find(|&position| !config[position..].starts_with("[[review.generated_paths]]"))
        .unwrap_or(end);
    config[start..end].to_owned()
}

/// A repository whose base holds the changelog and every proof input the
/// shipped declaration names, with the changelog then regenerated (1,307 lines
/// added, as the release bot's v0.513.0 pull request did).
fn regenerated_changelog(declarations: &str) -> Repo {
    let repo = Repo::new(declarations, false);
    repo.git(&["checkout", "-q", "main"]);
    for path in [
        "CHANGELOG.md",
        "scripts/verify-generated-changelog.sh",
        "src/app/changelog_cmd.rs",
        "src/changelog.rs",
    ] {
        repo.write(path, "old\n");
    }
    repo.commit();
    repo.git(&["push", "-q", "origin", "main"]);
    repo.git(&["fetch", "-q", "origin", "main"]);
    repo.git(&["checkout", "-q", "-B", "change", "main"]);
    repo.write("CHANGELOG.md", &"## entry\n".repeat(1_307));
    repo.commit();
    repo
}

#[test]
fn the_shipped_config_lets_a_regenerated_changelog_through_the_size_guard() {
    let repo = regenerated_changelog(&shipped_changelog_declaration());
    let count = repo.measure();
    assert!(count.lines < 20, "{}", count.lines);
    assert!(
        check_pr_size(&repo.config, repo.dir.path(), "main", None).is_ok(),
        "{}",
        count.lines
    );
}

#[test]
fn without_the_declaration_the_same_regenerated_changelog_is_refused() {
    let repo = regenerated_changelog("");
    let count = repo.measure();
    assert!(count.lines > 1_300, "{}", count.lines);
    assert!(check_pr_size(&repo.config, repo.dir.path(), "main", None).is_err());
}
