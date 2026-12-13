//! Shipped plugin examples and docs must only name `shipyard` subcommands and
//! flags that the real clap definition accepts. The CLI's own `--help` output
//! is the oracle, so a renamed or removed flag fails here instead of in an
//! agent's session.
#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_shipyard");

/// Documents that describe retired or historical behavior on purpose. Keep
/// this list short and explain each entry.
const EXCLUDED_FILES: &[&str] = &[
    // Design record of the retired Python implementation; its command names
    // are history, not instructions.
    "docs/ship-state-machine.md",
];

/// Invocations that are placeholders or deliberately fictional. An entry
/// matches the whole trimmed invocation; the second field is true only for
/// quoted output lines that carry a bracketed payload (`shipyard milestone
/// [...]`). Anything else after the entry, such as another word or a flag, is
/// checked like any other invocation.
const ALLOWED_INVOCATIONS: &[(&str, bool)] = &[
    // Output lines and error text quoted in prose, not commands.
    ("shipyard is not on PATH", false),
    ("shipyard internal", false),
    ("shipyard milestone", true),
    ("shipyard terminal", true),
    // Subcommands the docs name only to say they were removed.
    ("shipyard rollup", false),
    ("shipyard train", false),
];

fn is_allowed_invocation(invocation: &str) -> bool {
    let invocation = invocation.trim();
    ALLOWED_INVOCATIONS.iter().any(|(entry, bracketed_tail)| {
        invocation
            .strip_prefix(entry)
            .is_some_and(|tail| tail.is_empty() || (*bracketed_tail && tail.starts_with(" [")))
    })
}

/// Root options that take a value, so the value is not read as a subcommand.
const VALUE_FLAGS: &[&str] = &["--mode", "--global-dir", "--state-dir"];

#[derive(Default, Clone)]
struct Node {
    subcommands: BTreeSet<String>,
    flags: BTreeSet<String>,
    requires_subcommand: bool,
}

fn help(path: &[String]) -> String {
    let out = Command::new(BIN)
        .args(path)
        .arg("--help")
        .output()
        .expect("run shipyard --help");
    assert!(
        out.status.success(),
        "`shipyard {} --help` failed, so the CLI oracle is unusable: {}",
        path.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn parse_help(text: &str) -> Node {
    let mut node = Node::default();
    let mut section = "";
    for line in text.lines() {
        if line.starts_with("Usage:") {
            node.requires_subcommand = line.contains("<COMMAND>");
        }
        if line == "Commands:" {
            section = "commands";
            continue;
        }
        if line == "Options:" || line == "Arguments:" {
            section = "options";
            continue;
        }
        if !line.starts_with(' ') && !line.is_empty() {
            section = "";
        }
        match section {
            "commands" => {
                if let Some(name) = line.split_whitespace().next()
                    && line.starts_with("  ")
                    && !line.starts_with("   ")
                    && name != "help"
                {
                    node.subcommands.insert(name.to_owned());
                }
            }
            "options" => {
                let trimmed = line.trim_start();
                if trimmed.starts_with('-') {
                    for tok in trimmed.split(|c: char| c == ',' || c.is_whitespace()) {
                        if let Some(flag) = tok.strip_prefix("--") {
                            let flag = flag.split('=').next().unwrap_or(flag);
                            node.flags.insert(format!("--{flag}"));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    node.flags.insert("--help".into());
    node
}

struct Tree {
    cache: BTreeMap<Vec<String>, Node>,
}

impl Tree {
    /// Hidden subcommands are absent from `--help` listings but still run.
    fn hidden_exists(parent: &[String], name: &str) -> bool {
        let mut path = parent.to_vec();
        path.push(name.to_owned());
        Command::new(BIN)
            .args(&path)
            .arg("--help")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn node(&mut self, path: &[String]) -> Node {
        self.cache
            .entry(path.to_vec())
            .or_insert_with(|| parse_help(&help(path)))
            .clone()
    }
}

/// Every `shipyard ...` invocation in a line, cut at shell operators and
/// inline-code boundaries.
fn invocations(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(i) = find_word(rest, "shipyard") {
        let tail = &rest[i + "shipyard".len()..];
        if !tail.starts_with(' ') {
            rest = tail;
            continue;
        }
        let end = tail
            .find(['`', '|', ';', '&', ')', '>', '#'])
            .unwrap_or(tail.len());
        out.push(format!("shipyard{}", &tail[..end]));
        rest = &tail[end..];
    }
    out
}

fn find_word(hay: &str, word: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(pos) = hay[from..].find(word) {
        let at = from + pos;
        let before = hay[..at].chars().next_back();
        let ok_before =
            before.is_none_or(|c| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '/' | '.')));
        if ok_before {
            return Some(at);
        }
        from = at + word.len();
    }
    None
}

fn check(tree: &mut Tree, invocation: &str) -> Option<String> {
    if is_allowed_invocation(invocation) {
        return None;
    }
    let invocation = invocation.split("...").next().unwrap_or(invocation);
    let invocation = invocation.split('\u{2026}').next().unwrap_or(invocation);
    let tokens: Vec<&str> = invocation.split_whitespace().skip(1).collect();
    let mut path: Vec<String> = Vec::new();
    let mut node = tree.node(&path);
    let mut flags: Vec<&str> = Vec::new();
    let mut positional_seen = false;
    let mut skip_value = false;
    for tok in &tokens {
        if skip_value {
            skip_value = false;
            continue;
        }
        if tok.starts_with("--") {
            if path.is_empty() && VALUE_FLAGS.contains(tok) {
                skip_value = true;
                continue;
            }
            flags.push(tok);
        } else if tok.starts_with('-') || tok.starts_with('<') || tok.starts_with('[') {
            // Short flags and placeholders carry no checkable name.
        } else if !positional_seen
            && (node.subcommands.contains(*tok)
                || ((path.is_empty() || node.requires_subcommand)
                    && tok.chars().all(|c| c.is_ascii_lowercase() || c == '-')
                    && !node.subcommands.is_empty()
                    && Tree::hidden_exists(&path, tok)))
        {
            path.push((*tok).to_owned());
            node = tree.node(&path);
        } else if !positional_seen
            && (path.is_empty() || node.requires_subcommand)
            && tok.chars().all(|c| c.is_ascii_lowercase() || c == '-')
            && !node.subcommands.is_empty()
        {
            return Some(format!(
                "unknown subcommand `{tok}` after `shipyard {}`",
                path.join(" ")
            ));
        } else {
            positional_seen = true;
        }
    }
    // Flags may be accepted by the resolved command or any ancestor (global).
    let mut accepted = node.flags.clone();
    for depth in 0..path.len() {
        accepted.extend(tree.node(&path[..depth]).flags);
    }
    for flag in flags {
        let name = flag.split('=').next().unwrap_or(flag);
        let name = name.trim_end_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '-'));
        if name.len() > 2 && !accepted.contains(name) {
            return Some(format!(
                "`shipyard {}` has no flag `{name}`",
                path.join(" ")
            ));
        }
    }
    None
}

/// Gather every `.md` below `rel`. An unreadable directory or entry panics:
/// a docs tree this test cannot walk must fail the check, not shrink it.
fn collect(root: &Path, rel: &str, out: &mut Vec<PathBuf>) {
    let dir = root.join(rel);
    let read = std::fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("cannot read docs directory {}: {error}", dir.display()));
    for entry in read {
        let entry = entry
            .unwrap_or_else(|error| panic!("cannot read an entry of {}: {error}", dir.display()));
        let p = entry.path();
        let kind = entry
            .file_type()
            .unwrap_or_else(|error| panic!("cannot stat {}: {error}", p.display()));
        if kind.is_dir() {
            collect(root, &p.strip_prefix(root).unwrap().to_string_lossy(), out);
        } else if p.extension().is_some_and(|e| e == "md") {
            out.push(p);
        }
    }
}

fn doc_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for dir in ["commands", "agents", "skills", "docs"] {
        collect(root, dir, &mut files);
    }
    for f in ["README.md", "CLAUDE.md"] {
        files.push(root.join(f));
    }
    files.retain(|p| {
        let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
        !EXCLUDED_FILES.contains(&rel.as_str())
    });
    files.sort();
    files
}

fn scan(root: &Path, files: &[PathBuf]) -> Vec<String> {
    let mut tree = Tree {
        cache: BTreeMap::new(),
    };
    let mut problems = Vec::new();
    for file in files {
        let rel = file
            .strip_prefix(root)
            .unwrap_or(file)
            .display()
            .to_string();
        let text = match std::fs::read_to_string(file) {
            Ok(text) => text,
            Err(error) => {
                problems.push(format!(
                    "{rel}: unreadable doc, so it was not checked: {error}"
                ));
                continue;
            }
        };
        let mut fence = false;
        for (n, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("```") {
                fence = !fence;
                continue;
            }
            // Inline code or a fenced shell line; prose mentions are skipped.
            let candidate = if fence {
                line.trim_start().trim_start_matches("$ ").to_owned()
            } else {
                inline_code(line)
            };
            for inv in invocations(&candidate) {
                if let Some(msg) = check(&mut tree, &inv) {
                    problems.push(format!("{rel}:{}: {msg}  [{}]", n + 1, inv.trim()));
                }
            }
        }
    }
    problems
}

fn inline_code(line: &str) -> String {
    let mut spans = Vec::new();
    for (i, part) in line.split('`').enumerate() {
        if i % 2 == 1 {
            spans.push(part.to_owned());
        }
    }
    spans.join(" ` ")
}

#[test]
fn shipped_docs_only_use_supported_shipyard_commands() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let problems = scan(root, &doc_files(root));
    assert!(
        problems.is_empty(),
        "docs name shipyard commands or flags the CLI does not accept:\n{}",
        problems.join("\n")
    );
}

/// Claims the CLI contradicts or no longer honors. Matched case-insensitively
/// against shipped docs outside `EXCLUDED_FILES`.
const RETIRED_CLAIMS: &[&str] = &[
    "reuse_if_paths_unchanged",
    "no `shipyard config` subcommand",
    "not have a `shipyard config` subcommand",
    "no `shipyard config` or `shipyard targets`",
];

/// Retired claims found in `files`, plus one entry per file that could not be
/// read, so an unreadable doc fails the check instead of passing it.
fn retired_claim_hits(root: &Path, files: &[PathBuf]) -> Vec<String> {
    let mut hits = Vec::new();
    for file in files {
        let rel = file.strip_prefix(root).unwrap_or(file).display();
        let text = match std::fs::read_to_string(file) {
            Ok(text) => text,
            Err(error) => {
                hits.push(format!(
                    "{rel}: unreadable doc, so it was not checked: {error}"
                ));
                continue;
            }
        };
        let lower = text.to_lowercase();
        for claim in RETIRED_CLAIMS {
            if lower.contains(&claim.to_lowercase()) {
                hits.push(format!("{rel}: {claim}"));
            }
        }
    }
    hits
}

#[test]
fn shipped_docs_make_no_retired_claims() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let hits = retired_claim_hits(root, &doc_files(root));
    assert!(
        hits.is_empty(),
        "retired claims remain:\n{}",
        hits.join("\n")
    );
}

#[test]
fn checker_rejects_unsupported_flags_and_subcommands() {
    let mut tree = Tree {
        cache: BTreeMap::new(),
    };
    assert!(check(&mut tree, "shipyard ship --no-resume --json").is_some());
    assert!(check(&mut tree, "shipyard ship --allow-root-mismatch").is_some());
    assert!(check(&mut tree, "shipyard frobnicate --json").is_some());
    assert!(check(&mut tree, "shipyard run --allow-root-mismatch --json").is_none());
    assert!(check(&mut tree, "shipyard ship --adopt-head --json").is_none());
    assert!(check(&mut tree, "shipyard config show --json").is_none());
    assert!(check(&mut tree, "shipyard --mode isolated runner capacity --json").is_none());
    assert!(check(&mut tree, "shipyard auth helper-argv --wrapper w --repo r").is_none());
}

#[test]
fn checker_flags_stale_claims_in_a_fixture_doc() {
    let dir = std::env::temp_dir().join(format!("shipyard-docs-cli-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("commands")).unwrap();
    let doc = dir.join("commands/x.md");
    std::fs::write(
        &doc,
        "```bash\nshipyard ship --no-resume --json\n```\nUse `shipyard nosuch`.\n",
    )
    .unwrap();
    let problems = scan(&dir, &[doc]);
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(problems.len(), 2, "{problems:?}");
}

#[test]
fn an_allowlisted_prefix_does_not_exempt_a_longer_command() {
    let mut tree = Tree {
        cache: BTreeMap::new(),
    };
    for allowed in [
        "shipyard train",
        "shipyard rollup",
        "shipyard internal",
        "shipyard is not on PATH",
        "shipyard terminal [exit 0]",
        "shipyard milestone [build]",
    ] {
        assert!(is_allowed_invocation(allowed), "{allowed}");
    }
    for not_allowed in [
        "shipyard trainwreck",
        "shipyard train --stale-flag",
        "shipyard rollup now",
        "shipyard internals",
        "shipyard milestone-x [a]",
        "shipyard milestone nope",
    ] {
        assert!(!is_allowed_invocation(not_allowed), "{not_allowed}");
    }
    assert!(check(&mut tree, "shipyard trainwreck").is_some());
}

#[test]
fn an_unreadable_doc_is_a_problem_in_both_scans() {
    let dir = std::env::temp_dir().join(format!("shipyard-docs-unreadable-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    let dangling = dir.join("docs/dangling.md");
    std::os::unix::fs::symlink(dir.join("docs/missing-target.md"), &dangling).unwrap();
    let files = vec![dangling];
    let scanned = scan(&dir, &files);
    let claims = retired_claim_hits(&dir, &files);
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(scanned.len(), 1, "{scanned:?}");
    assert!(scanned[0].contains("unreadable"), "{scanned:?}");
    assert_eq!(claims.len(), 1, "{claims:?}");
    assert!(claims[0].contains("unreadable"), "{claims:?}");
}

#[test]
#[should_panic(expected = "cannot read docs directory")]
fn an_unreadable_docs_directory_is_a_failure() {
    let mut out = Vec::new();
    collect(
        Path::new("/nonexistent-shipyard-docs-root"),
        "docs",
        &mut out,
    );
}

#[test]
fn the_shipped_doc_set_is_not_empty() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let files = doc_files(root);
    assert!(files.len() > 5, "doc walk found only {} files", files.len());
}
