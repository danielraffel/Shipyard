//! The two outside reads: GitHub through Shipyard's App client, and OSV.

use std::time::Duration;

use serde_json::Value;

use crate::cloud::GitHubActions;

const GITHUB_API: &str = "https://api.github.com/";
const OSV_QUERY: &str = "https://api.osv.dev/v1/query";
const READ_TIMEOUT: Duration = Duration::from_mins(1);
const OSV_TIMEOUT: Duration = Duration::from_secs(30);
const OSV_MAX_BODY: u64 = 16 * 1024 * 1024;

/// One GitHub response.
#[derive(Clone, Debug, Default)]
pub struct Page {
    /// Response body.
    pub body: String,
    /// API path of the next page, from the `Link` header.
    pub next: Option<String>,
}

/// A read that produced no usable answer.
#[derive(Clone, Debug)]
pub struct ReadError {
    /// HTTP status, when GitHub answered.
    pub status: Option<u16>,
    /// GitHub's message or the transport failure.
    pub message: String,
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(status) => write!(formatter, "HTTP {status}: {}", self.message),
            None => formatter.write_str(&self.message),
        }
    }
}

/// Read one GitHub API path.
pub trait GitHubRead {
    /// `raw` asks for a file's contents rather than its JSON description.
    ///
    /// # Errors
    ///
    /// Any response that is not a success.
    fn get(&self, path: &str, raw: bool) -> Result<Page, ReadError>;
}

/// Post one OSV query.
pub trait OsvQuery {
    /// # Errors
    ///
    /// Any transport, status or parse failure.
    fn query(&self, body: &Value) -> Result<Value, String>;
}

/// `gh api -i` through the configured App credential.
pub struct GhReader {
    /// Client already scoped to the repository being read.
    pub actions: GitHubActions,
}

impl GitHubRead for GhReader {
    fn get(&self, path: &str, raw: bool) -> Result<Page, ReadError> {
        let args = github_read_args(path, raw);
        let transport = |message: String| ReadError {
            status: None,
            message,
        };
        let output = self
            .actions
            .run_gh_with_timeout_output(&args, READ_TIMEOUT)
            .map_err(|error| transport(error.to_string()))?;
        let failure = (!output.success()).then(|| output.command_error(&args).to_string());
        parse_response(&String::from_utf8_lossy(output.stdout()), failure)
    }
}

pub(super) fn github_read_args(path: &str, raw: bool) -> Vec<String> {
    let mut args = vec!["api".to_owned(), "-i".to_owned()];
    if raw {
        args.push("-H".to_owned());
        args.push("Accept: application/vnd.github.raw+json".to_owned());
    }
    args.push(path.to_owned());
    args
}

/// Split `gh api -i` output into status, `Link` and body. `failure` is the
/// command's error text when it exited non-zero.
pub(crate) fn parse_response(raw: &str, failure: Option<String>) -> Result<Page, ReadError> {
    let (head, body) = raw
        .split_once("\r\n\r\n")
        .or_else(|| raw.split_once("\n\n"))
        .unwrap_or((raw, ""));
    let status = head
        .lines()
        .next()
        .filter(|line| line.starts_with("HTTP/"))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok());
    if failure.is_some() || !status.is_some_and(|code| (200..300).contains(&code)) {
        let message = serde_json::from_str::<Value>(body.trim())
            .ok()
            .and_then(|value| value.get("message")?.as_str().map(str::to_owned))
            .or(failure)
            .unwrap_or_else(|| "response had no HTTP status line".to_owned());
        return Err(ReadError { status, message });
    }
    let next = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("link"))
        .and_then(|(_, value)| next_link(value));
    let next = match next {
        None => None,
        // Only the API host may receive the token.
        Some(url) => Some(
            url.strip_prefix(GITHUB_API)
                .ok_or_else(|| ReadError {
                    status,
                    message: "next page link does not point at the GitHub API".to_owned(),
                })?
                .to_owned(),
        ),
    };
    Ok(Page {
        body: body.to_owned(),
        next,
    })
}

fn next_link(header: &str) -> Option<&str> {
    header.split(", ").find_map(|part| {
        let (url, rel) = part.split_once(';')?;
        rel.contains("rel=\"next\"")
            .then(|| url.trim().trim_start_matches('<').trim_end_matches('>'))
    })
}

/// OSV over HTTPS. Sends only the query body.
pub struct OsvHttp;

impl OsvQuery for OsvHttp {
    fn query(&self, body: &Value) -> Result<Value, String> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(OSV_TIMEOUT))
            .user_agent("shipyard")
            .build()
            .into();
        let mut response = agent
            .post(OSV_QUERY)
            .header("Content-Type", "application/json")
            .send(body.to_string())
            .map_err(|error| error.to_string())?;
        let text = response
            .body_mut()
            .with_config()
            .limit(OSV_MAX_BODY)
            .read_to_string()
            .map_err(|error| error.to_string())?;
        serde_json::from_str(&text).map_err(|error| error.to_string())
    }
}
