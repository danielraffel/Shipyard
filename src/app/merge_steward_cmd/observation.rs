use super::{
    BTreeMap, CapacityPreemptionPolicy, CliFailure, DateTime, Duration, GitHubActions, Instant,
    MergeQueueSnapshot, ObservedPr, Path, RepoObservation, RequiredCheck, StewardCheck, StewardJob,
    StewardPullRequest, StewardRun, Utc, Value, is_admin_protection_denied,
    is_capacity_preemption_workflow, is_full_sha, is_implicitly_managed,
    is_private_free_entitlement,
};
use crate::required_check_policy::{
    classic_required_checks, encode_path_segment as encode_policy_path_segment,
    evaluated_required_checks as parse_evaluated_required_checks, normalize_required_checks,
};
use chrono::SecondsFormat;

const BOUNDED_GH_STDOUT_BYTES: usize = 4 * 1024 * 1024;
const BOUNDED_GH_STDERR_BYTES: usize = 64 * 1024;
const MAX_MERGE_QUEUE_PAGES: usize = 10;
// Keep the GraphQL connection bounded well below gh's 1,000-row maximum. The
// release smoke gate uses the same read with the Actions token, where a 1,000
// row request has repeatedly produced 502/EOF responses despite a 48-PR repo.
const MAX_OPEN_PR_ROWS: usize = 200;
const MAX_COMPLETED_MERGE_GROUP_RUNS: usize = 20;
type MergeQueueSnapshotWithBase = (
    bool,
    BTreeMap<u64, u64>,
    BTreeMap<u64, String>,
    BTreeMap<u64, String>,
    Option<String>,
);

pub(super) fn resolve_repos(mut repos: Vec<String>, cwd: &Path) -> Result<Vec<String>, CliFailure> {
    if repos.is_empty() {
        repos.push(super::super::runner_cmd::resolve_repo_slug(None, cwd)?);
    }
    repos.sort();
    repos.dedup();
    for repo in &repos {
        let Some((owner, name)) = repo.split_once('/') else {
            return Err(CliFailure::new(
                1,
                format!("invalid repository slug `{repo}`"),
            ));
        };
        if owner.is_empty() || name.is_empty() || name.contains('/') {
            return Err(CliFailure::new(
                1,
                format!("invalid repository slug `{repo}`"),
            ));
        }
    }
    Ok(repos)
}

pub(super) fn observe_repo(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
    preempt_capacity: bool,
) -> Result<RepoObservation, String> {
    observe_repo_with_status_history(actions, repo, base, preempt_capacity, None)
}

/// [`observe_repo`], reusing the commit-status histories an earlier pass
/// kept at `status_history` when the live rollup shows them current (see
/// [`super::head_rollup`]).
pub(super) fn observe_repo_with_status_history(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
    preempt_capacity: bool,
    status_history: Option<&Path>,
) -> Result<RepoObservation, String> {
    observe_repo_for(
        actions,
        repo,
        base,
        preempt_capacity,
        status_history,
        PrCensus::Steward,
    )
}

/// [`observe_repo`] for the runner admission gate, which reads the open pull
/// requests as [`PrCensus::Admission`].
pub(super) fn observe_repo_for_admission(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
) -> Result<RepoObservation, String> {
    observe_repo_for(actions, repo, base, false, None, PrCensus::Admission)
}

fn observe_repo_for(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
    preempt_capacity: bool,
    status_history: Option<&Path>,
    census: PrCensus,
) -> Result<RepoObservation, String> {
    let settings = gh_json(
        actions,
        &["api".to_owned(), format!("repos/{repo}")],
        "repository settings",
    )?;
    let repo = canonical_repo_name(&settings)?;
    let allow_auto_merge = settings
        .get("allow_auto_merge")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let evaluated_rules = evaluated_branch_rules(actions, &repo, base)?;
    let required_checks =
        required_checks_with_evaluated_rules(actions, &repo, base, &evaluated_rules)?;
    let (merge_queue, queue_positions, merge_group_heads, merge_group_enqueued_at, base_sha) =
        merge_queue_snapshot_with_base(actions, &repo, base)?;
    let mut prs = pull_requests_for(actions, &repo, base, &queue_positions, census)?;
    let mut history =
        status_history.map(|path| super::head_rollup::StatusHistory::load(path, &repo));
    hydrate_census_check_identities_for(
        actions,
        &repo,
        &required_checks,
        &mut prs,
        history.as_mut(),
        census,
    )?;
    let mut runs = active_runs(actions, &repo)?;
    let capacity_preemption_policy = CapacityPreemptionPolicy::for_repository(&repo);
    let front_head = queue_positions
        .iter()
        .min_by_key(|(_, position)| **position)
        .and_then(|(number, _)| merge_group_heads.get(number))
        .map(String::as_str);
    let preemption_error = if preempt_capacity {
        hydrate_preemption_jobs(
            actions,
            &repo,
            front_head,
            &capacity_preemption_policy,
            &mut runs,
        )
        .err()
    } else {
        None
    };
    Ok(RepoObservation {
        repo,
        base: base.to_owned(),
        allow_auto_merge,
        merge_queue,
        required_checks,
        prs,
        runs,
        merge_group_heads,
        merge_group_enqueued_at,
        base_sha,
        capacity_preemption_policy,
        preemption_error,
        merge_queue_grouping: merge_queue_grouping(&evaluated_rules),
    })
}

/// Fields `pr_next_action_snapshot` reads for one pull request: the census
/// fields plus the state, diff size and merge time only a single-PR read
/// needs.
pub(super) const PR_VIEW_FIELDS: &str = "id,number,state,isDraft,baseRefName,headRefOid,headRefName,mergeStateStatus,autoMergeRequest,labels,author,changedFiles,mergedAt,createdAt,isCrossRepository";

/// One open pull request in the shape [`observe_repo`] gives a repository:
/// the same policy and queue reads, one census row (`row`, a `gh pr view`
/// answer with [`PR_VIEW_FIELDS`]), and no run census, which only the
/// coalescing and preemption plans read.
pub(super) fn observe_pull_request(
    actions: &GitHubActions,
    settings: &Value,
    base: &str,
    row: &Value,
) -> Result<RepoObservation, String> {
    let repo = canonical_repo_name(settings)?;
    let allow_auto_merge = settings
        .get("allow_auto_merge")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let evaluated_rules = evaluated_branch_rules(actions, &repo, base)?;
    let required_checks =
        required_checks_with_evaluated_rules(actions, &repo, base, &evaluated_rules)?;
    let (merge_queue, queue_positions, merge_group_heads, merge_group_enqueued_at, base_sha) =
        merge_queue_snapshot_with_base(actions, &repo, base)?;
    let mut prs = vec![parse_pr(row, &queue_positions)?];
    hydrate_empty_diff_facts(actions, &repo, base, &mut prs);
    hydrate_census_check_identities(actions, &repo, &required_checks, &mut prs)?;
    let capacity_preemption_policy = CapacityPreemptionPolicy::for_repository(&repo);
    Ok(RepoObservation {
        repo,
        base: base.to_owned(),
        allow_auto_merge,
        merge_queue,
        required_checks,
        prs,
        runs: Vec::new(),
        merge_group_heads,
        merge_group_enqueued_at,
        base_sha,
        capacity_preemption_policy,
        preemption_error: None,
        merge_queue_grouping: merge_queue_grouping(&evaluated_rules),
    })
}

/// The repository facts that decide how a head is admitted, without the
/// pull-request and run census `observe_repo` also loads.
pub(super) fn admission_policy(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
) -> Result<crate::merge_steward::StewardPolicy, String> {
    let settings = gh_json(
        actions,
        &["api".to_owned(), format!("repos/{repo}")],
        "repository settings",
    )?;
    let repo = canonical_repo_name(&settings)?;
    let allow_auto_merge = settings
        .get("allow_auto_merge")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let evaluated_rules = evaluated_branch_rules(actions, &repo, base)?;
    let required_checks =
        required_checks_with_evaluated_rules(actions, &repo, base, &evaluated_rules)?;
    let (merge_queue, ..) = merge_queue_snapshot(actions, &repo, base)?;
    Ok(crate::merge_steward::StewardPolicy {
        merge_queue,
        native_auto_merge: allow_auto_merge,
        approval_context: crate::merge_steward::DEFAULT_APPROVAL_CONTEXT.to_owned(),
        required_checks,
        opt_out_label: String::new(),
        provenance_blocking_labels: Vec::new(),
        managed_label: None,
        handoff_context: String::new(),
        max_transient_reruns: 0,
        ejection_guards: crate::merge_steward::EjectionGuards::from_config(
            &|argv: &[String]| actions.run_gh(argv).map_err(|error| error.to_string()),
            &repo,
            base,
            merge_queue,
        ),
    })
}

pub(super) fn canonical_repo_name(settings: &Value) -> Result<String, String> {
    let full_name = settings
        .get("full_name")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "repository settings missing canonical full_name".to_owned())?;
    let Some((owner, name)) = full_name.split_once('/') else {
        return Err("repository settings returned malformed canonical full_name".to_owned());
    };
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return Err("repository settings returned malformed canonical full_name".to_owned());
    }
    Ok(full_name.to_owned())
}

pub(super) fn gh_json(
    actions: &GitHubActions,
    args: &[String],
    purpose: &str,
) -> Result<Value, String> {
    let raw = actions
        .run_gh(args)
        .map_err(|error| format!("{purpose} failed: {error}"))?;
    serde_json::from_str(&raw)
        .map_err(|error| format!("{purpose} returned malformed JSON: {error}"))
}

pub(super) fn gh_json_timeout(
    actions: &GitHubActions,
    args: &[String],
    purpose: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let raw = actions
        .run_gh_with_timeout(args, timeout)
        .map_err(|error| format!("{purpose} failed: {error}"))?;
    serde_json::from_str(&raw)
        .map_err(|error| format!("{purpose} returned malformed JSON: {error}"))
}

/// Longest one attempt of a deadline-bound read may run. A stalled request
/// rarely recovers, so capping the first attempt leaves budget for a fresh
/// one instead of letting a single hung call spend the whole deadline.
const BOUNDED_READ_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(15);
/// A retry with less time than this left is not started.
const BOUNDED_READ_RETRY_FLOOR: Duration = Duration::from_secs(1);

/// Read JSON from GitHub before `deadline`. Every caller is a read, so a
/// timed-out or transiently failed first attempt gets one more attempt within
/// the same deadline; the deadline itself never moves.
pub(super) fn gh_json_before(
    actions: &GitHubActions,
    args: &[String],
    purpose: &str,
    deadline: Instant,
) -> Result<Value, String> {
    gh_json_before_with_attempt_timeout(
        actions,
        args,
        purpose,
        deadline,
        BOUNDED_READ_ATTEMPT_TIMEOUT,
    )
}

pub(super) fn gh_json_before_with_attempt_timeout(
    actions: &GitHubActions,
    args: &[String],
    purpose: &str,
    deadline: Instant,
    attempt_timeout: Duration,
) -> Result<Value, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(format!("{purpose} exceeded its bounded deadline"));
    }
    let attempt = |timeout: Duration| {
        actions
            .run_gh_with_timeout_bounded(
                args,
                timeout,
                BOUNDED_GH_STDOUT_BYTES,
                BOUNDED_GH_STDERR_BYTES,
            )
            .map_err(|error| error.to_string())
    };
    let raw = match attempt(remaining.min(attempt_timeout)) {
        Ok(raw) => raw,
        Err(first) => {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !is_retryable_read_failure(&first) || remaining < BOUNDED_READ_RETRY_FLOOR {
                return Err(format!("{purpose} failed: {first}"));
            }
            attempt(remaining.min(attempt_timeout)).map_err(|second| {
                format!("{purpose} failed after one retry: {second} (first attempt: {first})")
            })?
        }
    };
    serde_json::from_str(&raw)
        .map_err(|error| format!("{purpose} returned malformed JSON: {error}"))
}

/// Failures a fresh attempt of the same read can plausibly cure: a local
/// timeout, a gateway error, or a dropped connection. Authorization, rate
/// limits, and not-found answers are not retried.
pub(super) fn is_retryable_read_failure(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "timed out after",
        "http 500",
        "http 502",
        "http 503",
        "http 504",
        "connection reset",
        "unexpected eof",
        "tls handshake timeout",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

pub(super) fn gh_json_with_deadline(
    actions: &GitHubActions,
    args: &[String],
    purpose: &str,
    deadline: Option<Instant>,
) -> Result<Value, String> {
    deadline.map_or_else(
        || gh_json(actions, args, purpose),
        |deadline| gh_json_before(actions, args, purpose, deadline),
    )
}

pub(super) fn required_checks(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
) -> Result<Vec<RequiredCheck>, String> {
    let evaluated_rules = evaluated_branch_rules(actions, repo, base)?;
    required_checks_with_evaluated_rules(actions, repo, base, &evaluated_rules)
}

pub(super) fn required_checks_with_evaluated_rules(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
    evaluated_rules: &Value,
) -> Result<Vec<RequiredCheck>, String> {
    let encoded_base = encode_path_segment(base);
    let args = vec![
        "api".to_owned(),
        format!("repos/{repo}/branches/{encoded_base}/protection/required_status_checks"),
    ];
    let raw = match actions.run_gh(&args) {
        Ok(raw) => raw,
        Err(error)
            if is_private_free_entitlement(&error.to_string())
                || is_admin_protection_denied(&error.to_string()) =>
        {
            return evaluated_required_checks(evaluated_rules);
        }
        Err(error) if error.to_string().contains("HTTP 404") => {
            return evaluated_required_checks(evaluated_rules);
        }
        Err(error) => return Err(format!("required-check policy read failed: {error}")),
    };
    let value: Value = serde_json::from_str(&raw)
        .map_err(|error| format!("required-check policy returned malformed JSON: {error}"))?;
    let mut checks = classic_required_checks(&value)?;
    checks.extend(evaluated_required_checks(evaluated_rules)?);
    Ok(normalize_required_checks(checks))
}

/// The `grouping_strategy` of the merge queue rule among the evaluated
/// branch rules (`--paginate --slurp`: a list of pages, or one list).
pub(super) fn merge_queue_grouping(evaluated_rules: &Value) -> Option<String> {
    let rows: Vec<&Value> = match evaluated_rules.as_array() {
        Some(items) if items.iter().all(Value::is_array) => {
            items.iter().filter_map(Value::as_array).flatten().collect()
        }
        Some(items) => items.iter().collect(),
        None => Vec::new(),
    };
    rows.into_iter()
        .find(|rule| rule.get("type").and_then(Value::as_str) == Some("merge_queue"))
        .and_then(|rule| rule.pointer("/parameters/grouping_strategy"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

pub(super) fn evaluated_branch_rules(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
) -> Result<Value, String> {
    let encoded_base = encode_path_segment(base);
    gh_json(
        actions,
        &[
            "api".to_owned(),
            format!("repos/{repo}/rules/branches/{encoded_base}"),
            "--paginate".to_owned(),
            "--slurp".to_owned(),
        ],
        "evaluated branch rules",
    )
}

pub(super) fn encode_path_segment(value: &str) -> String {
    encode_policy_path_segment(value)
}

pub(super) fn evaluated_required_checks(value: &Value) -> Result<Vec<RequiredCheck>, String> {
    parse_evaluated_required_checks(value)
}

pub(super) fn merge_queue_snapshot(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
) -> Result<MergeQueueSnapshot, String> {
    merge_queue_snapshot_with_deadline(actions, repo, base, None)
}

fn merge_queue_snapshot_with_base(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
) -> Result<MergeQueueSnapshotWithBase, String> {
    let (snapshot, pages, base_sha) =
        load_merge_queue_snapshot_once_with_base(actions, repo, base, None)?;
    if !snapshot.0 || pages == 1 {
        return Ok((snapshot.0, snapshot.1, snapshot.2, snapshot.3, base_sha));
    }
    let (confirmation, confirmation_pages, confirmation_sha) =
        load_merge_queue_snapshot_once_with_base(actions, repo, base, None)?;
    if confirmation_pages != pages || confirmation != snapshot || confirmation_sha != base_sha {
        return Err(
            "merge queue changed during pagination; refusing an inconsistent snapshot".to_owned(),
        );
    }
    Ok((snapshot.0, snapshot.1, snapshot.2, snapshot.3, base_sha))
}

pub(super) fn merge_queue_snapshot_before(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
    deadline: Instant,
) -> Result<MergeQueueSnapshot, String> {
    merge_queue_snapshot_with_deadline(actions, repo, base, Some(deadline))
}

fn merge_queue_snapshot_with_deadline(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
    deadline: Option<Instant>,
) -> Result<MergeQueueSnapshot, String> {
    let (snapshot, pages, _) = load_merge_queue_snapshot_once(actions, repo, base, deadline)?;
    if !snapshot.0 || pages == 1 {
        return Ok(snapshot);
    }
    let (confirmation, confirmation_pages, _) =
        load_merge_queue_snapshot_once(actions, repo, base, deadline)?;
    if confirmation_pages != pages || confirmation != snapshot {
        return Err(
            "merge queue changed during pagination; refusing an inconsistent snapshot".to_owned(),
        );
    }
    Ok(snapshot)
}

/// One page of a base branch's merge queue.
pub(super) const MERGE_QUEUE_QUERY: &str = "query($owner:String!,$name:String!,$branch:String!,$cursor:String){repository(owner:$owner,name:$name){mergeQueue(branch:$branch){entries(first:100,after:$cursor){nodes{position enqueuedAt headCommit{oid} pullRequest{number}} pageInfo{hasNextPage endCursor}}}}}";
const MERGE_QUEUE_QUERY_WITH_IDENTITY: &str = "query($owner:String!,$name:String!,$branch:String!,$cursor:String){repository(owner:$owner,name:$name){mergeQueue(branch:$branch){entries(first:100,after:$cursor){nodes{id position enqueuedAt headCommit{oid} pullRequest{number headRefOid}} pageInfo{hasNextPage endCursor}}}}}";
const MERGE_QUEUE_QUERY_WITH_BASE: &str = "query($owner:String!,$name:String!,$branch:String!,$qualifiedBase:String!,$cursor:String){repository(owner:$owner,name:$name){ref(qualifiedName:$qualifiedBase){target{oid}} mergeQueue(branch:$branch){entries(first:100,after:$cursor){nodes{position enqueuedAt headCommit{oid} pullRequest{number}} pageInfo{hasNextPage endCursor}}}}}";

type QueueIdentities = BTreeMap<u64, (String, String)>;

pub(super) fn merge_queue_snapshot_with_identity(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
) -> Result<(MergeQueueSnapshot, QueueIdentities), String> {
    let mut identities = QueueIdentities::new();
    let (snapshot, pages, _) = load_merge_queue_snapshot_once_inner(
        actions,
        repo,
        base,
        None,
        MERGE_QUEUE_QUERY_WITH_IDENTITY,
        Some(&mut identities),
    )?;
    if snapshot.0 && pages > 1 {
        let mut confirmed = QueueIdentities::new();
        let (confirmation, confirmed_pages, _) = load_merge_queue_snapshot_once_inner(
            actions,
            repo,
            base,
            None,
            MERGE_QUEUE_QUERY_WITH_IDENTITY,
            Some(&mut confirmed),
        )?;
        if confirmation != snapshot || confirmed_pages != pages || confirmed != identities {
            return Err("merge queue identity changed during pagination".to_owned());
        }
    }
    Ok((snapshot, identities))
}

fn load_merge_queue_snapshot_once(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
    deadline: Option<Instant>,
) -> Result<(MergeQueueSnapshot, usize, Option<String>), String> {
    load_merge_queue_snapshot_once_inner(actions, repo, base, deadline, MERGE_QUEUE_QUERY, None)
}

fn load_merge_queue_snapshot_once_inner(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
    deadline: Option<Instant>,
    query: &str,
    mut identities: Option<&mut QueueIdentities>,
) -> Result<(MergeQueueSnapshot, usize, Option<String>), String> {
    // `gh api graphql` has no `--repo` flag. Scope the authenticated client
    // instead so repository-specific token helpers still receive provenance
    // while the argv remains valid for the native GitHub CLI.
    let actions = actions.clone().with_repo_override(repo);
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| format!("invalid repository slug `{repo}`"))?;
    let mut positions = BTreeMap::new();
    let mut heads = BTreeMap::new();
    let mut enqueued = BTreeMap::new();
    let mut base_sha = None;
    let mut cursor: Option<String> = None;
    let mut seen_cursors = std::collections::BTreeSet::new();
    for page in 1..=MAX_MERGE_QUEUE_PAGES {
        let mut args = vec![
            "api".to_owned(),
            "graphql".to_owned(),
            "-f".to_owned(),
            format!("query={query}"),
            "-F".to_owned(),
            format!("owner={owner}"),
            "-F".to_owned(),
            format!("name={name}"),
            "-F".to_owned(),
            format!("branch={base}"),
        ];
        if query.contains("qualifiedBase") {
            args.extend(["-F".to_owned(), format!("qualifiedBase=refs/heads/{base}")]);
        }
        if let Some(cursor) = cursor.as_deref() {
            args.extend(["-F".to_owned(), format!("cursor={cursor}")]);
        }
        let value = match gh_json_with_deadline(&actions, &args, "merge-queue policy", deadline) {
            Ok(value) => value,
            Err(error) if page == 1 && is_private_free_entitlement(&error) => {
                return Ok((
                    (false, BTreeMap::new(), BTreeMap::new(), BTreeMap::new()),
                    page,
                    base_sha,
                ));
            }
            Err(error) => return Err(error),
        };
        if value
            .get("errors")
            .and_then(Value::as_array)
            .is_some_and(|errors| !errors.is_empty())
        {
            let text = value.to_string();
            if page == 1 && is_private_free_entitlement(&text) {
                return Ok((
                    (false, BTreeMap::new(), BTreeMap::new(), BTreeMap::new()),
                    page,
                    None,
                ));
            }
            return Err(format!("merge-queue GraphQL errors: {text}"));
        }
        let Some(queue) = value.pointer("/data/repository/mergeQueue") else {
            return Err("merge-queue response missing repository.mergeQueue".to_owned());
        };
        if base_sha.is_none() {
            base_sha = value
                .pointer("/data/repository/ref/target/oid")
                .and_then(Value::as_str)
                .filter(|sha| is_full_sha(sha))
                .map(str::to_owned);
        }
        if queue.is_null() {
            if page == 1 {
                return Ok((
                    (false, BTreeMap::new(), BTreeMap::new(), BTreeMap::new()),
                    page,
                    base_sha,
                ));
            }
            return Err("merge-queue response became unavailable during pagination".to_owned());
        }
        if identities.is_some() && value.get("errors").is_some() {
            return Err("merge-queue identity response has GraphQL errors".to_owned());
        }
        append_merge_queue_nodes(
            queue,
            &mut positions,
            &mut heads,
            &mut enqueued,
            identities.as_deref_mut(),
        )?;
        let Some(next_cursor) = merge_queue_next_cursor(queue)? else {
            return Ok(((true, positions, heads, enqueued), page, base_sha));
        };
        if page == MAX_MERGE_QUEUE_PAGES {
            return Err(format!(
                "merge queue exceeds {} entries; refusing a partial snapshot",
                MAX_MERGE_QUEUE_PAGES * 100
            ));
        }
        if !seen_cursors.insert(next_cursor.to_owned()) {
            return Err("merge-queue pagination repeated endCursor".to_owned());
        }
        cursor = Some(next_cursor.to_owned());
    }
    unreachable!("bounded merge-queue pagination returns from every page")
}

fn load_merge_queue_snapshot_once_with_base(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
    deadline: Option<Instant>,
) -> Result<(MergeQueueSnapshot, usize, Option<String>), String> {
    load_merge_queue_snapshot_once_inner(
        actions,
        repo,
        base,
        deadline,
        MERGE_QUEUE_QUERY_WITH_BASE,
        None,
    )
}

fn append_merge_queue_nodes(
    queue: &Value,
    positions: &mut BTreeMap<u64, u64>,
    heads: &mut BTreeMap<u64, String>,
    enqueued: &mut BTreeMap<u64, String>,
    identities: Option<&mut QueueIdentities>,
) -> Result<(), String> {
    let nodes = queue
        .pointer("/entries/nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| "merge-queue response missing entries.nodes".to_owned())?;
    if nodes.len() > 100 {
        return Err("merge-queue page exceeds the requested 100 entries".to_owned());
    }
    let mut identities = identities;
    for node in nodes {
        let Some(number) = node.pointer("/pullRequest/number").and_then(Value::as_u64) else {
            return Err("merge-queue entry missing PR number".to_owned());
        };
        if positions.contains_key(&number) {
            return Err(format!(
                "merge-queue pagination repeated PR #{number}; refusing an overlapping snapshot"
            ));
        }
        let Some(position) = node.get("position").and_then(Value::as_u64) else {
            return Err(format!("merge-queue PR #{number} missing position"));
        };
        if let Some(identities) = identities.as_deref_mut() {
            let id = node
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| format!("merge-queue PR #{number} missing entry ID"))?;
            let pr_head = node
                .pointer("/pullRequest/headRefOid")
                .and_then(Value::as_str)
                .filter(|head| is_full_sha(head))
                .ok_or_else(|| format!("merge-queue PR #{number} missing PR head"))?;
            identities.insert(number, (id.to_owned(), pr_head.to_owned()));
        }
        positions.insert(number, position);
        let Some(enqueued_at) = node.get("enqueuedAt").and_then(Value::as_str) else {
            return Err(format!("merge-queue PR #{number} missing enqueuedAt"));
        };
        enqueued.insert(number, enqueued_at.to_owned());
        if let Some(head) = node
            .pointer("/headCommit/oid")
            .and_then(Value::as_str)
            .filter(|head| is_full_sha(head))
        {
            heads.insert(number, head.to_owned());
        }
    }
    Ok(())
}

fn merge_queue_next_cursor(queue: &Value) -> Result<Option<&str>, String> {
    let page_info = queue
        .pointer("/entries/pageInfo")
        .ok_or_else(|| "merge-queue response missing entries.pageInfo".to_owned())?;
    let has_next_page = page_info
        .get("hasNextPage")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            "merge-queue response missing boolean entries.pageInfo.hasNextPage".to_owned()
        })?;
    if !has_next_page {
        return Ok(None);
    }
    page_info
        .get("endCursor")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty())
        .map(Some)
        .ok_or_else(|| {
            "merge-queue response has next page without a non-empty endCursor".to_owned()
        })
}

/// Fields shared by open-PR listing and live admission revalidation.
///
/// Only scalar fields and single-node or flat connections belong here. Some
/// fields are deliberately absent because their cost multiplies across every
/// open pull request and the whole read then fails wholesale exactly when the
/// backlog is deepest -- which is when admission is needed most:
///
/// - `statusCheckRollup` costs roughly 19 KB per pull request and exceeds
///   GitHub's response budget. Checks are reconstructed per head in
///   `hydrate_required_check_identities`, for the only pull requests that can
///   have them consulted.
/// - `body` can make the bulk response too large for the restricted
///   token. Owner markers are read for capped page candidates.
/// - `commits` nests an `authors` connection inside the commit connection, so a
///   page of pull requests requests over 500,000 possible nodes and GitHub
///   refuses the query outright. The only consumer is the owner fallback for an
///   owner wake, which [`hydrate_owner`] reads per pull request on demand.
pub(super) const OPEN_PR_LIST_FIELDS: &str = "id,number,isDraft,baseRefName,headRefOid,headRefName,mergeStateStatus,autoMergeRequest,labels,author,changedFiles,createdAt,isCrossRepository";

/// [`OPEN_PR_LIST_FIELDS`] without `mergeStateStatus`, for
/// [`PrCensus::Admission`]. GitHub works that field out per row, which makes
/// it the slowest one in the list.
pub(super) const ADMISSION_PR_LIST_FIELDS: &str = "id,number,isDraft,baseRefName,headRefOid,headRefName,autoMergeRequest,labels,author,changedFiles,createdAt,isCrossRepository";

/// Which facts a census of the open pull requests has to carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PrCensus {
    /// Everything a steward decision reads, the merge state included.
    Steward,
    /// What the runner admission gate compares: each head, its labels, and the
    /// handoff status of a head with the managed label. The merge state of
    /// every row is `UNKNOWN`, so no decision that reads it may use this
    /// census.
    Admission,
}

impl PrCensus {
    const fn list_fields(self) -> &'static str {
        match self {
            Self::Steward => OPEN_PR_LIST_FIELDS,
            Self::Admission => ADMISSION_PR_LIST_FIELDS,
        }
    }

    /// Whether this census needs the checks of `pr`. Admission excludes a pull
    /// request without the managed label whatever its checks say.
    fn needs_checks(self, pr: &ObservedPr) -> bool {
        match self {
            Self::Steward => checks_are_consulted(pr) && checks_can_change_decision(pr),
            Self::Admission => has_managed_label(pr),
        }
    }
}

/// Fields read per pull request to resolve the owner a wake is addressed to.
pub(super) const OWNER_VIEW_FIELDS: &str = "body,commits";

/// The owner named by an observed row, when the row carries enough to decide.
///
/// A whence session in the body is authoritative. Without one the owner falls
/// back to the last commit's author, which is only known when the row carries
/// `commits`; a row without them leaves the owner unresolved rather than
/// guessing, and [`hydrate_owner`] completes it when a wake needs it.
pub(super) fn observed_owner(row: &Value) -> Option<String> {
    let whence = row
        .get("body")
        .and_then(Value::as_str)
        .and_then(crate::pr_fold::whence_session);
    if whence.is_some() || row.get("commits").is_some() {
        Some(crate::app::pr_status_cmd::owner_for(row))
    } else {
        None
    }
}

/// Resolve the owner of one pull request, reading its body and commits only
/// when the bulk observation could not decide.
pub(super) fn hydrate_owner(
    actions: &GitHubActions,
    repo: &str,
    pr: &ObservedPr,
) -> Result<String, String> {
    if let Some(owner) = &pr.owner {
        return Ok(owner.clone());
    }
    let args = [
        "pr".to_owned(),
        "view".to_owned(),
        pr.fact.number.to_string(),
        "--repo".to_owned(),
        repo.to_owned(),
        "--json".to_owned(),
        OWNER_VIEW_FIELDS.to_owned(),
    ];
    let view = gh_json(actions, &args, "PR owner")?;
    Ok(crate::app::pr_status_cmd::owner_for(&view))
}

pub(super) fn pull_requests(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
    positions: &BTreeMap<u64, u64>,
) -> Result<Vec<ObservedPr>, String> {
    pull_requests_for(actions, repo, base, positions, PrCensus::Steward)
}

pub(super) fn pull_requests_for(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
    positions: &BTreeMap<u64, u64>,
    census: PrCensus,
) -> Result<Vec<ObservedPr>, String> {
    let args = vec![
        "pr".to_owned(),
        "list".to_owned(),
        "--repo".to_owned(),
        repo.to_owned(),
        "--state".to_owned(),
        "open".to_owned(),
        "--base".to_owned(),
        base.to_owned(),
        "--limit".to_owned(),
        MAX_OPEN_PR_ROWS.to_string(),
        "--json".to_owned(),
        census.list_fields().to_owned(),
    ];
    let value = match gh_json(actions, &args, "open PR list") {
        Ok(value) => value,
        Err(error) if transient_open_pr_error(&error) => {
            let rest_args = vec![
                "api".to_owned(),
                format!(
                    "repos/{repo}/pulls?state=open&base={}&per_page=100&page=1",
                    encode_path_segment(base)
                ),
            ];
            let rest = gh_json(actions, &rest_args, "open PR REST fallback")?;
            let rows = rest
                .as_array()
                .ok_or_else(|| "open PR REST fallback was not an array".to_owned())?;
            if rows.len() == 100 {
                return Err(
                    "open PR REST fallback reached 100; refusing a possibly partial snapshot"
                        .to_owned(),
                );
            }
            let mut rows = rows.iter().map(rest_pull_request_row).collect::<Vec<_>>();
            if census == PrCensus::Steward {
                hydrate_rest_merge_states(actions, repo, positions, &mut rows);
            }
            Value::Array(rows)
        }
        Err(error) => return Err(error),
    };
    let rows = value
        .as_array()
        .ok_or_else(|| "open PR list was not an array".to_owned())?;
    if rows.len() == MAX_OPEN_PR_ROWS {
        return Err(format!(
            "open PR list reached {MAX_OPEN_PR_ROWS}; refusing a possibly partial snapshot"
        ));
    }
    let mut prs = rows
        .iter()
        .map(|row| parse_pr(row, positions))
        .collect::<Result<Vec<_>, _>>()?;
    hydrate_empty_diff_facts(actions, repo, base, &mut prs);
    Ok(prs)
}

/// REST exposes both counts without loading every commit in the bulk GraphQL
/// census. A failed or stale read leaves the commit count unknown.
fn hydrate_empty_diff_facts(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
    prs: &mut [ObservedPr],
) {
    for pr in prs.iter_mut().filter(|pr| pr.fact.changed_files == Some(0)) {
        let args = [
            "api".to_owned(),
            format!("repos/{repo}/pulls/{}", pr.fact.number),
        ];
        let Ok(live) = gh_json(actions, &args, "empty-diff PR counts") else {
            continue;
        };
        if live.pointer("/head/sha").and_then(Value::as_str) != Some(pr.fact.head_sha.as_str())
            || live.pointer("/base/ref").and_then(Value::as_str) != Some(base)
        {
            continue;
        }
        pr.fact.changed_files = live.get("changed_files").and_then(Value::as_u64);
        pr.fact.commit_count = live.get("commits").and_then(Value::as_u64);
    }
}

fn transient_open_pr_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    [
        "bad gateway",
        "http 502",
        "http 504",
        "gateway timeout",
        "service unavailable",
        "connection aborted",
        "connection closed",
        "connection refused",
        "connection reset",
        "timed out",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Number of concurrent per-pull-request reads during hydration.
const HYDRATION_CONCURRENCY: usize = 4;

/// Run `work` over `items` with at most [`HYDRATION_CONCURRENCY`] in flight.
///
/// The first error wins and stops further items from starting, so a failing
/// read still fails the pass exactly as the sequential loop did.
fn run_bounded<T: Send>(
    items: Vec<T>,
    work: &(impl Fn(T) -> Result<(), String> + Sync),
) -> Result<(), String> {
    if items.len() < 2 {
        return items.into_iter().try_for_each(work);
    }
    let workers = HYDRATION_CONCURRENCY.min(items.len());
    let queue = std::sync::Mutex::new(items);
    let first_error = std::sync::Mutex::new(None::<String>);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    if first_error.lock().is_ok_and(|error| error.is_some()) {
                        return;
                    }
                    let Some(item) = queue.lock().ok().and_then(|mut queue| queue.pop()) else {
                        return;
                    };
                    if let Err(error) = work(item)
                        && let Ok(mut slot) = first_error.lock()
                    {
                        slot.get_or_insert(error);
                    }
                }
            });
        }
    });
    match first_error.into_inner() {
        Ok(None) => Ok(()),
        Ok(Some(error)) => Err(error),
        Err(_) => Err("hydration worker panicked".to_owned()),
    }
}

/// The REST list endpoint omits `mergeable_state`; only `GET pulls/{n}`
/// carries it. Read it for the rows that can still be admitted. A row that
/// cannot be read keeps no state, which parses as `UNKNOWN` and is refused by
/// the native arming backstop.
fn hydrate_rest_merge_states(
    actions: &GitHubActions,
    repo: &str,
    positions: &BTreeMap<u64, u64>,
    rows: &mut [Value],
) {
    let candidates = rows
        .iter_mut()
        .filter(|row| {
            let number = row.get("number").and_then(Value::as_u64);
            row.get("isDraft").and_then(Value::as_bool) == Some(false)
                && number.is_some_and(|number| !positions.contains_key(&number))
                && row
                    .get("headRefOid")
                    .and_then(Value::as_str)
                    .is_some_and(is_full_sha)
        })
        .collect::<Vec<_>>();
    let _ = run_bounded(candidates, &|row: &mut Value| {
        let Some(number) = row.get("number").and_then(Value::as_u64) else {
            return Ok(());
        };
        if let Some(head) = row.get("headRefOid").and_then(Value::as_str)
            && let Ok(Some(state)) = rest_merge_state(actions, repo, number, head)
        {
            row["mergeStateStatus"] = Value::String(state);
        }
        Ok(())
    });
}

pub(super) fn rest_merge_state(
    actions: &GitHubActions,
    repo: &str,
    number: u64,
    head: &str,
) -> Result<Option<String>, String> {
    let live = gh_json(
        actions,
        &["api".to_owned(), format!("repos/{repo}/pulls/{number}")],
        "open PR merge state",
    )?;
    let same_head = live.pointer("/head/sha").and_then(Value::as_str) == Some(head);
    Ok(live
        .get("mergeable_state")
        .and_then(Value::as_str)
        .filter(|_| same_head)
        .map(str::to_ascii_uppercase))
}

fn rest_pull_request_row(value: &Value) -> Value {
    let mut row = serde_json::Map::new();
    row.insert(
        "id".to_owned(),
        value
            .get("node_id")
            .cloned()
            .or_else(|| value.get("id").map(|id| Value::String(id.to_string())))
            .unwrap_or(Value::Null),
    );
    row.insert(
        "number".to_owned(),
        value.get("number").cloned().unwrap_or(Value::Null),
    );
    row.insert(
        "isDraft".to_owned(),
        value.get("draft").cloned().unwrap_or(Value::Bool(true)),
    );
    row.insert(
        "baseRefName".to_owned(),
        value.pointer("/base/ref").cloned().unwrap_or(Value::Null),
    );
    row.insert(
        "headRefOid".to_owned(),
        value.pointer("/head/sha").cloned().unwrap_or(Value::Null),
    );
    row.insert(
        "headRefName".to_owned(),
        value.pointer("/head/ref").cloned().unwrap_or(Value::Null),
    );
    row.insert(
        "mergeStateStatus".to_owned(),
        value.get("mergeable_state").cloned().unwrap_or(Value::Null),
    );
    row.insert(
        "autoMergeRequest".to_owned(),
        value.get("auto_merge").cloned().unwrap_or(Value::Null),
    );
    row.insert(
        "labels".to_owned(),
        value
            .get("labels")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    row.insert(
        "createdAt".to_owned(),
        value.get("created_at").cloned().unwrap_or(Value::Null),
    );
    let head_repo = value
        .pointer("/head/repo/full_name")
        .and_then(Value::as_str);
    let base_repo = value
        .pointer("/base/repo/full_name")
        .and_then(Value::as_str);
    row.insert(
        "isCrossRepository".to_owned(),
        head_repo
            .zip(base_repo)
            .map_or(Value::Null, |(head, base)| {
                Value::Bool(!head.eq_ignore_ascii_case(base))
            }),
    );
    // Force the normal REST check/status hydration path below. The marker is
    // represented by the same 100-entry sentinel used for a truncated GraphQL
    // rollup, while parse_check ignores the null entries.
    row.insert(
        "statusCheckRollup".to_owned(),
        Value::Array((0..100).map(|_| Value::Null).collect()),
    );
    Value::Object(row)
}

pub(super) fn parse_pr(row: &Value, positions: &BTreeMap<u64, u64>) -> Result<ObservedPr, String> {
    let number = row
        .get("number")
        .and_then(Value::as_u64)
        .ok_or_else(|| "PR row missing number".to_owned())?;
    let node_id = row
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| format!("PR #{number} missing node ID"))?
        .to_owned();
    let labels = row
        .get("labels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|label| label.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let rollup = row.get("statusCheckRollup").and_then(Value::as_array);
    let checks = rollup.map_or_else(Vec::new, |rollup| {
        rollup.iter().filter_map(parse_check).collect()
    });
    let fact = StewardPullRequest {
        number,
        changed_files: row.get("changedFiles").and_then(Value::as_u64),
        commit_count: None,
        head_sha: row
            .get("headRefOid")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        head_branch: row
            .get("headRefName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        author: row
            .get("author")
            .and_then(|author| author.get("login"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        draft: row.get("isDraft").and_then(Value::as_bool).unwrap_or(true),
        merge_state: row
            .get("mergeStateStatus")
            .and_then(Value::as_str)
            .unwrap_or("UNKNOWN")
            .to_owned(),
        auto_merge_active: row
            .get("autoMergeRequest")
            .is_some_and(|request| !request.is_null()),
        queue_position: positions.get(&number).copied(),
        labels,
        checks,
        created_at: row
            .get("createdAt")
            .and_then(Value::as_str)
            .map(str::to_owned),
        cross_repository: row.get("isCrossRepository").and_then(Value::as_bool),
    };
    // A rollup that is present but at the page cap may be incomplete. A rollup
    // that is absent entirely was never observed, which is not the same as a
    // head with no checks -- so it must not be reported as a complete empty set.
    // Implicitly managed fleet pull requests consult checks just like explicit
    // handoffs, so they must also be marked for per-head hydration.
    let check_rollup_maybe_truncated = rollup.map_or_else(
        || {
            fact.labels
                .iter()
                .any(|label| label.eq_ignore_ascii_case(super::MANAGED_LABEL))
                || is_implicitly_managed(&fact)
        },
        |checks| checks.len() == 100,
    );
    Ok(ObservedPr {
        node_id,
        owner: observed_owner(row),
        fact,
        check_rollup_maybe_truncated,
    })
}

pub(super) fn parse_check(value: &Value) -> Option<StewardCheck> {
    match value.get("__typename").and_then(Value::as_str)? {
        "CheckRun" => Some(StewardCheck {
            name: value.get("name")?.as_str()?.to_owned(),
            source: crate::merge_steward::StewardCheckSource::CheckRun,
            app_id: value
                .pointer("/checkSuite/app/databaseId")
                .or_else(|| value.pointer("/app/id"))
                .and_then(Value::as_u64),
            status: value.get("status")?.as_str()?.to_owned(),
            conclusion: value
                .get("conclusion")
                .and_then(Value::as_str)
                .filter(|conclusion| !conclusion.is_empty())
                .map(str::to_owned),
            run_id: value
                .get("detailsUrl")
                .and_then(Value::as_str)
                .and_then(run_id_from_url),
            observed_at: value
                .get("completedAt")
                .and_then(Value::as_str)
                .or_else(|| value.get("startedAt").and_then(Value::as_str))
                .or_else(|| value.get("createdAt").and_then(Value::as_str))
                .map(str::to_owned),
            check_id: value.get("databaseId").and_then(Value::as_u64).or_else(|| {
                value
                    .get("detailsUrl")
                    .and_then(Value::as_str)
                    .and_then(crate::merge_steward::job_id_from_url)
            }),
            description: None,
        }),
        "StatusContext" => {
            let state = value.get("state")?.as_str()?;
            Some(StewardCheck {
                name: value.get("context")?.as_str()?.to_owned(),
                source: crate::merge_steward::StewardCheckSource::StatusContext,
                app_id: None,
                status: if matches!(state, "PENDING" | "EXPECTED") {
                    "IN_PROGRESS"
                } else {
                    "COMPLETED"
                }
                .to_owned(),
                conclusion: match state {
                    "SUCCESS" => Some("SUCCESS".to_owned()),
                    "ERROR" | "FAILURE" => Some("FAILURE".to_owned()),
                    _ => None,
                },
                run_id: value
                    .get("targetUrl")
                    .and_then(Value::as_str)
                    .and_then(run_id_from_url),
                observed_at: value
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                check_id: None,
                description: None,
            })
        }
        _ => None,
    }
}

pub(super) fn hydrate_required_check_identities(
    actions: &GitHubActions,
    repo: &str,
    required_checks: &[RequiredCheck],
    prs: &mut [ObservedPr],
) -> Result<(), String> {
    hydrate_required_check_identities_with_deadline(actions, repo, required_checks, prs, None)
}

/// Hydrate check identity for a whole open-pull-request census.
///
/// Hydration costs one round trip per pull request, so over a census it scales
/// with the backlog -- the same coupling that makes a global snapshot fail
/// exactly when the queue is deepest. Only a managed pull request can have its
/// checks reach a decision, so the census hydrates those and leaves the rest
/// (see [`PrCensus::needs_checks`]), while the single-pull-request callers
/// below still hydrate unconditionally.
pub(super) fn hydrate_census_check_identities(
    actions: &GitHubActions,
    repo: &str,
    required_checks: &[RequiredCheck],
    prs: &mut [ObservedPr],
) -> Result<(), String> {
    hydrate_census_check_identities_for(
        actions,
        repo,
        required_checks,
        prs,
        None,
        PrCensus::Steward,
    )
}

/// [`hydrate_census_check_identities`] for the rows `census` needs, with an
/// optional store of status histories read on earlier passes.
///
/// A head without a usable rollup row (every census row, since the bulk list
/// leaves the rollup out) needs its complete check set. Those heads are read
/// [`super::head_rollup::HEADS_PER_QUERY`] at a time through one GraphQL
/// rollup query, with each head's status history read over REST only when
/// the rollup shows it may have changed. The store, when given, is rewritten
/// to hold exactly the histories this census used.
pub(super) fn hydrate_census_check_identities_for(
    actions: &GitHubActions,
    repo: &str,
    required_checks: &[RequiredCheck],
    prs: &mut [ObservedPr],
    history: Option<&mut super::head_rollup::StatusHistory>,
    census: PrCensus,
) -> Result<(), String> {
    let (complete, partial): (Vec<_>, Vec<_>) = prs
        .iter_mut()
        .filter(|pr| census.needs_checks(pr))
        .partition(|pr| pr.check_rollup_maybe_truncated && is_full_sha(&pr.fact.head_sha));
    run_bounded(partial, &|pr: &mut ObservedPr| {
        hydrate_required_check_identities_with_deadline(
            actions,
            repo,
            required_checks,
            std::slice::from_mut(pr),
            None,
        )
    })?;
    // The batch size follows measured rollup latency when the pass reads in
    // process ([`crate::github_read::batch`]); otherwise it stays fixed.
    let heads_per_query = actions
        .inproc_reads()
        .and_then(crate::github_read::InprocReads::batch)
        .map_or(
            super::head_rollup::HEADS_PER_QUERY,
            crate::github_read::batch::BatchSizer::size,
        );
    let mut batches: Vec<Vec<&mut ObservedPr>> = Vec::new();
    for pr in complete {
        match batches.last_mut() {
            Some(batch) if batch.len() < heads_per_query => batch.push(pr),
            _ => batches.push(vec![pr]),
        }
    }
    let used = std::sync::Mutex::new(BTreeMap::new());
    let stored = history.as_deref();
    run_bounded(batches, &|batch: Vec<&mut ObservedPr>| {
        hydrate_complete_head_checks_batch(actions, repo, batch, stored, &used)
    })?;
    if let Some(history) = history {
        history.replace_and_save(
            used.into_inner()
                .map_err(|_| "status history collection panicked".to_owned())?,
        );
    }
    Ok(())
}

/// Complete check sets for a batch of heads from one rollup read. If the
/// rollup cannot be read whole, every head in the batch takes the per-head
/// REST path instead, which fails closed as it always has.
fn hydrate_complete_head_checks_batch(
    actions: &GitHubActions,
    repo: &str,
    batch: Vec<&mut ObservedPr>,
    history: Option<&super::head_rollup::StatusHistory>,
    used: &std::sync::Mutex<BTreeMap<String, Vec<Value>>>,
) -> Result<(), String> {
    let heads = batch
        .iter()
        .map(|pr| pr.fact.head_sha.clone())
        .collect::<Vec<_>>();
    let started = Instant::now();
    let read = super::head_rollup::read_rollups(actions, repo, &heads, None);
    if let Some(sizer) = actions
        .inproc_reads()
        .and_then(crate::github_read::InprocReads::batch)
    {
        sizer.record(started.elapsed(), read.is_ok());
    }
    let rollups = match read {
        Ok(rollups) => rollups,
        // A spent rate limit is not cured by spending two REST reads per head
        // from the same installation; the pass defers instead.
        Err(error) if super::pass_budget::is_rate_limited(&error) => return Err(error),
        Err(error) => {
            if let Some(pass) = actions.gh_pass() {
                pass.record_fallback(
                    &format!(
                        "census check rollup -> REST: {}",
                        super::head_rollup::fallback_reason(&error)
                    ),
                    &error,
                );
            }
            for pr in batch {
                hydrate_complete_head_checks(actions, repo, pr, None)?;
            }
            return Ok(());
        }
    };
    for pr in batch {
        let head = pr.fact.head_sha.clone();
        let rollup = rollups
            .get(&head)
            .ok_or_else(|| format!("current-head check rollup lost {head}"))?;
        let mut checks = rollup.check_runs.clone();
        if rollup.has_statuses {
            let rows = match history
                .and_then(|history| history.get(&head))
                .filter(|rows| rollup.history_is_current(rows))
            {
                Some(rows) => rows.to_vec(),
                None => commit_status_rows_for_head_with_deadline(actions, repo, &head, None)?,
            };
            checks.extend(rows.iter().filter_map(parse_rest_status));
            if let Ok(mut used) = used.lock() {
                used.insert(head, rows);
            }
        }
        pr.fact.checks = checks;
        pr.check_rollup_maybe_truncated = false;
    }
    Ok(())
}

/// Whether the steward could still reach a check-dependent decision for this
/// pull request.
///
/// `classify_pr` answers queued, draft, invalid-head and conflicting pull
/// requests before it weighs a required check, so those rows skip hydration.
/// A row carrying the managed label is the exception: `classify_management`
/// runs first and reads the handoff commit status from the hydrated checks, so
/// without them a labelled queued, draft or conflicting row would classify as
/// `HandoffMissing` and lose its recovery wake, success continuation and run
/// supersedence.
fn checks_can_change_decision(pr: &ObservedPr) -> bool {
    let fact = &pr.fact;
    if has_managed_label(pr) {
        return true;
    }
    fact.queue_position.is_none()
        && !fact.draft
        && is_full_sha(&fact.head_sha)
        && !matches!(
            fact.merge_state.to_ascii_uppercase().as_str(),
            "DIRTY" | "CONFLICTING"
        )
}

pub(super) fn hydrate_required_check_identities_before(
    actions: &GitHubActions,
    repo: &str,
    required_checks: &[RequiredCheck],
    prs: &mut [ObservedPr],
    deadline: Instant,
) -> Result<(), String> {
    hydrate_required_check_identities_with_deadline(
        actions,
        repo,
        required_checks,
        prs,
        Some(deadline),
    )
}

fn hydrate_required_check_identities_with_deadline(
    actions: &GitHubActions,
    repo: &str,
    required_checks: &[RequiredCheck],
    prs: &mut [ObservedPr],
    deadline: Option<Instant>,
) -> Result<(), String> {
    if !required_checks.iter().any(|check| check.app_id.is_some()) {
        for pr in prs {
            if pr.check_rollup_maybe_truncated {
                hydrate_complete_head_checks(actions, repo, pr, deadline)?;
            }
        }
        return Ok(());
    }
    for pr in prs {
        if !is_full_sha(&pr.fact.head_sha) {
            continue;
        }
        if pr.check_rollup_maybe_truncated {
            hydrate_complete_head_checks(actions, repo, pr, deadline)?;
        } else {
            pr.fact.checks.extend(check_runs_for_head_with_deadline(
                actions,
                repo,
                &pr.fact.head_sha,
                deadline,
            )?);
            hydrate_app_bound_status_identities(actions, repo, required_checks, pr, deadline)?;
        }
    }
    Ok(())
}

/// Attribute the commit statuses that can satisfy an app-bound rule.
///
/// The pull-request rollup names a commit status without its creator, so a
/// status from the bound app is indistinguishable there from anyone else's of
/// the same name. When a bound rule's context appears as a rollup status, read
/// the head's statuses over REST, which carry the creator, and add the ones
/// attributed to an app. Without this, a rule GitHub satisfies with the app's
/// status alone reads as never having run.
fn hydrate_app_bound_status_identities(
    actions: &GitHubActions,
    repo: &str,
    required_checks: &[RequiredCheck],
    pr: &mut ObservedPr,
    deadline: Option<Instant>,
) -> Result<(), String> {
    let bound_status_seen = required_checks.iter().any(|required| {
        required.app_id.is_some()
            && pr.fact.checks.iter().any(|check| {
                check.source == crate::merge_steward::StewardCheckSource::StatusContext
                    && check.name.eq_ignore_ascii_case(&required.context)
            })
    });
    if !bound_status_seen {
        return Ok(());
    }
    let statuses =
        commit_statuses_for_head_with_deadline(actions, repo, &pr.fact.head_sha, deadline)?;
    pr.fact.checks.extend(
        statuses
            .into_iter()
            .filter(|status| status.app_id.is_some()),
    );
    Ok(())
}

/// Whether this pull request's check set can reach a decision.
///
/// Every consumer of `StewardPullRequest::checks` is gated behind explicit or
/// implicit management: an ordinary unmanaged pull request is classified
/// `Unmanaged` before its checks are weighed, while fleet-authored pull
/// requests are managed before the label handoff is copied. Hydrating a head
/// whose checks cannot change an outcome costs a round trip per open pull
/// request, which is the cost that must not scale with the backlog.
fn checks_are_consulted(pr: &ObservedPr) -> bool {
    has_managed_label(pr) || is_implicitly_managed(&pr.fact)
}

fn has_managed_label(pr: &ObservedPr) -> bool {
    pr.fact
        .labels
        .iter()
        .any(|label| label.eq_ignore_ascii_case(super::MANAGED_LABEL))
}

/// `observation` with the complete check set of every pull request from a
/// bot the base adopts (`[auto_merge] adopt_bot_authors`) that the census
/// left unhydrated, or `None` when there is none.
///
/// The census reads checks only for managed pull requests
/// ([`checks_are_consulted`]), and an adopted bot's pull request is
/// unmanaged until classification sees an admissible head, so the pass reads
/// these few heads here, once it knows the base's list. A repository that
/// adopts no bot reads nothing more, and neither does a row that cannot be
/// adopted on its census facts ([`could_adopt_on_census_facts`]).
///
/// The reads are bounded like the census: nothing is read once `deadline`
/// has passed, and the first rate-limited answer stops the rest. A head
/// whose checks were not read keeps none, which classifies `Unmanaged`; a
/// failed read is returned, never guessed past.
pub(super) fn with_adoptable_bot_checks(
    actions: &GitHubActions,
    observation: &RepoObservation,
    policy: &crate::merge_steward::StewardPolicy,
    deadline: Option<Instant>,
) -> (Option<RepoObservation>, Vec<String>) {
    let candidates = observation
        .prs
        .iter()
        .enumerate()
        .filter(|(_, pr)| {
            !checks_are_consulted(pr)
                && crate::merge_steward::is_adoptable_bot_author(&pr.fact, policy)
                && could_adopt_on_census_facts(pr, policy)
        })
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return (None, Vec::new());
    }
    let mut adopted = observation.clone();
    let mut errors = Vec::new();
    for index in candidates {
        let pr = &mut adopted.prs[index];
        pr.fact.checks.clear();
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break;
        }
        if let Err(error) = hydrate_complete_head_checks(actions, &adopted.repo, pr, deadline) {
            pr.fact.checks.clear();
            let rate_limited = super::pass_budget::is_rate_limited(&error);
            errors.push(format!(
                "adopted bot pull request #{} checks unreadable: {error}",
                pr.fact.number
            ));
            if rate_limited {
                break;
            }
        }
    }
    (Some(adopted), errors)
}

/// Whether a bot's pull request could still be adopted on what the census
/// already shows: a full head that is not a draft, not conflicting, and
/// carries no opt-out, hold or provenance label. A queued row is kept: an
/// adopted queued head needs its checks to report `Queued`.
fn could_adopt_on_census_facts(
    pr: &ObservedPr,
    policy: &crate::merge_steward::StewardPolicy,
) -> bool {
    let fact = &pr.fact;
    is_full_sha(&fact.head_sha)
        && !fact.draft
        && !matches!(
            fact.merge_state.to_ascii_uppercase().as_str(),
            "DIRTY" | "CONFLICTING"
        )
        && !fact
            .labels
            .iter()
            .any(|label| label.eq_ignore_ascii_case(&policy.opt_out_label))
        && crate::merge_steward::excluded_admission_label(&fact.labels).is_none()
        && crate::merge_steward::matching_provenance_blockers(fact, policy).is_empty()
}

fn hydrate_complete_head_checks(
    actions: &GitHubActions,
    repo: &str,
    pr: &mut ObservedPr,
    deadline: Option<Instant>,
) -> Result<(), String> {
    if !is_full_sha(&pr.fact.head_sha) {
        return Ok(());
    }
    let mut checks = check_runs_for_head_with_deadline(actions, repo, &pr.fact.head_sha, deadline)?;
    checks.extend(commit_statuses_for_head_with_deadline(
        actions,
        repo,
        &pr.fact.head_sha,
        deadline,
    )?);
    pr.fact.checks = checks;
    pr.check_rollup_maybe_truncated = false;
    Ok(())
}

#[cfg(all(test, unix))]
pub(super) fn check_runs_for_head(
    actions: &GitHubActions,
    repo: &str,
    head_sha: &str,
) -> Result<Vec<StewardCheck>, String> {
    check_runs_for_head_with_deadline(actions, repo, head_sha, None)
}

fn check_runs_for_head_with_deadline(
    actions: &GitHubActions,
    repo: &str,
    head_sha: &str,
    deadline: Option<Instant>,
) -> Result<Vec<StewardCheck>, String> {
    let mut checks = Vec::new();
    for page in 1..=10 {
        let args = [
            "api".to_owned(),
            format!("repos/{repo}/commits/{head_sha}/check-runs?per_page=100&page={page}"),
        ];
        let value = match deadline {
            Some(deadline) => {
                gh_json_before(actions, &args, "current-head check identities", deadline)
            }
            None => retry_check_observation(
                || gh_json(actions, &args, "current-head check identities"),
                std::thread::sleep,
            ),
        }?;
        let rows = value
            .get("check_runs")
            .and_then(Value::as_array)
            .ok_or_else(|| "current-head check identities missing check_runs".to_owned())?;
        let count = rows.len();
        checks.extend(rows.iter().filter_map(parse_rest_check));
        if count < 100 {
            return Ok(checks);
        }
    }
    Err("current-head check runs exceed 1000; refusing partial identity scan".to_owned())
}

pub(super) fn complete_checks_for_head(
    actions: &GitHubActions,
    repo: &str,
    head_sha: &str,
) -> Result<Vec<StewardCheck>, String> {
    let mut checks = check_runs_for_head_with_deadline(actions, repo, head_sha, None)?;
    checks.extend(commit_statuses_for_head_with_deadline(
        actions, repo, head_sha, None,
    )?);
    Ok(checks)
}

// Only the read-only check-run and status endpoints use these retries. A persistent outage
// still refuses the observation; no partial check set reaches admission.
pub(super) fn retry_check_observation<T>(
    mut read: impl FnMut() -> Result<T, String>,
    mut sleep: impl FnMut(Duration),
) -> Result<T, String> {
    for attempt in 0..3 {
        match read() {
            Ok(value) => return Ok(value),
            Err(error) => {
                let transient_http = ["(HTTP 500)", "(HTTP 502)", "(HTTP 503)", "(HTTP 504)"]
                    .iter()
                    .any(|status| error.contains(status));
                if attempt == 2 || !transient_http {
                    return Err(error);
                }
                sleep(Duration::from_millis(250 << attempt));
            }
        }
    }
    unreachable!("the final attempt returns")
}

/// Every commit status of `head_sha`, oldest ones included.
pub(crate) fn commit_statuses(
    actions: &GitHubActions,
    repo: &str,
    head_sha: &str,
) -> Result<Vec<StewardCheck>, String> {
    commit_statuses_for_head_with_deadline(actions, repo, head_sha, None)
}

pub(super) fn commit_statuses_for_head_with_deadline(
    actions: &GitHubActions,
    repo: &str,
    head_sha: &str,
    deadline: Option<Instant>,
) -> Result<Vec<StewardCheck>, String> {
    Ok(
        commit_status_rows_for_head_with_deadline(actions, repo, head_sha, deadline)?
            .iter()
            .filter_map(parse_rest_status)
            .collect(),
    )
}

/// Every commit status row on `head_sha`, newest first, as REST lists them.
pub(super) fn commit_status_rows_for_head_with_deadline(
    actions: &GitHubActions,
    repo: &str,
    head_sha: &str,
    deadline: Option<Instant>,
) -> Result<Vec<Value>, String> {
    let mut rows_read = Vec::new();
    for page in 1..=10 {
        let args = [
            "api".to_owned(),
            format!("repos/{repo}/commits/{head_sha}/statuses?per_page=100&page={page}"),
        ];
        let value = match deadline {
            Some(deadline) => {
                gh_json_before(actions, &args, "current-head commit statuses", deadline)
            }
            None => retry_check_observation(
                || gh_json(actions, &args, "current-head commit statuses"),
                std::thread::sleep,
            ),
        }?;
        let rows = value
            .as_array()
            .ok_or_else(|| "current-head commit statuses were not an array".to_owned())?;
        let count = rows.len();
        rows_read.extend(rows.iter().cloned());
        if count < 100 {
            return Ok(rows_read);
        }
    }
    Err("current-head commit statuses exceed 1000; refusing partial status scan".to_owned())
}

pub(crate) fn parse_rest_check(value: &Value) -> Option<StewardCheck> {
    Some(StewardCheck {
        name: value.get("name")?.as_str()?.to_owned(),
        source: crate::merge_steward::StewardCheckSource::CheckRun,
        app_id: value.pointer("/app/id").and_then(Value::as_u64),
        status: value.get("status")?.as_str()?.to_owned(),
        conclusion: value
            .get("conclusion")
            .and_then(Value::as_str)
            .filter(|conclusion| !conclusion.is_empty())
            .map(str::to_owned),
        run_id: value
            .get("details_url")
            .and_then(Value::as_str)
            .and_then(run_id_from_url),
        observed_at: value
            .get("completed_at")
            .and_then(Value::as_str)
            .or_else(|| value.get("started_at").and_then(Value::as_str))
            .map(str::to_owned),
        check_id: value.get("id").and_then(Value::as_u64),
        description: None,
    })
}

pub(crate) fn parse_rest_status(value: &Value) -> Option<StewardCheck> {
    let state = value.get("state")?.as_str()?;
    let context = value.get("context")?.as_str()?;
    let creator = value.pointer("/creator/login").and_then(Value::as_str);
    // An approval script that predates `pending` for "no verdict yet" posts
    // `failure` with a fixed description; that head is waiting on review.
    let state = if crate::merge_steward::is_awaiting_verdict_failure(
        state,
        value.get("description").and_then(Value::as_str),
    ) {
        "pending"
    } else {
        state
    };
    Some(StewardCheck {
        name: context.to_owned(),
        source: crate::merge_steward::StewardCheckSource::StatusContext,
        app_id: crate::merge_steward::status_creator_app_id(
            creator,
            value.pointer("/creator/id").and_then(Value::as_u64),
        ),
        status: if state.eq_ignore_ascii_case("pending") {
            "IN_PROGRESS"
        } else {
            "COMPLETED"
        }
        .to_owned(),
        conclusion: if state.eq_ignore_ascii_case("success") {
            Some("SUCCESS".to_owned())
        } else if matches!(state.to_ascii_lowercase().as_str(), "error" | "failure") {
            Some("FAILURE".to_owned())
        } else {
            None
        },
        run_id: value
            .get("target_url")
            .and_then(Value::as_str)
            .and_then(run_id_from_url),
        observed_at: value
            .get("updated_at")
            .and_then(Value::as_str)
            .or_else(|| value.get("created_at").and_then(Value::as_str))
            .map(str::to_owned),
        check_id: value.get("id").and_then(Value::as_u64),
        // Anyone can post a status of a marker's name; only the fleet App's
        // keeps the text that makes it one.
        description: value
            .get("description")
            .and_then(Value::as_str)
            .filter(|_| crate::deliberate_cancel::description_counts(context, creator))
            .map(str::to_owned),
    })
}

pub(super) fn run_id_from_url(url: &str) -> Option<u64> {
    let tail = url.split("/actions/runs/").nth(1)?;
    tail.split('/').next()?.parse().ok()
}

pub(super) fn active_runs(actions: &GitHubActions, repo: &str) -> Result<Vec<StewardRun>, String> {
    let mut all = Vec::new();
    for status in ["queued", "waiting", "pending", "requested", "in_progress"] {
        for page in 1..=10 {
            let value = gh_json(
                actions,
                &[
                    "api".to_owned(),
                    format!("repos/{repo}/actions/runs?status={status}&per_page=100&page={page}"),
                ],
                "active workflow runs",
            )?;
            let rows = value
                .get("workflow_runs")
                .and_then(Value::as_array)
                .ok_or_else(|| "active workflow response missing workflow_runs".to_owned())?;
            let count = rows.len();
            for row in rows {
                all.push(parse_run(row).ok_or_else(|| {
                    "active workflow response contained malformed run".to_owned()
                })?);
            }
            if count < 100 {
                break;
            }
            if page == 10 {
                return Err("active workflow runs exceed 1000; refusing partial scan".to_owned());
            }
        }
    }
    all.sort_unstable_by_key(|run| run.id);
    all.dedup_by_key(|run| run.id);
    Ok(all)
}

/// Completed merge-group runs for the observed base. This is a bounded
/// diagnostic census used only when a base-stalled candidate exists. A failed
/// merge group is commonly ejected from the live queue before this read, so
/// filtering by current queue heads would lose the very run whose job should
/// be named. The merge-group branch retains the base identity instead.
pub(super) fn completed_merge_group_runs(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
    since: DateTime<Utc>,
    deadline: Option<Instant>,
) -> Result<Vec<StewardRun>, String> {
    let argv = vec![
        "api".to_owned(),
        completed_merge_group_runs_query(repo, since),
    ];
    let value = if let Some(deadline) = deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(Vec::new());
        }
        gh_json_timeout(actions, &argv, "completed merge-group runs", remaining)?
    } else {
        gh_json(actions, &argv, "completed merge-group runs")?
    };
    let rows = value
        .get("workflow_runs")
        .and_then(Value::as_array)
        .ok_or_else(|| "completed merge-group response missing workflow_runs".to_owned())?;
    // The newest page is enough for this bounded diagnostic census. Match the
    // merge-group branch's base component rather than live queue heads: an
    // ejected group no longer has a queue entry but its completed run remains.
    let mut candidates: Vec<&Value> = rows
        .iter()
        .filter(|row| {
            row.get("event").and_then(Value::as_str) == Some("merge_group")
                && row.get("status").and_then(Value::as_str) == Some("completed")
                && row
                    .get("head_branch")
                    .and_then(Value::as_str)
                    .is_some_and(|branch| merge_group_branch_matches_base(branch, base))
        })
        .collect();
    // GitHub normally returns newest first, but make the bounded scan explicit
    // so the first failed run is the newest one even if that ordering changes.
    candidates.sort_by(|left, right| {
        right
            .get("created_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(left.get("created_at").and_then(Value::as_str).unwrap_or(""))
    });
    let mut runs = Vec::new();
    for row in candidates.into_iter().take(MAX_COMPLETED_MERGE_GROUP_RUNS) {
        let mut run = parse_run(row)
            .ok_or_else(|| "completed merge-group response contained malformed run".to_owned())?;
        run.jobs = match deadline {
            Some(deadline) => fetch_run_jobs_before(actions, repo, run.id, deadline)?,
            None => fetch_run_jobs(actions, repo, run.id)?,
        };
        if run
            .jobs
            .iter()
            .any(super::dwell_pass::is_failed_merge_group_job)
        {
            runs.push(run);
            break;
        }
    }
    Ok(runs)
}

pub(super) fn completed_merge_group_runs_query(repo: &str, since: DateTime<Utc>) -> String {
    format!(
        "repos/{repo}/actions/runs?event=merge_group&status=completed&created=%3E{}&per_page=100",
        since.to_rfc3339_opts(SecondsFormat::Secs, true)
    )
}

pub(super) fn merge_group_branch_matches_base(branch: &str, base: &str) -> bool {
    branch.starts_with(&format!("gh-readonly-queue/{base}/"))
}

pub(super) fn parse_run(value: &Value) -> Option<StewardRun> {
    let pull_request_number = value
        .get("pull_requests")
        .and_then(Value::as_array)
        .filter(|pull_requests| pull_requests.len() == 1)
        .and_then(|pull_requests| pull_requests[0].get("number"))
        .and_then(Value::as_u64);
    Some(StewardRun {
        id: value.get("id")?.as_u64()?,
        workflow_id: value.get("workflow_id")?.as_u64()?,
        run_attempt: value
            .get("run_attempt")?
            .as_u64()
            .filter(|attempt| *attempt > 0)?,
        workflow: value.get("name")?.as_str()?.to_owned(),
        head_sha: value.get("head_sha")?.as_str()?.to_owned(),
        head_branch: value.get("head_branch")?.as_str()?.to_owned(),
        status: value.get("status")?.as_str()?.to_owned(),
        event: value.get("event")?.as_str()?.to_owned(),
        pull_request_number,
        created_at: value.get("created_at")?.as_str()?.to_owned(),
        jobs: Vec::new(),
    })
}

pub(super) fn hydrate_preemption_jobs(
    actions: &GitHubActions,
    repo: &str,
    front_head: Option<&str>,
    policy: &CapacityPreemptionPolicy,
    runs: &mut [StewardRun],
) -> Result<(), String> {
    if !policy.is_enabled() {
        return Ok(());
    }
    let Some(front_head) = front_head else {
        return Ok(());
    };
    for run in runs {
        let is_front_candidate =
            run.event == "merge_group" && front_head.eq_ignore_ascii_case(&run.head_sha);
        let is_preemption_candidate = run.event == "pull_request"
            && run.status.eq_ignore_ascii_case("in_progress")
            && is_capacity_preemption_workflow(&run.workflow, policy);
        if is_front_candidate || is_preemption_candidate {
            run.jobs = fetch_run_jobs(actions, repo, run.id)?;
        }
    }
    Ok(())
}

pub(super) fn fetch_run_jobs(
    actions: &GitHubActions,
    repo: &str,
    run_id: u64,
) -> Result<Vec<StewardJob>, String> {
    let mut all = Vec::new();
    for page in 1..=10 {
        let value = gh_json(
            actions,
            &[
                "api".to_owned(),
                format!(
                    "repos/{repo}/actions/runs/{run_id}/jobs?filter=all&per_page=100&page={page}"
                ),
            ],
            "workflow jobs",
        )?;
        let rows = value
            .get("jobs")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("workflow run {run_id} response missing jobs"))?;
        let count = rows.len();
        for row in rows {
            all.push(parse_job(row)?);
        }
        if count < 100 {
            return Ok(all);
        }
    }
    Err(format!(
        "workflow run {run_id} exceeds 1000 jobs; refusing partial scan"
    ))
}

pub(super) fn fetch_run_jobs_before(
    actions: &GitHubActions,
    repo: &str,
    run_id: u64,
    deadline: Instant,
) -> Result<Vec<StewardJob>, String> {
    let mut all = Vec::new();
    for page in 1..=10 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!("workflow run {run_id} job fetch timed out"));
        }
        let value = gh_json_timeout(
            actions,
            &[
                "api".to_owned(),
                format!(
                    "repos/{repo}/actions/runs/{run_id}/jobs?filter=all&per_page=100&page={page}"
                ),
            ],
            "workflow jobs",
            remaining,
        )?;
        let rows = value
            .get("jobs")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("workflow run {run_id} response missing jobs"))?;
        let count = rows.len();
        for row in rows {
            all.push(parse_job(row)?);
        }
        if count < 100 {
            return Ok(all);
        }
    }
    Err(format!(
        "workflow run {run_id} exceeds 1000 jobs; refusing partial scan"
    ))
}

pub(super) fn parse_job(value: &Value) -> Result<StewardJob, String> {
    Ok(StewardJob {
        // Older fixture/ledger observations may not carry a job ID. They stay
        // readable as zero, but zero can never authorize the stale-run wedge.
        id: value.get("id").and_then(Value::as_u64).unwrap_or(0),
        name: value
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "workflow job missing name".to_owned())?
            .to_owned(),
        status: value
            .get("status")
            .and_then(Value::as_str)
            .ok_or_else(|| "workflow job missing status".to_owned())?
            .to_owned(),
        conclusion: value
            .get("conclusion")
            .and_then(Value::as_str)
            .map(str::to_owned),
        labels: value
            .get("labels")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        runner_name: value
            .get("runner_name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
    })
}
