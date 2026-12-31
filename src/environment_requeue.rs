//! Decide whether one same-head re-enqueue is safe after an *environment*
//! ejection.
//!
//! ## The problem this answers
//!
//! Under `ALLGREEN` grouping a head the queue ejected for `failed_checks` is
//! refused a same-head re-enqueue: re-entering the queue with the head that
//! broke a batch breaks the next batch too, and takes its batch-mates with it
//! ([`crate::pr_queue_state::same_head_requeue_cascades`]). That is right when
//! the head, or a flaky test, broke the batch. It is wrong when the batch died
//! because the network did: a package relay answered 403, a download host
//! did not resolve, an upload connection was reset. The head is as good as it
//! was, and the only way back into the queue was to push a new head and pay a
//! whole required-gate cycle for a commit that changes nothing.
//!
//! ## What counts as an environment failure
//!
//! Positive evidence only, never absence. Every failing **required** check on
//! the ejecting merge-group commit must be a GitHub Actions job whose every
//! failing step printed an [`ENVIRONMENT_SIGNATURES`] line within
//! [`FAILURE_PROXIMITY_LINES`] output lines of that step's first `##[error]`.
//! One required failure without that evidence refuses the whole verdict, and
//! so does anything that could not be read.
//!
//! Three details carry the safety:
//!
//! * **Output, not script.** A `run:` step's log opens with a
//!   `##[group]Run …` block that echoes the step's own script, and a script can
//!   contain the signature: Pulp's `Install visual-analysis Python
//!   dependencies` step carries a comment quoting `Tunnel connection failed:
//!   403 Forbidden`. Lines inside that echo are never read as output.
//! * **The failing step, located by the API.** A `continue-on-error` or
//!   `if: always()` step can print its own `##[error]` after the real one, so
//!   "the first `##[error]` in the log" is not the failing step. The step is
//!   taken from the jobs API (`conclusion == failure`) and its output from the
//!   first `Run` segment that starts at or after the step's `started_at`,
//!   through the first `##[error]` in or after it.
//! * **Near the failure.** A long `Build` step can print a retried, recovered
//!   network warning and then fail to compile. Only the tail before the error
//!   is read, so a signature thousands of lines earlier explains nothing.
//!
//! ## Bounded
//!
//! A repository's own content can produce a signature (a head that points a
//! download at a host that does not exist). So the allowance is one
//! re-enqueue per head: [`crate::pr_queue_state::PrQueueReport::ejections_of_current_head`]
//! must be exactly one, over a timeline window that reached the start of
//! history. A head the queue ejected twice has had its retry, and the
//! ordinary refusal applies. The worst a wrong allowance can cost is the one
//! batch the retry joins.
//!
//! ## Not the head's fault
//!
//! When no network or interruption signature explains the ejection, a head
//! the queue ejected **once** still gets one retry when every failing required
//! check is positively attributed away from it ([`FailureAttribution`]): the
//! check ended in a runner conclusion ([`INFRA_CONCLUSIONS`]) or its
//! annotations say the runner was lost ([`RUNNER_LOST_ANNOTATIONS`]); or the
//! same check is failing on the base branch tip too; or the same check passed
//! on the pull request's own head. A check that passed on the base tip, failed
//! on the merge group and did not pass on the head is the head's fault, and a
//! check none of those reads can place is unknown; either refuses. This is the
//! [`RequeueClass::NotHeadCaused`] allowance: one per head, counted like a
//! network retry, so a head ejected twice is left for repair.
//!
//! ## Opt-in
//!
//! Off unless the repository sets `queue.environment_requeue.enabled = true`
//! in its Shipyard config. Which failures the network can cause and a diff
//! cannot is a property of the repository's CI, and a repository whose CI
//! fetches from hosts its own content names should not inherit the allowance
//! silently.

use serde::Serialize;
use serde_json::Value;

use crate::pr_queue_state::{PrQueueReport, PrQueueState};

/// Shipyard config key that opts a repository in.
pub const CONFIG_KEY: &str = "queue.environment_requeue.enabled";

/// Transport failures that say the network, not the caller, failed.
///
/// Shared with [`crate::classify`], whose SSH/infra classifier matches the
/// same spellings on a validation leg's stderr. Case-sensitive: these are the
/// exact spellings libc, OpenSSH and curl print.
pub const NETWORK_TRANSPORT_MARKERS: [&str; 4] = [
    "Could not resolve host",
    "Network is unreachable",
    "No route to host",
    "Connection reset by peer",
];

/// Job-log lines that prove a step failed on the network.
///
/// [`NETWORK_TRANSPORT_MARKERS`] plus the spellings package managers and
/// download tools use: Node (`ENOTFOUND`, `EAI_AGAIN`, `ECONNRESET`,
/// `getaddrinfo`), pip through a proxy (`Tunnel connection failed`), curl
/// (`curl: (6)` could not resolve, `curl: (56)` receive failure,
/// `Proxy CONNECT aborted`), and glibc's resolver.
///
/// Deliberately **not** the fleet-read `TRANSIENT_MARKERS`
/// (`app::fleet_status_cmd::readability`): `timeout`, `timed out`,
/// `rate limit` and `server error` are words a test log prints when the head
/// is at fault, and `Connection refused` / `Connection timed out` are what a
/// test prints when a server the head broke never came up.
pub const ENVIRONMENT_SIGNATURES: [&str; 13] = [
    NETWORK_TRANSPORT_MARKERS[0],
    NETWORK_TRANSPORT_MARKERS[1],
    NETWORK_TRANSPORT_MARKERS[2],
    NETWORK_TRANSPORT_MARKERS[3],
    "ENOTFOUND",
    "getaddrinfo",
    "EAI_AGAIN",
    "Tunnel connection failed",
    "Proxy CONNECT aborted",
    "Temporary failure in name resolution",
    "ECONNRESET",
    "curl: (6)",
    "curl: (56)",
];

/// Failing-step lines that say the job was interrupted after its work was
/// done, not that the work failed. An artifact upload that stalls after a
/// green test step reads red and ejects the batch; the head is as good as it
/// was.
pub const INTERRUPTION_SIGNATURES: [&str; 1] = ["Upload progress stalled"];

/// The error of an upload step whose file an earlier step should have made.
const NOTHING_TO_UPLOAD: &str = "##[error]No files were found with the provided path:";

/// Failing-step lines that name an infrastructure failure, read only under
/// the steward's retry discipline ([`assess_with`] `infra_only`): GitHub's own
/// step-timeout line, an HTTP 5xx or rate-limit answer from a download, and
/// the runner's own shutdown lines. Exact spellings from real merge-group
/// logs (Generous-Corp/pulp, 2026-11-03..09), never the bare words `timeout`
/// or `500`, which a test prints when the head is at fault. A test-level
/// timeout (ctest `***Timeout`) is deliberately absent: a head can introduce
/// a hang that only the merged tree exercises. Because a step timeout or an
/// HTTP error line can come from the head too, a hit clears the head only
/// when the same check passed on the head itself. A step or job timeout
/// (`has timed out after`, a `cancelled` job) still gets its one retry
/// deliberately: it is far more often a stalled bootstrap or runner than a
/// merged-tree-only hang, and the retry is bounded to one per head.
pub const INFRA_STEP_SIGNATURES: [&str; 16] = [
    "has timed out after",
    "HTTP Error 403: rate limit exceeded",
    "API rate limit exceeded",
    "HTTP Error 500",
    "HTTP Error 502",
    "HTTP Error 503",
    "HTTP Error 504",
    "The requested URL returned error: 500",
    "The requested URL returned error: 502",
    "The requested URL returned error: 503",
    "The requested URL returned error: 504",
    "502 Bad Gateway",
    "503 Service Unavailable",
    // CMake's file(DOWNLOAD) and FetchContent, when paired with an explicit
    // transient HTTP status in the same diagnostic. This error also covers 404s,
    // so it cannot qualify by itself.
    "HTTP response code said error",
    "The runner has received a shutdown signal",
    "lost communication with the server",
];

const CMAKE_DOWNLOAD_FAILURE: &str = "file DOWNLOAD cannot compute hash on failed download";

/// A required job cancelled before any runner took it is starved only after
/// it waited this long. A shorter no-runner cancel is a superseding push or a
/// concurrency-group cancel, which says nothing about capacity.
pub const STARVATION_MIN_WAIT_MINUTES: i64 = 10;

/// Check-run annotation text that marks a cancelled job as superseded by a
/// concurrency group, not starved: GitHub cancels a waiting job when a
/// higher-priority run for the same group arrives, and that job also never
/// had a runner. Seen on Generous-Corp/pulp runs 37890997376 and 37891885987,
/// whose macos jobs waited 11.6 and 16.5 minutes before the supersede.
pub const SUPERSEDED_ANNOTATIONS: [&str; 1] = ["higher priority waiting request"];

/// Same-head re-enqueues an interruption allows, counting every ejection of
/// the head. An environment (network) failure allows one.
pub const INTERRUPTION_REARM_LIMIT: u32 = 2;

/// Output lines before (and including) a failing step's first `##[error]`
/// that may carry the signature.
pub const FAILURE_PROXIMITY_LINES: usize = 60;

/// Check-run conclusions a runner produces, not a diff: the job ran out of
/// time, never started, or GitHub gave up on it. `cancelled` is deliberately
/// absent: a short or superseded cancel says nothing on its own (see
/// [`starved_job`]), so a cancelled check is placed by comparison instead.
pub const INFRA_CONCLUSIONS: [&str; 3] = ["timed_out", "startup_failure", "stale"];

/// Check-run annotation text GitHub writes when the runner, not the job,
/// failed: a hosted or self-hosted runner that went away mid-job.
pub const RUNNER_LOST_ANNOTATIONS: [&str; 3] = [
    "The runner has received a shutdown signal",
    "lost communication with the server",
    "The hosted runner encountered an error",
];

/// Conclusions that count as the base tip failing the same check.
const FAILING_CONCLUSIONS: [&str; 4] = ["failure", "timed_out", "startup_failure", "error"];

const RUN_GROUP: &str = "##[group]Run ";
const END_GROUP: &str = "##[endgroup]";
const ERROR: &str = "##[error]";

/// One signature line found in a failing step's output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SignatureHit {
    /// The [`ENVIRONMENT_SIGNATURES`] entry that matched.
    pub signature: String,
    /// The output line it matched, timestamp stripped, trimmed to 240 chars.
    pub line: String,
}

/// What one failing step's log says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "reading", rename_all = "snake_case")]
pub enum StepReading {
    /// An environment signature near the step's failure.
    Environment(SignatureHit),
    /// An interruption: an [`INTERRUPTION_SIGNATURES`] line at the step's
    /// failure, or a required job starved of a runner.
    Interruption(SignatureHit),
    /// The step's output was found and carries no signature near its failure.
    NoSignature,
    /// No `Run` segment with an `##[error]` starts at or after the step's
    /// `started_at` (a runner-generated step, or a log that is not this job's).
    NotLocated,
}

/// Split a job log line into its `YYYY-MM-DDTHH:MM:SS` prefix and the text.
fn split_timestamp(raw: &str) -> (Option<&str>, &str) {
    let raw = raw.trim_start_matches('\u{feff}');
    let bytes = raw.as_bytes();
    let looks_stamped = bytes.len() >= 20
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':';
    if !looks_stamped {
        return (None, raw);
    }
    let Some(end) = raw.find('Z') else {
        return (None, raw);
    };
    let text = raw[end + 1..].strip_prefix(' ').unwrap_or(&raw[end + 1..]);
    (Some(&raw[..19]), text)
}

struct Segment<'a> {
    started: Option<&'a str>,
    output: Vec<&'a str>,
    has_error: bool,
}

/// The log's `Run` segments: each `##[group]Run` header with the output that
/// follows its closing `##[endgroup]`, script echo excluded.
fn segments(log: &str) -> Vec<Segment<'_>> {
    let mut segments: Vec<Segment<'_>> = Vec::new();
    let mut in_echo = false;
    for raw in log.lines() {
        let (stamp, text) = split_timestamp(raw);
        if text.starts_with(RUN_GROUP) {
            segments.push(Segment {
                started: stamp,
                output: Vec::new(),
                has_error: false,
            });
            in_echo = true;
            continue;
        }
        let Some(current) = segments.last_mut() else {
            continue;
        };
        if in_echo {
            if text.starts_with(END_GROUP) {
                in_echo = false;
            }
            continue;
        }
        if text.starts_with(ERROR) {
            current.has_error = true;
        }
        current.output.push(text);
    }
    segments
}

/// The output of the step that started at `started_at` (the jobs API's
/// `steps[].started_at`), through its first `##[error]` line. `None` when no
/// segment at or after `started_at` carries an error.
#[must_use]
pub fn failing_step_output<'a>(log: &'a str, started_at: &str) -> Option<Vec<&'a str>> {
    let started_at = started_at.get(..19)?;
    let mut output = Vec::new();
    for segment in segments(log) {
        if segment.started.is_none_or(|stamp| stamp < started_at) {
            continue;
        }
        if segment.has_error {
            let error = segment
                .output
                .iter()
                .position(|line| line.starts_with(ERROR))
                .unwrap_or(segment.output.len().saturating_sub(1));
            output.extend_from_slice(&segment.output[..=error]);
            return Some(output);
        }
        output.extend(segment.output);
    }
    None
}

/// The first signature in the last [`FAILURE_PROXIMITY_LINES`] lines of
/// `output`, searching from the failure backwards.
#[must_use]
pub fn signature_near_failure(output: &[&str]) -> Option<SignatureHit> {
    let tail = &output[output.len().saturating_sub(FAILURE_PROXIMITY_LINES)..];
    tail.iter().rev().find_map(|line| {
        ENVIRONMENT_SIGNATURES
            .iter()
            .find(|signature| line.contains(**signature))
            .map(|signature| SignatureHit {
                signature: (*signature).to_owned(),
                line: line.trim().chars().take(240).collect(),
            })
    })
}

/// Read one failing step out of its job's log.
#[must_use]
pub fn read_failing_step(log: &str, started_at: &str) -> StepReading {
    match failing_step_output(log, started_at) {
        None => StepReading::NotLocated,
        Some(output) => signature_near_failure(&output).map_or_else(
            || {
                interruption_at_failure(&output)
                    .map_or(StepReading::NoSignature, StepReading::Interruption)
            },
            StepReading::Environment,
        ),
    }
}

/// The first [`INFRA_STEP_SIGNATURES`] line within
/// [`FAILURE_PROXIMITY_LINES`] of the failing step's own error, searching
/// back from it. Script echo is never read ([`failing_step_output`]).
#[must_use]
pub fn infra_signature_at_failure(log: &str, started_at: &str) -> Option<SignatureHit> {
    let output = failing_step_output(log, started_at)?;
    let tail = &output[output.len().saturating_sub(FAILURE_PROXIMITY_LINES)..];
    // A CMake failure must not inherit an earlier request's HTTP signature.
    if let Some(index) = tail
        .iter()
        .rposition(|line| line.contains(CMAKE_DOWNLOAD_FAILURE))
    {
        let header = tail.get(index.checked_sub(2)?)?.trim();
        let response = tail.get(index.checked_sub(1)?)?.trim();
        let status = response.strip_prefix("server response: HTTP status code: ")?;
        let error = tail.get(index + 1)?.trim();
        return (header.starts_with("CMake Error at ")
            && header.ends_with(" (file):")
            && tail[index].trim() == CMAKE_DOWNLOAD_FAILURE
            && matches!(status, "500" | "502" | "503" | "504")
            && error == "status: [22;\"HTTP response code said error\"]")
            .then(|| SignatureHit {
                signature: "HTTP response code said error".to_owned(),
                line: error.chars().take(240).collect(),
            });
    }
    tail.iter().rev().find_map(|line| {
        INFRA_STEP_SIGNATURES
            .iter()
            .find(|signature| {
                **signature != "HTTP response code said error" && line.contains(**signature)
            })
            .map(|signature| SignatureHit {
                signature: (*signature).to_owned(),
                line: line.trim().chars().take(240).collect(),
            })
    })
}

/// An [`INTERRUPTION_SIGNATURES`] line on the step's own `##[error]` line or
/// the line just before it. Only the failure itself counts: an earlier,
/// recovered stall says nothing about why the step failed.
fn interruption_at_failure(output: &[&str]) -> Option<SignatureHit> {
    output.iter().rev().take(2).find_map(|line| {
        INTERRUPTION_SIGNATURES
            .iter()
            .find(|signature| line.contains(**signature))
            .map(|signature| SignatureHit {
                signature: (*signature).to_owned(),
                line: line.trim().chars().take(240).collect(),
            })
    })
}

/// Whether a required job that concluded `cancelled` was starved: no runner
/// ever took it ([`crate::gate_cost::proxy::ejection_cause`] says `starved`)
/// it waited at least [`STARVATION_MIN_WAIT_MINUTES`], and its check run
/// carries no [`SUPERSEDED_ANNOTATIONS`] text. Missing times fail closed.
#[must_use]
pub fn starved_job(job: &Value, annotations: &Value) -> Option<SignatureHit> {
    let superseded = annotations
        .as_array()
        .into_iter()
        .flatten()
        .any(|annotation| {
            annotation
                .get("message")
                .and_then(Value::as_str)
                .is_some_and(|message| {
                    SUPERSEDED_ANNOTATIONS
                        .iter()
                        .any(|text| message.contains(text))
                })
        });
    if superseded {
        return None;
    }
    let sample = crate::gate_cost::GateJobSample::from_job(0, "merge_group", job);
    if crate::gate_cost::proxy::ejection_cause(&sample).as_deref() != Some("starved") {
        return None;
    }
    let waited = sample
        .completed_at?
        .signed_duration_since(sample.created_at?)
        .num_minutes();
    (waited >= STARVATION_MIN_WAIT_MINUTES).then(|| SignatureHit {
        signature: "starved".to_owned(),
        line: format!("cancelled with no runner after {waited} min queued"),
    })
}

/// One failing step of one failing required check, and what its log says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StepEvidence {
    /// The required check (job) name.
    pub check: String,
    /// The Actions job id (equal to the check-run id).
    pub job_id: u64,
    /// The failing step's name.
    pub step: String,
    /// What its output says.
    #[serde(flatten)]
    pub reading: StepReading,
    /// An [`INFRA_STEP_SIGNATURES`] line near the step's failure, when one
    /// is there. Consulted only under the retry discipline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub infra: Option<SignatureHit>,
    /// The tests the step's own output says failed (a ctest `The following
    /// tests FAILED:` block). Consulted only for `known_flaky_tests`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed_tests: Vec<String>,
    /// An upload that found no file after an earlier step of the job failed.
    /// It says nothing about the cause: the earlier step decides.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub follow_on: bool,
}

impl StepEvidence {
    /// One line for a human.
    #[must_use]
    pub fn render(&self) -> String {
        let what = match &self.reading {
            StepReading::Environment(hit) => {
                format!("environment ({}): {}", hit.signature, hit.line)
            }
            StepReading::Interruption(hit) => {
                format!("interruption ({}): {}", hit.signature, hit.line)
            }
            StepReading::NoSignature => format!(
                "no environment signature within {FAILURE_PROXIMITY_LINES} lines of its failure"
            ),
            StepReading::NotLocated => "its output could not be located in the job log".to_owned(),
        };
        format!(
            "{} / {} [job {}]: {what}",
            self.check, self.step, self.job_id
        )
    }
}

/// Whether one same-head re-enqueue is allowed after this ejection, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EnvironmentRequeue {
    /// Whether the re-enqueue is allowed.
    pub allowed: bool,
    /// Why, in one sentence.
    pub reason: String,
    /// Which allowance an allowed verdict spends: `network` (one per head)
    /// or `interruption` ([`INTERRUPTION_REARM_LIMIT`] per head, and not
    /// counted toward [`crate::head_approval::EJECTION_CAP`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class: Option<RequeueClass>,
    /// The merge-group commit whose required checks were read.
    pub merge_group_commit: Option<String>,
    /// Per failing step of each failing required check, what its log says.
    pub evidence: Vec<StepEvidence>,
    /// Per failing required check, whether it is the head's fault. Filled
    /// only when the signatures above did not explain the ejection and the
    /// head has not been ejected before.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attribution: Vec<CheckAttribution>,
}

/// What kind of ejection an allowed verdict answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequeueClass {
    /// Every failing required step printed a network signature.
    Network,
    /// At least one failing required check was interrupted (starved of a
    /// runner, or an upload that stalled after its work passed) and every
    /// other one failed on the network.
    Interruption,
    /// No signature explained the ejection, but every failing required
    /// check is attributed away from the head ([`FailureAttribution`]).
    /// First ejection only.
    NotHeadCaused,
}

/// Why one failing required check on the merge group is, or is not, the
/// head's fault.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "cause", content = "detail", rename_all = "snake_case")]
pub enum FailureAttribution {
    /// A runner or network failure: an [`INFRA_CONCLUSIONS`] conclusion, a
    /// [`RUNNER_LOST_ANNOTATIONS`] annotation, or every failing step carried
    /// an environment or interruption signature.
    Infra(String),
    /// The same check is failing on the base branch tip.
    FailsOnBase(String),
    /// The same check passed on the pull request's own head.
    PassedOnHead(String),
    /// The check passed on the base tip, failed on the merge group, and did
    /// not pass on the head.
    HeadCaused(String),
    /// None of the reads could place it.
    Unknown(String),
    /// Under the retry discipline: every test the failing step names is a
    /// configured known flake (or the check itself is), and the same check
    /// passed on the head.
    KnownFlake(String),
    /// Under the retry discipline: no infrastructure signature explains it,
    /// so whether it passed on the head or fails on the base is not read.
    NoInfraSignature(String),
}

impl FailureAttribution {
    /// Whether this attribution clears the head.
    #[must_use]
    pub fn clears_head(&self) -> bool {
        matches!(
            self,
            Self::Infra(_) | Self::FailsOnBase(_) | Self::PassedOnHead(_) | Self::KnownFlake(_)
        )
    }

    fn label(&self) -> (&'static str, &str) {
        match self {
            Self::Infra(detail) => ("infra", detail),
            Self::FailsOnBase(detail) => ("fails on base", detail),
            Self::PassedOnHead(detail) => ("passed on head", detail),
            Self::HeadCaused(detail) => ("head-caused", detail),
            Self::Unknown(detail) => ("unknown", detail),
            Self::NoInfraSignature(detail) => ("no infrastructure signature", detail),
            Self::KnownFlake(detail) => ("known flake", detail),
        }
    }
}

/// One failing required check and its [`FailureAttribution`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CheckAttribution {
    /// The required check name.
    pub check: String,
    /// Whether it is the head's fault, and why.
    pub attribution: FailureAttribution,
}

impl CheckAttribution {
    /// One line for a human.
    #[must_use]
    pub fn render(&self) -> String {
        let (label, detail) = self.attribution.label();
        format!("`{}` {label}: {detail}", self.check)
    }
}

impl EnvironmentRequeue {
    /// Whether this is an allowed interruption re-enqueue, the one class
    /// that is not counted toward the head-approval ejection cap.
    #[must_use]
    pub fn is_allowed_interruption(&self) -> bool {
        self.allowed && self.class == Some(RequeueClass::Interruption)
    }

    /// A refusal with no evidence read.
    #[must_use]
    pub fn refused(reason: impl Into<String>, merge_group_commit: Option<String>) -> Self {
        Self::refuse(reason, merge_group_commit)
    }

    fn refuse(reason: impl Into<String>, merge_group_commit: Option<String>) -> Self {
        Self {
            allowed: false,
            class: None,
            reason: reason.into(),
            merge_group_commit,
            evidence: Vec::new(),
            attribution: Vec::new(),
        }
    }
}

/// A `gh` transport: stdout, or a message that includes stderr.
pub type RunGh<'a> = &'a dyn Fn(&[String]) -> Result<String, String>;

fn api(run_gh: RunGh<'_>, path: String) -> Result<String, String> {
    run_gh(&["api".to_owned(), path])
}

fn api_json(run_gh: RunGh<'_>, path: &str) -> Result<Value, String> {
    let raw = api(run_gh, path.to_owned())?;
    serde_json::from_str(&raw).map_err(|error| format!("{path} was not JSON: {error}"))
}

/// Whether the repository opted in, read from `base`'s tracked
/// `.shipyard/config.toml` through the GitHub API, never from a head: a
/// branch must not be able to opt itself in. A missing file is `false`.
///
/// # Errors
///
/// When the file exists but cannot be read or parsed.
pub fn read_opt_in(run_gh: RunGh<'_>, repo: &str, base: &str) -> Result<bool, String> {
    let raw = match run_gh(&[
        "api".to_owned(),
        "-H".to_owned(),
        "Accept: application/vnd.github.raw+json".to_owned(),
        format!("repos/{repo}/contents/.shipyard/config.toml?ref={base}"),
    ]) {
        Ok(raw) => raw,
        Err(detail) if detail.contains("404") || detail.contains("Not Found") => return Ok(false),
        Err(detail) => {
            return Err(format!(
                ".shipyard/config.toml on {base} unreadable: {detail}"
            ));
        }
    };
    let table = raw
        .parse::<toml::Table>()
        .map_err(|error| format!(".shipyard/config.toml on {base} does not parse: {error}"))?;
    Ok(table
        .get("queue")
        .and_then(|queue| queue.get("environment_requeue"))
        .and_then(|section| section.get("enabled"))
        .and_then(toml::Value::as_bool)
        == Some(true))
}

/// Whether the report is the case this module speaks to: an open pull request
/// the queue ejected for `failed_checks` with no new head since.
#[must_use]
pub fn applies(report: &PrQueueReport) -> bool {
    matches!(
        &report.state,
        PrQueueState::Ejected { reason, new_head_since_removal: false, .. }
            if reason.eq_ignore_ascii_case("failed_checks")
    )
}

/// The checks that gate `base`, from rulesets plus classic protection.
fn required_contexts(run_gh: RunGh<'_>, repo: &str, base: &str) -> Result<Vec<String>, String> {
    let mut contexts = Vec::new();
    let rules = api_json(run_gh, &format!("repos/{repo}/rules/branches/{base}"))?;
    for rule in rules.as_array().into_iter().flatten() {
        if rule.get("type").and_then(Value::as_str) != Some("required_status_checks") {
            continue;
        }
        for check in rule
            .pointer("/parameters/required_status_checks")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(context) = check.get("context").and_then(Value::as_str) {
                contexts.push(context.to_owned());
            }
        }
    }
    match api_json(
        run_gh,
        &format!("repos/{repo}/branches/{base}/protection/required_status_checks"),
    ) {
        Ok(classic) => {
            for context in classic
                .get("contexts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                contexts.push(context.to_owned());
            }
        }
        Err(error) if error.contains("404") => {}
        Err(error) => return Err(error),
    }
    contexts.sort();
    contexts.dedup();
    Ok(contexts)
}

/// A required check that did not pass on the merge-group commit.
struct FailedCheck {
    name: String,
    id: Option<u64>,
    conclusion: String,
    actions_job: bool,
}

fn failed_required_checks(
    run_gh: RunGh<'_>,
    repo: &str,
    sha: &str,
    required: &[String],
) -> Result<Vec<FailedCheck>, String> {
    let runs = api_json(
        run_gh,
        &format!("repos/{repo}/commits/{sha}/check-runs?per_page=100"),
    )?;
    let list = runs
        .get("check_runs")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("check runs of {sha} carried no check_runs"))?;
    if runs.get("total_count").and_then(Value::as_u64) != Some(list.len() as u64) {
        return Err(format!(
            "{sha} has more check runs than one page returned; refusing a partial reading"
        ));
    }
    let mut failed = Vec::new();
    for context in required {
        // Re-runs leave several check runs under one name; the newest decides.
        let Some(latest) = list
            .iter()
            .filter(|run| run.get("name").and_then(Value::as_str) == Some(context.as_str()))
            .max_by_key(|run| run.get("id").and_then(Value::as_u64).unwrap_or(0))
        else {
            continue;
        };
        if latest.get("status").and_then(Value::as_str) != Some("completed") {
            return Err(format!(
                "required check `{context}` on {sha} has not completed"
            ));
        }
        let conclusion = latest
            .get("conclusion")
            .and_then(Value::as_str)
            .unwrap_or("none")
            .to_owned();
        if matches!(conclusion.as_str(), "success" | "neutral" | "skipped") {
            continue;
        }
        failed.push(FailedCheck {
            name: context.clone(),
            id: latest.get("id").and_then(Value::as_u64),
            conclusion,
            actions_job: latest.pointer("/app/slug").and_then(Value::as_str)
                == Some("github-actions"),
        });
    }
    let statuses = api_json(run_gh, &format!("repos/{repo}/commits/{sha}/status"))?;
    for status in statuses
        .get("statuses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let context = status.get("context").and_then(Value::as_str).unwrap_or("");
        let state = status.get("state").and_then(Value::as_str).unwrap_or("");
        if required.iter().any(|required| required == context)
            && matches!(state, "failure" | "error")
        {
            failed.push(FailedCheck {
                name: context.to_owned(),
                id: None,
                conclusion: state.to_owned(),
                actions_job: false,
            });
        }
    }
    Ok(failed)
}

/// Read every failing step of one failing required Actions job.
fn read_job(
    run_gh: RunGh<'_>,
    repo: &str,
    check: &str,
    job_id: u64,
) -> Result<Vec<StepEvidence>, String> {
    let job = api_json(run_gh, &format!("repos/{repo}/actions/jobs/{job_id}"))?;
    let failing = job
        .get("steps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|step| step.get("conclusion").and_then(Value::as_str) == Some("failure"))
        .collect::<Vec<_>>();
    if failing.is_empty() {
        return Err(format!(
            "`{check}` [job {job_id}] failed with no failing step recorded, which is not \
             evidence of anything"
        ));
    }
    // Logs carry ANSI colour; the shared reader asks `gh` (and `ghapp`, which
    // neutralises them) to return them instead of withholding the response.
    let log = crate::gate_cost::fetch_job_log(run_gh, repo, job_id).map_err(|error| {
        format!("the log of `{check}` [job {job_id}] could not be read ({error})")
    })?;
    Ok(failing
        .into_iter()
        .enumerate()
        .map(|(index, step)| StepEvidence {
            check: check.to_owned(),
            job_id,
            step: step
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            reading: step
                .get("started_at")
                .and_then(Value::as_str)
                .map_or(StepReading::NotLocated, |started| {
                    read_failing_step(&log, started)
                }),
            infra: step
                .get("started_at")
                .and_then(Value::as_str)
                .and_then(|started| infra_signature_at_failure(&log, started)),
            failed_tests: step
                .get("started_at")
                .and_then(Value::as_str)
                .map(|started| failed_tests_in_step(&log, started))
                .unwrap_or_default(),
            follow_on: index > 0
                && step
                    .get("started_at")
                    .and_then(Value::as_str)
                    .and_then(|started| failing_step_output(&log, started))
                    .and_then(|output| output.last().copied())
                    .is_some_and(|line| line.starts_with(NOTHING_TO_UPLOAD)),
        })
        .collect())
}

/// Decide the one environment re-enqueue for `report`, reading the ejecting
/// merge group's required checks and job logs through `run_gh`.
///
/// `None` when the report is not a same-head `failed_checks` ejection
/// ([`applies`]); the ordinary guidance stands untouched there. Every other
/// answer carries its reason, allowed or not.
#[must_use]
pub fn assess(
    run_gh: RunGh<'_>,
    repo: &str,
    report: &PrQueueReport,
    opted_in: bool,
) -> Option<EnvironmentRequeue> {
    assess_with(run_gh, repo, report, opted_in, None)
}

/// [`assess`], with `discipline` (`Some(known_flaky_tests)`) applying the
/// steward's retry discipline
/// ([`crate::merge_steward::EjectionGuards::infra_only_retry`]): the
/// not-head-caused retry is allowed only when every failing required check
/// is an infrastructure failure ([`FailureAttribution::Infra`]: a runner
/// conclusion or `cancelled`, a lost-runner annotation, or an environment,
/// interruption or [`INFRA_STEP_SIGNATURES`] line at the failing step).
/// "Passed on the head" and "fails on the base" no longer earn it: on Pulp
/// every merge-group-only failure passed on its head, and 9 of 23 same-head
/// retries failed again the same way.
#[must_use]
pub fn assess_with(
    run_gh: RunGh<'_>,
    repo: &str,
    report: &PrQueueReport,
    opted_in: bool,
    discipline: Option<&[String]>,
) -> Option<EnvironmentRequeue> {
    if !applies(report) {
        return None;
    }
    let commit = report
        .last_ejection
        .as_ref()
        .and_then(|ejection| ejection.merge_group_commit.clone());
    if !opted_in {
        return Some(EnvironmentRequeue::refuse(
            format!(
                "this repository has not opted in to environment re-enqueues (`{CONFIG_KEY} = \
                 true` in its Shipyard config)"
            ),
            commit,
        ));
    }
    if report.timeline_complete != Some(true) {
        return Some(EnvironmentRequeue::refuse(
            "the timeline window does not reach the start of history, so an earlier ejection \
             of this head cannot be ruled out",
            commit,
        ));
    }
    if report.ejections_of_current_head == 0
        || report.ejections_of_current_head > INTERRUPTION_REARM_LIMIT
    {
        return Some(EnvironmentRequeue::refuse(
            format!(
                "the queue has ejected this head {} times; the re-enqueues a head is allowed \
                 have been spent",
                report.ejections_of_current_head
            ),
            commit,
        ));
    }
    let Some(sha) = commit.clone() else {
        return Some(EnvironmentRequeue::refuse(
            "the removal names no merge-group commit, so the checks that ejected it cannot be \
             read",
            None,
        ));
    };
    Some(
        match assess_merge_group(run_gh, repo, report, &sha, discipline) {
            Ok(verdict) => verdict,
            Err(detail) => EnvironmentRequeue::refuse(detail, commit),
        },
    )
}

fn assess_merge_group(
    run_gh: RunGh<'_>,
    repo: &str,
    report: &PrQueueReport,
    sha: &str,
    discipline: Option<&[String]>,
) -> Result<EnvironmentRequeue, String> {
    let pr = report
        .pr
        .ok_or_else(|| "the pull request number is unknown".to_owned())?;
    let pull = api_json(run_gh, &format!("repos/{repo}/pulls/{pr}"))?;
    let base = pull
        .pointer("/base/ref")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("PR #{pr} carries no base ref"))?;
    let required = required_contexts(run_gh, repo, base)
        .map_err(|error| format!("the required checks of `{base}` could not be read ({error})"))?;
    if required.is_empty() {
        return Err(format!(
            "`{base}` declares no required checks, so no failure can be scoped to them"
        ));
    }
    let failed = failed_required_checks(run_gh, repo, sha, &required)?;
    if failed.is_empty() {
        return Err(format!(
            "no required check failed on merge-group commit {}, so the ejection is unexplained",
            short(sha)
        ));
    }
    let mut evidence = Vec::new();
    let signatures = read_signatures(run_gh, repo, &failed, &mut evidence)
        .map(|()| verdict_from_evidence(sha, report.ejections_of_current_head, evidence.clone()));
    if matches!(&signatures, Ok(verdict) if verdict.allowed) {
        return signatures;
    }
    // The one not-head-caused retry belongs to a head's first ejection; a
    // second ejection keeps the signature verdict, which says it is spent.
    let Some(head) = report
        .head_oid
        .as_deref()
        .filter(|_| report.ejections_of_current_head == 1)
    else {
        if report.ejections_of_current_head <= 1 {
            return signatures;
        }
        let spent = |reason: String| {
            format!("{reason}; the one not-head-caused retry this head is allowed has been spent")
        };
        return match signatures {
            Ok(mut verdict) if !verdict.allowed => {
                verdict.reason = spent(verdict.reason);
                Ok(verdict)
            }
            Err(detail) => Err(spent(detail)),
            allowed => allowed,
        };
    };
    let attribution = failed
        .iter()
        .map(|check| CheckAttribution {
            check: check.name.clone(),
            attribution: attribute(run_gh, repo, base, head, check, &evidence, discipline),
        })
        .collect::<Vec<_>>();
    Ok(verdict_from_attribution(
        sha,
        signatures,
        evidence,
        attribution,
    ))
}

/// Whether one failing check run on a live merge group, not yet ejected,
/// failed on the environment. This is the signature layer of
/// [`assess_with`] only: the failing step's output must carry an
/// [`ENVIRONMENT_SIGNATURES`] line or an interruption near its `##[error]`.
/// [`assess_with`]'s widened attribution ("passed on the pull request's own
/// head") is left out on purpose: a head combined with the base fails exactly
/// that way, and it would excuse every such failure.
///
/// `Ok(Some(reason))`: an environment failure. `Ok(None)`: every failing
/// step's output was located and shows no environment signature.
///
/// # Errors
///
/// The job or its log could not be read, a failing step's output could not
/// be located in the log, or the conclusion is not one a log can explain;
/// the caller must not read that as "not the environment".
pub fn live_failure_environment(
    run_gh: RunGh<'_>,
    repo: &str,
    _sha: &str,
    check: &str,
    job_id: u64,
    conclusion: &str,
) -> Result<Option<String>, String> {
    Ok(live_evidence(run_gh, repo, check, job_id, conclusion)?
        .iter()
        .find(|step| reads_as_environment(step))
        .map(StepEvidence::render))
}

/// [`live_failure_environment`], and an [`INFRA_STEP_SIGNATURES`] line too: a
/// service outage or a step timeout can fail two merge groups at one step.
///
/// # Errors
///
/// As [`live_failure_environment`].
pub fn live_failure_outside_change(
    run_gh: RunGh<'_>,
    repo: &str,
    check: &str,
    job_id: u64,
    conclusion: &str,
) -> Result<bool, String> {
    Ok(live_evidence(run_gh, repo, check, job_id, conclusion)?
        .iter()
        .any(|step| reads_as_environment(step) || step.infra.is_some()))
}

fn reads_as_environment(step: &StepEvidence) -> bool {
    matches!(
        step.reading,
        StepReading::Environment(_) | StepReading::Interruption(_)
    )
}

/// Every failing step of one job, each located in its log.
fn live_evidence(
    run_gh: RunGh<'_>,
    repo: &str,
    check: &str,
    job_id: u64,
    conclusion: &str,
) -> Result<Vec<StepEvidence>, String> {
    let failed = [FailedCheck {
        name: check.to_owned(),
        id: Some(job_id),
        conclusion: conclusion.to_owned(),
        actions_job: true,
    }];
    let mut evidence = Vec::new();
    read_signatures(run_gh, repo, &failed, &mut evidence)?;
    // A failing step whose output could not be located (a truncated log, a
    // runner-generated step) proves nothing either way: fail closed.
    if let Some(step) = evidence
        .iter()
        .find(|step| matches!(step.reading, StepReading::NotLocated))
    {
        return Err(format!(
            "the failing step `{}` of `{check}` [job {job_id}] could not be located in its log \
             (truncated, or not this job's), so an environment failure cannot be ruled out",
            step.step
        ));
    }
    Ok(evidence)
}

/// Read every failing required check's signature evidence into `evidence`,
/// stopping at the first check that cannot be read as a signature.
fn read_signatures(
    run_gh: RunGh<'_>,
    repo: &str,
    failed: &[FailedCheck],
    evidence: &mut Vec<StepEvidence>,
) -> Result<(), String> {
    for check in failed {
        let Some(job_id) = check.id.filter(|_| check.actions_job) else {
            return Err(format!(
                "required check `{}` ({}) is not a GitHub Actions job, so it has no log to read",
                check.name, check.conclusion
            ));
        };
        if check.conclusion == "cancelled" {
            let job = api_json(run_gh, &format!("repos/{repo}/actions/jobs/{job_id}"))?;
            // An unreadable annotation list cannot rule out a supersede.
            let annotations = api_json(
                run_gh,
                &format!("repos/{repo}/check-runs/{job_id}/annotations"),
            )?;
            evidence.push(StepEvidence {
                check: check.name.clone(),
                job_id,
                step: "(queued)".to_owned(),
                reading: starved_job(&job, &annotations)
                    .map_or(StepReading::NoSignature, StepReading::Interruption),
                infra: None,
                failed_tests: Vec::new(),
                follow_on: false,
            });
            continue;
        }
        if check.conclusion != "failure" {
            return Err(format!(
                "required check `{}` concluded `{}`, which is not an environment signature",
                check.name, check.conclusion
            ));
        }
        evidence.extend(read_job(run_gh, repo, &check.name, job_id)?);
    }
    Ok(())
}

/// Whether one failing required check is the head's fault. Positive evidence
/// only: anything unread is [`FailureAttribution::Unknown`].
fn attribute(
    run_gh: RunGh<'_>,
    repo: &str,
    base: &str,
    head: &str,
    check: &FailedCheck,
    evidence: &[StepEvidence],
    discipline: Option<&[String]>,
) -> FailureAttribution {
    let infra_only = discipline.is_some();
    let steps = evidence
        .iter()
        .filter(|step| step.check == check.name)
        .collect::<Vec<_>>();
    let established = |step: &&StepEvidence| {
        matches!(
            step.reading,
            StepReading::Environment(_) | StepReading::Interruption(_)
        )
    };
    // The first failing step of a job is never a follow-on, so one is always left.
    let causes = steps
        .iter()
        .copied()
        .filter(|step| !step.follow_on)
        .collect::<Vec<_>>();
    // The discipline's wider readings (a step-timeout, HTTP 5xx or rate-limit
    // line, a `cancelled` conclusion) are also what a head-caused hang or a
    // test of HTTP error handling produces. They clear the head only when the
    // same check passed on the head itself; positive evidence, never absence.
    let widened = infra_only
        && ((!causes.is_empty()
            && causes
                .iter()
                .all(|step| established(step) || step.infra.is_some())
            && !causes.iter().all(established))
            || check.conclusion == "cancelled");
    if widened {
        return widened_attribution(run_gh, repo, head, check, &causes);
    }
    if !causes.is_empty() && causes.iter().all(established) {
        return FailureAttribution::Infra(
            causes
                .iter()
                .map(|step| step.render())
                .collect::<Vec<_>>()
                .join("; "),
        );
    }
    if INFRA_CONCLUSIONS.contains(&check.conclusion.as_str()) {
        return FailureAttribution::Infra(format!(
            "concluded `{}` on the merge group",
            check.conclusion
        ));
    }
    if let Some(job_id) = check.id.filter(|_| check.actions_job)
        && let Ok(annotations) = api_json(
            run_gh,
            &format!("repos/{repo}/check-runs/{job_id}/annotations"),
        )
        && let Some(message) = runner_lost(&annotations)
    {
        return FailureAttribution::Infra(format!("[job {job_id}] {message}"));
    }
    if let Some(known_flaky) = discipline.filter(|list| !list.is_empty())
        && let Some(tests) = known_flake(check, &steps, known_flaky)
    {
        return known_flake_attribution(run_gh, repo, head, check, &tests);
    }
    if infra_only {
        return FailureAttribution::NoInfraSignature(format!(
            "`{}` on the merge group with no runner, network, timeout, HTTP 5xx, rate-limit or \
             download signature at its failure; a same-head retry would re-run it",
            check.conclusion
        ));
    }
    let on_base = latest_conclusion(run_gh, repo, base, &check.name);
    if let Ok(Some(conclusion)) = &on_base
        && FAILING_CONCLUSIONS.contains(&conclusion.as_str())
    {
        return FailureAttribution::FailsOnBase(format!("also `{conclusion}` on the `{base}` tip"));
    }
    let on_head = latest_conclusion(run_gh, repo, head, &check.name);
    if matches!(&on_head, Ok(Some(conclusion)) if conclusion == "success") {
        return FailureAttribution::PassedOnHead(format!(
            "passed on head {}, `{}` on the merge group",
            short(head),
            check.conclusion
        ));
    }
    let describe = |read: &Result<Option<String>, String>| match read {
        Ok(Some(conclusion)) => format!("`{conclusion}`"),
        Ok(None) => "no completed run".to_owned(),
        Err(error) => format!("unreadable ({error})"),
    };
    if matches!(&on_base, Ok(Some(conclusion)) if conclusion == "success") {
        return FailureAttribution::HeadCaused(format!(
            "passed on the `{base}` tip, `{}` on the merge group, {} on head {}",
            check.conclusion,
            describe(&on_head),
            short(head)
        ));
    }
    FailureAttribution::Unknown(format!(
        "`{}` on the merge group; {} on the `{base}` tip, {} on head {}",
        check.conclusion,
        describe(&on_base),
        describe(&on_head),
        short(head)
    ))
}

/// Under the retry discipline, a widened infrastructure reading (an
/// [`INFRA_STEP_SIGNATURES`] line, or a `cancelled` conclusion) clears the
/// head only when the same check passed on the head itself.
fn widened_attribution(
    run_gh: RunGh<'_>,
    repo: &str,
    head: &str,
    check: &FailedCheck,
    steps: &[&StepEvidence],
) -> FailureAttribution {
    match latest_conclusion(run_gh, repo, head, &check.name) {
        Ok(Some(conclusion)) if conclusion == "success" => FailureAttribution::Infra(
            steps
                .iter()
                .map(|step| match (&step.reading, &step.infra) {
                    (StepReading::Environment(_) | StepReading::Interruption(_), _) | (_, None) => {
                        step.render()
                    }
                    (_, Some(hit)) => format!(
                        "{} / {} [job {}]: infrastructure ({}): {}",
                        step.check, step.step, step.job_id, hit.signature, hit.line
                    ),
                })
                .chain(
                    (check.conclusion == "cancelled")
                        .then(|| "concluded `cancelled` on the merge group".to_owned()),
                )
                .chain(std::iter::once(format!("passed on head {}", short(head))))
                .collect::<Vec<_>>()
                .join("; "),
        ),
        other => FailureAttribution::NoInfraSignature(format!(
            "`{}` on the merge group looks like infrastructure, but the same check did not \
                 pass on head {} ({}), so a head-caused failure is not ruled out",
            check.conclusion,
            short(head),
            match other {
                Ok(Some(conclusion)) => format!("`{conclusion}`"),
                Ok(None) => "no completed run".to_owned(),
                Err(error) => format!("unreadable: {error}"),
            }
        )),
    }
}

/// The tests a failing step's output lists under ctest's `The following
/// tests FAILED:` blocks, every block in the step. Empty, which grants no
/// known-flake allowance, when the step has no block, when a block does not
/// end on a recognised terminator (a blank line, `Errors while running
/// CTest`, or the step's `##[error]`), when a parsed name contains a control
/// character, or when the last block ends more than
/// [`FAILURE_PROXIMITY_LINES`] before the step's error: then something else
/// in the step failed. An `Errors while running CTest` line between entries
/// is skipped when an entry follows it; a wrapped line that is not an entry
/// makes the result empty, so no entry is silently dropped.
#[must_use]
pub fn failed_tests_in_step(log: &str, started_at: &str) -> Vec<String> {
    let Some(output) = failing_step_output(log, started_at) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    let mut last_end = None;
    let mut index = 0;
    while index < output.len() {
        if output[index].trim() != "The following tests FAILED:" {
            index += 1;
            continue;
        }
        index += 1;
        let mut entries = 0;
        loop {
            let Some(line) = output.get(index) else {
                return Vec::new();
            };
            let text = line.trim();
            // ctest's stderr line can land between the header and its first
            // entry when stdout and stderr interleave (real Vellum jobs
            // 141255961067, 141040611891, 140652639477).
            if entries == 0 && text == "Errors while running CTest" {
                index += 1;
                continue;
            }
            // The marker can land mid-block too; an entry right after it
            // means the block continues.
            if text == "Errors while running CTest"
                && output
                    .get(index + 1)
                    .is_some_and(|next| ctest_entry(next.trim()).is_some())
            {
                index += 1;
                continue;
            }
            if text.is_empty() || text == "Errors while running CTest" || text.starts_with(ERROR) {
                break;
            }
            let Some(name) = ctest_entry(text) else {
                return Vec::new();
            };
            if name.chars().any(char::is_control) {
                return Vec::new();
            }
            names.push(name);
            entries += 1;
            index += 1;
        }
        if entries == 0 {
            return Vec::new();
        }
        last_end = Some(index);
    }
    match last_end {
        Some(end) if output.len().saturating_sub(end) <= FAILURE_PROXIMITY_LINES => names,
        _ => Vec::new(),
    }
}

/// The test name of a ctest failure entry, `13716 - <name> (Failed)`.
fn ctest_entry(text: &str) -> Option<String> {
    let (number, rest) = text.split_once(" - ")?;
    number.trim().parse::<u64>().ok()?;
    let name = rest.rsplit_once(" (").map_or(rest, |(name, _)| name).trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Whether `name` matches a `known_flaky_tests` entry: an exact name, or a
/// glob where `*` matches any run of characters (`/` and spaces included).
#[must_use]
pub fn known_flaky_match(pattern: &str, name: &str) -> bool {
    fn matches(pattern: &[u8], text: &[u8]) -> bool {
        match pattern.split_first() {
            None => text.is_empty(),
            Some((b'*', rest)) => (0..=text.len()).any(|index| matches(rest, &text[index..])),
            Some((first, rest)) => text
                .split_first()
                .is_some_and(|(byte, others)| first == byte && matches(rest, others)),
        }
    }
    matches(pattern.trim().as_bytes(), name.trim().as_bytes())
}

/// The known-flake names that explain `check`'s failure: the check itself
/// when its exact name is listed, else every failing step's named tests when each
/// step names at least one and all of them are listed. `None` otherwise.
fn known_flake(
    check: &FailedCheck,
    steps: &[&StepEvidence],
    known_flaky: &[String],
) -> Option<Vec<String>> {
    // A bare `*` lists nothing: it would switch the discipline off.
    let patterns = known_flaky
        .iter()
        .filter(|glob| !glob.trim().chars().all(|c| c == '*'))
        .collect::<Vec<_>>();
    let listed = |name: &str| patterns.iter().any(|glob| known_flaky_match(glob, name));
    // A check is listed only by its exact name, never by a glob written for
    // test names.
    if patterns.iter().any(|name| name.trim() == check.name) {
        return Some(vec![check.name.clone()]);
    }
    if steps.is_empty() || steps.iter().any(|step| step.failed_tests.is_empty()) {
        return None;
    }
    let tests = steps
        .iter()
        .flat_map(|step| step.failed_tests.iter().cloned())
        .collect::<Vec<_>>();
    tests.iter().all(|name| listed(name)).then_some(tests)
}

/// A known flake clears the head only when the same check passed on the head.
fn known_flake_attribution(
    run_gh: RunGh<'_>,
    repo: &str,
    head: &str,
    check: &FailedCheck,
    tests: &[String],
) -> FailureAttribution {
    match latest_conclusion(run_gh, repo, head, &check.name) {
        Ok(Some(conclusion)) if conclusion == "success" => FailureAttribution::KnownFlake(format!(
            "only configured known flakes failed ({}); passed on head {}",
            tests.join(", "),
            short(head)
        )),
        other => FailureAttribution::NoInfraSignature(format!(
            "only configured known flakes failed ({}), but the same check did not pass on head \
             {} ({}), so a head-caused failure is not ruled out",
            tests.join(", "),
            short(head),
            match other {
                Ok(Some(conclusion)) => format!("`{conclusion}`"),
                Ok(None) => "no completed run".to_owned(),
                Err(error) => format!("unreadable: {error}"),
            }
        )),
    }
}

/// The first [`RUNNER_LOST_ANNOTATIONS`] annotation message.
fn runner_lost(annotations: &Value) -> Option<String> {
    annotations
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|annotation| annotation.get("message").and_then(Value::as_str))
        .find(|message| {
            RUNNER_LOST_ANNOTATIONS
                .iter()
                .any(|text| message.contains(text))
        })
        .map(|message| message.trim().chars().take(240).collect())
}

/// The newest completed conclusion of check `name` on `reference` (a branch
/// or a commit), from check runs, else from commit statuses. `None` when
/// neither has a completed result.
fn latest_conclusion(
    run_gh: RunGh<'_>,
    repo: &str,
    reference: &str,
    name: &str,
) -> Result<Option<String>, String> {
    let runs = api_json(
        run_gh,
        &format!(
            "repos/{repo}/commits/{reference}/check-runs?check_name={}&per_page=100",
            percent_encode(name)
        ),
    )?;
    let newest = runs
        .get("check_runs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|run| {
            run.get("name").and_then(Value::as_str) == Some(name)
                && run.get("status").and_then(Value::as_str) == Some("completed")
        })
        .max_by_key(|run| run.get("id").and_then(Value::as_u64).unwrap_or(0));
    if let Some(run) = newest {
        return Ok(run
            .get("conclusion")
            .and_then(Value::as_str)
            .map(str::to_owned));
    }
    let statuses = api_json(run_gh, &format!("repos/{repo}/commits/{reference}/status"))?;
    Ok(statuses
        .get("statuses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|status| status.get("context").and_then(Value::as_str) == Some(name))
        .and_then(|status| status.get("state").and_then(Value::as_str))
        .filter(|state| *state != "pending")
        .map(str::to_owned))
}

/// Percent-encode a query value (check names carry spaces and slashes).
fn percent_encode(value: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            write!(out, "%{byte:02X}").expect("write to String");
        }
    }
    out
}

/// The verdict once the signature reading refused and every failing required
/// check was attributed: allowed only when every attribution clears the head.
fn verdict_from_attribution(
    sha: &str,
    signatures: Result<EnvironmentRequeue, String>,
    evidence: Vec<StepEvidence>,
    attribution: Vec<CheckAttribution>,
) -> EnvironmentRequeue {
    let commit = Some(sha.to_owned());
    let signature_reason = match signatures {
        Ok(verdict) => verdict.reason,
        Err(detail) => detail,
    };
    let blocking = attribution
        .iter()
        .filter(|check| !check.attribution.clears_head())
        .map(CheckAttribution::render)
        .collect::<Vec<_>>();
    if attribution.is_empty() || !blocking.is_empty() {
        return EnvironmentRequeue {
            allowed: false,
            class: None,
            reason: format!(
                "{signature_reason}; not retried, because a failing required check on \
                 merge-group commit {} is not cleared of the head: {}",
                short(sha),
                if blocking.is_empty() {
                    "none was attributed".to_owned()
                } else {
                    blocking.join("; ")
                }
            ),
            merge_group_commit: commit,
            evidence,
            attribution,
        };
    }
    EnvironmentRequeue {
        allowed: true,
        class: Some(RequeueClass::NotHeadCaused),
        reason: format!(
            "no failing required check on merge-group commit {} is the head's fault ({}), and \
             this is the head's first ejection, so it gets its one retry",
            short(sha),
            attribution
                .iter()
                .map(CheckAttribution::render)
                .collect::<Vec<_>>()
                .join("; ")
        ),
        merge_group_commit: commit,
        evidence,
        attribution,
    }
}

/// The verdict once every failing required check's evidence is read: refused
/// when any step is unexplained, else an interruption (bounded by the caller's
/// ejection check) or a network failure (first ejection only).
fn verdict_from_evidence(
    sha: &str,
    ejections: u32,
    evidence: Vec<StepEvidence>,
) -> EnvironmentRequeue {
    let unexplained = evidence
        .iter()
        .filter(|step| {
            !matches!(
                step.reading,
                StepReading::Environment(_) | StepReading::Interruption(_)
            )
        })
        .map(StepEvidence::render)
        .collect::<Vec<_>>();
    let commit = Some(sha.to_owned());
    if !unexplained.is_empty() {
        return EnvironmentRequeue {
            allowed: false,
            class: None,
            reason: format!(
                "a required failure on merge-group commit {} is not an environment failure or \
                 an interruption: {}",
                short(sha),
                unexplained.join("; ")
            ),
            merge_group_commit: commit,
            evidence,
            attribution: Vec::new(),
        };
    }
    let interrupted = evidence
        .iter()
        .any(|step| matches!(step.reading, StepReading::Interruption(_)));
    if interrupted {
        EnvironmentRequeue {
            allowed: true,
            class: Some(RequeueClass::Interruption),
            reason: format!(
                "every failing required check on merge-group commit {} was interrupted or \
                 failed on the network, and this is ejection {ejections} of at most \
                 {INTERRUPTION_REARM_LIMIT} for this head",
                short(sha)
            ),
            merge_group_commit: commit,
            evidence,
            attribution: Vec::new(),
        }
    } else if ejections == 1 {
        EnvironmentRequeue {
            allowed: true,
            class: Some(RequeueClass::Network),
            reason: format!(
                "every failing required check on merge-group commit {} failed on the network, \
                 and this is the head's first ejection",
                short(sha)
            ),
            merge_group_commit: commit,
            evidence,
            attribution: Vec::new(),
        }
    } else {
        EnvironmentRequeue {
            allowed: false,
            class: None,
            reason: format!(
                "the queue has ejected this head {ejections} times; the one environment \
                 re-enqueue a head is allowed has been spent"
            ),
            merge_group_commit: commit,
            evidence,
            attribution: Vec::new(),
        }
    }
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

#[cfg(test)]
mod tests;
