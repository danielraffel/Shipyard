//! Shipped plugin examples and docs must only name `shipyard` subcommands and
//! flags that the real clap definition accepts. The CLI's own `--help` output
//! is the oracle, so a renamed or removed flag fails here instead of in an
//! agent's session.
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
    // The signature of the comment the steward posts, quoted in docs.
    ("shipyard steward, close-superseded", false),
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
            .is_some_and(|tail| tail.is_empty() || (*bracketed_tail && is_bracketed_payload(tail)))
    })
}

/// ` [payload]` and nothing after the closing bracket.
fn is_bracketed_payload(tail: &str) -> bool {
    tail.strip_prefix(" [")
        .and_then(|rest| rest.strip_suffix(']'))
        .is_some_and(|payload| !payload.contains(']'))
}

/// A token that stands for a value rather than naming a command: shell
/// variables, quoted text, placeholders, paths and ellipses.
fn is_placeholder(token: &str) -> bool {
    !token.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-')
}

/// Root options that take a value, so the value is not read as a subcommand.
const VALUE_FLAGS: &[&str] = &["--mode", "--global-dir", "--state-dir"];

#[derive(Default, Clone)]
struct Node {
    subcommands: BTreeSet<String>,
    flags: BTreeSet<String>,
    /// Single-dash options, without the dash.
    short_flags: BTreeSet<char>,
    /// Short flags whose help line shows a value placeholder; the rest of
    /// a cluster after one of these is its attached value.
    value_shorts: BTreeSet<char>,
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
                    let takes_value = trimmed.contains('<');
                    for tok in trimmed.split(|c: char| c == ',' || c.is_whitespace()) {
                        if let Some(flag) = tok.strip_prefix("--") {
                            let flag = flag.split('=').next().unwrap_or(flag);
                            node.flags.insert(format!("--{flag}"));
                        } else if let Some(short) = tok.strip_prefix('-')
                            && let Some(letter) = short.chars().next()
                            && letter.is_ascii_alphabetic()
                        {
                            node.short_flags.insert(letter);
                            if takes_value {
                                node.value_shorts.insert(letter);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    node.flags.insert("--help".into());
    node.short_flags.insert('h');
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

fn check_short_clusters(
    path: &[String],
    shorts: &[&str],
    accepted_shorts: &BTreeSet<char>,
    value_shorts: &BTreeSet<char>,
) -> Option<String> {
    for cluster in shorts {
        for (index, letter) in cluster.chars().enumerate() {
            if !letter.is_ascii_alphabetic() {
                if index == 0 {
                    return Some(format!(
                        "`shipyard {}` has no option `-{cluster}`",
                        path.join(" ")
                    ));
                }
                // A suffix is an attached value only after an option that
                // advertises one. Punctuation after a flag-only option is an
                // unsupported option, not a value.
                if value_shorts.contains(&cluster.chars().nth(index - 1).unwrap()) {
                    break;
                }
                return Some(format!(
                    "`shipyard {}` has an attached value on flag-only option `-{}`",
                    path.join(" "),
                    cluster
                ));
            }
            if !accepted_shorts.contains(&letter) {
                return Some(format!(
                    "`shipyard {}` has no short flag `-{letter}`",
                    path.join(" ")
                ));
            }
            if value_shorts.contains(&letter) {
                break;
            }
        }
    }
    None
}

/// Every `shipyard ...` invocation in a line, cut at shell operators and
/// inline-code boundaries.
fn invocations(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(i) = find_word(rest, "shipyard") {
        let tail = &rest[i + "shipyard".len()..];
        if !tail.chars().next().is_some_and(char::is_whitespace) {
            rest = tail;
            continue;
        }
        let mut end = tail
            .find(['`', '|', ';', '&', ')', '>', '#'])
            .unwrap_or(tail.len());
        // Inside a double-quoted phrase (`"shipyard diagnose" check`), the
        // closing quote ends the command.
        let offset = line.len() - rest.len() + i;
        if line[..offset].matches('"').count() % 2 == 1
            && let Some(quote) = tail.find('"')
        {
            end = end.min(quote);
        }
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
    let mut shorts: Vec<&str> = Vec::new();
    let mut positional_seen = false;
    let mut skip_value = false;
    for tok in &tokens {
        if skip_value {
            skip_value = false;
            continue;
        }
        if *tok == "--" {
            // Everything after a bare `--` belongs to the wrapped command.
            break;
        }
        if tok.starts_with("--") {
            if path.is_empty() && VALUE_FLAGS.contains(tok) {
                skip_value = true;
                continue;
            }
            flags.push(tok);
        } else if let Some(cluster) = tok.strip_prefix('-') {
            // A bare `-` (stdin) and a complete negative number are values;
            // anything else is an option cluster and every character of it
            // is validated below.
            let numeric =
                !cluster.is_empty() && cluster.parse::<f64>().is_ok_and(|value| value.is_finite());
            if !cluster.is_empty() && !numeric {
                shorts.push(cluster);
            }
        } else if is_placeholder(tok) {
            // A variable, quoted text, bracketed placeholder or path.
        } else if !positional_seen
            && (path.is_empty() || node.requires_subcommand || node.subcommands.contains(*tok))
            && !node.subcommands.is_empty()
        {
            // Prose punctuation after a command word is not part of it, and
            // `a/b` names alternatives, each of which must be a real command
            // (the first is followed).
            let word = tok.trim_end_matches([',', '.', ':', ';', '\'', '"', '!', '?']);
            let alternatives: Vec<&str> = word.split('/').collect();
            for alternative in &alternatives {
                if !node.subcommands.contains(*alternative)
                    && !Tree::hidden_exists(&path, alternative)
                {
                    return Some(format!(
                        "unknown subcommand `{alternative}` after `shipyard {}`",
                        path.join(" ")
                    ));
                }
            }
            path.push(alternatives[0].to_owned());
            node = tree.node(&path);
        } else {
            positional_seen = true;
        }
    }
    // Flags may be accepted by the resolved command or any ancestor (global).
    let mut accepted = node.flags.clone();
    let mut accepted_shorts = node.short_flags.clone();
    let mut value_shorts = node.value_shorts.clone();
    for depth in 0..path.len() {
        let ancestor = tree.node(&path[..depth]);
        accepted.extend(ancestor.flags);
        accepted_shorts.extend(ancestor.short_flags);
        value_shorts.extend(ancestor.value_shorts);
    }
    for flag in flags {
        let name = flag.split('=').next().unwrap_or(flag);
        let name = name.trim_end_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '-'));
        if !accepted.contains(name) {
            return Some(format!(
                "`shipyard {}` has no flag `{name}`",
                path.join(" ")
            ));
        }
    }
    if let Some(problem) = check_short_clusters(&path, &shorts, &accepted_shorts, &value_shorts) {
        return Some(problem);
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
        let rel = p
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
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
    concat!("reuse_if_", "paths_unchanged"),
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
    assert!(check(&mut tree, "shipyard ship --x").is_some());
    assert!(check(&mut tree, "shipyard ship --ab").is_some());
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
        "shipyard steward, close-superseded later",
        "shipyard milestone-x [a]",
        "shipyard milestone nope",
    ] {
        assert!(!is_allowed_invocation(not_allowed), "{not_allowed}");
    }
    assert!(check(&mut tree, "shipyard trainwreck").is_some());
}

#[cfg(unix)]
fn dangling_doc(dir: &Path) -> PathBuf {
    let dangling = dir.join("docs/dangling.md");
    std::os::unix::fs::symlink(dir.join("docs/missing-target.md"), &dangling).unwrap();
    dangling
}

/// A listed doc that does not exist: unreadable on every platform.
#[cfg(not(unix))]
fn dangling_doc(dir: &Path) -> PathBuf {
    dir.join("docs/dangling.md")
}

#[test]
fn an_unreadable_doc_is_a_problem_in_both_scans() {
    let dir = std::env::temp_dir().join(format!("shipyard-docs-unreadable-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    let files = vec![dangling_doc(&dir)];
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

#[test]
fn a_bracketed_allowlist_entry_ends_at_its_payload() {
    for allowed in ["shipyard terminal [exit 0]", "shipyard milestone [a b]"] {
        assert!(is_allowed_invocation(allowed), "{allowed}");
    }
    for not_allowed in [
        "shipyard terminal [exit 0] --unsupported",
        "shipyard terminal [exit 0] trailing words",
        "shipyard milestone [a] [b]",
        "shipyard terminal [unclosed",
        "shipyard terminal []] x",
    ] {
        assert!(!is_allowed_invocation(not_allowed), "{not_allowed}");
    }
}

#[test]
fn short_flags_are_checked_against_the_help_tree() {
    let mut tree = Tree {
        cache: BTreeMap::new(),
    };
    assert!(check(&mut tree, "shipyard ship -z").is_some());
    assert!(check(&mut tree, "shipyard ship -zq").is_some());
    assert!(check(&mut tree, "shipyard --version").is_none());
    assert!(check(&mut tree, "shipyard ship -h").is_none());
    assert!(check(&mut tree, "shipyard -V").is_none());
    // A negative number is a value, not an option.
    assert!(check(&mut tree, "shipyard ship -1").is_none());
    // Every member of a cluster is validated, not just the first.
    assert!(check(&mut tree, "shipyard ship -hz").is_some());
    assert!(check(&mut tree, "shipyard ship -zh").is_some());
    assert!(check(&mut tree, "shipyard ship -hh").is_none());
    // A suffix after a flag-only option is not an attached value.
    assert!(check(&mut tree, "shipyard ship -h5").is_some());
    assert!(check(&mut tree, "shipyard ship -h?").is_some());
    // An option that does not start with a letter is refused, not skipped.
    assert!(check(&mut tree, "shipyard ship -?").is_some());
    assert!(check(&mut tree, "shipyard ship -1z").is_some());
    assert!(check(&mut tree, "shipyard ship -_").is_some());
    // A complete number and a bare dash are values.
    assert!(check(&mut tree, "shipyard ship -1.5").is_none());
    assert!(check(&mut tree, "shipyard ship -").is_none());
    assert!(check(&mut tree, "shipyard ship -..").is_some());
    assert!(check(&mut tree, "shipyard ship -1..2").is_some());
    assert!(check(&mut tree, "shipyard ship -NaN").is_some());
    assert!(check(&mut tree, "shipyard ship -inf").is_some());
}

#[test]
fn tab_separated_invocations_are_scanned() {
    assert_eq!(
        invocations("run shipyard\ttrainwreck now"),
        ["shipyard\ttrainwreck now"]
    );
    let mut tree = Tree {
        cache: BTreeMap::new(),
    };
    for line in ["shipyard\ttrainwreck", "shipyard \tnosuch --json"] {
        let found = invocations(line);
        assert_eq!(found.len(), 1, "{line}");
        assert!(check(&mut tree, &found[0]).is_some(), "{line}");
    }
}

#[test]
fn an_unknown_subcommand_is_refused_whatever_characters_it_has() {
    let mut tree = Tree {
        cache: BTreeMap::new(),
    };
    for bad in [
        "shipyard train_wreck",
        "shipyard v2",
        "shipyard ship2",
        "shipyard 9lives",
        "shipyard runner fleet_update",
    ] {
        assert!(check(&mut tree, bad).is_some(), "{bad}");
    }
    // Placeholders and variables stand for values and are not commands.
    for ok in [
        "shipyard <command>",
        "shipyard $CMD",
        "shipyard \"x\"",
        "shipyard [options]",
    ] {
        assert!(check(&mut tree, ok).is_none(), "{ok}");
    }
}

#[test]
fn a_quoted_command_phrase_ends_at_its_closing_quote() {
    assert_eq!(
        invocations(r#"run "shipyard diagnose" check, then shipyard ship"#),
        ["shipyard diagnose", "shipyard ship"]
    );
}

#[test]
fn arguments_after_a_bare_double_dash_are_not_shipyard_options() {
    let mut tree = Tree {
        cache: BTreeMap::new(),
    };
    assert!(check(&mut tree, "shipyard run command --target t -- bash -lc 'x'").is_none());
    assert!(check(&mut tree, "shipyard run command -l").is_some());
}

/// The checker must run on every supported platform; only fixtures that need
/// Unix (symlinks) are gated, never the whole file.
#[test]
fn the_checker_is_not_disabled_on_any_platform() {
    let source = include_str!("docs_cli_examples.rs");
    let crate_level = concat!("#!", "[cfg(unix)]");
    assert!(
        !source.contains(crate_level),
        "a crate-level platform gate disables the docs check elsewhere"
    );
}
