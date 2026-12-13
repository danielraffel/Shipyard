//! Which `gh` argument vectors an in-process read may answer.
//!
//! The classifier is deliberately narrow. It accepts only the exact shapes the
//! steward's read paths build, and only when every argument is understood.
//! Anything else, including every flag that could make `gh` write or send a
//! body to a REST endpoint, is declined and runs through `gh` unchanged.

use serde_json::{Map, Value};

use super::jq::Program;
use super::pr_view::PrField;

/// One read an in-process client can answer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ReadRequest {
    /// `gh api repos/OWNER/REPO/...`: a REST `GET`.
    Rest {
        /// Endpoint path and query, without a leading slash.
        path: String,
    },
    /// `gh api [--paginate [--slurp]] [--jq FILTER] repos/OWNER/REPO/...`: a
    /// REST `GET` whose pages are followed, joined or filtered in process.
    RestShaped {
        /// Endpoint path and query, without a leading slash.
        path: String,
        /// Follow `Link: rel="next"` as `gh --paginate` does.
        paginate: bool,
        /// Wrap the pages' bodies in one array (`--slurp`).
        slurp: bool,
        /// Filter applied to each page (`--jq`), with its source for logs.
        jq: Option<Program>,
    },
    /// `gh api graphql -f query=... [-f|-F name=value]...`: a read query.
    Graphql {
        /// Query document.
        query: String,
        /// Variables, typed the way `gh` types them.
        variables: Map<String, Value>,
    },
    /// `gh pr view N --repo OWNER/REPO --json FIELDS`.
    PrView {
        /// Pull-request number.
        number: u64,
        /// Requested fields, in request order.
        fields: Vec<PrField>,
    },
}

/// A classified read and the exact repository whose App installation must
/// answer it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ClassifiedRead {
    pub(crate) request: ReadRequest,
    pub(crate) repo: String,
}

/// Classify `args`. `scope_repo` is the repository the caller scoped its
/// client to (`GH_REPO` for the wrapper); a read whose own repository
/// disagrees with it is declined rather than guessed.
pub(crate) fn classify(args: &[String], scope_repo: Option<&str>) -> Option<ClassifiedRead> {
    classify_with(args, scope_repo, Program::parse_allowed)
}

/// Whether argv is a read-only GitHub request, independent of repository scope.
pub(crate) fn is_read_only(args: &[String]) -> bool {
    match args.first().map(String::as_str) {
        Some("pr") => {
            args.get(1).map(String::as_str) == Some("view") && args.iter().any(|a| a == "--json")
        }
        Some("api") if args.get(1).map(String::as_str) == Some("graphql") => {
            let query = args
                .iter()
                .find_map(|arg| arg.strip_prefix("query="))
                .or_else(|| {
                    args.windows(2)
                        .find(|pair| {
                            matches!(pair[0].as_str(), "-f" | "-F" | "--field" | "--raw-field")
                        })
                        .and_then(|pair| pair[1].strip_prefix("query="))
                })
                .or_else(|| {
                    args.iter().find_map(|arg| {
                        attached_field_value(arg).and_then(|v| v.strip_prefix("query="))
                    })
                });
            query.is_some_and(|query| !query.to_ascii_lowercase().contains("mutation"))
        }
        Some("api") => !args.iter().any(|arg| {
            matches!(
                arg.as_str(),
                "-X" | "--method" | "-f" | "--raw-field" | "-F" | "--field" | "--input"
            ) || is_attached_write_flag(arg)
        }),
        _ => false,
    }
}

/// The value of a field flag written in one argument (`--field=k=v`,
/// `--raw-field=k=v`, `-fk=v`, `-Fk=v`).
fn attached_field_value(arg: &str) -> Option<&str> {
    ["--field=", "--raw-field="]
        .iter()
        .find_map(|flag| arg.strip_prefix(flag))
        .or_else(|| {
            arg.strip_prefix("-f")
                .or_else(|| arg.strip_prefix("-F"))
                .filter(|value| !value.is_empty() && !value.starts_with('-'))
        })
}

/// A method, field or body flag with its value attached (`--method=POST`,
/// `-XPOST`, `--input=file`, `-fk=v`): the wrapper executes these as writes.
fn is_attached_write_flag(arg: &str) -> bool {
    arg.starts_with("--method=")
        || arg.starts_with("--input=")
        || attached_field_value(arg).is_some()
        || arg
            .strip_prefix("-X")
            .is_some_and(|value| !value.is_empty())
}

/// [`classify`] with its own rule for which `--jq` filters may be parsed.
pub(crate) fn classify_with(
    args: &[String],
    scope_repo: Option<&str>,
    parse_filter: fn(&str) -> Option<Program>,
) -> Option<ClassifiedRead> {
    let first = args.first()?.as_str();
    let classified = match first {
        "api" if args.get(1).map(String::as_str) == Some("graphql") => {
            let request = classify_graphql(&args[2..])?;
            ClassifiedRead {
                request,
                repo: exact_slug(scope_repo?)?,
            }
        }
        "api" => classify_rest(args, parse_filter)?,
        "pr" => classify_pr_view(args)?,
        _ => return None,
    };
    if let Some(scope) = scope_repo
        && !scope.eq_ignore_ascii_case(&classified.repo)
    {
        return None;
    }
    Some(classified)
}

fn classify_rest(
    args: &[String],
    parse_filter: fn(&str) -> Option<Program>,
) -> Option<ClassifiedRead> {
    // `api ENDPOINT`, optionally with `--paginate`, `--slurp` and `--jq` in
    // any order. Any other flag (`-X`, `-f`, `--input`, `-H`, ...) changes
    // the method, the body or the output and is declined.
    let mut endpoint = None;
    let mut paginate = false;
    let mut slurp = false;
    let mut jq = None;
    let mut iter = args[1..].iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--paginate" if !paginate => paginate = true,
            "--slurp" if !slurp => slurp = true,
            "--jq" | "-q" if jq.is_none() => jq = Some(iter.next()?),
            flag if flag.starts_with('-') => return None,
            _ if endpoint.replace(arg).is_some() => return None,
            _ => {}
        }
    }
    let endpoint = endpoint?;
    // The shaped forms whose output is proven against `gh`: a filter on one
    // page, a filter on every page, or every page's body as one array. A bare
    // `--paginate` (gh splices the pages itself) and `--slurp` without
    // `--paginate` stay with `gh`.
    let shaped = match (paginate, slurp, jq.is_some()) {
        (false, false, false) => false,
        (_, false, true) | (true, true, false) => true,
        _ => return None,
    };
    let jq = match jq {
        Some(source) => Some(parse_filter(source)?),
        None => None,
    };
    let path = endpoint.strip_prefix('/').unwrap_or(endpoint);
    if path.is_empty()
        || path.starts_with('-')
        || path
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '#' | '{' | '}' | '\\'))
    {
        return None;
    }
    let route = path.split('?').next().unwrap_or_default();
    let segments = route.split('/').collect::<Vec<_>>();
    let ["repos", owner, name, ..] = segments.as_slice() else {
        return None;
    };
    if segments
        .iter()
        .any(|segment| matches!(*segment, "" | "." | ".."))
    {
        return None;
    }
    let repo = exact_slug(&format!("{owner}/{name}"))?;
    let path = path.to_owned();
    let request = if shaped {
        ReadRequest::RestShaped {
            path,
            paginate,
            slurp,
            jq,
        }
    } else {
        ReadRequest::Rest { path }
    };
    Some(ClassifiedRead { request, repo })
}

fn classify_graphql(rest: &[String]) -> Option<ReadRequest> {
    let mut query = None;
    let mut variables = Map::new();
    let mut iter = rest.iter();
    while let Some(flag) = iter.next() {
        let raw = match flag.as_str() {
            "-f" | "--raw-field" => true,
            "-F" | "--field" => false,
            _ => return None,
        };
        let (key, value) = iter.next()?.split_once('=')?;
        if !is_variable_name(key) {
            return None;
        }
        let value = if raw {
            Value::String(value.to_owned())
        } else {
            typed_field(value)?
        };
        if key == "query" {
            let Value::String(text) = value else {
                return None;
            };
            if query.replace(text).is_some() {
                return None;
            }
        } else if key == "operationName" || variables.insert(key.to_owned(), value).is_some() {
            return None;
        }
    }
    let query = query?;
    is_read_only_query(&query).then_some(ReadRequest::Graphql { query, variables })
}

/// `gh api -F` value typing: `true`, `false`, `null` and integers become
/// JSON literals; a leading `@` reads a file, which this client never does.
fn typed_field(value: &str) -> Option<Value> {
    // `gh` fills `{owner}`/`{repo}`/`{branch}` placeholders in `-F` values
    // from the checkout; this client has none to fill them from.
    if value.starts_with('@') || value.contains('{') {
        return None;
    }
    Some(match value {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        "null" => Value::Null,
        _ => value
            .parse::<i64>()
            .ok()
            // Go's strconv.Atoi and Rust's parser accept the same text: an
            // optional sign, then decimal digits.
            .map_or_else(|| Value::String(value.to_owned()), Value::from),
    })
}

fn is_variable_name(key: &str) -> bool {
    let mut chars = key.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// A query document that cannot write: it opens with `query` or a bare
/// selection set, and names no `mutation` or `subscription` anywhere.
pub(crate) fn is_read_only_query(query: &str) -> bool {
    let trimmed = query.trim_start();
    let opens_as_read = trimmed.starts_with('{')
        || trimmed.strip_prefix("query").is_some_and(|rest| {
            rest.starts_with(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
        });
    let words = query
        .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
        .collect::<Vec<_>>();
    opens_as_read
        && !words
            .iter()
            .any(|word| matches!(*word, "mutation" | "subscription"))
}

fn classify_pr_view(args: &[String]) -> Option<ClassifiedRead> {
    if args.get(1).map(String::as_str) != Some("view") {
        return None;
    }
    let number = args.get(2)?;
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let number = number.parse::<u64>().ok().filter(|number| *number > 0)?;
    let mut repo = None;
    let mut fields = None;
    let mut iter = args[3..].iter();
    while let Some(flag) = iter.next() {
        let value = iter.next()?;
        let slot = match flag.as_str() {
            "--repo" | "-R" => &mut repo,
            "--json" => &mut fields,
            _ => return None,
        };
        if slot.replace(value.clone()).is_some() {
            return None;
        }
    }
    let repo = exact_slug(&repo?)?;
    let mut parsed = Vec::new();
    for name in fields?.split(',') {
        let field = PrField::parse(name)?;
        if parsed.contains(&field) {
            return None;
        }
        parsed.push(field);
    }
    if parsed.is_empty() {
        return None;
    }
    Some(ClassifiedRead {
        request: ReadRequest::PrView {
            number,
            fields: parsed,
        },
        repo,
    })
}

/// `OWNER/REPO` exactly as GitHub spells a repository, or `None`.
pub(crate) fn exact_slug(slug: &str) -> Option<String> {
    let (owner, name) = slug.split_once('/')?;
    let owner_ok = (1..=39).contains(&owner.len())
        && owner
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && owner
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    let name_ok = !matches!(name, "" | "." | "..")
        && name.len() <= 100
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    (owner_ok && name_ok).then(|| slug.to_owned())
}
