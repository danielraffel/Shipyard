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
    token.starts_with(['$', '<', '[', '{', '(', '/', '~', '@', '%', '*'])
        || token.starts_with("./")
        || token.starts_with("../")
        || token == "."
        || token == ".."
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

/// Split an invocation into shell words: quotes group and are removed, and a
/// backslash escapes the next character outside single quotes. An unclosed
/// quote is an error, so a line this cannot read is reported rather than
/// guessed at.
fn shell_words(text: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            '\'' => {
                started = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(inner) => current.push(inner),
                        None => return Err("unclosed single quote".into()),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(inner @ ('"' | '\\' | '$' | '`')) => current.push(inner),
                            Some(inner) => {
                                current.push('\\');
                                current.push(inner);
                            }
                            None => return Err("unclosed double quote".into()),
                        },
                        Some(inner) => current.push(inner),
                        None => return Err("unclosed double quote".into()),
                    }
                }
            }
            '\\' => {
                started = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            other => {
                started = true;
                current.push(other);
            }
        }
    }
    if started {
        words.push(current);
    }
    Ok(words)
}

/// Where an invocation ends: at the first shell operator or inline-code
/// boundary that is not inside quotes. `outer_quote` is the quote character
/// of a phrase that began before the invocation, so its closing quote ends the
/// command.
fn invocation_end(tail: &str, outer_quote: Option<char>) -> usize {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut word_start = true;
    for (i, c) in tail.char_indices() {
        if escaped {
            escaped = false;
            word_start = false;
            continue;
        }
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' {
                    escaped = true;
                }
            }
            None => match c {
                '\\' => escaped = true,
                c if Some(c) == outer_quote => return i,
                '"' | '\'' => quote = Some(c),
                '`' | '|' | ';' | '&' | ')' | '>' => return i,
                '#' if word_start => return i,
                _ => {}
            },
        }
        word_start = quote.is_none() && c.is_whitespace();
    }
    tail.len()
}

/// The quote character still open at the end of `prefix`, if any.
fn open_quote(prefix: &str) -> Option<char> {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in prefix.chars() {
        if escaped {
            escaped = false;
        } else if c == '\\' && quote != Some('\'') {
            escaped = true;
        } else if quote == Some(c) {
            quote = None;
        } else if quote.is_none() && (c == '"' || c == '\'') {
            quote = Some(c);
        }
    }
    quote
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
        // Inside a double-quoted phrase (`"shipyard diagnose" check`), the
        // closing quote ends the command.
        let offset = line.len() - rest.len() + i;
        let outer_quote = open_quote(&line[..offset]);
        let end = invocation_end(tail, outer_quote);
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
    let words = match shell_words(invocation) {
        Ok(words) => words,
        Err(error) => {
            return Some(format!(
                "cannot read the invocation ({error}), so it was not checked"
            ));
        }
    };
    // An ellipsis stands for omitted text: nothing after it is checked, and
    // only the part of its own word before it is kept.
    let mut tokens: Vec<&str> = Vec::new();
    for word in words.iter().skip(1) {
        match word.find("...").or_else(|| word.find('\u{2026}')) {
            Some(0) => break,
            Some(at) => {
                tokens.push(&word[..at]);
                break;
            }
            None => tokens.push(word),
        }
    }
    let mut path: Vec<String> = Vec::new();
    let mut node = tree.node(&path);
    let mut flags: Vec<&str> = Vec::new();
    let mut shorts: Vec<&str> = Vec::new();
    let mut positional_seen = false;
    let mut skip_value = false;
    for tok in &tokens {
        if skip_value {
            skip_value = false;
            if tok.len() > 1 && tok.starts_with('-') {
                return Some(format!("option before `{tok}` is missing its value"));
            }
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
            let numeric = !cluster.is_empty() && cluster.parse::<f64>().is_ok_and(f64::is_finite);
            if !cluster.is_empty() && !numeric {
                shorts.push(cluster);
            }
        } else if is_placeholder(tok) {
            // A variable, quoted text, bracketed placeholder or path.
        } else if !positional_seen
            && (path.is_empty() || node.requires_subcommand || node.subcommands.contains(*tok))
            && !node.subcommands.is_empty()
        {
            // The token is validated exactly as written. `a/b` names
            // alternatives, each of which must be a real command (the first
            // is followed).
            let word = *tok;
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
        // A fenced shell command continued with a trailing backslash is one
        // command: its lines are joined before they are read.
        let mut pending: Option<(usize, String)> = None;
        let mut paragraph: Option<(usize, String)> = None;
        let mut candidates: Vec<(usize, String)> = Vec::new();
        for (n, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("```") {
                flush_paragraph(&rel, &mut paragraph, &mut candidates, &mut problems);
                fence = !fence;
                if let Some(joined) = pending.take() {
                    candidates.push(joined);
                }
                continue;
            }
            if fence {
                let body = line.trim_start().trim_start_matches("$ ");
                let (start, mut joined) = pending.take().unwrap_or((n, String::new()));
                joined.push_str(body.trim_end().strip_suffix('\\').unwrap_or(body));
                if body.trim_end().ends_with('\\') {
                    joined.push(' ');
                    pending = Some((start, joined));
                } else {
                    candidates.push((start, joined));
                }
            } else if line.trim().is_empty() {
                flush_paragraph(&rel, &mut paragraph, &mut candidates, &mut problems);
            } else {
                // Inline code spans may wrap across lines, so prose is read
                // a paragraph at a time.
                let (_, text) = paragraph.get_or_insert((n, String::new()));
                text.push_str(line);
                text.push(' ');
            }
        }
        flush_paragraph(&rel, &mut paragraph, &mut candidates, &mut problems);
        if let Some(joined) = pending.take() {
            candidates.push(joined);
        }
        for (n, candidate) in candidates {
            for inv in invocations(&candidate) {
                if let Some(msg) = check(&mut tree, &inv) {
                    problems.push(format!("{rel}:{}: {msg}  [{}]", n + 1, inv.trim()));
                }
            }
        }
    }
    problems
}

/// Turn a finished prose paragraph into a scan candidate. An unmatched
/// backtick that sits in a paragraph naming `shipyard` is a problem, not a
/// line to skip.
fn flush_paragraph(
    rel: &str,
    paragraph: &mut Option<(usize, String)>,
    candidates: &mut Vec<(usize, String)>,
    problems: &mut Vec<String>,
) {
    let Some((start, text)) = paragraph.take() else {
        return;
    };
    let (code, unclosed) = inline_code(&text);
    if unclosed && find_word(&text, "shipyard").is_some() {
        problems.push(format!(
            "{rel}:{}: unclosed inline code span, so it was not checked",
            start + 1
        ));
    }
    candidates.push((start, code));
}

/// Inline code spans of a prose paragraph: a run of N backticks opens a span
/// that the next run of exactly N backticks closes. The flag is true when a
/// run never found its closer.
fn inline_spans(text: &str) -> (Vec<String>, bool) {
    let chars: Vec<char> = text.chars().collect();
    let mut spans = Vec::new();
    let mut unclosed = false;
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '`' {
            i += 1;
            continue;
        }
        let open = i;
        while i < chars.len() && chars[i] == '`' {
            i += 1;
        }
        let width = i - open;
        let mut j = i;
        let mut close = None;
        while j < chars.len() {
            if chars[j] == '`' {
                let run = j;
                while j < chars.len() && chars[j] == '`' {
                    j += 1;
                }
                if j - run == width {
                    close = Some(run);
                    break;
                }
            } else {
                j += 1;
            }
        }
        let Some(close) = close else {
            unclosed = true;
            break;
        };
        spans.push(chars[i..close].iter().collect());
        i = close + width;
    }
    (spans, unclosed)
}

fn inline_code(text: &str) -> (String, bool) {
    let (spans, unclosed) = inline_spans(text);
    (spans.join(" ` "), unclosed)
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
    for ok in ["shipyard <command>", "shipyard $CMD", "shipyard [options]"] {
        assert!(check(&mut tree, ok).is_none(), "{ok}");
    }
    // A quoted word in command position is still a command word.
    assert!(check(&mut tree, "shipyard \"x\"").is_some());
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

#[test]
fn quoted_options_and_subcommands_are_checked_after_unquoting() {
    let mut tree = Tree {
        cache: BTreeMap::new(),
    };
    for bad in [
        "shipyard ship '--unsupported'",
        "shipyard ship \"--unsupported\"",
        "shipyard 'unknown-command'",
        "shipyard \"unknown-command\" --json",
        "shipyard ship --un\"sup\"ported",
        "shipyard ship \"unclosed",
        "shipyard ship 'unclosed",
    ] {
        assert!(check(&mut tree, bad).is_some(), "{bad}");
    }
    for ok in [
        "shipyard ship '--json'",
        "shipyard ship --pr \"$PR\"",
        "shipyard 'ship' --json",
        "shipyard run command --target t -- bash -lc 'x --y'",
    ] {
        assert!(check(&mut tree, ok).is_none(), "{ok}");
    }
}

#[test]
fn shell_delimiters_inside_quotes_do_not_end_an_invocation() {
    let found = invocations("shipyard ship --message \"#\" --unsupported");
    assert_eq!(found, ["shipyard ship --message \"#\" --unsupported"]);
    let mut tree = Tree {
        cache: BTreeMap::new(),
    };
    assert!(check(&mut tree, &found[0]).is_some());
    for line in [
        "shipyard ship --message 'a|b;c' --unsupported",
        "shipyard ship --message \"a && b\" --unsupported",
    ] {
        let found = invocations(line);
        assert_eq!(found.len(), 1, "{line}");
        assert!(found[0].ends_with("--unsupported"), "{line}: {found:?}");
    }
    // Unquoted operators and comments still end the command.
    assert_eq!(
        invocations("shipyard ship --json | jq ."),
        ["shipyard ship --json "]
    );
    assert_eq!(
        invocations("shipyard ship --json # --unsupported"),
        ["shipyard ship --json "]
    );
}

#[test]
fn a_root_option_value_cannot_be_another_option() {
    let mut tree = Tree {
        cache: BTreeMap::new(),
    };
    assert!(check(&mut tree, "shipyard --mode --unsupported").is_some());
    assert!(check(&mut tree, "shipyard --mode isolated runner capacity --json").is_none());
}

#[test]
fn command_and_option_tokens_are_validated_exactly_as_written() {
    let mut tree = Tree {
        cache: BTreeMap::new(),
    };
    for bad in [
        "shipyard ship?",
        "shipyard ship.",
        "shipyard ship,",
        "shipyard ship --json?",
        "shipyard ship --json.",
        "shipyard !unknown",
        "shipyard _unknown",
        "shipyard #unknown",
        "shipyard runner _unknown",
    ] {
        assert!(check(&mut tree, bad).is_some(), "{bad}");
    }
    for ok in [
        "shipyard ship --json",
        "shipyard ship <pr>",
        "shipyard ship $PR",
        "shipyard ship ./path",
        "shipyard ship ~/x",
        "shipyard ship [options]",
    ] {
        assert!(check(&mut tree, ok).is_none(), "{ok}");
    }
}

fn scan_fixture(name: &str, body: &str) -> Vec<String> {
    let dir = std::env::temp_dir().join(format!("shipyard-docs-{name}-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("commands")).unwrap();
    let doc = dir.join("commands/x.md");
    std::fs::write(&doc, body).unwrap();
    let problems = scan(&dir, &[doc]);
    std::fs::remove_dir_all(&dir).ok();
    problems
}

#[test]
fn a_backslash_continued_command_is_read_as_one_command() {
    let bad = scan_fixture(
        "cont-bad",
        "```bash\nshipyard ship \\\n  --unsupported\n```\n",
    );
    assert_eq!(bad.len(), 1, "{bad:?}");
    let bad = scan_fixture(
        "cont-chain",
        "```bash\n$ shipyard run \\\n  --json \\\n  --nosuch\n```\n",
    );
    assert_eq!(bad.len(), 1, "{bad:?}");
    let good = scan_fixture("cont-good", "```bash\nshipyard ship \\\n  --json\n```\n");
    assert!(good.is_empty(), "{good:?}");
    // A continuation left open at the closing fence is still scanned.
    let open = scan_fixture("cont-open", "```bash\nshipyard ship --nosuch \\\n```\n");
    assert_eq!(open.len(), 1, "{open:?}");
}

#[test]
fn an_unclosed_inline_code_span_is_reported() {
    let problems = scan_fixture("unclosed", "Run `shipyard nosuch --x for the thing.\n");
    assert!(
        problems.iter().any(|p| p.contains("unclosed inline code")),
        "{problems:?}"
    );
    let fine = scan_fixture("closed", "Run `shipyard ship --json` and `shipyard run`.\n");
    assert!(fine.is_empty(), "{fine:?}");
}

#[test]
fn an_inline_code_span_wrapped_across_lines_is_scanned() {
    let bad = scan_fixture("wrap-bad", "Run `shipyard nosuch\n--json` now.\n");
    assert_eq!(bad.len(), 1, "{bad:?}");
    let good = scan_fixture("wrap-good", "Run `shipyard ship\n--json` now.\n");
    assert!(good.is_empty(), "{good:?}");
}

#[test]
fn a_command_quoted_inside_another_command_ends_at_its_closing_quote() {
    let found = invocations("git config --add helper '!shipyard auth git-credential'");
    assert_eq!(found, ["shipyard auth git-credential"]);
    let mut tree = Tree {
        cache: BTreeMap::new(),
    };
    assert!(check(&mut tree, &found[0]).is_none());
}

#[test]
fn a_multi_backtick_span_is_one_span() {
    let fine = scan_fixture(
        "multi",
        "- fence marker (```` ``` ````) and `shipyard ship --json`.\n",
    );
    assert!(fine.is_empty(), "{fine:?}");
    let (spans, unclosed) = inline_spans("a ``x ` y`` b `z`");
    assert_eq!(spans, ["x ` y", "z"]);
    assert!(!unclosed);
}
