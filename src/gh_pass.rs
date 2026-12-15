//! One steward pass's GitHub reads: how many, where, and a narrow cache.
//!
//! A [`GhPass`] is attached to a [`crate::cloud::GitHubActions`] for the
//! length of one pass. Every `gh` child the client spawns is counted by call
//! site (REST or GraphQL, endpoint shape), so a pass can report what it cost.
//! When caching is on, a successful answer to a read in [`pass_cacheable`] is
//! reused for the rest of the pass instead of being asked again.
//!
//! Only two kinds of read are cacheable, and both are safe to reuse within a
//! pass by construction:
//!
//! * content-addressed reads, whose answer cannot change: a commit, tree or
//!   blob by full SHA, or a compare between two full SHAs;
//! * the base branch's policy: a file read at a named ref (the base's
//!   `.shipyard/config.toml`), the base's evaluated rules and its branch
//!   protection. The pass already takes those as one snapshot elsewhere (the
//!   unapproved-admission sweep reads its policy once per pass).
//!
//! Nothing that decides whether one head may land right now is cached:
//! reviews, comments, check runs, statuses, queue state, the pull request
//! itself and every GraphQL read are always asked fresh, so each live
//! revalidation before a mutation still sees the live answer. A failed read is
//! never cached either; the next caller asks again.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;

/// Which GitHub budget a `gh` command spends.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiKind {
    /// The REST core budget.
    Rest,
    /// The GraphQL budget.
    Graphql,
}

/// What one named phase of a pass spent: its wall time and its reads.
#[derive(Default)]
struct PhaseStats {
    wall_millis: u128,
    rest: u64,
    graphql: u64,
    millis: u128,
    sites: BTreeMap<String, (u64, u128)>,
}

#[derive(Default)]
struct SiteStats {
    calls: u64,
    millis: u128,
}

#[derive(Default)]
struct WrapperStats {
    reads: u64,
    read_millis: u128,
    writes: u64,
    write_millis: u128,
}

#[derive(Default)]
struct TransportStats {
    millis: Vec<u64>,
    timeouts: u64,
    failures: u64,
}

#[derive(Default)]
struct CostStats {
    attempts: u64,
    retries: u64,
    conditional_hits: u64,
    token_mints: u64,
    rate_limit: BTreeMap<String, (u64, u64)>,
}

#[derive(Default)]
struct Inner {
    sites: BTreeMap<(ApiKind, String), SiteStats>,
    wrapper: WrapperStats,
    transports: BTreeMap<&'static str, TransportStats>,
    cost: CostStats,
    cache: HashMap<Vec<String>, String>,
    comment_reads: HashMap<String, Result<String, String>>,
    cache_hits: BTreeMap<(ApiKind, String), u64>,
    fallbacks: BTreeMap<String, (u64, String)>,
    /// The phase reads are being attributed to, and when it began.
    phase: Option<(&'static str, std::time::Instant)>,
    phases: BTreeMap<&'static str, PhaseStats>,
}

/// Counters, and optionally a read cache, for one pass.
#[derive(Default)]
pub struct GhPass {
    cache_reads: bool,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for GhPass {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GhPass")
            .field("cache_reads", &self.cache_reads)
            .finish_non_exhaustive()
    }
}

/// One call site's line in a [`GhPassReport`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SiteReport {
    /// Budget spent.
    pub kind: ApiKind,
    /// Endpoint shape, with SHAs, numbers and query strings elided.
    pub site: String,
    /// Children spawned.
    pub calls: u64,
    /// Answers served from the pass cache instead.
    pub cache_hits: u64,
    /// Wall time spent in those children, in milliseconds.
    pub millis: u128,
}

/// Timing for wrapper calls, split by read and write.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct WrapperTimingReport {
    /// Read calls.
    pub reads: u64,
    /// Total read wall time in seconds.
    pub read_seconds: u64,
    /// Write calls.
    pub writes: u64,
    /// Total write wall time in seconds.
    pub write_seconds: u64,
}

/// What one pass asked GitHub.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct GhPassReport {
    /// REST children spawned.
    pub rest: u64,
    /// GraphQL children spawned.
    pub graphql: u64,
    /// Reads answered from the pass cache.
    pub cache_hits: u64,
    /// Summed wall time of every child, in milliseconds. Children run
    /// concurrently during hydration, so this can exceed the pass's own time.
    pub millis: u128,
    /// Per call site, most calls first.
    pub sites: Vec<SiteReport>,
    /// Timing for calls that went through the ghapp wrapper.
    pub wrapper: WrapperTimingReport,
    /// Faster reads that were refused and answered by a slower path instead,
    /// by reason. Empty on a healthy pass; a reason that keeps appearing is a
    /// schema change or a persistent failure, not noise.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<FallbackReport>,
    /// Per-read latency by transport (`gh` or `inproc`). A read answered from
    /// a cache is not a transport call and is not counted here.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub latency: BTreeMap<String, LatencyReport>,
    /// What in-process reads cost GitHub. Absent when none ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_cost: Option<ApiCostReport>,
    /// Heads per check-rollup GraphQL query this pass, and the size the next
    /// pass will use. Absent when the size is fixed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollup_batch: Option<RollupBatchReport>,
    /// Wall time and reads per named phase of the pass, longest first. Empty
    /// when the pass names no phases.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub phases: Vec<PhaseReport>,
}

/// One named phase of a pass.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct PhaseReport {
    /// The phase name.
    pub phase: String,
    /// Wall time in the phase, in milliseconds.
    pub wall_ms: u128,
    /// REST children spawned in the phase.
    pub rest: u64,
    /// GraphQL children spawned in the phase.
    pub graphql: u64,
    /// Summed wall time of those children, in milliseconds.
    pub read_ms: u128,
    /// The phase's three most-called sites: `[site, calls, milliseconds]`.
    pub top_sites: Vec<(String, u64, u128)>,
}

/// The adaptive check-rollup batch size ([`crate::github_read::batch`]).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct RollupBatchReport {
    /// Heads per query used this pass.
    pub heads_per_query: usize,
    /// Heads per query the next pass will use.
    pub next_heads_per_query: usize,
}

/// Latency of one transport's reads during a pass.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct LatencyReport {
    /// Reads.
    pub calls: u64,
    /// Median, in milliseconds (nearest rank).
    pub p50_ms: u64,
    /// 90th percentile, in milliseconds (nearest rank).
    pub p90_ms: u64,
    /// Slowest read, in milliseconds.
    pub max_ms: u64,
    /// Reads that hit their timeout.
    pub timeouts: u64,
    /// Reads that failed without an answer for any other reason.
    pub failures: u64,
}

/// GitHub API cost of a pass's in-process reads.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct ApiCostReport {
    /// HTTP requests sent for reads, retries included.
    pub requests: u64,
    /// Requests that were retries of a transient failure.
    pub retries: u64,
    /// REST reads GitHub answered `304 Not Modified`; these do not count
    /// against the primary rate limit.
    pub conditional_hits: u64,
    /// Installation tokens minted during the pass.
    pub token_mints: u64,
    /// Lowest `x-ratelimit-remaining`, and highest `x-ratelimit-used`, seen
    /// per rate-limit resource (`core`, `graphql`, ...).
    pub rate_limit: BTreeMap<String, RateLimitSeen>,
}

/// The tightest rate-limit reading a pass saw for one resource.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct RateLimitSeen {
    /// Lowest remaining.
    pub remaining: u64,
    /// Highest used.
    pub used: u64,
}

/// How one transport call ended, for [`GhPass::record_transport`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallEnd {
    /// An answer arrived (whatever its status).
    Answered,
    /// The call hit its timeout.
    TimedOut,
    /// The call failed without an answer.
    Failed,
}

/// One reason a pass fell back from a faster read to a slower one.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct FallbackReport {
    /// What fell back, and why, in a stable short form.
    pub reason: String,
    /// How many times this pass.
    pub count: u64,
    /// The last refusal's message, bounded.
    pub last_detail: String,
}

impl GhPass {
    /// Counters only.
    #[must_use]
    pub fn counting() -> Self {
        Self::default()
    }

    /// Counters, and reuse of [`pass_cacheable`] reads for the pass.
    #[must_use]
    pub fn caching() -> Self {
        Self {
            cache_reads: true,
            inner: Mutex::default(),
        }
    }

    /// A cached answer to `args`, when caching is on and one is held.
    pub(crate) fn cached(&self, args: &[String]) -> Option<String> {
        if !self.cache_reads || !pass_cacheable(args) {
            return None;
        }
        let mut inner = self.inner.lock().ok()?;
        let hit = inner.cache.get(args).cloned()?;
        *inner.cache_hits.entry(site(args)).or_default() += 1;
        Some(hit)
    }

    /// Keep a successful answer to `args` for the rest of the pass.
    pub(crate) fn remember(&self, args: &[String], stdout: &str) {
        if !self.cache_reads || !pass_cacheable(args) {
            return;
        }
        if let Ok(mut inner) = self.inner.lock() {
            inner.cache.insert(args.to_vec(), stdout.to_owned());
        }
    }

    /// Keep comment reads for the report. Approval checks still read live.
    pub(crate) fn observe_comment_read<E: std::fmt::Display>(
        &self,
        args: &[String],
        output: &Result<String, E>,
    ) {
        let [api, paginate, path, jq, projection] = args else {
            return;
        };
        let path = path.split('?').next().unwrap_or(path);
        if api == "api"
            && paginate == "--paginate"
            && jq == "--jq"
            && projection == crate::head_approval::COMMENT_RECORD_JQ
            && path.contains("/issues/")
            && path.ends_with("/comments")
            && let Ok(mut inner) = self.inner.lock()
        {
            inner.comment_reads.insert(
                path.to_owned(),
                output.as_ref().cloned().map_err(ToString::to_string),
            );
        }
    }

    pub(crate) fn observed_comments(&self, path: &str) -> Option<Result<String, String>> {
        self.inner.lock().ok()?.comment_reads.get(path).cloned()
    }

    /// Attribute the reads that follow to the named phase of the pass, and
    /// close the previous phase's wall clock. Phases are sequential; reads
    /// that run on worker threads inside a phase belong to it.
    pub(crate) fn set_phase(&self, name: &'static str) {
        if let Ok(mut inner) = self.inner.lock() {
            let now = std::time::Instant::now();
            if let Some((previous, began)) = inner.phase.take() {
                inner.phases.entry(previous).or_default().wall_millis +=
                    now.duration_since(began).as_millis();
            }
            inner.phases.entry(name).or_default();
            inner.phase = Some((name, now));
        }
    }

    /// Count one spawned child.
    pub(crate) fn record(&self, args: &[String], elapsed: Duration) {
        let is_read = crate::github_read::argv::is_read_only(args);
        if let Ok(mut inner) = self.inner.lock() {
            let key = site(args);
            if is_read && let Some((phase, _)) = inner.phase {
                let stats = inner.phases.entry(phase).or_default();
                match key.0 {
                    ApiKind::Rest => stats.rest += 1,
                    ApiKind::Graphql => stats.graphql += 1,
                }
                stats.millis += elapsed.as_millis();
                let site_stats = stats.sites.entry(key.1.clone()).or_default();
                site_stats.0 += 1;
                site_stats.1 += elapsed.as_millis();
            }
            let stats = inner.sites.entry(key).or_default();
            stats.calls += 1;
            stats.millis += elapsed.as_millis();
            let millis = elapsed.as_millis();
            if is_read {
                inner.wrapper.reads += 1;
                inner.wrapper.read_millis += millis;
            } else {
                inner.wrapper.writes += 1;
                inner.wrapper.write_millis += millis;
            }
        }
    }

    /// Count a child that used the trusted native binary, excluding it from wrapper timing.
    pub(crate) fn record_native(&self, args: &[String], elapsed: Duration) {
        self.record(args, elapsed);
        if let Ok(mut inner) = self.inner.lock()
            && crate::github_read::argv::is_read_only(args)
        {
            inner.wrapper.reads = inner.wrapper.reads.saturating_sub(1);
            inner.wrapper.read_millis = inner
                .wrapper
                .read_millis
                .saturating_sub(elapsed.as_millis());
        }
    }

    /// Time one transport call (`gh` or `inproc`).
    pub fn record_transport(&self, transport: &'static str, elapsed: Duration, end: CallEnd) {
        if let Ok(mut inner) = self.inner.lock() {
            let stats = inner.transports.entry(transport).or_default();
            stats
                .millis
                .push(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
            match end {
                CallEnd::Answered => {}
                CallEnd::TimedOut => stats.timeouts += 1,
                CallEnd::Failed => stats.failures += 1,
            }
        }
    }

    /// Add one in-process read's request cost.
    pub(crate) fn record_inproc_cost(&self, meta: &crate::github_read::CallMeta) {
        if let Ok(mut inner) = self.inner.lock() {
            let cost = &mut inner.cost;
            cost.attempts += u64::from(meta.attempts);
            cost.retries += u64::from(meta.attempts.saturating_sub(1));
            cost.conditional_hits += u64::from(meta.conditional_hit);
            cost.token_mints += u64::from(meta.minted);
            if let Some(limit) = &meta.rate_limit {
                let entry = cost
                    .rate_limit
                    .entry(limit.resource.clone())
                    .or_insert((u64::MAX, 0));
                entry.0 = entry.0.min(limit.remaining);
                entry.1 = entry.1.max(limit.used);
            }
        }
    }

    /// Count one fallback from a faster read to a slower one.
    pub(crate) fn record_fallback(&self, reason: &str, detail: &str) {
        if let Ok(mut inner) = self.inner.lock() {
            let entry = inner
                .fallbacks
                .entry(reason.to_owned())
                .or_insert((0, String::new()));
            entry.0 += 1;
            entry.1 = detail.chars().take(300).collect();
        }
    }

    /// Everything counted so far.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn report(&self) -> GhPassReport {
        let Ok(inner) = self.inner.lock() else {
            return GhPassReport::default();
        };
        let mut keys = inner
            .sites
            .keys()
            .chain(inner.cache_hits.keys())
            .cloned()
            .collect::<Vec<_>>();
        keys.sort();
        keys.dedup();
        let seconds = |millis: u128| u64::try_from(millis / 1000).unwrap_or(u64::MAX);
        let mut report = GhPassReport {
            wrapper: WrapperTimingReport {
                reads: inner.wrapper.reads,
                read_seconds: seconds(inner.wrapper.read_millis),
                writes: inner.wrapper.writes,
                write_seconds: seconds(inner.wrapper.write_millis),
            },
            ..GhPassReport::default()
        };
        for key in keys {
            let (calls, millis) = inner
                .sites
                .get(&key)
                .map_or((0, 0), |stats| (stats.calls, stats.millis));
            let cache_hits = inner.cache_hits.get(&key).copied().unwrap_or(0);
            match key.0 {
                ApiKind::Rest => report.rest += calls,
                ApiKind::Graphql => report.graphql += calls,
            }
            report.cache_hits += cache_hits;
            report.millis += millis;
            report.sites.push(SiteReport {
                kind: key.0,
                site: key.1,
                calls,
                cache_hits,
                millis,
            });
        }
        report.fallbacks = inner
            .fallbacks
            .iter()
            .map(|(reason, (count, detail))| FallbackReport {
                reason: reason.clone(),
                count: *count,
                last_detail: detail.clone(),
            })
            .collect();
        for (transport, stats) in &inner.transports {
            let mut sorted = stats.millis.clone();
            sorted.sort_unstable();
            report.latency.insert(
                (*transport).to_owned(),
                LatencyReport {
                    calls: sorted.len() as u64,
                    p50_ms: nearest_rank(&sorted, 50),
                    p90_ms: nearest_rank(&sorted, 90),
                    max_ms: sorted.last().copied().unwrap_or(0),
                    timeouts: stats.timeouts,
                    failures: stats.failures,
                },
            );
        }
        if inner.transports.contains_key(INPROC) {
            let cost = &inner.cost;
            report.api_cost = Some(ApiCostReport {
                requests: cost.attempts,
                retries: cost.retries,
                conditional_hits: cost.conditional_hits,
                token_mints: cost.token_mints,
                rate_limit: cost
                    .rate_limit
                    .iter()
                    .map(|(resource, (remaining, used))| {
                        (
                            resource.clone(),
                            RateLimitSeen {
                                remaining: *remaining,
                                used: *used,
                            },
                        )
                    })
                    .collect(),
            });
        }
        let now = std::time::Instant::now();
        report.phases = inner
            .phases
            .iter()
            .map(|(name, stats)| {
                let open = match inner.phase {
                    Some((current, began)) if current == *name => {
                        now.duration_since(began).as_millis()
                    }
                    _ => 0,
                };
                let mut sites = stats
                    .sites
                    .iter()
                    .map(|(site, (calls, millis))| (site.clone(), *calls, *millis))
                    .collect::<Vec<_>>();
                sites.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
                sites.truncate(3);
                PhaseReport {
                    phase: (*name).to_owned(),
                    wall_ms: stats.wall_millis + open,
                    rest: stats.rest,
                    graphql: stats.graphql,
                    read_ms: stats.millis,
                    top_sites: sites,
                }
            })
            .collect();
        report.phases.sort_by(|left, right| {
            right
                .wall_ms
                .cmp(&left.wall_ms)
                .then(left.phase.cmp(&right.phase))
        });
        report.sites.sort_by(|left, right| {
            right
                .calls
                .cmp(&left.calls)
                .then(left.site.cmp(&right.site))
        });
        report
    }
}

/// Transport label for reads run through `gh`.
pub const GH: &str = "gh";
/// Transport label for reads answered in process.
pub const INPROC: &str = "inproc";

/// Nearest-rank percentile of an ascending slice; 0 when empty.
fn nearest_rank(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (pct * sorted.len()).div_ceil(100).max(1);
    sorted[rank.min(sorted.len()) - 1]
}

/// `gh api` flags that take a value.
const API_VALUE_FLAGS: &[&str] = &[
    "-X",
    "--method",
    "-H",
    "--header",
    "-f",
    "--raw-field",
    "-F",
    "--field",
    "-q",
    "--jq",
    "-t",
    "--template",
    "--input",
    "--cache",
    "--hostname",
    "-p",
    "--preview",
];

/// Flags that make `gh api` write, or send a body.
const API_WRITE_FLAGS: &[&str] = &[
    "-X",
    "--method",
    "-f",
    "--raw-field",
    "-F",
    "--field",
    "--input",
];

/// The endpoint a `gh api` command names, and whether it carries a write flag.
fn api_endpoint(args: &[String]) -> Option<(&str, bool)> {
    if args.first().map(String::as_str) != Some("api") {
        return None;
    }
    let mut writes = false;
    let mut endpoint = None;
    let mut rest = args[1..].iter();
    while let Some(arg) = rest.next() {
        let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
        if API_WRITE_FLAGS.contains(&flag) {
            writes = true;
        }
        if API_VALUE_FLAGS.contains(&arg.as_str()) {
            rest.next();
        } else if arg.starts_with('-') {
            // `--paginate`, `--slurp`, `--flag=value` and the like.
        } else if endpoint.is_none() {
            endpoint = Some(arg.as_str());
        }
    }
    endpoint.map(|endpoint| (endpoint, writes))
}

fn is_full_sha(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Whether one pass may reuse a successful answer to `args`. See the module
/// documentation for what qualifies and why.
#[must_use]
pub fn pass_cacheable(args: &[String]) -> bool {
    let Some((endpoint, writes)) = api_endpoint(args) else {
        return false;
    };
    if writes {
        return false;
    }
    let (path, query) = endpoint
        .trim_start_matches('/')
        .split_once('?')
        .unwrap_or((endpoint.trim_start_matches('/'), ""));
    let segments = path.split('/').collect::<Vec<_>>();
    let ["repos", owner, name, rest @ ..] = segments.as_slice() else {
        return false;
    };
    if owner.is_empty() || name.is_empty() {
        return false;
    }
    match rest {
        ["commits", sha] | ["git", "commits" | "trees" | "blobs", sha] => is_full_sha(sha),
        ["compare", range] => range
            .split_once("...")
            .is_some_and(|(base, head)| is_full_sha(base) && is_full_sha(head)),
        ["contents", path @ ..] => {
            !path.is_empty() && query.split('&').any(|pair| pair.starts_with("ref="))
        }
        ["rules", "branches", branch] | ["branches", branch, "protection", ..] => {
            !branch.is_empty()
        }
        _ => false,
    }
}

/// The budget and endpoint shape `args` spends, for counting.
#[must_use]
pub fn site(args: &[String]) -> (ApiKind, String) {
    let command = args.first().map_or("", String::as_str);
    if let Some((endpoint, _)) = api_endpoint(args) {
        if endpoint.trim_start_matches('/') == "graphql" {
            return (ApiKind::Graphql, graphql_site(args));
        }
        return (ApiKind::Rest, rest_site(endpoint));
    }
    let sub = args.get(1).map_or("", String::as_str);
    let kind = match command {
        // `gh pr`, `gh issue` and `gh repo` read and write through GraphQL.
        "pr" | "issue" | "repo" => ApiKind::Graphql,
        _ => ApiKind::Rest,
    };
    (kind, format!("gh {command} {sub}").trim_end().to_owned())
}

fn rest_site(endpoint: &str) -> String {
    let path = endpoint
        .trim_start_matches('/')
        .split('?')
        .next()
        .unwrap_or_default();
    let shape = path
        .split('/')
        .enumerate()
        .map(|(index, segment)| {
            if is_full_sha(segment) {
                "{sha}".to_owned()
            } else if segment.contains("...") {
                "{range}".to_owned()
            } else if !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()) {
                "{n}".to_owned()
            } else if index == 1 || index == 2 {
                // Owner and repository: one pass reads one repository.
                "*".to_owned()
            } else {
                segment.to_owned()
            }
        })
        .collect::<Vec<_>>();
    // Keep the shape short: the branch or file under a policy endpoint is
    // the same site whatever it names.
    let mut shape = shape;
    if let Some(position) = shape
        .iter()
        .position(|segment| segment == "contents" || segment == "branches")
    {
        shape.truncate(position + 1);
    }
    format!("api {}", shape.join("/"))
}

/// The first field a GraphQL query selects under its root (or under
/// `repository`), so different queries count separately.
fn graphql_site(args: &[String]) -> String {
    let query = args
        .iter()
        .find_map(|arg| arg.strip_prefix("query="))
        .unwrap_or_default();
    let operation = if query.trim_start().starts_with("mutation") {
        "mutation"
    } else {
        "query"
    };
    let body = query
        .find("repository(")
        .and_then(|start| query[start..].find('{').map(|open| start + open + 1))
        .or_else(|| query.find('{').map(|open| open + 1))
        .map_or("", |start| &query[start..]);
    let field = body
        .trim_start()
        .split(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
        .next()
        .unwrap_or_default();
    format!("graphql {operation} {field}").trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_owned()).collect()
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn content_addressed_and_policy_reads_are_cacheable() {
        for args in [
            argv(&["api", &format!("repos/o/r/commits/{SHA}")]),
            argv(&[
                "api",
                &format!("repos/o/r/commits/{SHA}"),
                "--jq",
                ".commit.committer.date",
            ]),
            argv(&["api", &format!("repos/o/r/git/blobs/{SHA}")]),
            argv(&["api", &format!("repos/o/r/compare/{SHA}...{SHA}")]),
            argv(&[
                "api",
                "-H",
                "Accept: application/vnd.github.raw+json",
                "repos/o/r/contents/.shipyard/config.toml?ref=main",
            ]),
            argv(&["api", "repos/o/r/rules/branches/main", "--paginate"]),
            argv(&[
                "api",
                "repos/o/r/branches/main/protection/required_status_checks",
            ]),
        ] {
            assert!(pass_cacheable(&args), "{args:?}");
        }
    }

    #[test]
    fn live_and_write_reads_are_never_cacheable() {
        for args in [
            // Anything a head's admission reads live.
            argv(&["api", "--paginate", "repos/o/r/pulls/7/reviews"]),
            argv(&["api", "--paginate", "repos/o/r/issues/7/comments"]),
            argv(&["api", &format!("repos/o/r/commits/{SHA}/check-runs?page=1")]),
            argv(&["api", &format!("repos/o/r/commits/{SHA}/statuses?page=1")]),
            argv(&["api", "repos/o/r/pulls/7"]),
            argv(&["api", "repos/o/r"]),
            argv(&["api", "graphql", "-f", "query=query{viewer{login}}"]),
            argv(&["pr", "view", "7", "--repo", "o/r"]),
            // A compare against a moving branch name.
            argv(&["api", &format!("repos/o/r/compare/main...{SHA}")]),
            // A commit by branch name.
            argv(&["api", "repos/o/r/commits/main"]),
            // A file at the default ref, which moves.
            argv(&["api", "repos/o/r/contents/README.md"]),
            // Writes, whatever the endpoint.
            argv(&["api", "-X", "DELETE", "repos/o/r/rules/branches/main"]),
            argv(&[
                "api",
                "--method=PATCH",
                &format!("repos/o/r/git/blobs/{SHA}"),
            ]),
            argv(&["api", "repos/o/r/contents/x?ref=main", "-f", "content=x"]),
        ] {
            assert!(!pass_cacheable(&args), "{args:?}");
        }
    }

    #[test]
    fn sites_elide_identity_and_split_budgets() {
        assert_eq!(
            site(&argv(&[
                "api",
                &format!("repos/o/r/commits/{SHA}/check-runs?page=2")
            ])),
            (
                ApiKind::Rest,
                "api repos/*/*/commits/{sha}/check-runs".to_owned()
            )
        );
        assert_eq!(
            site(&argv(&["api", "--paginate", "repos/o/r/pulls/12/reviews"])),
            (ApiKind::Rest, "api repos/*/*/pulls/{n}/reviews".to_owned())
        );
        assert_eq!(
            site(&argv(&[
                "api",
                "graphql",
                "-f",
                "query=query($o:String!){repository(owner:$o,name:$n){mergeQueue(branch:$b){x}}}"
            ])),
            (ApiKind::Graphql, "graphql query mergeQueue".to_owned())
        );
        assert_eq!(
            site(&argv(&["pr", "list", "--repo", "o/r"])),
            (ApiKind::Graphql, "gh pr list".to_owned())
        );
    }

    #[test]
    fn reads_are_attributed_to_the_named_phase() {
        let pass = GhPass::default();
        let reviews = argv(&["api", "repos/o/r/pulls/7/reviews"]);
        let view = argv(&["pr", "view", "7", "--repo", "o/r", "--json", "state"]);
        pass.record(&reviews, Duration::from_millis(10));
        pass.set_phase("observe");
        pass.record(&reviews, Duration::from_millis(20));
        pass.set_phase("dwell");
        pass.record(&view, Duration::from_millis(30));
        pass.record(&view, Duration::from_millis(40));
        std::thread::sleep(Duration::from_millis(5));
        let report = pass.report();
        // A read before any phase is counted in the totals but in no phase.
        assert_eq!(report.rest + report.graphql, 4);
        let by_name = |name: &str| {
            report
                .phases
                .iter()
                .find(|phase| phase.phase == name)
                .unwrap()
        };
        assert_eq!(
            (by_name("observe").rest, by_name("observe").graphql),
            (1, 0)
        );
        assert_eq!((by_name("dwell").rest, by_name("dwell").graphql), (0, 2));
        assert_eq!(by_name("dwell").read_ms, 70);
        assert_eq!(
            by_name("dwell").top_sites,
            vec![("gh pr view".to_owned(), 2, 70)]
        );
        // The open phase reports its wall time so far.
        assert!(by_name("dwell").wall_ms >= 5);
    }

    #[test]
    fn writes_are_not_attributed_to_the_named_phase() {
        let pass = GhPass::default();
        pass.set_phase("apply");
        let write = argv(&["api", "repos/o/r/issues/7/comments", "-f", "body=x"]);
        pass.record(&write, Duration::from_millis(12));

        let phase = pass
            .report()
            .phases
            .into_iter()
            .find(|phase| phase.phase == "apply")
            .expect("named phase");
        assert_eq!((phase.rest, phase.graphql, phase.read_ms), (0, 0, 0));
        assert!(phase.top_sites.is_empty());
    }

    #[test]
    fn a_pass_without_phases_reports_none() {
        let pass = GhPass::default();
        pass.record(
            &argv(&["api", "repos/o/r/pulls/7/reviews"]),
            Duration::from_millis(1),
        );
        assert!(pass.report().phases.is_empty());
    }

    #[test]
    fn caching_reuses_only_successful_cacheable_answers() {
        let pass = GhPass::caching();
        let policy = argv(&["api", "repos/o/r/contents/.shipyard/config.toml?ref=main"]);
        let reviews = argv(&["api", "repos/o/r/pulls/7/reviews"]);
        assert_eq!(pass.cached(&policy), None);
        pass.remember(&policy, "[auto_merge]");
        pass.remember(&reviews, "[]");
        assert_eq!(pass.cached(&policy).as_deref(), Some("[auto_merge]"));
        assert_eq!(pass.cached(&reviews), None);
        assert_eq!(pass.report().cache_hits, 1);

        let counting = GhPass::counting();
        counting.remember(&policy, "[auto_merge]");
        assert_eq!(counting.cached(&policy), None);
    }

    #[test]
    fn report_splits_wrapper_read_and_write_timing() {
        let pass = GhPass::counting();
        pass.record(
            &argv(&["api", "repos/o/r/pulls/1"]),
            Duration::from_millis(1_250),
        );
        pass.record(
            &argv(&["api", "repos/o/r/issues/1/comments", "-f", "body=x"]),
            Duration::from_millis(2_500),
        );
        let wrapper = pass.report().wrapper;
        assert_eq!((wrapper.reads, wrapper.read_seconds), (1, 1));
        assert_eq!((wrapper.writes, wrapper.write_seconds), (1, 2));
    }

    #[test]
    fn report_totals_each_budget() {
        let pass = GhPass::counting();
        pass.record(
            &argv(&["api", "repos/o/r/pulls/1"]),
            Duration::from_millis(5),
        );
        pass.record(
            &argv(&["api", "repos/o/r/pulls/2"]),
            Duration::from_millis(5),
        );
        pass.record(&argv(&["pr", "list"]), Duration::from_millis(1));
        let report = pass.report();
        assert_eq!((report.rest, report.graphql, report.millis), (2, 1, 11));
        assert_eq!(report.sites[0].site, "api repos/*/*/pulls/{n}");
        assert_eq!(report.sites[0].calls, 2);
    }
}
