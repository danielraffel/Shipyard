use super::*;
use crate::config::LoadedConfig;
use crate::pr::{
    PrSizeStatus, check_pr_size, has_generated_marker, load_base_policy, pre_gate_size_check_at,
};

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
fn an_added_file_at_a_declared_path_is_exempt() {
    let repo = Repo::new(DECLARATIONS, false);
    repo.modify_declared();
    let count = repo.measure();
    assert_eq!(count.lines, 0);
    assert_eq!(count.generated_paths, 2);
    assert_eq!(count.generated_diagnostic, None);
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
fn a_malformed_entry_is_refused_alone_and_explained() {
    let declarations = DECLARATIONS.replace("proof_check = \"check-a\"\n", "");
    let repo = Repo::new(&declarations, true);
    repo.modify_declared();
    let count = repo.measure();
    // snapshots/a.json (7 added, 1 deleted) counts; catalog/b.json is still exempt.
    assert_eq!(count.lines, 8);
    assert_eq!(count.generated_paths, 1);
    assert_eq!(count.generated_diagnostic, None);
    assert_eq!(
        count.generated_notes,
        ["entry 1 requires a non-empty proof_check"]
    );
}

#[test]
fn a_malformed_review_table_voids_every_entry() {
    let declarations =
        format!("[review]\ngenerated_index_inputs = \"tools/verify.py\"\n{DECLARATIONS}");
    let repo = Repo::new(&declarations, true);
    repo.modify_declared();
    let count = repo.measure();
    assert_eq!(count.lines, 21);
    assert_eq!(count.generated_paths, 0);
    assert_eq!(
        count.generated_diagnostic.as_deref(),
        Some("generated_index_inputs requires an array of unique paths")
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

const INDEX: &str = "registry/index.json";
const INDEX_BASE: &str =
    "{\n  \"schema\": \"x\",\n  \"entries\": {\n    \"a\": \"snapshots/a.json\"\n  }\n}\n";
const INDEX_ADDED: &str = "{\n  \"schema\": \"x\",\n  \"entries\": {\n    \"a\": \"snapshots/a.json\",\n    \"b\": \"catalog/b.json\"\n  }\n}\n";

/// DECLARATIONS with `registry/index.json` as a proof input of both entries,
/// optionally named in `[review] generated_index_inputs`.
fn index_declarations(opt_in: bool) -> String {
    let review = if opt_in {
        "[review]\ngenerated_index_inputs = [\"registry/index.json\"]\n"
    } else {
        ""
    };
    let entries = DECLARATIONS
        .replace(
            "[\"tools/verify.py\"]",
            "[\"tools/verify.py\", \"registry/index.json\"]",
        )
        .replace(
            "[\"support/verify.py\"]",
            "[\"support/verify.py\", \"registry/index.json\"]",
        );
    format!("{review}{entries}")
}

/// A repository whose base holds the index, with both declared files then
/// regenerated on the branch and the index replaced by `index`.
fn index_change(opt_in: bool, index: &str) -> Repo {
    let repo = Repo::new(&index_declarations(opt_in), true);
    repo.git(&["checkout", "-q", "main"]);
    repo.write(INDEX, INDEX_BASE);
    repo.commit();
    repo.git(&["push", "-q", "origin", "main"]);
    repo.git(&["fetch", "-q", "origin", "main"]);
    repo.git(&["checkout", "-q", "-B", "change", "main"]);
    repo.modify_declared();
    repo.write(INDEX, index);
    repo.commit();
    repo
}

fn assert_void(repo: &Repo, why: &str) {
    let count = repo.measure();
    // Both declared files' 21 lines count again, with the index lines.
    assert!(count.lines > 21, "{why}: {}", count.lines);
    assert_eq!(count.generated_paths, 0, "{why}");
    assert_eq!(
        count.generated_diagnostic.as_deref(),
        Some("the branch changes a proof input"),
        "{why}"
    );
}

#[test]
fn adding_an_index_entry_keeps_the_exemption() {
    let repo = index_change(true, INDEX_ADDED);
    // The index's own lines still count: one rewritten line and one new entry.
    repo.assert_excludes_both(3);
    assert_eq!(repo.measure().generated_diagnostic, None);
}

#[test]
fn an_index_entry_added_without_the_opt_in_voids_the_exemption() {
    assert_void(&index_change(false, INDEX_ADDED), "no opt-in");
}

#[test]
fn modifying_or_removing_an_index_entry_voids_the_exemption() {
    let modified = INDEX_ADDED.replace("snapshots/a.json", "snapshots/other.json");
    assert_void(&index_change(true, &modified), "modified entry");
    let removed = INDEX_BASE.replace("    \"a\": \"snapshots/a.json\"\n", "");
    assert_void(&index_change(true, &removed), "removed entry");
    let replaced = INDEX_BASE.replace("\"a\"", "\"b\"");
    assert_void(&index_change(true, &replaced), "renamed entry");
    let schema = INDEX_ADDED.replace("\"x\"", "\"y\"");
    assert_void(
        &index_change(true, &schema),
        "added entry and changed schema",
    );
    let two_objects =
        INDEX_ADDED.replace("\"schema\": \"x\",", "\"schema\": \"x\",\n  \"extra\": 1,");
    assert_void(
        &index_change(true, &two_objects),
        "members added to two objects",
    );
}

#[test]
fn an_unparseable_index_voids_the_exemption() {
    let broken = INDEX_ADDED.replace("\"b\": \"catalog/b.json\"", "\"b\": catalog");
    assert_void(&index_change(true, &broken), "head is not JSON");
    let reformatted = INDEX_BASE.replace('\n', "\n\n");
    let count = index_change(true, &reformatted).measure();
    assert_eq!(
        count.generated_paths, 0,
        "a format-only change adds no entry"
    );
}

#[test]
fn another_proof_input_change_voids_the_exemption_with_an_index_entry() {
    let repo = index_change(true, INDEX_ADDED);
    repo.assert_excludes_both(3);
    repo.write(INPUT, "new\n");
    repo.commit();
    assert_void(&repo, "unrelated proof input");
}

#[test]
fn an_index_entry_does_not_lift_the_addition_rule() {
    let repo = index_change(true, INDEX_ADDED);
    repo.assert_excludes_both(3);
    repo.write("snapshots/new.json", "new\n");
    repo.commit();
    let count = repo.measure();
    assert_eq!(count.lines, 25);
    assert_eq!(count.generated_paths, 0);
    assert_eq!(
        count.generated_diagnostic.as_deref(),
        Some("the branch adds a file near a declared path or proof input")
    );
}

#[test]
fn an_index_input_that_is_not_a_declared_proof_input_is_refused() {
    let declarations = index_declarations(true).replace(
        "generated_index_inputs = [\"registry/index.json\"]",
        "generated_index_inputs = [\"registry/other.json\"]",
    );
    let repo = Repo::new(&declarations, true);
    repo.modify_declared();
    let count = repo.measure();
    assert_eq!(count.lines, 0);
    assert_eq!(count.generated_paths, 2);
    assert_eq!(
        count.generated_notes,
        ["generated_index_inputs names registry/other.json, which is not a declared proof input"]
    );
}

const RECORDS: &str = r#"
[review]
generated_index_inputs = ["records/index.json"]

[[review.generated_paths]]
dir = "records"
proof_check = "check-records"
proof_step = "Compare records"
proof_inputs = ["tools/verify.py", "records/index.json"]
"#;

/// A repository whose base holds `records/index.json` and one record, then a
/// branch that adds a record directory, regenerates the old record and adds
/// its index entry.
fn new_record(declarations: &str) -> Repo {
    let repo = Repo::new(declarations, true);
    repo.git(&["checkout", "-q", "main"]);
    repo.write("records/index.json", INDEX_BASE);
    repo.write("records/a/data.json", "old\n");
    repo.write("records/a/record.json", "old\n");
    repo.commit();
    repo.git(&["push", "-q", "origin", "main"]);
    repo.git(&["fetch", "-q", "origin", "main"]);
    repo.git(&["checkout", "-q", "-B", "change", "main"]);
    repo.write("records/b/data.json", &"new\n".repeat(10));
    repo.write("records/b/record.json", &"new\n".repeat(5));
    repo.write("records/a/data.json", &"updated\n".repeat(4));
    repo.write("records/index.json", INDEX_ADDED);
    repo.commit();
    repo
}

fn record_exclusions(exclude: &str) -> String {
    format!("{RECORDS}exclude = {exclude}\n")
}

#[test]
fn excluded_record_counts_without_voiding_either_declaration() {
    let declarations = format!("{}{ABSENT}", record_exclusions(r#"["**/record.json"]"#))
        .replace("snapshots/absent.json", FIRST);
    let repo = new_record(&declarations);
    repo.write(FIRST, "updated\n");
    repo.commit();
    let count = repo.measure();
    assert_eq!(count.generated_diagnostic, None);
    assert_eq!(count.lines, 8);
    assert_eq!(count.generated_paths, 3);
    assert_eq!(count.generated_lines, 17);
    assert_eq!(
        count.counted_generated_exclusions,
        ["records/b/record.json"]
    );
}

#[test]
fn excluded_record_modifications_and_deletions_keep_other_files_exempt() {
    let repo = new_record(&record_exclusions(r#"["?/rec*.json"]"#));
    repo.write("records/a/record.json", "edited\nrewritten\n");
    repo.commit();
    let count = repo.measure();
    assert_eq!((count.lines, count.generated_paths), (11, 2));
    assert_eq!(
        count.counted_generated_exclusions,
        ["records/a/record.json", "records/b/record.json"]
    );

    repo.git(&["rm", "records/a/record.json"]);
    repo.commit();
    let count = repo.measure();
    assert_eq!((count.lines, count.generated_paths), (9, 2));
    assert_eq!(
        count.counted_generated_exclusions,
        ["records/a/record.json", "records/b/record.json"]
    );
}

#[test]
fn exclusions_match_from_the_declared_directory_with_exact_case() {
    let repo = new_record(&record_exclusions(r#"["record.json", "OTHER.json"]"#));
    repo.write("records/record.json", "counted\n");
    repo.write("records/other.json", "exempt\n");
    repo.commit();
    let count = repo.measure();
    assert_eq!((count.lines, count.generated_paths), (4, 4));
    assert_eq!(count.counted_generated_exclusions, ["records/record.json"]);
}

#[test]
fn malformed_exclusions_refuse_only_their_entry() {
    for exclude in [
        r#""record.json""#,
        "[false]",
        r#"["/record.json"]"#,
        r#"["C:/record.json"]"#,
        r#"["a/../record.json"]"#,
        r#"["a//record.json"]"#,
        r#"["a/./record.json"]"#,
        r#"["a/**record.json"]"#,
        r#"["record[1].json"]"#,
    ] {
        let declarations = format!("{}{DECLARATIONS}", record_exclusions(exclude));
        let repo = new_record(&declarations);
        repo.modify_declared();
        let count = repo.measure();
        assert_eq!((count.lines, count.generated_paths), (23, 2), "{exclude}");
        assert!(count.generated_notes[0].contains("exclude"), "{exclude}");
    }

    let repo = Repo::new(&format!("{DECLARATIONS}exclude = []\n"), true);
    repo.modify_declared();
    let count = repo.measure();
    assert_eq!((count.lines, count.generated_paths), (13, 1));
    assert!(count.generated_notes[0].contains("exclude"));
}

#[test]
fn an_excluded_proof_input_refuses_the_directory_even_if_it_is_an_index() {
    let declarations = format!(
        "{}{}",
        record_exclusions(r#"["INDEX.json"]"#),
        DECLARATIONS.replace("support/verify.py", "records/index.json")
    )
    .replace(
        r#"["tools/verify.py", "records/index.json"]"#,
        r#"["tools/verify.py"]"#,
    );
    let repo = Repo::new(&declarations, true);
    repo.modify_declared();
    let count = repo.measure();
    assert_eq!((count.lines, count.generated_paths), (0, 2));
    assert_eq!(
        count.generated_notes,
        ["dir records excludes a proof input"]
    );
}

#[test]
fn a_directory_declaration_exempts_added_and_modified_files_beneath_it() {
    let count = new_record(RECORDS).measure();
    assert_eq!(count.generated_diagnostic, None);
    // Only the index entry counts: one rewritten line and one new line.
    assert_eq!(count.lines, 3);
    assert_eq!(count.generated_paths, 3);
    assert_eq!(count.generated_lines, 10 + 5 + 5);
    assert_eq!(
        count.generated_summary().as_deref(),
        Some("Excluded 20 lines in 3 base-declared generated paths (proof: check-records)")
    );
}

#[test]
fn without_a_base_directory_declaration_a_new_record_counts_in_full() {
    let count = new_record("").measure();
    assert_eq!(count.lines, 23);
    assert_eq!(count.generated_paths, 0);

    // A declaration the branch adds is not trusted either.
    let repo = new_record("");
    repo.write(CONFIG, &format!("{THRESHOLDS}{RECORDS}"));
    repo.commit();
    let count = repo.measure();
    assert_eq!(count.generated_paths, 0);
    assert!(count.lines > 23, "{}", count.lines);
}

#[test]
fn a_directory_declaration_still_counts_undeclared_files() {
    let repo = new_record(RECORDS);
    repo.write("src/notes.txt", "new\nexplanation\n");
    repo.write("docs/added.md", "new\n");
    repo.commit();
    let count = repo.measure();
    assert_eq!(count.lines, 3 + 3 + 1);
    assert_eq!(count.generated_paths, 3);
}

#[test]
fn a_directory_declaration_is_void_on_input_config_or_index_edits() {
    let edits: [(&str, String); 4] = [
        (INPUT, "new\n".into()),
        (CONFIG, format!("{THRESHOLDS}{RECORDS}# changed\n")),
        (WORKFLOW, "new\n".into()),
        (
            "records/index.json",
            INDEX_ADDED.replace("snapshots/a.json", "x"),
        ),
    ];
    for (path, content) in edits {
        let repo = new_record(RECORDS);
        repo.write(path, &content);
        repo.commit();
        let count = repo.measure();
        assert_eq!(count.generated_paths, 0, "{path}");
        assert!(count.lines >= 23, "{path}: {}", count.lines);
    }
}

#[test]
fn an_executable_file_beneath_a_declared_directory_voids_it() {
    let repo = new_record(RECORDS);
    repo.write("records/b/run.sh", "new\n");
    repo.git(&["update-index", "--add", "--chmod=+x", "records/b/run.sh"]);
    repo.git(&["commit", "-qm", "Add executable"]);
    let count = repo.measure();
    assert_eq!(count.generated_paths, 0);
    assert_eq!(
        count.generated_diagnostic.as_deref(),
        Some("the branch adds a file near a declared path or proof input")
    );
}

#[test]
fn an_excluded_executable_addition_still_voids_the_exemption() {
    let repo = new_record(&record_exclusions(r#"["**/record.json"]"#));
    repo.git(&["update-index", "--chmod=+x", "records/b/record.json"]);
    repo.git(&["commit", "-qm", "Make the record executable"]);
    let count = repo.measure();
    assert_eq!(count.generated_paths, 0);
    assert_eq!(
        count.generated_diagnostic.as_deref(),
        Some("the branch adds a file near a declared path or proof input")
    );
}

#[test]
fn a_malformed_or_overlapping_directory_declaration_exempts_nothing() {
    let nested_dir = format!(
        "{RECORDS}\n[[review.generated_paths]]\ndir = \"records/b\"\nproof_check = \"check-b\"\nproof_step = \"Compare\"\nproof_inputs = [\"tools/verify.py\"]\n"
    );
    let path_in_dir = format!(
        "{RECORDS}\n[[review.generated_paths]]\npath = \"records/a/data.json\"\nproof_check = \"check-a\"\nproof_step = \"Compare\"\nproof_inputs = [\"tools/verify.py\"]\n"
    );
    for (declarations, reasons) in [
        (
            RECORDS.replace(
                "dir = \"records\"",
                "dir = \"records\"\npath = \"records/a\"",
            ),
            vec![
                "entry 1 requires exactly one of path or dir",
                "generated_index_inputs names records/index.json, which is not a declared proof input",
            ],
        ),
        (
            RECORDS.replace("\"tools/verify.py\"", "\"records/verify.py\""),
            vec!["dir records holds a proof input that is not a generated index input"],
        ),
        (nested_dir, vec!["records and records/b overlap"]),
        (path_in_dir, vec!["records and records/a/data.json overlap"]),
    ] {
        let count = new_record(&declarations).measure();
        assert_eq!(count.generated_paths, 0, "{reasons:?}");
        assert_eq!(count.generated_notes, reasons);
    }
}

const ABSENT: &str = r#"
[[review.generated_paths]]
path = "snapshots/absent.json"
proof_check = "check-c"
proof_step = "Compare later snapshot"
proof_inputs = ["tools/verify.py"]
"#;

#[test]
fn a_declared_path_absent_at_head_is_skipped_and_reported() {
    let repo = Repo::new(&format!("{DECLARATIONS}{ABSENT}"), true);
    repo.modify_declared();
    repo.assert_excludes_both(0);
    let count = repo.measure();
    assert_eq!(count.generated_diagnostic, None);
    assert_eq!(
        count.generated_notes,
        ["skipped snapshots/absent.json: absent at HEAD"]
    );
}

#[test]
fn a_declared_path_present_but_executable_is_skipped_alone() {
    let declarations =
        format!("{DECLARATIONS}{ABSENT}").replace("snapshots/absent.json", "src/notes.txt");
    let repo = Repo::new(&declarations, true);
    repo.modify_declared();
    // The index entry, so later `git add .` runs cannot reset the mode.
    repo.git(&["update-index", "--chmod=+x", "src/notes.txt"]);
    repo.git(&["commit", "-qm", "Make notes executable"]);
    repo.assert_excludes_both(0);
    let count = repo.measure();
    assert_eq!(count.generated_diagnostic, None);
    assert_eq!(
        count.generated_notes,
        ["skipped src/notes.txt: not a non-executable regular file"]
    );
}

#[test]
fn pinned_comparison_keeps_policy_markers_and_proof_inputs_at_the_captured_commits() {
    let repo = index_change(true, INDEX_ADDED);
    repo.write("src/new.rs", "line\n");
    repo.commit();
    let comparison = Comparison::capture(repo.dir.path(), "main", "HEAD").unwrap();
    let (policy, declarations) =
        crate::pr::load_policy_at(&repo.config, repo.dir.path(), &comparison.base_sha).unwrap();
    let before = measure_at(repo.dir.path(), &comparison, &policy, &declarations).unwrap();
    assert_eq!(before.lines, 4);
    assert_eq!(before.generated_paths, 2);
    repo.write("src/new.rs", "// @generated\nline\n");
    repo.write(INDEX, "{}\n");
    repo.write(INPUT, "changed proof\n");
    repo.write(FIRST, "// @generated\nchanged\n");
    repo.write(
        CONFIG,
        "[pr.size]\nwarn_threshold = 10000\nrefuse_threshold = 20000\n",
    );
    repo.commit();
    repo.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let after = measure_at(repo.dir.path(), &comparison, &policy, &declarations).unwrap();
    assert_eq!(before.lines, after.lines);
    assert_eq!(before.generated_paths, after.generated_paths);
    assert_eq!(before.generated_notes, after.generated_notes);
    assert_eq!(
        crate::pr::load_policy_at(&repo.config, repo.dir.path(), &comparison.base_sha)
            .unwrap()
            .0,
        policy
    );
    assert_eq!(
        crate::pr::changed_file_count(repo.dir.path(), &comparison).unwrap(),
        4
    );
    assert!(comparison.verify(repo.dir.path()).is_err());
}

#[test]
fn prospective_base_does_not_inherit_default_branch_generated_exemptions() {
    let repo = Repo::new(DECLARATIONS, true);
    repo.modify_declared();
    let mut comparison = Comparison::capture(repo.dir.path(), "main", "HEAD").unwrap();
    assert_eq!(
        pre_gate_size_check_at(&repo.config, repo.dir.path(), &comparison).unwrap(),
        PrSizeStatus::Pass { count: 0 }
    );
    comparison.intended_base = "release/new".into();
    assert!(matches!(
        pre_gate_size_check_at(&repo.config, repo.dir.path(), &comparison).unwrap(),
        PrSizeStatus::NeedsSplit { count: 21, .. }
    ));
}
