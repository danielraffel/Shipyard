use std::ffi::OsString;
use std::path::PathBuf;

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};

use crate::identity::RuntimeMode;

/// Top-level command line for Shipyard.
#[derive(Debug, Parser)]
#[command(
    author,
    version,
    about = "Cross-platform CI coordination for local, SSH, and cloud runners."
)]
pub(super) struct Cli {
    /// Emit structured JSON compatible with Shipyard's CLI contract.
    #[arg(long, global = true)]
    pub(super) json: bool,
    /// Runtime path mode. Defaults to production Shipyard paths; use
    /// `--mode isolated` for sandboxed validation.
    #[arg(long, global = true, value_enum, default_value_t = PathMode::Shipyard)]
    pub(super) mode: PathMode,
    /// Override the machine-global state root. Primarily for tests and
    /// explicit compatibility validation.
    #[arg(long, global = true, hide = true)]
    pub(super) state_dir: Option<PathBuf>,
    /// Override the machine-global config root. Primarily for tests and
    /// explicit compatibility validation.
    #[arg(long, global = true, hide = true)]
    pub(super) global_dir: Option<PathBuf>,
    /// Override the working directory used for git-branch-sensitive commands.
    #[arg(long, global = true, hide = true)]
    pub(super) cwd: Option<PathBuf>,
    #[command(subcommand)]
    pub(super) command: Command,
}

#[cfg(test)]
impl Cli {
    /// Clap builds the complete, intentionally broad command graph while
    /// parsing. Rust's default test-worker stack is smaller than the main
    /// thread used by the real CLI, so exercise that same parser on a bounded
    /// main-thread-sized stack instead of making every parser test depend on
    /// `RUST_MIN_STACK` in its environment.
    ///
    /// In a debug build the derived builder for the top-level `Command` enum
    /// takes about 1.5 MiB of stack in one frame and calls `RunnerCommand`'s,
    /// which takes about 1 MiB more, so a parse needs more than the 2 MiB a
    /// test worker gets.
    ///
    /// Visible to the rest of `app`: a test that calls `Cli::try_parse_from`
    /// from another module would otherwise resolve to clap's own method, which
    /// parses on the calling thread and overflows a default test worker.
    pub(super) fn try_parse_from<I, T>(arguments: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString>,
    {
        let arguments = arguments.into_iter().map(Into::into).collect::<Vec<_>>();
        std::thread::Builder::new()
            .name("shipyard-cli-parser-test".to_owned())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || <Self as Parser>::try_parse_from(arguments))
            .expect("spawn CLI parser test thread")
            .join()
            .expect("CLI parser test thread")
    }

    /// `Parser::parse_from` on the same main-thread-sized stack. Clap's own
    /// `parse_from` does not go through `try_parse_from` above, so without
    /// this every test that calls `Cli::parse_from` overflows a default test
    /// worker. On a parse error it exits the way clap's does.
    pub(super) fn parse_from<I, T>(arguments: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString>,
    {
        Self::try_parse_from(arguments).unwrap_or_else(|error| error.exit())
    }
}

#[derive(Debug, Subcommand)]
pub(super) enum Command {
    /// Internal external-writer lease guardian.
    #[command(name = "writer-domain-exec", hide = true)]
    WriterDomainExec {
        /// Protected path the external process may mutate.
        #[arg(long)]
        path: PathBuf,
        /// External command and arguments.
        #[arg(last = true, required = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
    /// Internal queue-idle admission wrapper for production-home sandbox audits.
    #[command(name = "sandbox-audit-exec", hide = true)]
    SandboxAuditExec {
        /// Stable identity for this exact audit attempt.
        #[arg(long)]
        work_id: String,
        /// Immutable source authority being audited.
        #[arg(long)]
        authority_sha: String,
        /// Internal process-custody generation. Presence selects worker mode.
        #[arg(long, hide = true)]
        worker_generation: Option<String>,
        /// Sandbox audit command and arguments.
        #[arg(last = true, required = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
    /// Internal daemon-owned queue worker.
    #[command(name = "execution-worker", hide = true)]
    ExecutionWorker {
        /// Exact durable queue job identifier.
        #[arg(long)]
        job_id: String,
        /// Unique worker generation used to reject stale PID receipts.
        #[arg(long)]
        generation: String,
    },
    /// Internal daemon-owned typed parallel-proof canary worker.
    #[command(name = "parallel-proof-canary-worker", hide = true)]
    ParallelProofCanaryWorker {
        /// Exact durable canary job identifier.
        #[arg(long)]
        job_id: String,
        /// Immutable launch generation used for receipt fencing.
        #[arg(long)]
        generation: String,
    },
    /// Print the resolved runtime paths for the selected mode.
    Paths,
    /// Show or bump a consumer repo's Shipyard version pin.
    Pin {
        /// Pin subcommand.
        #[command(subcommand)]
        command: PinCommand,
    },
    /// Install or audit the `ghapp` wrapper's guards (`queue-removal-guard`,
    /// `queue-arm-guard`, `branch-refresh-guard`) from this build's copies.
    Guards {
        /// Guards subcommand.
        #[command(subcommand)]
        command: GuardsCommand,
    },
    /// The push claim fence: refuse a push to a pull-request branch another
    /// session holds a live `repair-claim:` on, or take that claim over.
    Claim {
        /// Claim subcommand.
        #[command(subcommand)]
        command: ClaimCommand,
    },
    /// Qualify and pin immutable upstream dependencies.
    Dependency {
        /// Dependency family.
        #[command(subcommand)]
        command: DependencyCommand,
    },
    /// Inspect and switch project profiles and configuration.
    Config {
        /// Config subcommand. Defaults to `show`.
        #[command(subcommand)]
        command: Option<ConfigCommand>,
    },
    /// Inspect CI routing profiles and repo runner-placement plans.
    Ci {
        /// CI subcommand.
        #[command(subcommand)]
        command: CiCommand,
    },
    /// Record, import, and inspect runner performance metrics.
    Metrics {
        /// Metrics subcommand.
        #[command(subcommand)]
        command: Box<MetricsCommand>,
    },
    /// Run repository-local gates.
    Gate {
        /// Gate to run.
        #[command(subcommand)]
        command: GateCommand,
    },
    /// Inspect and move Shipyard GitHub auth config without secrets.
    Auth {
        /// Auth subcommand.
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// Configure Shipyard for the current project.
    Init {
        /// Show detected config output; preserves Python's current write behavior.
        #[arg(long = "discover-only")]
        discover_only: bool,
    },
    /// Generate and check CHANGELOG.md from git tags.
    Changelog {
        /// Changelog subcommand.
        #[command(subcommand)]
        command: ChangelogCommand,
    },
    /// Manage branch protection for individual branches.
    Branch {
        /// Branch subcommand.
        #[command(subcommand)]
        command: BranchCommand,
    },
    /// Manage branch protection and governance profiles.
    Governance {
        /// Governance subcommand.
        #[command(subcommand)]
        command: GovernanceCommand,
    },
    /// Daily read-only release-readiness canary for the next version.
    #[command(name = "release-canary")]
    ReleaseCanary {
        /// Release-canary subcommand.
        #[command(subcommand)]
        command: ReleaseCanaryCommand,
    },
    /// Guided `RELEASE_BOT_TOKEN` provisioning and diagnosis.
    #[command(name = "release-bot")]
    ReleaseBot {
        /// Release-bot subcommand.
        #[command(subcommand)]
        command: ReleaseBotCommand,
    },
    /// Supervise durable agent work items.
    #[command(name = "supervise")]
    WorkSupervise {
        /// Supervision subcommand.
        #[command(subcommand)]
        command: WorkSuperviseCommand,
    },
    /// Capture and update owner-request work items.
    Work {
        /// Work-item subcommand.
        #[command(subcommand)]
        command: WorkCommand,
    },
    /// Show queue, active runs, and recent results.
    Status,
    /// Show last-good-SHA evidence per target.
    Evidence {
        /// Evidence subcommand.
        #[command(subcommand)]
        command: Option<EvidenceCommand>,
        /// Branch to inspect. Defaults to current git branch or main.
        branch: Option<String>,
    },
    /// Show logs from a run.
    Logs {
        /// Job identifier.
        job_id: String,
        /// Show logs for a specific target.
        #[arg(short, long)]
        target: Option<String>,
    },
    /// Cancel a pending or running job.
    Cancel {
        /// Job identifier.
        job_id: String,
        /// Durable operator/controller reason recorded on the cancelled job.
        #[arg(long)]
        reason: Option<String>,
    },
    /// Audit or reconcile one legacy daemon orphan that has no worker receipt.
    #[command(name = "queue-reconcile-orphan")]
    QueueReconcileOrphan {
        /// Exact queue job identifier.
        job_id: String,
        /// Expected immutable submitted head (required with --apply).
        #[arg(long)]
        expected_head: Option<String>,
        /// SHA-256 of the exact durable request file (required with --apply).
        #[arg(long)]
        expected_request_sha256: Option<String>,
        /// SHA-256 of the canonical audited queue row (required with --apply).
        #[arg(long)]
        expected_job_sha256: Option<String>,
        /// Apply the exact-CAS terminalization after all live proofs pass.
        #[arg(long)]
        apply: bool,
        /// Explicitly acknowledge the bounded negative process inventory.
        #[arg(long, requires = "apply")]
        confirm_no_worker_tree: bool,
    },
    /// Quarantine one malformed raw queue row after an explicit dry run.
    #[command(name = "queue-quarantine")]
    QueueQuarantine {
        /// Exact malformed queue job identifier.
        job_id: String,
        /// Why this row is being quarantined.
        #[arg(long, default_value = "malformed queue row blocks safe cleanup")]
        reason: String,
        /// Move the row into queue-quarantine/<job-id>-<timestamp>.json.
        #[arg(long)]
        apply: bool,
    },
    /// Change the priority of a pending job.
    Bump {
        /// Job identifier.
        job_id: String,
        /// New priority.
        priority: QueuePriority,
    },
    /// Show all jobs in the queue, or triage a repository's GitHub CI backlog.
    Queue {
        /// Backlog subcommand. Omit to show Shipyard's local job queue.
        #[command(subcommand)]
        command: Option<QueueCommand>,
    },
    /// Check that open flow alerts have a current owner.
    Flow {
        /// Flow report to run.
        #[command(subcommand)]
        command: FlowCommand,
    },
    /// Hold local queue admission while an exact child mutates runner state.
    #[command(name = "queue-hold")]
    QueueHold {
        /// Queue-hold operation.
        #[command(subcommand)]
        command: QueueHoldCommand,
    },
    /// Observe GitHub pull requests and merge queue, emitting only transitions.
    #[command(name = "queue-observe")]
    QueueObserve {
        /// Owner/repo slug. Defaults to the current checkout's repo.
        #[arg(long)]
        repo: Option<String>,
        /// Base branch whose pull requests and merge queue should be observed.
        #[arg(long, default_value = "main")]
        base: String,
        /// Continue with adaptive 15/30/60/120/300-second polling.
        #[arg(long)]
        follow: bool,
        /// Override the durable canonical-state path.
        #[arg(long = "state-file")]
        state_file: Option<PathBuf>,
        /// Override the append-only transition-log path.
        #[arg(long = "transition-log")]
        transition_log: Option<PathBuf>,
        /// Replay a JSON fixture file or directory instead of querying GitHub.
        #[arg(long)]
        replay: Option<PathBuf>,
        /// Stop follow mode after this many polls. Test and supervised-run hook.
        #[arg(
            long = "max-polls",
            hide = true,
            value_parser = clap::value_parser!(u64).range(1..)
        )]
        max_polls: Option<u64>,
    },
    /// Summarize all durable queue-observer states without contacting GitHub.
    #[command(name = "queue-digest")]
    QueueDigest {
        /// Mark an observer stale after this many seconds without a fresh
        /// durable state write.
        #[arg(long, default_value_t = 900)]
        stale_after_seconds: u64,
    },
    /// Read-only flags for stuck open pull requests: repeated test failures,
    /// red-while-armed, repeated merge-queue ejections, rebase treadmills.
    ///
    /// Nothing is changed on GitHub except, with `--post-comments`, one
    /// sticky comment per flagged pull request. See docs/pr-watch.md.
    #[command(name = "pr-watch")]
    PrWatch {
        /// PR-watch subcommand.
        #[command(subcommand)]
        command: Box<PrWatchCommand>,
    },
    /// Name failed jobs' causes as `ci.cause/v1` records with C2, the
    /// rules-only failing-line extractor, and keep them.
    #[command(name = "cause")]
    Cause {
        /// Cause subcommand.
        #[command(subcommand)]
        command: Box<CauseCommand>,
    },
    /// Read the live test-reuse kill switch, or turn it off and file the
    /// tracking issue. Only the exact value `live` lets a changed-surface plan
    /// skip work; anything else, including unset or unreadable, is shadow.
    #[command(name = "reuse")]
    Reuse {
        /// Reuse subcommand.
        #[command(subcommand)]
        command: Box<ReuseCommand>,
    },
    /// Check whether the exact merge-group tree already has a valid CI receipt.
    Receipt {
        #[command(subcommand)]
        command: ReceiptCommand,
    },
    /// Explain a shadow test action key.
    #[command(name = "test")]
    Test {
        #[command(subcommand)]
        command: TestCommand,
    },
    /// Plan a fail-closed exact-head changed-surface test selection in shadow mode.
    #[command(name = "changed-surface-plan")]
    ChangedSurfacePlan {
        /// Target whose base-owned selector declaration should be evaluated.
        #[arg(long)]
        target: String,
        /// Pull request whose authenticated exact head is checked against this checkout.
        #[arg(long)]
        pr: u64,
        /// Owner/repo slug. Defaults to the current checkout's repository.
        #[arg(long)]
        repo: Option<String>,
        /// Write a shadow-only plan record under this directory instead of
        /// the host's ship state. A planner failure is recorded as
        /// `planner_error`; see docs/changed-surface-selection.md.
        #[arg(long, value_name = "DIR")]
        record: Option<PathBuf>,
    },
    /// Verify one exact-head changed-surface shadow-comparison trial.
    #[command(name = "changed-surface-trial-status")]
    ChangedSurfaceTrialStatus {
        /// Canonical owner/repo identity recorded by the activation plan.
        #[arg(long = "repo")]
        repository: String,
        /// Pull request whose exact-head shadow result is inspected.
        #[arg(long = "pr")]
        pull_request: u64,
        /// Target whose shadow-comparison receipt is inspected.
        #[arg(long)]
        target: String,
        /// Exact 40-character lowercase pull-request head SHA.
        #[arg(long = "head")]
        head_sha: String,
    },
    /// Plan or apply one default-off, receipt-only parallel-proof canary.
    #[command(name = "parallel-proof-canary")]
    ParallelProofCanary {
        /// Private strict JSON invocation file with exact proof and policy authority.
        #[arg(long, required_unless_present = "status")]
        request: Option<PathBuf>,
        /// Execute the digest-pinned adapter. Omit for no execution or mutation.
        #[arg(long, requires = "request", conflicts_with_all = ["status", "cancel"])]
        apply: bool,
        /// Inspect one durable canary job without launching or polling.
        #[arg(long, value_name = "JOB_ID", conflicts_with_all = ["request", "apply", "cancel"])]
        status: Option<String>,
        /// Request bounded cancellation using the authority in --request.
        #[arg(long, value_name = "JOB_ID", requires = "request", conflicts_with_all = ["apply", "status"])]
        cancel: Option<String>,
    },
    /// Clean up old logs, bundles, evidence, and optional ship-state.
    Cleanup {
        /// Indefinitely pin one job's logs for incident/audit preservation.
        #[arg(long, value_name = "JOB_ID")]
        pin: Option<String>,
        /// Show what would be cleaned up.
        #[arg(long = "dry-run", action = ArgAction::SetTrue, default_value_t = true)]
        dry_run: bool,
        /// Actually delete files.
        #[arg(long)]
        apply: bool,
        /// Also prune aged ship-state files.
        #[arg(long = "ship-state")]
        ship_state: bool,
        /// Instead, reclaim leftover `shipyard-validation-*` TMPDIRs whose run is
        /// gone (its owner process exited, or, for a directory with no owner
        /// file, no live process uses it as TMPDIR). Dry run unless --apply.
        #[arg(long = "validation-tmp", conflicts_with_all = ["pin", "ship_state"])]
        validation_tmp: bool,
        /// With --validation-tmp: keep anything changed more recently than this.
        #[arg(
            long = "older-than-hours",
            default_value_t = 6,
            requires = "validation_tmp"
        )]
        older_than_hours: u64,
        /// With --validation-tmp: reclaim only directories with an owner file.
        /// Scheduled cleanup uses this conservative mode; manual cleanup keeps
        /// the historical unowned-directory scan unless this flag is supplied.
        #[arg(long = "owned-only", requires = "validation_tmp")]
        owned_only: bool,
    },
    /// List, add, remove, and test validation targets.
    Targets {
        /// Targets subcommand. Defaults to `list`.
        #[command(subcommand)]
        command: Option<TargetsCommand>,
    },
    /// Manage the flaky-target quarantine list.
    Quarantine {
        /// Quarantine subcommand. Defaults to `list`.
        #[command(subcommand)]
        command: Option<QuarantineCommand>,
    },
    /// Check environment, dependencies, targets, and effective GitHub auth.
    /// Report whether each required status context can be scheduled onto a
    /// runner that exists, and self-check the classifier while doing it.
    ///
    /// Exit 0 clean, 8 when a required context will never be requested,
    /// 7 when one is requested but unschedulable, 1 when the instrument's own
    /// control lanes fail to discriminate.
    Landability {
        /// Exact OWNER/REPO. Defaults to the `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// Base branch whose protection and workflows are read.
        #[arg(long, value_name = "BRANCH")]
        base: Option<String>,
        /// Classify an existing pull request, spending up to three extra API
        /// reads to decide whether its gate was ever actually requested.
        /// Without it the classification is static and costs nothing.
        #[arg(long, value_name = "NUMBER")]
        pr: Option<u64>,
    },
    /// Report how work actually lands in a repository: merge queue, strict
    /// up-to-date protection, how to enqueue, where each required check runs,
    /// and the shape of the open backlog.
    ///
    /// Every field is measured from the GitHub API rather than read from a
    /// config file or a document, because those drift. Read-only: nothing
    /// here merges, enqueues, dispatches, or cancels.
    ///
    /// Exit 0 when the mechanism was fully determined, 9 when any headline
    /// field is UNKNOWN. An unreadable surface is never reported as absence.
    Landing {
        /// Exact OWNER/REPO. Defaults to the `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// Base branch whose landing model is reported.
        #[arg(long, value_name = "BRANCH")]
        base: Option<String>,
        /// How many recent completed runs to consider when deriving where a
        /// required check executes. Defaults to 30.
        #[arg(long = "run-sample", value_name = "COUNT")]
        run_sample: Option<usize>,
        /// Upper bound on per-run job reads spent deriving placement.
        /// Defaults to 15. Zero skips placement entirely.
        #[arg(long = "max-job-reads", value_name = "COUNT")]
        max_job_reads: Option<usize>,
        /// Instead of the repository model, report one pull request. The
        /// first line is the VERDICT to quote (RED / PENDING / GREEN /
        /// UNKNOWN on the current head's required checks, failing tests,
        /// REPEAT or shared-failure evidence, queue state), from a bounded
        /// set of reads whose count is printed. Then its merge-queue state
        /// (queued, armed, ejected, never armed, merged) from GraphQL queue
        /// membership and timeline history, with the field each fact came
        /// from. Exit 9 when either is UNKNOWN.
        #[arg(long, value_name = "NUMBER")]
        pr: Option<u64>,
    },
    /// Perform one routine release-movement act after checking its policy.
    ///
    /// `--retrigger` closes and reopens a pull request so GitHub rebuilds a
    /// stale merge ref: only when it is open, not queued or armed, no live
    /// repair claim holds it, required runs reported at the exact head and
    /// none is running, and `--reason` says why. `--release-hold` removes
    /// `shipyard:no-auto-merge`: only when every required check is green at
    /// the exact head, the steward's gate counts an exact-head APPROVE, and
    /// every `hold-condition:` the hold comment names is met, or `--decision`
    /// names a DECISIONS entry that names this pull request. Never on a pull
    /// request the caller authored or approved. Writes go through `ghapp`
    /// and its guards; each act posts one audit comment and appends one line
    /// to `advance.jsonl` in the state directory. Defect dequeues are not an
    /// act here: they keep their own audited path. Exits 0 acted, 1 refused,
    /// 2 a fact could not be read, 3 the act did not finish cleanly.
    Advance {
        /// The pull request, `OWNER/REPO#NUMBER`.
        #[arg(value_name = "OWNER/REPO#NUMBER")]
        target: String,
        /// Close and reopen to rebuild a stale merge ref.
        #[arg(long, conflicts_with = "release_hold")]
        retrigger: bool,
        /// Remove the `shipyard:no-auto-merge` label.
        #[arg(long)]
        release_hold: bool,
        /// Why (required for `--retrigger`).
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
        /// A DECISIONS entry releasing the hold: `OWNER/REPO:PATH[#anchor]`
        /// or a GitHub blob URL. The file must name this pull request.
        #[arg(long, value_name = "REF", requires = "release_hold")]
        decision: Option<String>,
        /// The head the caller expects; a different live head refuses.
        #[arg(long, value_name = "SHA")]
        head: Option<String>,
        /// Print the decision and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Whether a pull request's head may land, by the repository-side
    /// review rule. Read-only.
    ///
    /// The rule `queue-arm-guard` and Shipyard's own arm paths apply, with
    /// the host taken out: review is on for the repositories that require it
    /// by default, and an approval of an earlier head carries by merge-only
    /// updates or (unless `--no-rebase-carry`) across a rebase. Exits 0 when
    /// the head is allowed, 1 when refused, 2 when the answer cannot be read.
    ReviewVerdict {
        /// Pull request number.
        #[arg(long)]
        pr: u64,
        /// Exact OWNER/REPO. Defaults to the `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// The head to judge. Defaults to the pull request's current head.
        #[arg(long, value_name = "SHA")]
        head: Option<String>,
        /// Do not carry an approval across a rebase.
        #[arg(long)]
        no_rebase_carry: bool,
    },
    /// Check that merging the base into a PR branch did not drop base content
    /// outside the PR's own files. Local and read-only. Exits 0 on pass (edits
    /// made in the merge commit that keep every base line are warnings), 1
    /// when a file outside the PR's change set lost base content, 2 on error.
    MergeCheck {
        /// The base that was merged. Use the merged base commit if the base has
        /// moved on since: the head must contain it.
        #[arg(long, value_name = "REF", default_value = "origin/main")]
        base: String,
        /// The PR head before the merge. Defaults to `HEAD^1` when the head is
        /// a merge commit whose second parent is the base tip; otherwise
        /// required.
        #[arg(long, value_name = "REF")]
        pre: Option<String>,
        /// The post-merge head.
        #[arg(long, value_name = "REF", default_value = "HEAD")]
        head: String,
    },
    /// Check the latest HOLD findings against the repair diff. Read-only.
    RepairCheck {
        /// Pull request number.
        #[arg(long)]
        pr: u64,
        /// Exact OWNER/REPO.
        #[arg(long)]
        repo: Option<String>,
        /// Require this bot issue comment as the HOLD being checked. Formal reviews are outside this check.
        #[arg(long)]
        expect_hold_comment: Option<u64>,
        /// Answer a finding without changing code. Repeatable.
        #[arg(long = "answer", value_name = "ID=REASON")]
        answers: Vec<String>,
        /// Print the table prefixed as a `repaired:` comment body.
        #[arg(long)]
        comment_body: bool,
    },
    /// Record or reconcile reviewer-dispatch liveness receipts.
    #[command(name = "reviewer-dispatch")]
    ReviewerDispatch {
        /// Reviewer-dispatch receipt operation.
        #[command(subcommand)]
        command: ReviewerDispatchCommand,
    },
    /// Acquire, validate, or revoke a durable reviewer claim for one exact
    /// pull-request head. Claim acquisition publishes the configured
    /// `shipyard-reviewer-claim/v1` check-run receipt through the App client.
    ReviewerClaim {
        /// Reviewer claim operation.
        #[command(subcommand)]
        command: ReviewerClaimCommand,
    },
    /// Open security findings, printed locally. Read-only.
    ///
    /// For each repository: open Dependabot alerts, open code-scanning alerts,
    /// code scans that are failing or have stopped reporting, and OSV lookups
    /// for the pinned sources in `tools/deps/manifest.json` on the default
    /// branch. OSV coverage is incomplete: "no advisory found" is not "safe".
    ///
    /// The results are unfixed problems. Do not paste them into a public
    /// issue, pull request, comment or commit message. Nothing is posted to
    /// GitHub.
    ///
    /// Exit 0 nothing open and every source read, 10 something open, 9 nothing
    /// open was found but a source was unavailable or only partly read.
    Security {
        /// Print what this host last saved, without any network read. Exit 10
        /// something was open, 0 fresh, complete and clear, 9 otherwise.
        #[arg(long, conflicts_with_all = [
            "fleet", "stale_days", "history_days", "max_alert_pages", "max_analysis_pages"
        ])]
        last: bool,
        /// With --dry-run: read now and print what the daemon would tell each
        /// repository's lead, and why it would not. Writes and sends nothing.
        #[arg(long, requires = "dry_run", conflicts_with = "last")]
        deliver: bool,
        /// Only with --deliver.
        #[arg(long = "dry-run", requires = "deliver")]
        dry_run: bool,
        /// OWNER/REPO; repeat for several. Defaults to the `origin` remote.
        #[arg(long = "repo", value_name = "OWNER/REPO")]
        repos: Vec<String>,
        /// Also every repository on the merge steward's fleet list
        /// (`$SHIPYARD_STEWARD_FLEET_REPOS`, else
        /// `~/.local/share/shipyard-steward/fleet-repos.txt`).
        #[arg(long)]
        fleet: bool,
        /// A scan configuration with no result for longer than this is stale.
        #[arg(long = "stale-days", value_name = "DAYS", default_value_t = 7,
              value_parser = clap::value_parser!(u32).range(1..=3650))]
        stale_days: u32,
        /// Pages of 100 read per alert list before reporting it partial.
        #[arg(long = "max-alert-pages", value_name = "COUNT", default_value_t = 20,
              value_parser = clap::value_parser!(u32).range(1..=10_000))]
        max_alert_pages: u32,
        /// Days of scan history to read; must exceed --stale-days. A
        /// configuration silent for longer than this is not listed.
        #[arg(long = "history-days", value_name = "DAYS", default_value_t = 14,
              value_parser = clap::value_parser!(u32).range(2..=3650))]
        history_days: u32,
        /// Pages of 100 of scan history at most; scan health is partial when
        /// they run out before --history-days is covered.
        #[arg(long = "max-analysis-pages", value_name = "COUNT", default_value_t = 30,
              value_parser = clap::value_parser!(u32).range(1..=10_000))]
        max_analysis_pages: u32,
    },
    /// Pull requests that have sat in one blocked state past its dwell
    /// limit, with the next action, owner and any act taken. Read-only.
    ///
    /// Reads the snapshot the merge steward's last `--apply` pass wrote
    /// (`<state>/steward-dwell/<repo>.json`); never reads GitHub. Limits come
    /// from `[auto_merge.dwell]` in the base's `.shipyard/config.toml`. The
    /// report also shows reviewer HOLD age, stale HOLDs and repair routing.
    /// Without `--repo`, every repository the steward wrote a snapshot for.
    Overdue {
        /// Exact OWNER/REPO.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
    },
    /// The pull requests closest to mergeable, in the order the merge
    /// steward admits them, with the single action each needs. Read-only.
    ///
    /// Approved stack bases first, then approved and green, approved with
    /// checks running, green but needing a review, then the rest; within a
    /// tier, more unblocked pull requests first. Reads the steward's last
    /// snapshot; never reads GitHub.
    Next {
        /// Exact OWNER/REPO.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
    },
    /// One read-only page from the steward's local snapshots and optional local sources.
    #[command(name = "fleet-report")]
    FleetReport {
        /// Output format: md or json.
        #[arg(long, default_value = "md", value_parser = ["md", "json"])]
        format: String,
        /// JSON array of objects with host and status strings.
        #[arg(long, value_name = "PATH")]
        hosts_file: Option<PathBuf>,
        /// Replace an issue body with the Markdown report.
        #[arg(long, value_name = "OWNER/REPO#NUMBER")]
        publish_issue: Option<String>,
        /// Render and read the report without publishing it.
        #[arg(long)]
        dry_run: bool,
        /// Include local and cross-host session heartbeats.
        #[arg(long)]
        sessions: bool,
        /// Release the owner record of each session silent for 45 minutes that names a pull request (not with --dry-run).
        #[arg(long)]
        release_orphans: bool,
    },
    /// Record and inspect durable agent session heartbeats.
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// Which host and agent session armed, enqueued, merged or removed a
    /// pull request. Read-only.
    ///
    /// Joins the pull request's timeline to the guards' ledgers
    /// (`queue-arms.jsonl`, `queue-removals.jsonl`) read from every
    /// configured host class, by repository, pull request, verb and head;
    /// time only breaks ties. An event no ledger explains (a landing through
    /// native `gh`) is `unattributed`, never guessed. Prints its own
    /// time to answer.
    ///
    /// `--contact [PR]` instead names the live address of the session that
    /// owns the pull request (its owner record on any host, else its body
    /// marker, else the last stamped verdict author) and probes it over cmux.
    Who {
        /// Pull request number.
        #[arg(long)]
        pr: Option<u64>,
        /// Exact OWNER/REPO. Defaults to the `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// Resolve and probe the owning session's cmux address. Takes the
        /// pull request number, or uses `--pr`.
        #[arg(long, value_name = "PR", num_args = 0..=1)]
        #[allow(clippy::option_option)] // absent / bare flag / flag with a number
        contact: Option<Option<u64>>,
    },
    /// Record, move or hand off the agent session that owns a pull request.
    ///
    /// The record (host, client, cmux socket and surface, agent id, session
    /// id) is written to this host's state directory and as a
    /// `shipyard-owner:` marker in the pull request body, so `shipyard relay`
    /// can tell that session when the pull request changes. `shipyard pr` and
    /// `shipyard ship` register the pushing session automatically.
    Owner {
        /// Owner subcommand.
        #[command(subcommand)]
        command: OwnerCommand,
    },
    /// Run a command detached and record how it ends (not a queue job).
    #[command(subcommand)]
    Job(DetachedJobCommand),
    /// Register a dependency and return its wait ID.
    WaitFor(WaitForArgs),
    /// List open dependency waits and their age.
    Waits {
        #[arg(long)]
        surface: Option<String>,
    },
    /// Register an agent goal for stall detection.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    /// Deliver pull-request events (merged, closed, ejected, verdict,
    /// required red/green, conflicts after the base moved, repair claims,
    /// stacked base merged) to the session that owns each pull request.
    ///
    /// Model-free. One batched GraphQL read per repository per pass; no REST.
    /// Delivers over cmux (local, or ssh for another host), falling back to
    /// the repository's lead, then its repair lane, then one PR comment.
    /// `[relay]` in the machine config sets the repositories, mode, hosts and
    /// fallbacks; `relay.enabled = false` turns it off. Never approves, arms,
    /// merges or posts a verdict.
    Relay {
        /// Keep running, one pass every `--interval` seconds.
        #[arg(long)]
        follow: bool,
        /// Seconds between passes with `--follow`. Defaults to
        /// `relay.interval_secs` (120).
        #[arg(long, value_parser = clap::value_parser!(u64).range(15..))]
        interval: Option<u64>,
        /// Repository to relay (repeatable). Defaults to `relay.repos`.
        #[arg(long = "repo", value_name = "OWNER/REPO")]
        repos: Vec<String>,
        /// Deliver, overriding `relay.mode`.
        #[arg(long, conflicts_with = "shadow")]
        send: bool,
        /// Log what would be delivered without sending, overriding `relay.mode`.
        #[arg(long)]
        shadow: bool,
        /// Stop `--follow` after this many passes. Test and supervised-run hook.
        #[arg(long = "max-passes", hide = true, value_parser = clap::value_parser!(u64).range(1..))]
        max_passes: Option<u64>,
    },
    /// Watch macOS diagnostic reports and relay attributed crashes to sessions.
    #[command(name = "host-signals")]
    HostSignals {
        #[command(subcommand)]
        command: HostSignalsCommand,
    },
    /// Read the repository's CI and say what to change. Read-only.
    ///
    /// `--profile` prints the facts every check applies to: build systems,
    /// lockfiles and pin manifests, the commands workflows run, runner
    /// classes (as written, and as observed in a recent run for each
    /// computed `runs-on:`), the merge queue, required checks, test
    /// frameworks and release workflows. Each fact names the file line or
    /// API row it came from; a kind that could not be read says so and is
    /// never reported as absent.
    Inspect {
        /// Print the detected project profile.
        #[arg(long)]
        profile: bool,
        /// Exact OWNER/REPO. Defaults to the `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// Branch to read. Defaults to the configured base branch.
        #[arg(long, value_name = "BRANCH")]
        base: Option<String>,
        /// Workflows with a computed `runs-on:` whose latest run is read to
        /// observe their runner (two API calls each). Defaults to 8.
        #[arg(long = "max-runs", value_name = "COUNT")]
        max_runs: Option<usize>,
    },
    /// Commit CI's expected derived files to a pull request whose drift
    /// check failed.
    ///
    /// Reads the base branch's `[derived_files]` table, finds the newest
    /// failed run at the pull request's exact head that uploaded a configured
    /// expected-files artifact, and checks every entry: regular files only,
    /// inside the allowlist, no `..`, absolute paths or symlinks. Run it in a
    /// clean checkout at that head. It runs no repository code. Dry run by
    /// default; `--push` commits `chore: apply CI's expected derived files
    /// from run <id>` and pushes the head branch.
    #[command(name = "apply-derived")]
    ApplyDerived {
        /// Pull request to repair.
        #[arg(long = "pr", value_name = "PR")]
        pr: u64,
        /// Exact OWNER/REPO. Defaults to the checkout's `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// The pull request's checkout. Defaults to the current directory.
        #[arg(long, value_name = "DIR")]
        path: Option<std::path::PathBuf>,
        /// Write, commit and push. Without it nothing is written.
        #[arg(long)]
        push: bool,
    },
    /// Cancel workflow runs of a pull request's head on purpose.
    ///
    /// Nothing re-runs them, counts them red or repairs the pull request for
    /// them until `--lift` ends it or the head changes.
    /// Without `--run` it takes every run of the head that waits for a runner.
    /// A run with a job in progress is refused. See docs/deliberate-cancel.md.
    #[command(name = "cancel-runs")]
    CancelRuns {
        /// The pull request, as OWNER/REPO#NUMBER.
        #[arg(value_name = "OWNER/REPO#N")]
        target: String,
        /// A workflow run of the current head; repeat for several.
        #[arg(long = "run", value_name = "RUN_ID")]
        runs: Vec<u64>,
        /// Why (no `"` or line breaks). About 40 characters are kept.
        #[arg(long, required_unless_present = "lift", conflicts_with = "lift")]
        reason: Option<String>,
        /// Who cancels: up to 40 letters, digits or `._-/@`. Defaults to
        /// `$SHIPYARD_CLAIM_OWNER`, else `<user>@<host>`.
        #[arg(long, value_name = "ID", conflicts_with = "lift")]
        owner: Option<String>,
        /// Hours to record in the marker, at most 72. Use `--lift` to end the cancel.
        #[arg(long = "for", value_name = "HOURS", default_value_t = crate::deliberate_cancel::DEFAULT_HOURS)]
        hours: u32,
        /// Allow a named run with a job in progress.
        #[arg(long, requires = "runs", conflicts_with = "lift")]
        allow_started: bool,
        /// Lift the marker and rerun a matching cancelled attempt.
        #[arg(long)]
        lift: bool,
        /// Print what would be done; write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop a pull request landing, with a hold the merge steward lifts.
    ///
    /// Adds the `shipyard:hold` label (unless it is already on), turns off
    /// auto-merge, removes the pull request from the merge queue and confirms
    /// it: GitHub must show a new queue removal that is not a merge, with the
    /// pull request open and out of the queue. Exits nonzero with "NOT
    /// stopped" when it cannot confirm that. Converting a queued pull request
    /// to a draft does not remove it from the queue; this does. Then posts
    /// one marker comment:
    ///
    ///   shipyard-hold: until=<cond> reason="<text>" placer=<id>
    ///
    /// Conditions: `merged:<owner/repo>#<n>` lifts the hold once that pull
    /// request merges into its default branch; `superseded-by:<owner/repo>#<n>`
    /// reports this pull request superseded once that one merges (report
    /// only: closing waits on the superseded-close policy);
    /// `closed:<owner/repo>#<n>` lifts it once that issue is closed, for work
    /// that has no pull request yet; `released:<owner/repo>@<tag>` lifts it
    /// once the release for that tag is published (not a tag alone or a draft);
    /// `head-changed[:<sha>]` lifts it once the head is no longer <sha> (the
    /// live head when no SHA is given; a SHA that is not the live head is
    /// refused). A pull request closed without merging never counts.
    ///
    /// The steward reads the marker on every pass. Under `[auto_merge]
    /// structured_holds = "shadow"` (the default) it only reports
    /// `would_lift`/`would_close` on the row; under `"enforce"` it lifts. A
    /// label with no marker stays a manual hold. See
    /// docs/structured-holds.md.
    #[command(name = "hold")]
    Hold {
        /// The pull request, as OWNER/REPO#NUMBER.
        #[arg(value_name = "OWNER/REPO#N")]
        target: String,
        /// What lifts the hold: `merged:<owner/repo>#<n>`,
        /// `superseded-by:<owner/repo>#<n>`, `closed:<owner/repo>#<n>` (an
        /// issue), `released:<owner/repo>@<tag>` or `head-changed[:<sha>]`.
        #[arg(long, value_name = "COND")]
        until: String,
        /// Why the hold is placed (no `"` or line breaks, at most 300
        /// characters).
        #[arg(long)]
        reason: String,
        /// Who placed it. Defaults to `$SHIPYARD_CLAIM_OWNER`, else
        /// `<user>@<host>`.
        #[arg(long, value_name = "ID")]
        placer: Option<String>,
        /// Confirm that `--until` alone ends the hold although the reason
        /// names another pull request.
        #[arg(long)]
        only_this_condition: bool,
        /// Read the pull request and print what would be done; write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Bounded diagnosis of a red pull request or workflow run.
    ///
    /// For each failing REQUIRED check: the failing step, the failing tests,
    /// up to five groups of evidence lines, the runner, a classification
    /// (`infra`, `interrupted`, `stale_base`, `flake_candidate`, `real`) and
    /// a pointer to the full log, in a `shipyard.diagnose/v1` document never
    /// larger than `--max-bytes`. Read-only unless `--annotate post`.
    Diagnose {
        /// Pull request whose head to diagnose.
        #[arg(value_name = "PR", conflicts_with_all = ["run", "pr_flag"])]
        pr: Option<u64>,
        /// The same pull request as `--pr N`, the form steward and relay
        /// hints print.
        #[arg(long = "pr", value_name = "PR", conflicts_with = "run")]
        pr_flag: Option<u64>,
        /// Workflow run to diagnose instead of a pull request head.
        #[arg(long, value_name = "ID")]
        run: Option<u64>,
        /// Exact OWNER/REPO. Defaults to the `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// Base branch whose required checks gate a `--run` (and whose
        /// pr-watch ledger supplies flake history).
        #[arg(long, default_value = "main")]
        base: String,
        /// Required check name for `--run`, instead of reading the base
        /// branch's policy. Repeatable.
        #[arg(long = "required", value_name = "NAME")]
        required: Vec<String>,
        /// Cap on the serialized document, in bytes.
        #[arg(long, default_value_t = crate::diagnose::DEFAULT_MAX_BYTES)]
        max_bytes: usize,
        /// Check-run annotations: `off` (default), `plan` (print the check-run
        /// body), or `post` (create the neutral "shipyard diagnose" check run
        /// on the head).
        #[arg(long, default_value = "off", value_name = "off|plan|post")]
        annotate: String,
    },
    /// Ask the optional local model for advisory JSON.
    Consult {
        /// Named use whose mode controls whether a request is sent.
        #[arg(long = "use", default_value = "pre_review")]
        use_name: String,
        /// Prompt sent as the user message.
        #[arg(long)]
        prompt: String,
        /// Optional JSON schema description included in the request.
        #[arg(long)]
        schema: Option<String>,
    },
    /// Read the repository's base-poison signal and, for a poisoned base with
    /// a named fix pull request, print the commands that jump it to the front
    /// of the merge queue.
    ///
    /// Read-only unless `--act` is given. `--act` follows
    /// `base_health.auto_jump` (`off` by default; `dry-run` records "would jump
    /// PR #n" once per episode; `on` dequeues and re-enqueues the fix with
    /// `jump: true`). With `off`, `--act` returns before reading GitHub.
    #[command(name = "base-health")]
    BaseHealth {
        /// Exact OWNER/REPO. Defaults to the `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// Base branch whose merge groups are also read for poison.
        #[arg(long, default_value = "main")]
        base: String,
        /// Detector workflow publishing the signal. Defaults to
        /// `base_health.workflow`, else `main-health-detector.yml`.
        #[arg(long, value_name = "FILE")]
        workflow: Option<String>,
        /// Apply `base_health.auto_jump` to the advice.
        #[arg(long)]
        act: bool,
        /// Replay recorded base-poison episodes (a JSON array of replay
        /// facts) through the fix-first rule, and score each pick against
        /// the pull request that repaired the base. Reads nothing from
        /// GitHub and changes nothing.
        #[arg(long, value_name = "FILE", conflicts_with = "act")]
        replay: Option<std::path::PathBuf>,
    },
    Doctor {
        /// Exact OWNER/REPO used to resolve configured auth token placeholders.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// Additionally dispatch auto-release.yml to verify the release-bot chain.
        #[arg(long = "release-chain")]
        release_chain: bool,
        /// Probe configured non-local runner targets for reachability.
        #[arg(long)]
        runners: bool,
        /// Probe the effective GitHub auth source plus REST and GraphQL
        /// rate-limit buckets. Shows whether Shipyard is using ambient `gh`,
        /// an env token, or a command helper such as a GitHub App installation.
        #[arg(long = "rate-limit")]
        rate_limit: bool,
        /// Report every configured host class's installed Shipyard version
        /// against the latest published release, flagging hosts that lag
        /// past the soak. Reads each host over SSH; changes nothing.
        #[arg(long)]
        fleet: bool,
    },
    /// Validate current HEAD on configured targets.
    Run {
        /// Run subcommand.
        #[command(subcommand)]
        command: Option<RunSubcommand>,
        /// Comma-separated target names. Defaults to all configured targets.
        #[arg(long)]
        targets: Option<String>,
        /// Use smoke validation mode.
        #[arg(long)]
        smoke: bool,
        /// Skip remaining targets after the first failure.
        #[arg(long = "fail-fast")]
        fail_fast: bool,
        /// Resume validation from a specific stage.
        #[arg(long = "resume-from")]
        resume_from: Option<String>,
        /// Allow running outside the checkout that owns the config.
        #[arg(long = "allow-root-mismatch")]
        allow_root_mismatch: bool,
        /// Continue even when preflight cannot reach a backend.
        #[arg(long = "allow-unreachable-targets")]
        allow_unreachable_targets: bool,
        /// Continue even when this host has not converged to the declared
        /// fleet epoch.
        #[arg(long = "allow-fleet-epoch-drift")]
        allow_fleet_epoch_drift: bool,
        /// Waive an unserved-lane refusal for a specific runner label.
        /// Prints the full landability diagnosis as a warning and proceeds.
        /// Never set by automation.
        #[arg(long = "allow-unserved-lane", value_name = "LABEL")]
        allow_unserved_lanes: Vec<String>,
        /// Waive an unreachable-trigger refusal for a specific workflow.
        /// Use for a stacked pull request the author intends to leave
        /// unchecked until its parent lands. Deliberately NOT covered by
        /// --allow-unserved-lane: that waives a fleet fault, this waives a
        /// fault on the pull request itself.
        #[arg(long = "allow-unreachable-trigger", value_name = "WORKFLOW")]
        allow_unreachable_triggers: Vec<String>,
        /// Skip the landability gate entirely for this invocation.
        #[arg(long = "skip-landability")]
        skip_landability: bool,
        /// Skip a target after preflight.
        #[arg(long = "skip-target")]
        skip_targets: Vec<String>,
        /// Disable warm-pool reuse for this invocation.
        #[arg(long = "no-warm")]
        no_warm: bool,
        /// Suppress the staged working-tree drift guard.
        #[arg(long = "allow-tree-drift")]
        allow_tree_drift: bool,
        /// Execute in this terminal for debugging instead of daemon ownership.
        #[arg(long)]
        foreground: bool,
    },
    /// Run configured validation targets for a PR, creating one when omitted.
    Ship {
        /// Pull request number. Omit to find or create a PR for the current branch.
        #[arg(long)]
        pr: Option<u64>,
        /// Base branch recorded in ship-state.
        #[arg(long, default_value = "main")]
        base: String,
        /// Create missing develop/* or release/* base branches before opening a PR.
        #[arg(
            long = "auto-create-base",
            action = ArgAction::SetTrue,
            conflicts_with = "no_auto_create_base"
        )]
        auto_create_base: bool,
        /// Do not create missing base branches automatically.
        #[arg(long = "no-auto-create-base", action = ArgAction::SetTrue)]
        no_auto_create_base: bool,
        /// Disable warm-pool reuse for this invocation.
        #[arg(long = "no-warm")]
        no_warm: bool,
        /// Resume validation from a specific stage.
        #[arg(long = "resume-from")]
        resume_from: Option<String>,
        /// Continue even when preflight cannot reach a backend.
        #[arg(long = "allow-unreachable-targets")]
        allow_unreachable_targets: bool,
        /// Continue even when this host has not converged to the declared
        /// fleet epoch.
        #[arg(long = "allow-fleet-epoch-drift")]
        allow_fleet_epoch_drift: bool,
        /// Waive an unserved-lane refusal for a specific runner label.
        /// Prints the full landability diagnosis as a warning and proceeds.
        /// Never set by automation.
        #[arg(long = "allow-unserved-lane", value_name = "LABEL")]
        allow_unserved_lanes: Vec<String>,
        /// Waive an unreachable-trigger refusal for a specific workflow.
        /// Use for a stacked pull request the author intends to leave
        /// unchecked until its parent lands. Deliberately NOT covered by
        /// --allow-unserved-lane: that waives a fleet fault, this waives a
        /// fault on the pull request itself.
        #[arg(long = "allow-unreachable-trigger", value_name = "WORKFLOW")]
        allow_unreachable_triggers: Vec<String>,
        /// Skip the landability gate entirely for this invocation.
        #[arg(long = "skip-landability")]
        skip_landability: bool,
        /// Skip a target after preflight.
        #[arg(long = "skip-target")]
        skip_targets: Vec<String>,
        /// Also validate this opt-in target (`default = false`). Repeatable.
        #[arg(long = "target", value_name = "NAME")]
        targets: Vec<String>,
        /// Adopt the current head SHA when recorded ship-state drifted (amend /
        /// force-push), re-validating the new head instead of failing on
        /// SHA drift (Shipyard #346). A head that fast-forwards the recorded
        /// one on the same base branch is adopted without this flag.
        #[arg(long = "adopt-head")]
        adopt_head: bool,
        /// Validate only: nothing this ship runs arms, enqueues or merges the
        /// pull request. Native auto-merge is not armed when the pull request
        /// is known, and the merge phase after green validation is skipped
        /// (the ship reports the head left unarmed). By default Shipyard arms
        /// it (merge method MERGE) as soon as the pull request is known, so a
        /// green pull request cannot sit unqueued because nothing armed it.
        /// Arming is server-owned and survives this process; it does not merge
        /// anything a required check has not passed. Every arm or enqueue
        /// Shipyard does make passes the queue-arm guard's review rule.
        #[arg(long = "no-arm")]
        no_arm: bool,
        /// Arm native auto-merge when the head's review verdict allows it
        /// (the default). There is no override: a head without an exact-head
        /// approval from an allowed signer stays unarmed.
        #[arg(long = "arm", conflicts_with = "no_arm")]
        arm: bool,
        /// Execute in this terminal for debugging instead of daemon ownership.
        #[arg(long)]
        foreground: bool,
        /// Add this text to the pull request body once, after the
        /// attribution line and before the provenance block. `@path` reads
        /// the text from a file. Re-running with the same text changes nothing.
        #[arg(long = "body-append", value_name = "TEXT|@FILE")]
        body_append: Option<String>,
    },
    /// One-shot push-a-PR: skill-sync, version-bump, then ship.
    Pr {
        /// Read-only PR ledger action. `status --all` prints every open PR.
        #[arg(value_name = "ACTION")]
        action: Option<String>,
        /// Include every configured repository in the read-only status ledger.
        #[arg(long = "all")]
        all: bool,
        /// Base branch to ship into.
        #[arg(long, default_value = "main")]
        base: String,
        /// Continue even when preflight cannot reach a backend.
        #[arg(long = "allow-unreachable-targets")]
        allow_unreachable_targets: bool,
        /// Continue even when this host has not converged to the declared
        /// fleet epoch.
        #[arg(long = "allow-fleet-epoch-drift")]
        allow_fleet_epoch_drift: bool,
        /// Waive an unserved-lane refusal for a specific runner label.
        /// Prints the full landability diagnosis as a warning and proceeds.
        /// Never set by automation.
        #[arg(long = "allow-unserved-lane", value_name = "LABEL")]
        allow_unserved_lanes: Vec<String>,
        /// Waive an unreachable-trigger refusal for a specific workflow.
        /// Use for a stacked pull request the author intends to leave
        /// unchecked until its parent lands. Deliberately NOT covered by
        /// --allow-unserved-lane: that waives a fleet fault, this waives a
        /// fault on the pull request itself.
        #[arg(long = "allow-unreachable-trigger", value_name = "WORKFLOW")]
        allow_unreachable_triggers: Vec<String>,
        /// Skip the landability gate entirely for this invocation.
        #[arg(long = "skip-landability")]
        skip_landability: bool,
        /// Retired: a stacked pull request now names its parent with
        /// `--stacked-on <n>`. Passing `--stacked` alone refuses and says so.
        #[arg(long = "stacked", hide = true)]
        stacked: bool,
        /// Open this pull request stacked on open pull request `<n>`, whose
        /// head branch must be `--base`. Without it a base other than the
        /// configured base branch or an integration base (`[ship]
        /// integration_bases`, default `develop/*`, `release/*`) refuses with
        /// exit 8 and creates nothing.
        /// The pull request is labelled `stacked:<n>` (a repair-lane marker
        /// only; the steward's carried-commit guard still judges it like any
        /// other open pull request), and its body says its required checks
        /// run only after it is retargeted onto the base.
        #[arg(long = "stacked-on", visible_alias = "stack-base", value_name = "PR")]
        stacked_on: Option<u64>,
        /// This branch deliberately carries commits of another open, approved
        /// pull request while targeting the configured base. On a base that
        /// requires head approval, such a branch refuses without it (or
        /// `--stacked-on <n>`, offered when the steward could prove that
        /// parent): opened unstacked, its pull request would hold the other
        /// one at admission until it is approved itself. Unapproved carried
        /// commits refuse either way.
        #[arg(long = "not-stacked", conflicts_with = "stacked_on")]
        not_stacked: bool,
        /// Refuse to open a PR when GitHub withholds a per-file patch needed for review.
        #[arg(long = "refuse-no-patch")]
        refuse_no_patch: bool,
        /// Refuse to open a PR that exceeds the fleet reviewer’s line or file limit,
        /// or whose size GitHub Compare cannot verify.
        #[arg(long = "refuse-oversize")]
        refuse_oversize: bool,
        /// Skip a validation target. If every selected target is skipped,
        /// open the PR with validation deferred and print how to dispatch later.
        #[arg(long = "skip-target")]
        skip_targets: Vec<String>,
        /// Also validate this opt-in target (`default = false`). Repeatable.
        #[arg(long = "target", value_name = "NAME")]
        targets: Vec<String>,
        /// Add a Version-Bump skip trailer for a surface.
        #[arg(long = "skip-bump", value_name = "SURFACE")]
        skip_bump: Vec<String>,
        /// Reason used with --skip-bump.
        #[arg(long = "bump-reason")]
        bump_reason: Option<String>,
        /// Add a Skill-Update skip trailer for a skill.
        #[arg(long = "skip-skill-update", value_name = "SKILL")]
        skip_skill_update: Vec<String>,
        /// Reason used with --skip-skill-update.
        #[arg(long = "skill-reason")]
        skill_reason: Option<String>,
        /// Adopt the current head SHA when recorded ship-state drifted (amend /
        /// force-push), re-validating the new head instead of failing on
        /// SHA drift (Shipyard #346). A head that fast-forwards the recorded
        /// one on the same base branch is adopted without this flag.
        #[arg(long = "adopt-head")]
        adopt_head: bool,
        /// Durable workstream identifier for an atomic merge-steward handoff.
        /// Also enables handoff when the project default is disabled.
        #[arg(long = "workstream-id", conflicts_with_all = ["no_steward_handoff", "no_arm"])]
        workstream_id: Option<String>,
        /// Durable context URL for the steward receipt. Defaults to the PR URL.
        #[arg(long = "context-url", conflicts_with_all = ["no_steward_handoff", "no_arm"])]
        context_url: Option<String>,
        /// Disable a project-configured automatic steward handoff.
        #[arg(long = "no-steward-handoff", action = ArgAction::SetTrue)]
        no_steward_handoff: bool,
        /// Validate only: nothing this command starts arms, enqueues or merges
        /// the pull request. It implies `--no-steward-handoff` (no steward
        /// receipt is written), native auto-merge is not armed, and the handed
        /// off `shipyard ship` skips its merge phase after green validation.
        /// By default Shipyard arms it (merge method MERGE) as soon as the
        /// pull request is known, so a green pull request cannot sit unqueued
        /// because nothing armed it. Arming is server-owned and survives this
        /// process; it does not merge anything a required check has not
        /// passed. A steward that manages fleet pull requests on its own can
        /// still enqueue later, and only through the queue-arm guard's review
        /// rule: an exact-head `verdict: APPROVE head:<sha>` from an allowed
        /// signer.
        #[arg(long = "no-arm")]
        no_arm: bool,
        /// Arm native auto-merge when the head's review verdict allows it
        /// (the default). There is no override: a head without an exact-head
        /// approval from an allowed signer stays unarmed.
        #[arg(long = "arm", conflicts_with = "no_arm")]
        arm: bool,
        /// Before anything else, cherry-pick this sibling branch's own commits
        /// (over origin/<base>; merges, version bumps and patches already here
        /// are skipped) onto the current branch. Repeatable; all-or-nothing.
        #[arg(long = "fold", value_name = "BRANCH")]
        fold: Vec<String>,
        /// Open the pull request with this body instead of one composed from
        /// the branch's commits. `@path` reads it from a file. Only the
        /// provenance block is still added. A pull request that is already
        /// open keeps its body.
        #[arg(long = "body", value_name = "TEXT|@FILE")]
        body: Option<String>,
        /// Add this text to the pull request body once, after the
        /// attribution line and before the provenance block. `@path` reads
        /// the text from a file. Re-running with the same text changes nothing.
        #[arg(long = "body-append", value_name = "TEXT|@FILE")]
        body_append: Option<String>,
        /// Run the advisory pre-review (deterministic checks plus one model
        /// pass on diffs of 400 lines or fewer) before opening the pull request.
        #[arg(long = "pre-review")]
        pre_review: bool,
        /// Override the pass-runner prompt source.
        #[arg(long = "pre-review-prompt", requires = "pre_review")]
        pre_review_prompt: Option<PathBuf>,
        /// Override the reviewer command.
        #[arg(long = "pre-review-agent", requires = "pre_review")]
        pre_review_agent: Option<String>,
        /// Pre-review timeout in seconds.
        #[arg(
            long = "pre-review-timeout",
            default_value_t = 900,
            requires = "pre_review"
        )]
        pre_review_timeout: u64,
        /// Refuse to open the pull request when the pre-review predicts
        /// blocking findings. Off by default: pre-review only reports.
        #[arg(long = "pre-review-enforce", requires = "pre_review")]
        pre_review_enforce: bool,
        /// Append the prediction record to this JSONL file instead of the
        /// default under the state directory.
        #[arg(long = "pre-review-log", requires = "pre_review", value_name = "FILE")]
        pre_review_log: Option<PathBuf>,
    },
    /// Run the advisory pre-review against the local diff without opening a PR.
    #[command(name = "pre-review")]
    PreReview {
        #[arg(long, default_value = "main")]
        base: String,
        #[arg(long)]
        prompt: Option<PathBuf>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long, default_value_t = 900)]
        timeout: u64,
        /// Exit 1 when blocking findings are predicted. Off by default.
        #[arg(long)]
        enforce: bool,
        /// Prediction JSONL file; defaults to the state directory.
        #[arg(long, value_name = "FILE")]
        log: Option<PathBuf>,
        /// The pull request this head belongs to, recorded with the prediction.
        #[arg(long)]
        pr: Option<u64>,
    },
    /// Count the current branch's changed lines against the base branch.
    #[command(name = "pr-size")]
    PrSize {
        /// Base branch to compare with origin. For a stack slice this is the
        /// parent pull request's head branch.
        #[arg(long, default_value = "main")]
        base: String,
        /// Declare the branch as a slice of an existing pull request; requires
        /// `--base` to name that pull request's head branch.
        #[arg(long = "stack-base", value_name = "PR", requires = "base")]
        stack_base: Option<u64>,
    },
    /// Cloud runner operations.
    Cloud {
        /// Cloud subcommand.
        #[command(subcommand)]
        command: CloudCommand,
    },
    /// One-shot rescue for wedged-runner recovery: cancel + redispatch every
    /// stuck workflow run on a PR (or the whole repo) to a different provider,
    /// or (`--superseded-merge-group`) reap `merge_group` runs whose queue ref
    /// GitHub has already deleted.
    Rescue(RescueArgs),
    /// Update the locally-installed Shipyard CLI from a published GitHub Release.
    Update(UpdateArgs),
    /// Merge a PR once all ship-state targets are green.
    #[command(name = "auto-merge")]
    AutoMerge {
        /// Pull request number.
        pr: u64,
        /// Merge strategy passed to `gh pr merge`.
        #[arg(long = "merge-method", value_enum, default_value_t = MergeMethod::Squash)]
        merge_method: MergeMethod,
        /// Delete the head branch on successful merge.
        #[arg(long = "delete-branch", default_value_t = true)]
        delete_branch: bool,
        /// Preserve the head branch on successful merge.
        #[arg(long = "no-delete-branch")]
        no_delete_branch: bool,
        /// Pass `--admin` through to `gh pr merge`.
        #[arg(long)]
        admin: bool,
        /// Hidden test hook to bypass `gh pr view` for archived PR checks.
        #[arg(long, hide = true)]
        pr_snapshot_file: Option<PathBuf>,
        /// Hidden test hook to replace `gh pr merge` with a local command.
        #[arg(long, hide = true)]
        merge_command: Option<PathBuf>,
        /// Hidden test hook to force a merge result without shelling out.
        #[arg(long, hide = true, value_enum)]
        merge_result: Option<MergeResult>,
    },
    /// Run the live-mode IPC broker and ship-state fast path.
    Daemon {
        /// Daemon subcommand.
        #[command(subcommand)]
        command: DaemonCommand,
    },
    /// The per-repository autonomy mode (`[autonomy]` on the base branch):
    /// which autonomous acts are live, and why.
    Autonomy {
        /// Autonomy subcommand.
        #[command(subcommand)]
        command: AutonomyCommand,
    },
    /// Inspect or change this machine's merge-queue mutation hold.
    #[command(name = "merge-queue")]
    MergeQueue {
        /// Merge-queue control subcommand.
        #[command(subcommand)]
        command: MergeQueueCommand,
    },
    /// Wait for a GitHub condition to match.
    Wait {
        /// Wait subcommand.
        #[command(subcommand)]
        command: WaitCommand,
    },
    /// Live view of an in-flight ship.
    Watch {
        /// Watch subcommand. Omit for PR ship-state watch.
        #[command(subcommand)]
        command: Option<WatchSubcommand>,
        /// PR number to watch. Defaults to the active ship for the current branch.
        #[arg(long)]
        pr: Option<u64>,
        /// Keep polling until the ship reaches a terminal state.
        #[arg(long)]
        follow: bool,
        /// Render one snapshot and exit.
        #[arg(long = "no-follow")]
        no_follow: bool,
        /// Seconds between refreshes when `--follow`.
        #[arg(long, default_value_t = 5.0)]
        interval: f64,
    },
    /// Report finished validations that nobody has consumed.
    ///
    /// A validation that ran to completion and failed is not orphaned, so it
    /// never appears in `ship-state`. This lists terminal verdicts whose pull
    /// request is still open, resolving each repository in one batched call.
    Verdicts {
        /// Limit how many pull requests each repository lookup may return.
        #[arg(long, default_value_t = 300)]
        limit: u32,
    },
    /// Inspect durable in-flight ship-state records.
    #[command(name = "ship-state")]
    ShipState {
        /// Ship-state subcommand.
        #[command(subcommand)]
        command: ShipStateCommand,
    },
    /// Self-hosted runner watchdog: detect and recover stuck runner state.
    Runner {
        /// Runner subcommand.
        #[command(subcommand)]
        command: RunnerCommand,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum ReceiptCommand {
    /// Look up a completed, unexpired receipt. Exit 0 to skip the suite,
    /// exit 1 to run it, and exit 2 on lookup or policy errors.
    Check(ReceiptCheckArgs),
}

#[derive(Debug, Args)]
pub(super) struct ReceiptCheckArgs {
    /// Exact tree SHA of the merge-group commit.
    #[arg(long)]
    pub(super) tree: String,
    /// Required check name to reuse.
    #[arg(long)]
    pub(super) check: String,
    /// Protected base branch whose policy is authoritative.
    #[arg(long, default_value = "main")]
    pub(super) base: String,
    /// Base-owned receipt policy path.
    #[arg(long, default_value = ".shipyard/receipt-policy.toml")]
    pub(super) policy: String,
    /// Repository slug. Defaults to the checkout's configured repository.
    #[arg(long)]
    pub(super) repo: Option<String>,
    /// SHA-256 of the suite definition selected by the base policy.
    #[arg(long)]
    pub(super) suite_definition_sha256: String,
    /// Digest of the runner image and compiler/toolchain closure.
    #[arg(long)]
    pub(super) toolchain_digest: String,
    /// Runner architecture, such as `arm64`.
    #[arg(long)]
    pub(super) arch: String,
    /// Allowlisted environment input, repeated as NAME=VALUE.
    #[arg(long = "env")]
    pub(super) env: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub(super) enum HostSignalsCommand {
    /// Install the launchd watcher for macOS diagnostic reports.
    Install,
    /// Remove the launchd watcher for macOS diagnostic reports.
    Uninstall,
    /// Process reports present now. An explicit path is useful for fixtures.
    Scan {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Show watcher and durable processing state.
    Status,
}

#[derive(Debug, Subcommand)]
pub(super) enum FlowCommand {
    /// Show the durable PR flow monitor table.
    Status,
    /// Report ownerless, reopened, and regressed alerts.
    Owners {
        /// Append-only alert JSONL log.
        #[arg(long)]
        alerts: PathBuf,
        /// Alert owner TSV ledger.
        #[arg(long)]
        owners: PathBuf,
        /// Evaluation time. Defaults to the current UTC time.
        #[arg(long)]
        now: Option<String>,
        /// Maximum age of an unowned open alert in minutes.
        #[arg(long, default_value_t = 60)]
        max_unowned_min: i64,
    },
}

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)] // Clap argument structs are built once per invocation.
pub(super) enum SessionCommand {
    Beat {
        /// Session id. For `fleet-report --release-orphans` to release this
        /// session's owner record it must equal the client session id the owner
        /// was registered under (`CLAUDE_CODE_SESSION_ID`, `CODEX_THREAD_ID` or
        /// `SHIPYARD_STAMP_SESSION_ID`); any other id is treated as handed off.
        #[arg(long)]
        id: String,
        #[arg(long)]
        host: String,
        #[arg(long)]
        client: String,
        #[arg(long)]
        agent: String,
        #[arg(long)]
        lead: String,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        pr: Option<u64>,
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        stage: String,
        #[arg(long)]
        waiting_on: Option<String>,
        #[arg(long)]
        pid: Option<u32>,
        #[arg(long)]
        surface: Option<String>,
    },
    List {
        #[arg(long)]
        json: bool,
    },
    Prune {
        #[arg(long, default_value_t = 72)]
        older_than_hours: u64,
    },
}

/// Durable reviewer claim operations.
#[derive(Clone, Debug, Subcommand)]
pub(super) enum ReviewerClaimCommand {
    /// Claim the exact current head and publish its receipt.
    Acquire {
        /// Pull request number.
        #[arg(long)]
        pr: u64,
        /// Exact OWNER/REPO. Defaults to the origin remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// Exact 40-character pull-request head.
        #[arg(long)]
        head: String,
        /// Stable reviewer identity. This must match the later verdict signer.
        #[arg(long)]
        reviewer: String,
        /// Claim lifetime in seconds.
        #[arg(long, default_value_t = 1800)]
        deadline_seconds: i64,
        /// Receipt check-run name. It is fixed to `reviewer-claim`, which the
        /// base's `[auto_merge] reviewer_claim_receipt` must name.
        #[arg(long, default_value = crate::reviewer_receipt::REVIEWER_CLAIM_CHECK_NAME)]
        check_name: String,
    },
    /// Check whether a reviewer may publish a verdict now.
    Validate {
        /// Pull request number.
        #[arg(long)]
        pr: u64,
        /// Exact OWNER/REPO. Defaults to the origin remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// Exact 40-character pull-request head.
        #[arg(long)]
        head: String,
        /// Stable reviewer identity.
        #[arg(long)]
        reviewer: String,
    },
    /// Explicitly revoke a current reviewer claim (currently unavailable until
    /// authenticated App receipt invalidation is exposed).
    Revoke {
        /// Pull request number.
        #[arg(long)]
        pr: u64,
        /// Exact OWNER/REPO. Defaults to the origin remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// Exact 40-character pull-request head.
        #[arg(long)]
        head: String,
        /// Claim epoch returned by `acquire`.
        #[arg(long)]
        epoch: u64,
        /// Stable reviewer identity.
        #[arg(long)]
        reviewer: String,
        /// Receipt check-run name to invalidate with the claim.
        #[arg(long, default_value = crate::reviewer_receipt::REVIEWER_CLAIM_CHECK_NAME)]
        check_name: String,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ReviewerDispatchCommand {
    /// Append one authenticated launcher attempt to the receipt store.
    Record(ReviewerDispatchRecordArgs),
    /// Reconcile the latest attempt with an authenticated head and verdict read.
    Observe(ReviewerDispatchObserveArgs),
}

#[derive(Debug, Args)]
pub(crate) struct ReviewerDispatchRecordArgs {
    /// Canonical OWNER/REPO identity.
    #[arg(long)]
    pub(crate) repo: String,
    /// Pull request number.
    #[arg(long)]
    pub(crate) pr: u64,
    /// Full exact pull-request head SHA.
    #[arg(long)]
    pub(crate) head: String,
    /// Reviewer identity requested by the caller.
    #[arg(long)]
    pub(crate) reviewer: String,
    /// Distinct attempt identifier.
    #[arg(long)]
    pub(crate) attempt_id: String,
    /// One-based attempt number.
    #[arg(long, default_value_t = 1)]
    pub(crate) attempt: u32,
    /// Authenticated launcher identity.
    #[arg(long)]
    pub(crate) launcher_identity: String,
    /// Authenticated reviewer-session identifier, when started.
    #[arg(long)]
    pub(crate) session_id: Option<String>,
    /// Stable upstream dispatch/request identifier.
    #[arg(long)]
    pub(crate) dispatch_id: String,
    /// RFC 3339 attempt start time.
    #[arg(long)]
    pub(crate) started_at: String,
    /// RFC 3339 deadline.
    #[arg(long)]
    pub(crate) deadline_at: String,
    /// Launcher result: requested, started, or failed.
    #[arg(long)]
    pub(crate) result: String,
    /// Failure detail, required when result is failed.
    #[arg(long)]
    pub(crate) error: Option<String>,
    /// JSONL receipt store. Defaults to the machine state directory.
    #[arg(long)]
    pub(crate) store: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct ReviewerDispatchObserveArgs {
    /// Canonical OWNER/REPO identity.
    #[arg(long)]
    pub(crate) repo: String,
    /// Pull request number.
    #[arg(long)]
    pub(crate) pr: u64,
    /// Reviewer identity to observe.
    #[arg(long)]
    pub(crate) reviewer: String,
    /// Current authenticated exact pull-request head.
    #[arg(long)]
    pub(crate) head: String,
    /// RFC 3339 observation time. Defaults to now.
    #[arg(long)]
    pub(crate) now: Option<String>,
    /// Maximum number of retries after the first attempt.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(..=1))]
    pub(crate) max_retries: u32,
    /// JSONL receipt store. Defaults to the machine state directory.
    #[arg(long)]
    pub(crate) store: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub(super) enum EvidenceCommand {
    /// Show command-evidence bundles produced by `shipyard run command`.
    Command {
        /// Evidence id. Defaults to the most recent command-evidence bundle.
        id: Option<String>,
        /// Show all command-evidence bundle summaries.
        #[arg(long)]
        list: bool,
    },
}

/// `shipyard autonomy` subcommands.
#[derive(Clone, Debug, Subcommand)]
pub(super) enum AutonomyCommand {
    /// Show, per autonomous knob, the value the base sets, the value the mode
    /// sets, the effective value and where it came from. Read-only.
    ///
    /// Reads the snapshot the merge steward's last `--apply` pass wrote
    /// (`<state>/autonomy/<owner>__<repo>.status.json`); never reads GitHub.
    /// `--config-file` resolves a local copy of a base config instead, for
    /// checking a change before it merges.
    Status {
        /// Exact OWNER/REPO.
        #[arg(long, value_name = "OWNER/REPO", conflicts_with = "all")]
        repo: Option<String>,
        /// Every repository in the steward's fleet list and every repository
        /// with a snapshot. The default without `--repo`.
        #[arg(long)]
        all: bool,
        /// Resolve this `.shipyard/config.toml` instead of the snapshot
        /// (needs `--repo`; steward flags are then unknown).
        #[arg(long, value_name = "PATH", requires = "repo")]
        config_file: Option<PathBuf>,
        /// With `--config-file`: the base has a merge queue.
        #[arg(long, requires = "config_file")]
        merge_queue: bool,
    },
    /// Clamp a repository's autonomous acts (group C) to shadow, report,
    /// dry-run or off from the next steward pass, whatever its base config
    /// says. Landing, safety and signals keep running.
    ///
    /// Writes `<state>/autonomy/<owner>__<repo>.clamp.json` on this host and
    /// appends to `<state>/autonomy/switch.jsonl`; no GitHub read, no CI.
    /// Run it on the steward host. `--all` clamps every repository in the
    /// steward's fleet list and writes the fleet clamp, so a repository added
    /// later starts clamped.
    Off {
        /// Exact OWNER/REPO.
        #[arg(
            long,
            value_name = "OWNER/REPO",
            conflicts_with = "all",
            required_unless_present = "all"
        )]
        repo: Option<String>,
        /// Every repository in the steward's fleet list, and the fleet clamp.
        #[arg(long)]
        all: bool,
        /// Why (recorded in the clamp and the switch log).
        #[arg(long)]
        reason: String,
    },
    /// Lift a manual clamp `off` wrote. Restores what the reviewed base
    /// config holds, never more. A clamp a stop rule wrote is lifted only by
    /// a higher `[autonomy] epoch` on the base. Deleting the clamp file by
    /// hand does not lift it.
    #[command(visible_alias = "clear")]
    Resume {
        /// Exact OWNER/REPO.
        #[arg(
            long,
            value_name = "OWNER/REPO",
            conflicts_with = "all",
            required_unless_present = "all"
        )]
        repo: Option<String>,
        /// Every repository in the steward's fleet list, and the fleet clamp.
        #[arg(long, requires = "yes")]
        all: bool,
        /// Confirm `--all`.
        #[arg(long)]
        yes: bool,
        /// Why (recorded in the switch log).
        #[arg(long)]
        reason: String,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum MergeQueueCommand {
    /// Show whether queue mutations are centrally held on this machine.
    Status,
    /// Block every Shipyard merge-queue mutation before GitHub is contacted.
    Hold {
        /// Human-readable incident or maintenance reason.
        #[arg(long)]
        reason: String,
    },
    /// Remove the local hold. Machine-authority checks still apply.
    Resume,
    /// Resolve an uncertain mutation after authoritative GitHub reconciliation.
    Resolve {
        /// Correlation id shown by `merge-queue status --json`.
        correlation_id: String,
        /// Authoritative result: accepted or rejected.
        #[arg(long)]
        outcome: String,
        /// Human-readable reconciliation evidence.
        #[arg(long)]
        reason: String,
    },
}

/// Keep a pull-request CI backlog draining on a small runner pool.
///
/// Every subcommand is a dry run unless `--apply` is passed. Cancelled runs are
/// recorded in a restore ledger under the state directory, and `resume`
/// re-runs them once they can help their pull request merge again.
#[derive(Debug, Subcommand)]
pub(super) enum QueueCommand {
    /// Cancel workflow runs that cannot help their pull request merge.
    ///
    /// A pull-request run is doomed when its head is no longer the pull
    /// request's head, the pull request conflicts with its base, or a required
    /// check already failed on that head. Merge-group, push, and scheduled
    /// runs are never touched. When a required check is red on the base and
    /// exactly one open pull request says it fixes it, that pull request is
    /// prioritized too.
    Triage {
        /// Owner/repo slug. Defaults to the current checkout's repo.
        #[arg(long)]
        repo: Option<String>,
        /// Base branch whose open pull requests own the runs.
        #[arg(long, default_value = "main")]
        base: String,
        /// Report the unblocking fix but do not prioritize it.
        #[arg(long = "no-prioritize-unblocking")]
        no_prioritize_unblocking: bool,
        /// Cancel doomed runs and record them in the restore ledger.
        #[arg(long)]
        apply: bool,
        /// Override the restore-ledger path. Test hook.
        #[arg(long = "ledger", hide = true)]
        ledger: Option<PathBuf>,
    },
    /// Move one pull request's waiting jobs to the front of the runner queue.
    ///
    /// Cancels pull-request runs whose waiting jobs queued earlier on a
    /// compatible runner label set. A run with any job already in progress is
    /// never cancelled. Cancelled runs are recorded for `queue resume`.
    Prioritize {
        /// Pull request to move to the front.
        #[arg(long)]
        pr: u64,
        /// Owner/repo slug. Defaults to the current checkout's repo.
        #[arg(long)]
        repo: Option<String>,
        /// Base branch the pull request targets.
        #[arg(long, default_value = "main")]
        base: String,
        /// Cancel the yielding runs and record them in the restore ledger.
        #[arg(long)]
        apply: bool,
        /// Override the restore-ledger path. Test hook.
        #[arg(long = "ledger", hide = true)]
        ledger: Option<PathBuf>,
    },
    /// Re-run recorded runs that can help their pull request merge again.
    ///
    /// An entry is re-run when its pull request is still open at the same head
    /// and no longer doomed, then cleared. Entries whose pull request closed or
    /// advanced are cleared without a re-run; still-doomed entries are kept.
    Resume {
        /// Owner/repo slug. Defaults to the current checkout's repo; ledger
        /// entries naming another repository are never acted on.
        #[arg(long)]
        repo: Option<String>,
        /// Base branch the recorded pull requests target.
        #[arg(long, default_value = "main")]
        base: String,
        /// Re-run and clear entries. Without this flag, only report.
        #[arg(long)]
        apply: bool,
        /// Override the restore-ledger path. Test hook.
        #[arg(long = "ledger", hide = true)]
        ledger: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub(super) enum QueueHoldCommand {
    /// Execute one child while it owns the live local queue-admission hold.
    Exec {
        /// Narrow mutation purpose. Currently only tartci-pool-off is accepted.
        #[arg(long)]
        purpose: String,
        /// Canonical local host identity.
        #[arg(long = "host-id")]
        host_id: String,
        /// Exact launchd service label in the requested drain set.
        #[arg(long = "service", required = true)]
        services: Vec<String>,
        /// Exact owner/repository slug in the requested drain set.
        #[arg(long = "repo")]
        repos: Vec<String>,
        /// Exact GitHub runner name in the requested drain set.
        #[arg(long = "runner")]
        runners: Vec<String>,
        /// Maximum wait for queue.lock before no child is spawned.
        #[arg(long = "timeout-seconds", default_value_t = 30)]
        timeout_seconds: u64,
        /// Child command that assumes live-hold ownership.
        #[arg(last = true, required = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
    /// Verify live FD, owner, generation, revocation, and exact scope authority.
    Verify {
        /// Exact hold identifier received from the inherited environment.
        #[arg(long = "hold-id")]
        hold_id: String,
        /// Exact monotonic generation received from the inherited environment.
        #[arg(long)]
        generation: u64,
        /// Exact host identity received from the inherited environment.
        #[arg(long = "host-id")]
        host_id: String,
        /// Exact canonical-scope digest received from the inherited environment.
        #[arg(long = "scope-digest")]
        scope_digest: String,
        /// Exact child-owner PID received from the inherited environment.
        #[arg(long = "owner-pid")]
        owner_pid: u32,
        /// Exact child birth identity received from the inherited environment.
        #[arg(long = "owner-process-start")]
        owner_process_start: String,
        /// Exact inherited queue.lock descriptor number.
        #[arg(long)]
        fd: i32,
    },
    /// Revoke one exact current hold without killing its child or unlocking it.
    Revoke {
        /// Exact current hold identifier.
        #[arg(long = "hold-id")]
        hold_id: String,
        /// Exact current monotonic hold generation.
        #[arg(long)]
        generation: u64,
        /// Non-empty operator/controller revocation reason.
        #[arg(long)]
        reason: String,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum CiCommand {
    /// Inspect CI routing profiles.
    Profile {
        /// Profile subcommand.
        #[command(subcommand)]
        command: CiProfileCommand,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum CiProfileCommand {
    /// Print a profile file.
    Show {
        /// Profile name.
        name: String,
        /// Explicit profile TOML path. Defaults to .tartci/<name>.toml,
        /// .shipyard/ci-profiles/<name>.toml, then ci-profiles/<name>.toml.
        #[arg(long = "profile-file")]
        profile_file: Option<PathBuf>,
    },
    /// Produce a read-only plan of concrete GitHub variables/selectors.
    Plan {
        /// Profile name.
        name: String,
        /// Owner/repo slug.
        #[arg(long)]
        repo: String,
        /// Explicit profile TOML path. Defaults to .tartci/<name>.toml,
        /// .shipyard/ci-profiles/<name>.toml, then ci-profiles/<name>.toml.
        #[arg(long = "profile-file")]
        profile_file: Option<PathBuf>,
    },
    /// Proof-gate a profile's lanes and write the GitHub routing variables.
    ///
    /// Dry-run by default: prints every gate and what would be written, then
    /// stops. Pass --apply to actually write. A lane that fails any gate is
    /// never written, with or without --apply.
    Apply {
        /// Profile name.
        name: String,
        /// Owner/repo slug.
        #[arg(long)]
        repo: String,
        /// Profile context to apply: `pr`, `merge_group`, `release`, `coverage`.
        #[arg(long)]
        context: String,
        /// Actually write the variables. Without it, nothing is mutated.
        #[arg(long)]
        apply: bool,
        /// How stale dispatch evidence may be, in days.
        #[arg(long = "max-evidence-age-days", default_value_t = crate::profile_apply::DEFAULT_EVIDENCE_MAX_AGE_DAYS)]
        max_evidence_age_days: u32,
        /// Topology checker to run. Defaults to the repo's standard path.
        #[arg(long = "topology-check")]
        topology_check: Option<PathBuf>,
        /// Explicit profile TOML path. Defaults to .tartci/<name>.toml,
        /// .shipyard/ci-profiles/<name>.toml, then ci-profiles/<name>.toml.
        #[arg(long = "profile-file")]
        profile_file: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum GateCommand {
    /// Ratchet changed text files against a configured line-count ceiling.
    #[command(name = "size-ratchet")]
    SizeRatchet {
        /// Git revision to compare with HEAD.
        #[arg(long, default_value = "origin/main")]
        base: String,
    },
    /// Add a committed head to the durable gate queue.
    Submit {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        gate: String,
        #[arg(long, value_enum, default_value_t = super::gate_queue::Priority::New)]
        priority: super::gate_queue::Priority,
        #[arg(long)]
        notify: Option<String>,
        #[arg(long)]
        result_file: Option<PathBuf>,
    },
    /// Show one ticket.
    Status { ticket: String },
    /// Wait for a ticket result.
    Wait {
        ticket: String,
        #[arg(long, default_value_t = 1800)]
        timeout: u64,
    },
    /// Cancel a queued ticket.
    Cancel { ticket: String },
}

#[derive(Debug, Subcommand)]
pub(crate) enum MetricsCommand {
    /// Record one explicit step/job timing sample.
    Record(Box<MetricsRecordArgs>),
    /// Import metrics from an external source.
    Import {
        /// Import source.
        #[command(subcommand)]
        source: Box<MetricsImportCommand>,
    },
    /// Export producer-bound records for an explicit handoff.
    Export {
        /// Export source.
        #[command(subcommand)]
        source: MetricsExportCommand,
    },
    /// List recent job rows.
    List(MetricsListArgs),
    /// Summarize p50/p90/min/max/failure-rate by project,target,backend,host.
    ///
    /// `--group-by runner` (default) keys the host column by the recorded
    /// machine name, which for GitHub-imported jobs is the ephemeral runner.
    /// `--group-by host` folds runners into their physical host: a
    /// `*-host-<id>` label, else the `shipyard runner tag` in the runner name.
    Summary(MetricsSummaryArgs),
    /// Read-only repeated-work shadow cost aggregation.
    RepeatedWorkCost(MetricsRepeatedWorkCostArgs),
    /// Show slowest successful jobs.
    Slowest(MetricsListArgs),
    /// Compare before/after windows per job class.
    ///
    /// Verdicts use load-independent proxies by default. Wall-clock duration
    /// mostly tracks how busy the shared hosts were (1am vs peak), so p50/p90
    /// are shown only as "context (load-dependent)"; pass `--basis wall-time`
    /// for the duration-based verdict. Proxies, each with a minimum sample and
    /// a detection floor (below it the verdict is `insufficient_sample`):
    ///
    /// `failure_share` = failed / (success + failed) jobs.
    /// `cancelled_share` = cancelled / completed jobs.
    /// `starvation_share` = jobs cancelled before any runner was assigned /
    /// jobs with known runner assignment.
    /// `attempts_per_pr` = jobs / distinct pull requests.
    /// `queue_wait_per_job_ahead_ms` = median of wait / (1 + jobs of the same
    /// lane queued earlier and still waiting).
    /// `cache_hit_rate` = jobs whose every reported step hit / jobs reporting.
    /// `--before` bounds the earlier side to [split-before, split), while
    /// `--after` bounds the later side to [split, split+after); neither moves
    /// the `--split-days-ago` point. Both intervals are half-open.
    #[command(verbatim_doc_comment)]
    Compare(MetricsCompareArgs),
    /// Show recent rows plus each job class's earlier-half vs later-half
    /// verdict over --since.
    ///
    /// Verdicts use load-independent proxies by default. Wall-clock duration
    /// mostly tracks how busy the shared hosts were (1am vs peak), so p50/p90
    /// are shown only as "context (load-dependent)"; pass `--basis wall-time`
    /// for the duration-based verdict. Proxies, each with a minimum sample and
    /// a detection floor (below it the verdict is `insufficient_sample`):
    ///
    /// `failure_share` = failed / (success + failed) jobs.
    /// `cancelled_share` = cancelled / completed jobs.
    /// `starvation_share` = jobs cancelled before any runner was assigned /
    /// jobs with known runner assignment.
    /// `attempts_per_pr` = jobs / distinct pull requests.
    /// `queue_wait_per_job_ahead_ms` = median of wait / (1 + jobs of the same
    /// lane queued earlier and still waiting).
    /// `cache_hit_rate` = jobs whose every reported step hit / jobs reporting.
    #[command(verbatim_doc_comment)]
    Trend(MetricsTrendArgs),
    /// Emit agent-oriented drift findings: the --since window against the
    /// equal window before it.
    ///
    /// Verdicts use load-independent proxies by default. Wall-clock duration
    /// mostly tracks how busy the shared hosts were (1am vs peak), so p50/p90
    /// are shown only as "context (load-dependent)"; pass `--basis wall-time`
    /// for the duration-based verdict. Proxies, each with a minimum sample and
    /// a detection floor (below it the verdict is `insufficient_sample`):
    ///
    /// `failure_share` = failed / (success + failed) jobs.
    /// `cancelled_share` = cancelled / completed jobs.
    /// `starvation_share` = jobs cancelled before any runner was assigned /
    /// jobs with known runner assignment.
    /// `attempts_per_pr` = jobs / distinct pull requests.
    /// `queue_wait_per_job_ahead_ms` = median of wait / (1 + jobs of the same
    /// lane queued earlier and still waiting).
    /// `cache_hit_rate` = jobs whose every reported step hit / jobs reporting.
    #[command(verbatim_doc_comment)]
    Watch(MetricsWatchArgs),
    /// Emit agent-oriented placement advice.
    Advise(MetricsAdviseArgs),
    /// Emit one compact stewardship scorecard with explicit telemetry gaps,
    /// led by load-independent proxies and a verdict against the previous
    /// equal window.
    ///
    /// Verdicts use load-independent proxies by default. Wall-clock duration
    /// mostly tracks how busy the shared hosts were (1am vs peak), so p50/p90
    /// are shown only as "context (load-dependent)"; pass `--basis wall-time`
    /// for the duration-based verdict. Proxies, each with a minimum sample and
    /// a detection floor (below it the verdict is `insufficient_sample`):
    ///
    /// `failure_share` = failed / (success + failed) jobs.
    /// `cancelled_share` = cancelled / completed jobs.
    /// `starvation_share` = jobs cancelled before any runner was assigned /
    /// jobs with known runner assignment.
    /// `attempts_per_pr` = jobs / distinct pull requests.
    /// `queue_wait_per_job_ahead_ms` = median of wait / (1 + jobs of the same
    /// lane queued earlier and still waiting).
    /// `cache_hit_rate` = jobs whose every reported step hit / jobs reporting.
    #[command(verbatim_doc_comment)]
    Scorecard(MetricsWatchArgs),
    /// Read-only: required-gate minutes per merged PR, merge-queue batch
    /// fullness, and merge-group receipt reuse, read live from GitHub.
    ///
    /// Definitions:
    ///
    /// gate minutes = wall minutes (`completed_at - started_at`) of every job
    /// named exactly --gate-job in runs of --workflow whose event is one of
    /// --event and whose run was created in the window. Every attempt counts,
    /// including failed and cancelled ones: waste is a cost. Runs from events
    /// other than `merge_group` are reported as PR-head runs.
    ///
    /// gate minutes per merged PR = total gate minutes / pull requests merged
    /// into --base in the window (GitHub search).
    ///
    /// batch fullness = pull requests per merge-queue push to --base (one
    /// `merge_queue_merge` repository activity), counted by walking the pushed
    /// head's first-parent chain back to the pre-push commit, against the
    /// ruleset's `max_entries_to_merge`. Reported as mean and distribution.
    ///
    /// receipt reuse rate = merge-group runs in which a
    /// `shipyard-receipt-decision/v1` annotation reported verdict `reuse` for
    /// --receipt-target, divided by all merge-group runs of --workflow. A run
    /// that published no decision counts as not reused and is named as a gap.
    ///
    /// Output leads with count-based proxies, because gate minutes mostly
    /// track host load (1am vs peak) and cannot tell a better change from a
    /// quieter hour. Minutes stay as "context (load-dependent)". Each proxy
    /// reports its sample and minimum sample; below it, draw no verdict.
    ///
    /// gate runs per merged PR = PR-head runs, merge-group runs, and wasted
    /// (ran, not successful) gate attempts, each / merged PRs (min 5 PRs).
    ///
    /// starvation = gate attempts cancelled with no runner ever assigned /
    /// gate attempts that ran (min 10).
    ///
    /// placement = jobs of any name in the gate-workflow runs that no runner
    /// picked up and whose exact label set nothing serves, plus the
    /// placement-correct share per job class. A label set is served when a
    /// registered repository or organisation runner (online or offline)
    /// advertises it, or any job with that set got a runner in the window.
    ///
    /// queue wait per job ahead = median of (`started_at` - `created_at`) /
    /// (1 + gate jobs queued earlier and still waiting), in place of raw wait.
    ///
    /// merge queue = merge-group gate attempts per merged PR, and ejections
    /// (runs whose final gate attempt did not succeed) by cause: `gate_failed`,
    /// `starved`, `cancelled_after_start`.
    ///
    /// push cancellations = PR-head runs whose gate was cancelled while a
    /// newer run on the same branch at another commit had been created. Push
    /// type is not split (named as a gap).
    ///
    /// scorecard (`--scorecard`), per ISO week of the window:
    ///   open to merge = median and p90 hours from `createdAt` to `mergedAt`
    ///   of pull requests merged into the base;
    ///   ejection rate = queue removals by github-merge-queue with reason
    ///   `failed_checks` or `checks_timed_out` / queue entries, from the
    ///   timelines of the pull requests the window's merge-group runs name
    ///   and those merged in it; it judges every required check. Other
    ///   removals (`merged`, `merge_conflict`, `manual`) are listed by reason
    ///   and actor;
    ///   merge-group gate failure rate = merge-group runs whose final attempt
    ///   of --gate-job did not pass / runs whose final gate attempt completed;
    ///   it judges that one job, and a failed group the queue rebuilds is not
    ///   an ejection;
    ///   red after push = merged pull requests' commits carrying a required
    ///   context on which a required context is red (latest run per name;
    ///   `cancelled` is not red) / commits carrying a required context;
    ///   repeat failures = check names red on two or more pull requests;
    ///   merge-head verdict = per merged pull request, the latest verdict
    ///   naming its merge head posted by the merge (the queue-arm guard's
    ///   trusted reviewers): approve, hold (merged anyway), none, or unread;
    ///   selector recall (with --selection-step) = for each test a failed
    ///   merge-group gate lists under "The following tests FAILED", what the
    ///   gate job of the `pull_request`/`workflow_dispatch` runs created
    ///   before the group, on the head of each pull request in the group,
    ///   did with it: `selected` (a selection step ran it), `ran_outside`
    ///   (only another step ran it, and whether it failed there, a failure
    ///   the head's check ignored), `missed` (every head selected tests and
    ///   none ran it), or `undetermined` (a head unread, a head on which no
    ///   selection step ran, or a group that could not be read). recall =
    ///   selected / (selected + `ran_outside` + missed); recall anywhere
    ///   counts `ran_outside` as run. The group is the pull request the queue branch
    ///   names plus every entry ahead of it that had not merged when the run
    ///   was created.
    /// Required contexts are the base's classic protection, or
    /// `--required-context`.
    /// same-SHA flakes (with --flakes) = tests whose `CTest` result lines in
    /// the gate job's logs, over the window's `pull_request`, `merge_group`
    /// and `workflow_dispatch` runs, include both a pass and a failure on one head
    /// commit: in one job (a `--repeat` retry) or across its jobs (a
    /// re-run). Ranked by such commits; a report only.
    ///
    /// Every list is paginated completely; a read whose length disagrees with
    /// the API's `total_count` fails instead of reporting a smaller number.
    /// Defaults for every flag may be set in `[metrics.gate_cost]` of
    /// `.shipyard/config.toml` (keys: `repo`, `workflow`, `gate_job`,
    /// `base_branch`, `events`, `receipt_job`, `receipt_target`). Run it from inside a checkout of
    /// the repository so GitHub credentials resolve for it.
    #[command(name = "gate-cost", verbatim_doc_comment)]
    GateCost(Box<MetricsGateCostArgs>),
    /// Read-only weekly reviewer-quality scorecard from merged pull requests.
    ReviewQuality(MetricsReviewQualityArgs),
}

#[derive(Debug, Args)]
pub(crate) struct MetricsReviewQualityArgs {
    /// Repository slug. Repeat for multiple repositories.
    #[arg(long = "repo", required = true)]
    pub(crate) repos: Vec<String>,
    /// Number of days ending now to inspect.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub(crate) days: u64,
}

#[derive(Debug, Args)]
#[allow(clippy::struct_excessive_bools)] // Independent opt-in report switches.
pub(crate) struct MetricsGateCostArgs {
    /// Owner/repo slug.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// Workflow file name or id hosting the gate job, for example `build.yml`.
    #[arg(long)]
    pub(crate) workflow: Option<String>,
    /// Exact name of the required gate job, for example `macos`.
    #[arg(long = "gate-job")]
    pub(crate) gate_job: Option<String>,
    /// Protected branch the merge queue merges into. Defaults to `main`.
    #[arg(long)]
    pub(crate) base: Option<String>,
    /// Workflow-run event counted as a gate run. Repeatable. Defaults to
    /// `pull_request` and `merge_group`.
    #[arg(long = "event")]
    pub(crate) events: Vec<String>,
    /// Only read receipt decisions from jobs with this exact name. Default:
    /// every job of the merge-group run that ran.
    #[arg(long = "receipt-job")]
    pub(crate) receipt_job: Option<String>,
    /// Target a reuse decision must name. Defaults to the gate job name.
    #[arg(long = "receipt-target")]
    pub(crate) receipt_target: Option<String>,
    /// Window length ending at --to (or now), for example `48h` or `7d`.
    #[arg(long, default_value = "48h", conflicts_with = "from")]
    pub(crate) since: String,
    /// Window start, RFC 3339. Overrides --since.
    #[arg(long)]
    pub(crate) from: Option<String>,
    /// Window end, RFC 3339 (exclusive). Defaults to now.
    #[arg(long)]
    pub(crate) to: Option<String>,
    /// Read every answer live instead of reusing settled answers (completed
    /// run attempts, completed check runs, commit parents) cached by earlier
    /// runs.
    #[arg(long)]
    pub(crate) no_cache: bool,
    /// Most GitHub reads this run may send (default 300; each `--paginate`
    /// call counts once). At the cap it stops and marks the result partial.
    /// Before reading, the run prints an estimate and refuses when it exceeds
    /// the cap, unless this flag is given explicitly.
    #[arg(long = "max-reads", value_name = "N")]
    pub(crate) max_reads: Option<u64>,
    /// Send no GitHub reads: report only what the local cache holds, over the
    /// window of the last live run with the same length. Marked partial.
    #[arg(long = "cached-only", conflicts_with_all = ["no_cache", "scorecard", "max_reads"])]
    pub(crate) cached_only: bool,
    /// Report the success-rate scorecard instead: per ISO week, open-to-merge
    /// median and p90, merge-queue ejection rate, red-after-push rate on
    /// required checks, and check names red across pull requests.
    #[arg(long)]
    pub(crate) scorecard: bool,
    /// Also list the tests that both passed and failed on one head commit in
    /// the window (a `--repeat` retry, or a re-run), top ten by commits,
    /// reading the log of every completed gate job. Use `--since 14d`.
    #[arg(long, requires = "scorecard")]
    pub(crate) flakes: bool,
    /// Required context for the scorecard's red-after-push rate, in place of
    /// the base branch protection's. Repeatable.
    #[arg(long = "required-context", requires = "scorecard")]
    pub(crate) required_contexts: Vec<String>,
    /// Name of a gate-job step that runs a pull-request head's test
    /// selection. Repeatable. Given, the scorecard also reports selector
    /// recall, reading the logs of failed merge-group gates and of their
    /// groups' heads.
    #[arg(long = "selection-step", requires = "scorecard")]
    pub(crate) selection_steps: Vec<String>,
    /// Also write one JSONL row per case the scorecard read to this file: a
    /// red required check on a merged pull request's commit, a merge-group
    /// gate that did not pass, or a queue removal other than `merged`, with
    /// the merge-head verdict. Rows are unlabelled (`label` null,
    /// `label_not_before` 24 h after the case). A receipt with the row count
    /// and the SHA-256 of the file is written next to it as
    /// `<file>.receipt.json` and printed to stderr. Implies `--causes`, so
    /// each red case carries its `cause` and `evidence`.
    #[arg(long = "export-cases", value_name = "FILE", requires = "scorecard")]
    pub(crate) export_cases: Option<PathBuf>,
    /// Also name the cause of every red case: read each red required check's
    /// and failed merge-group gate's job and log through `shipyard
    /// diagnose`'s extractor, and report how many have a named cause (`high`
    /// or `medium` confidence) and the time to it. What a completed job
    /// yields is cached, never the log.
    #[arg(long, requires = "scorecard")]
    pub(crate) causes: bool,
    /// Name causes from a local `cause record` archive instead of reading
    /// GitHub job logs. The archive is bounded and joined by exact repo/run/job
    /// identity; ambiguous rows stay unreadable.
    #[arg(
        long = "causes-archive",
        value_name = "DIR",
        requires = "scorecard",
        conflicts_with = "causes"
    )]
    pub(crate) causes_archive: Option<PathBuf>,
    /// Most red jobs whose job and log `--causes` (or `--export-cases`)
    /// fetches in one run, newest first; each costs two GitHub API calls. A
    /// job whose cause is cached does not count. Jobs over the budget count
    /// as unreadable ("skipped: over the --causes-max-jobs budget").
    #[arg(
        long,
        requires = "scorecard",
        default_value_t = crate::gate_cost::scorecard::causes::DEFAULT_MAX_JOBS
    )]
    pub(crate) causes_max_jobs: usize,
}

#[derive(Debug, Subcommand)]
pub(crate) enum CauseCommand {
    /// Name the cause in one job log. Prints C2's records (`--format c2`)
    /// or the job's `ci.cause/v1` record (`--format record`, the default);
    /// with `--notice`, the workflow command that puts the record in the
    /// job's own log. Where the job ran comes from the flags, else from the
    /// runner's `GITHUB_*` environment. Never fails the step it runs in:
    /// only a missing or unreadable log exits non-zero.
    Extract(CauseExtractArgs),
    /// Append `ci.cause/v1` records to an append-only archive: one
    /// `causes/YYYY-MM.jsonl` per month of `named_at` under `--dir`. A record whose
    /// id is already archived is skipped; nothing is rewritten.
    Archive(CauseArchiveArgs),
    /// Preview or apply bounded age/size retention to a local cause archive.
    /// The default is a dry run; malformed or unclassifiable rows refuse the
    /// operation rather than being guessed away.
    Prune(CausePruneArgs),
    /// Keep a labels archive current: read the workflow's completed runs
    /// since `--since`, write a `ci.cause/v1` record for each red job not yet
    /// in `--dir`, and a fix-link for each red that a later run on its pull
    /// request or branch turned green. Read-only toward GitHub; never part of
    /// `ship`, `pr` or `run`.
    Record(CauseRecordArgs),
    /// Search the local cause archive for deterministic historical advice.
    Advise(CauseAdviseArgs),
    /// Audit the local cause archive without contacting GitHub or rewriting it.
    Audit(CauseAuditArgs),
}

#[derive(Debug, Args)]
pub(crate) struct CauseExtractArgs {
    /// The job log (a step's captured output also works).
    #[arg(long, value_name = "FILE")]
    pub(crate) log: PathBuf,
    /// The job's payload from the jobs API; gives its steps, so the cause is
    /// read from the failing step.
    #[arg(long, value_name = "FILE")]
    pub(crate) job_json: Option<PathBuf>,
    /// `record` (default) or `c2`.
    #[arg(long, default_value = "record", value_name = "record|c2")]
    pub(crate) format: String,
    /// Print `::notice title=ci-cause::<record>` instead of JSON.
    #[arg(long)]
    pub(crate) notice: bool,
    /// OWNER/REPO; defaults to `GITHUB_REPOSITORY`.
    #[arg(long, value_name = "OWNER/REPO")]
    pub(crate) repo: Option<String>,
    /// Workflow run; defaults to `GITHUB_RUN_ID`.
    #[arg(long, value_name = "ID")]
    pub(crate) run_id: Option<u64>,
    /// Run attempt; defaults to `GITHUB_RUN_ATTEMPT`.
    #[arg(long)]
    pub(crate) attempt: Option<u64>,
    /// Job name as the jobs API shows it; defaults to `GITHUB_JOB` (the job's
    /// key). A record whose name differs from the job's display name is not
    /// trusted by the scorecard, so pass the display name for a matrix job.
    #[arg(long)]
    pub(crate) job: Option<String>,
    /// Commit; defaults to the pull request's head from `GITHUB_EVENT_PATH`,
    /// else `GITHUB_SHA`.
    #[arg(long, value_name = "SHA")]
    pub(crate) head_sha: Option<String>,
    /// Workflow-run event; defaults to `GITHUB_EVENT_NAME`.
    #[arg(long)]
    pub(crate) event: Option<String>,
    /// Pull request, when known.
    #[arg(long)]
    pub(crate) pr: Option<u64>,
}

#[derive(Debug, Args)]
pub(crate) struct CauseRecordArgs {
    /// OWNER/REPO.
    #[arg(long, value_name = "OWNER/REPO")]
    pub(crate) repo: String,
    /// Workflow file whose jobs are read, for example `build.yml`.
    #[arg(long, value_name = "FILE")]
    pub(crate) workflow: String,
    /// The archive: `data/ci-cause` in a private labels checkout.
    #[arg(long, value_name = "DIR")]
    pub(crate) dir: PathBuf,
    /// Earliest run creation read, RFC 3339; default three days ago.
    #[arg(long, value_name = "TIME")]
    pub(crate) since: Option<String>,
    /// The repository's default branch.
    #[arg(long, default_value = "main")]
    pub(crate) base: String,
}

#[derive(Debug, Args)]
pub(crate) struct CauseArchiveArgs {
    /// Archive parent directory containing `causes/` and `fixlinks.jsonl` (for
    /// example `data/ci-cause` in a private labels checkout).
    #[arg(long, value_name = "DIR")]
    pub(crate) dir: PathBuf,
    /// JSONL of `ci.cause/v1` records, or of scorecard case rows (their
    /// `cause` is taken). Repeatable.
    #[arg(long = "input", value_name = "FILE", required = true)]
    pub(crate) inputs: Vec<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct CausePruneArgs {
    /// Cause archive parent (containing causes/ and fixlinks.jsonl).
    #[arg(long, value_name = "DIR")]
    pub(crate) dir: PathBuf,
    /// Keep rows named within this many days. Default: 365.
    #[arg(long, default_value_t = 365)]
    pub(crate) retention_days: i64,
    /// Maximum retained JSONL payload bytes. Default: 64 MiB.
    #[arg(long, default_value_t = 64 * 1024 * 1024)]
    pub(crate) max_bytes: u64,
    /// Apply the planned rotation. Without this flag the command is a preview.
    #[arg(long)]
    pub(crate) apply: bool,
    /// Explicitly enroll an existing unmarked archive before applying.
    #[arg(long, requires = "apply")]
    pub(crate) initialize: bool,
}

#[derive(Debug, Args)]
pub(crate) struct CauseAdviseArgs {
    /// Cause archive directory (the directory containing causes/ and fixlinks.jsonl).
    #[arg(long, value_name = "DIR")]
    pub(crate) dir: PathBuf,
    /// OWNER/REPO for the current failure.
    #[arg(long, value_name = "OWNER/REPO")]
    pub(crate) repo: String,
    /// Full 40-hex SHA of the current PR head.
    #[arg(long, value_name = "SHA")]
    pub(crate) head_sha: String,
    /// Case-insensitive lexical query (signature, failed step, job, or detail).
    #[arg(long)]
    pub(crate) query: String,
    /// Current pull request; historical rows from this PR are excluded.
    #[arg(long)]
    pub(crate) pr: Option<u64>,
    /// JSONL outage windows with `start`, `end`, and optional `reason`.
    #[arg(long, value_name = "FILE")]
    pub(crate) outage_windows: Option<PathBuf>,
    /// Maximum historical candidates to return.
    #[arg(long, default_value_t = 5)]
    pub(crate) limit: usize,
}

#[derive(Debug, Args)]
pub(crate) struct CauseAuditArgs {
    /// Archive directory (for example `data/ci-cause`).
    #[arg(long, value_name = "DIR")]
    pub(crate) dir: PathBuf,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ReuseCommand {
    /// Read the switch variable and report whether plans would act (`live`)
    /// or only record (`shadow`), and why.
    Switch(ReuseSwitchArgs),
    /// Set the switch variable to `off` and open or update its tracking issue.
    /// Dry run unless `--apply`; a reason the issue already records is not
    /// added again.
    Trip(ReuseTripArgs),
    /// Re-derive one keyed shadow run on this host and record the verdict in
    /// its trial directory. A result already re-derived is left alone; the
    /// second refusal on this host turns live reuse off.
    Rederive(ReuseRederiveArgs),
    /// Re-derive the newest keyed runs on this host that have no verdict yet.
    RederiveSweep(ReuseRederiveSweepArgs),
    /// List the reuse records a keyed plan against the base would bind on
    /// this host: the daily measure of hosts holding a bindable record.
    Records(ReuseRecordsArgs),
}

#[derive(Debug, Subcommand)]
pub(crate) enum TestCommand {
    /// Print the action key for one unit from the base test configuration.
    Explain(TestExplainArgs),
    /// File what one keyed run produced in a result store (shadow: nothing is skipped).
    Record(TestRecordArgs),
    /// Report what each unit's stored results would let a run skip (shadow: nothing is skipped).
    Plan(TestPlanArgs),
    /// Replay a result store and report how many failures the trust judge would have hidden.
    Backtest(TestBacktestArgs),
}

#[derive(Debug, Args)]
pub(crate) struct TestPlanArgs {
    /// Neutral JSON manifest of observed test commands.
    #[arg(long)]
    pub(crate) units: PathBuf,
    /// Directory holding declared build artifacts.
    #[arg(long, default_value = "build")]
    pub(crate) build_root: PathBuf,
    /// Result store directory.
    #[arg(long)]
    pub(crate) store: PathBuf,
    /// Plan only these units (default: every declared unit).
    #[arg(long = "unit")]
    pub(crate) only: Vec<String>,
    /// Oldest result a plan may count, in hours.
    #[arg(long, default_value_t = 24)]
    pub(crate) max_age_hours: u64,
}

#[derive(Debug, Args)]
pub(crate) struct TestBacktestArgs {
    /// Result store directory.
    #[arg(long)]
    pub(crate) store: PathBuf,
    /// Oldest result the judge may count, in hours.
    #[arg(long, default_value_t = 24)]
    pub(crate) max_age_hours: u64,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum RecordedResult {
    Pass,
    Fail,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum RecordedContext {
    MergeGroup,
    Branch,
    PullRequest,
}

#[derive(Debug, Args)]
pub(crate) struct TestRecordArgs {
    /// Unit identifier from `.shipyard/test.toml`.
    pub(crate) unit: String,
    /// Neutral JSON manifest of observed test commands.
    #[arg(long)]
    pub(crate) units: PathBuf,
    /// Directory holding declared build artifacts.
    #[arg(long, default_value = "build")]
    pub(crate) build_root: PathBuf,
    /// Result store directory.
    #[arg(long)]
    pub(crate) store: PathBuf,
    /// What the unit produced.
    #[arg(long, value_enum)]
    pub(crate) result: RecordedResult,
    /// Attempts the unit needed (more than one marks the result flaky).
    #[arg(long, default_value_t = 1)]
    pub(crate) attempts: u32,
    /// Where the run happened.
    #[arg(long, value_enum)]
    pub(crate) context: RecordedContext,
    /// The run came from a fork.
    #[arg(long)]
    pub(crate) fork: bool,
    /// Wall-clock seconds the unit took.
    #[arg(long)]
    pub(crate) duration: Option<f64>,
    /// After filing, remove records older than this many days.
    #[arg(long)]
    pub(crate) prune_days: Option<u32>,
}

#[derive(Debug, Args)]
pub(crate) struct TestExplainArgs {
    /// Unit identifier from `.shipyard/test.toml`.
    pub(crate) unit: String,
    /// Neutral JSON manifest of observed test commands.
    #[arg(long)]
    pub(crate) units: PathBuf,
    /// Directory holding declared build artifacts.
    #[arg(long, default_value = "build")]
    pub(crate) build_root: PathBuf,
    /// JSON output from a previous explanation.
    #[arg(long)]
    pub(crate) against: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct ReuseRecordsArgs {
    /// Target whose protected-base policy declares `executable_reuse`.
    #[arg(long)]
    pub(crate) target: String,
    /// The base to bind against (a ref or commit in this checkout).
    #[arg(long, default_value = "origin/main")]
    pub(crate) base: String,
    /// List only the records of this commit. The plan's own count is unchanged.
    #[arg(long)]
    pub(crate) sha: Option<String>,
    /// Owner/repo the caller expects; refused when the base names another.
    #[arg(long)]
    pub(crate) repo: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct ReuseRederiveArgs {
    /// Owner/repo slug. Defaults to the current checkout's repository.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// Pull request number.
    #[arg(long)]
    pub(crate) pr: u64,
    /// Target name.
    #[arg(long)]
    pub(crate) target: String,
    /// Exact head SHA the run validated.
    #[arg(long)]
    pub(crate) head: String,
}

#[derive(Debug, Args)]
pub(crate) struct ReuseRederiveSweepArgs {
    /// Most runs to re-derive in this pass.
    #[arg(long, default_value_t = 8)]
    pub(crate) cap: usize,
}

#[derive(Debug, Args)]
pub(crate) struct ReuseSwitchArgs {
    /// Owner/repo slug. Defaults to the current checkout's repository.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// The repository variable that holds the switch.
    #[arg(long)]
    pub(crate) variable: String,
}

#[derive(Debug, Args)]
pub(crate) struct ReuseTripArgs {
    /// Owner/repo slug. Defaults to the current checkout's repository.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// The repository variable that holds the switch.
    #[arg(long)]
    pub(crate) variable: String,
    /// Why the switch is being turned off; recorded in the tracking issue.
    #[arg(long)]
    pub(crate) reason: String,
    /// Send the writes. Without it nothing is changed.
    #[arg(long)]
    pub(crate) apply: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum PrWatchCommand {
    /// One pass over the repository's pull requests. Dry run by default:
    /// prints the flags and the comment and digest it would send.
    Scan(PrWatchScanArgs),
    /// Offline simulation of a past window, evaluating the same rules at
    /// every tick. Exits 1 when an `--expect` fails or a cleanly merged pull
    /// request was flagged (`--control merged-clean`).
    Replay(PrWatchReplayArgs),
    /// Build the hourly digest from the ledger; `--post` delivers it through
    /// `[pr_watch.digest] command`.
    Digest(PrWatchDigestArgs),
    /// List closed and merged pull requests still carrying
    /// `shipyard:needs-agent`; `--apply` removes the label from them. Open
    /// pull requests and issues are never touched.
    SweepLabels(PrWatchSweepLabelsArgs),
    /// How well the hand-back calls owners back: episodes raised, sent,
    /// seen, resolved, the time each step took, and the calls nobody has
    /// answered, from the ledger's `wake.*` events.
    Wakes(PrWatchWakesArgs),
    /// Whether this host's pr-watch passes still complete: each watched
    /// repository's last completed pass against `[pr_watch]
    /// stale_after_minutes` (45). Exits 1 when a scanning host is stale; a
    /// host with `[pr_watch] enabled` off is never stale. Reads machine-global
    /// config and local state only.
    Liveness,
    /// Rules-first watcher: one JSONL event on stdout per new condition a
    /// close monitor would act on (a READY head nobody reviewed, an armed
    /// head nobody approved, a red required check with its failing tests, a
    /// stuck or removed queue entry, a verdict to route, a host alarm), each
    /// once, and nothing otherwise. The first pass only records the current
    /// conditions. Read-only on GitHub.
    Rules(PrWatchRulesArgs),
    /// Replay the rules watcher over a past window: the same rules at every
    /// tick, each event stamped with the tick that first saw it.
    RulesReplay(PrWatchRulesReplayArgs),
}

#[derive(Debug, Args)]
pub(crate) struct PrWatchRulesSource {
    /// Repository to watch, `OWNER/REPO` or `OWNER/REPO@workflow.yml` (the
    /// gate workflow whose pull-request runs mark each head; default
    /// `[pr_watch] workflow`). Repeatable.
    #[arg(long = "repo", required = true)]
    pub(crate) repos: Vec<String>,
    /// Repository whose `[tartci] ...` issues are host alarms.
    #[arg(long = "alarm-repo")]
    pub(crate) alarm_repo: Option<String>,
    /// JSONL file of events from another source (`kind`, `key`, `at`, and
    /// optionally `summary`, `repo`, `pr`), passed through once per key.
    /// Repeatable.
    #[arg(long = "input-events")]
    pub(crate) input_events: Vec<PathBuf>,
    /// Also report a head with neither a READY nor a verdict after this long
    /// (for example `45m`). Off by default: it fires for every head an agent
    /// is still working on.
    #[arg(long = "head-unreviewed-after")]
    pub(crate) head_unreviewed_after: Option<String>,
    /// A merge-queue entry is reported stuck after this long.
    #[arg(long = "queue-stuck-after", default_value = "90m")]
    pub(crate) queue_stuck_after: String,
    /// An approved head nobody armed is reported after this long.
    #[arg(long = "approved-unarmed-after", default_value = "15m")]
    pub(crate) approved_unarmed_after: String,
    /// A HOLD on the current head that nothing was pushed to answer is
    /// reported after this long.
    #[arg(long = "held-after", default_value = "60m")]
    pub(crate) held_after: String,
    /// `OWNER/REPO=NAME`: the reviewer a head of that repository is routed
    /// to; each event's `fix` names it. Repeatable.
    #[arg(long = "reviewer")]
    pub(crate) reviewers: Vec<String>,
    /// Read every answer live instead of reusing settled answers.
    #[arg(long = "no-cache")]
    pub(crate) no_cache: bool,
}

#[derive(Debug, Args)]
pub(crate) struct PrWatchRulesArgs {
    #[command(flatten)]
    pub(crate) source: PrWatchRulesSource,
    /// History to read behind now, for heads, queue state and trails.
    #[arg(long, default_value = "3d")]
    pub(crate) lookback: String,
    /// Override the ledger of emitted keys.
    #[arg(long = "state-file")]
    pub(crate) state_file: Option<PathBuf>,
    /// Print what would be emitted without recording it.
    #[arg(long = "dry-run")]
    pub(crate) dry_run: bool,
    /// Skip the pass (exit 75, nothing read past the check) when the GitHub
    /// App's remaining core or GraphQL budget for a watched repository is
    /// below this; later passes wait for the budget's reset. A cold pass over
    /// four repositories reads about a thousand times.
    #[arg(long = "min-rate-remaining", default_value_t = 1500)]
    pub(crate) min_rate_remaining: u64,
}

#[derive(Debug, Args)]
pub(crate) struct PrWatchRulesReplayArgs {
    #[command(flatten)]
    pub(crate) source: PrWatchRulesSource,
    /// Window length ending at --until (or now), for example `2d`.
    #[arg(long, default_value = "2d")]
    pub(crate) since: String,
    /// Window end, RFC 3339. Defaults to now.
    #[arg(long)]
    pub(crate) until: Option<String>,
    /// Evaluation step.
    #[arg(long, default_value = "5m")]
    pub(crate) tick: String,
    /// History read before the window start, so the first tick knows the
    /// heads, queue state and verdicts already in place.
    #[arg(long, default_value = "3d")]
    pub(crate) lookback: String,
    /// Write the events here instead of stdout.
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
    /// Record every GitHub request and answer under this directory.
    #[arg(long, hide = true)]
    pub(crate) record: Option<PathBuf>,
    /// Serve GitHub answers from a recording instead of the network.
    #[arg(long, hide = true)]
    pub(crate) fixtures: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct PrWatchSweepLabelsArgs {
    /// Owner/repo slug. Defaults to the current checkout's repository.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// Remove the label. Without this, only list.
    #[arg(long)]
    pub(crate) apply: bool,
}

#[derive(Debug, Args)]
pub(crate) struct PrWatchWakesArgs {
    /// Owner/repo slug. Defaults to the current checkout's repository.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// Base branch. Defaults to `[pr_watch] base`, else `main`.
    #[arg(long)]
    pub(crate) base: Option<String>,
    /// Window: episodes raised in the last `24h`, `7d`, `90m`.
    #[arg(long, default_value = "24h")]
    pub(crate) since: String,
    /// List open episodes sent this long ago and not yet seen.
    #[arg(long = "unseen-after", default_value = "30m")]
    pub(crate) unseen_after: String,
    /// Override the ledger path.
    #[arg(long = "state-file")]
    pub(crate) state_file: Option<PathBuf>,
}

#[allow(clippy::struct_excessive_bools)] // Independent opt-in write switches.
#[derive(Debug, Args)]
pub(crate) struct PrWatchScanArgs {
    /// Owner/repo slug. Defaults to the current checkout's repository.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// Base branch. Defaults to `[pr_watch] base`, else `main`.
    #[arg(long)]
    pub(crate) base: Option<String>,
    /// Create or update the sticky PR comment (comment endpoints only).
    #[arg(long = "post-comments")]
    pub(crate) post_comments: bool,
    /// Also deliver the digest through `[pr_watch.digest] command`.
    #[arg(long)]
    pub(crate) digest: bool,
    /// Override the ledger path.
    #[arg(long = "state-file")]
    pub(crate) state_file: Option<PathBuf>,
    /// Read every answer live instead of reusing settled answers.
    #[arg(long = "no-cache")]
    pub(crate) no_cache: bool,
    /// Plan the hand-back (dry run): resolve owners, probe liveness
    /// read-only, and print the label/notify/inbox deliveries it would make.
    #[arg(long)]
    pub(crate) handback: bool,
    /// Deliver the hand-back through the channels `[pr_watch.handback]`
    /// enables. Needs `[pr_watch.handback] enabled = true`.
    #[arg(long = "deliver-handback")]
    pub(crate) deliver_handback: bool,
}

#[derive(Debug, Args)]
pub(crate) struct PrWatchReplayArgs {
    /// Owner/repo slug. Defaults to the current checkout's repository.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// Base branch. Defaults to `[pr_watch] base`, else `main`.
    #[arg(long)]
    pub(crate) base: Option<String>,
    /// Window length ending at --until (or now), for example `7d`.
    #[arg(long, default_value = "7d")]
    pub(crate) since: String,
    /// Window end, RFC 3339. Defaults to now.
    #[arg(long)]
    pub(crate) until: Option<String>,
    /// Evaluation step, for example `15m`.
    #[arg(long, default_value = "15m")]
    pub(crate) tick: String,
    /// `PR=FLAGS`, for example `8933=1,3,4,5`: these flags must be raised on
    /// that pull request at some tick. Repeatable.
    #[arg(long = "expect")]
    pub(crate) expect: Vec<String>,
    /// Control check. `merged-clean`: no flag on a pull request that merged
    /// with zero failed required jobs and zero `failed_checks` removals.
    #[arg(long, value_enum)]
    pub(crate) control: Option<PrWatchControl>,
    /// Write the simulated ledger here (a throwaway path; never live state).
    #[arg(long = "state-file")]
    pub(crate) state_file: Option<PathBuf>,
    /// Read every answer live instead of reusing settled answers.
    #[arg(long = "no-cache")]
    pub(crate) no_cache: bool,
    /// Record every GitHub request and answer into this directory.
    #[arg(long, hide = true)]
    pub(crate) record: Option<PathBuf>,
    /// Serve GitHub answers from a recording instead of the network.
    #[arg(long, hide = true)]
    pub(crate) fixtures: Option<PathBuf>,
}

/// Replay control checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum PrWatchControl {
    /// No flags on cleanly merged pull requests.
    MergedClean,
}

#[derive(Debug, Args)]
pub(crate) struct PrWatchDigestArgs {
    /// Owner/repo slug. Defaults to the current checkout's repository.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// Base branch. Defaults to `[pr_watch] base`, else `main`.
    #[arg(long)]
    pub(crate) base: Option<String>,
    /// Deliver it (claim-then-send). Without this, print it.
    #[arg(long)]
    pub(crate) post: bool,
    /// Override the ledger path.
    #[arg(long = "state-file")]
    pub(crate) state_file: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum WorkSuperviseCommand {
    /// Read-only list of durable work items and their next actions.
    Status,
}

#[derive(Debug, Subcommand)]
pub(crate) enum WorkCommand {
    /// Retain a committed lane result for host gates and publication.
    SubmitLane {
        /// Directory containing lane-result.json and its repo clone.
        #[arg(long)]
        lane: PathBuf,
    },
    /// Add an owner request to the durable supervisor store.
    Add {
        /// Stable work-item identifier.
        id: String,
        /// Owner who made the request.
        #[arg(long)]
        requester: String,
        /// Repository associated with the request.
        #[arg(long)]
        repo: String,
        /// Acceptance condition for completion.
        #[arg(long)]
        acceptance: String,
        /// Next action for the live owner.
        #[arg(long)]
        next_action: String,
        /// RFC3339 deadline.
        #[arg(long, value_parser = parse_work_deadline)]
        deadline: chrono::DateTime<chrono::Utc>,
    },
    /// List all durable owner requests.
    List,
    /// Claim an owner request for a live lane or agent.
    Claim {
        /// Stable work-item identifier.
        id: String,
        /// Live owner identity.
        #[arg(long)]
        owner: String,
    },
    /// Mark an owned request complete.
    Done {
        /// Stable work-item identifier.
        id: String,
        /// Live owner identity.
        #[arg(long)]
        owner: String,
    },
    /// Flag open requests that have been ownerless for thirty minutes.
    Check,
}

fn parse_work_deadline(value: &str) -> Result<chrono::DateTime<chrono::Utc>, String> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|value| value.with_timezone(&chrono::Utc))
        .map_err(|error| format!("invalid RFC3339 deadline: {error}"))
}

#[derive(Debug, Subcommand)]
pub(crate) enum MetricsImportCommand {
    /// Import tartci runtime export JSON/JSONL.
    Tartci(MetricsImportTartciArgs),
    /// Import `TartCI` observation-only fleet-capacity receipts.
    FleetCapacity(MetricsImportFleetCapacityArgs),
    /// Import GitHub Actions jobs for recent workflow runs.
    Github(MetricsImportGithubArgs),
    /// Import producer-self-asserted, format-validated protected-branch merge receipts (JSON/JSONL).
    MergeReceipt(MetricsImportMergeReceiptArgs),
    /// Reconcile one Pulp merge-group artifact with complete GitHub snapshots and import its receipt.
    GithubMergeReceipt(Box<MetricsImportGithubMergeReceiptArgs>),
}

#[derive(Debug, Subcommand)]
pub(crate) enum MetricsExportCommand {
    /// Export validated protected-branch merge receipts as JSONL.
    MergeReceipt(MetricsExportMergeReceiptArgs),
}

#[derive(Debug, Args)]
pub(crate) struct MetricsExportMergeReceiptArgs {
    /// Exact owner/repo slug to export; prevents cross-repository handoffs.
    #[arg(long)]
    pub(crate) repo: String,
    /// Destination JSONL file. The write is atomic.
    #[arg(long, required_unless_present = "stdout", conflicts_with = "stdout")]
    pub(crate) file: Option<PathBuf>,
    /// Write canonical JSONL records to stdout for a governed transport.
    /// No summary or other status is written to stdout in this mode.
    #[arg(long, conflicts_with = "file")]
    pub(crate) stdout: bool,
}

#[derive(Debug, Args)]
pub(crate) struct MetricsRecordArgs {
    /// Project key, for example `pulp`.
    #[arg(long)]
    pub(crate) project: String,
    /// Owner/repo slug.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// Git branch.
    #[arg(long)]
    pub(crate) branch: Option<String>,
    /// Git commit SHA.
    #[arg(long)]
    pub(crate) sha: Option<String>,
    /// Pull request number.
    #[arg(long)]
    pub(crate) pr: Option<i64>,
    /// Workflow name.
    #[arg(long)]
    pub(crate) workflow: Option<String>,
    /// Routing profile name.
    #[arg(long)]
    pub(crate) profile: Option<String>,
    /// Routing decision, for example primary/fallback/forced.
    #[arg(long = "routing-decision")]
    pub(crate) routing_decision: Option<String>,
    /// Job/lane name.
    #[arg(long)]
    pub(crate) job: String,
    /// Target/lane key.
    #[arg(long)]
    pub(crate) target: Option<String>,
    /// Platform, for example macos/linux/windows.
    #[arg(long)]
    pub(crate) platform: Option<String>,
    /// Backend, for example local/cloud/vm/ssh.
    #[arg(long)]
    pub(crate) backend: Option<String>,
    /// Provider, for example github-hosted/tart-macos/qemu-windows.
    #[arg(long)]
    pub(crate) provider: Option<String>,
    /// Runner or machine name.
    #[arg(long)]
    pub(crate) runner: Option<String>,
    /// Host name.
    #[arg(long)]
    pub(crate) host: Option<String>,
    /// Step name. Defaults to `total`.
    #[arg(long)]
    pub(crate) step: Option<String>,
    /// Duration in milliseconds.
    #[arg(long = "duration-ms", conflicts_with = "duration")]
    pub(crate) duration_ms: Option<i64>,
    /// Duration with units, for example `18423ms` or `18.4s`.
    #[arg(long)]
    pub(crate) duration: Option<String>,
    /// Status, for example pass/fail/success/failure.
    #[arg(long, default_value = "pass")]
    pub(crate) status: String,
    /// Process exit code.
    #[arg(long = "exit-code")]
    pub(crate) exit_code: Option<i64>,
    /// Failure class when status is not healthy.
    #[arg(long = "failure-class")]
    pub(crate) failure_class: Option<String>,
    /// External dedupe key, for example github:run/job/attempt.
    #[arg(long = "external-id")]
    pub(crate) external_id: Option<String>,
    /// Stable correlation key shared by all observations and phase rows for
    /// one job. Defaults to provider plus external-id when both are present.
    #[arg(long = "correlation-id")]
    pub(crate) correlation_id: Option<String>,
    /// RFC3339 time the provider queued the job. Enables the
    /// queue-wait-per-job-ahead proxy for this row.
    #[arg(long = "queued-at")]
    pub(crate) queued_at: Option<String>,
    /// Whether a runner was ever assigned (`true`/`false`). A cancelled job
    /// with `false` counts toward the starvation proxy; omit when unknown.
    #[arg(long = "runner-assigned", action = ArgAction::Set)]
    pub(crate) runner_assigned: Option<bool>,
    /// Runner label the job requested. Repeatable.
    #[arg(long = "label")]
    pub(crate) labels: Vec<String>,
    /// RFC3339 start timestamp.
    #[arg(long = "started-at")]
    pub(crate) started_at: Option<String>,
    /// RFC3339 completion timestamp.
    #[arg(long = "completed-at")]
    pub(crate) completed_at: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct MetricsImportTartciArgs {
    /// Read tartci runtime export JSON/JSONL from this file. Omit or pass `-` for stdin.
    #[arg(long)]
    pub(crate) file: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct MetricsImportFleetCapacityArgs {
    /// Read a `TartCI` capacity receipt JSON/JSONL file. Omit or pass `-` for stdin.
    #[arg(long)]
    pub(crate) file: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct MetricsImportMergeReceiptArgs {
    /// JSON array, one object, or JSONL file. Omit or pass `-` for stdin.
    #[arg(long)]
    pub(crate) file: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct MetricsImportGithubMergeReceiptArgs {
    /// Exact owner/repo slug.
    #[arg(long)]
    pub(crate) repo: String,
    /// Metrics project key.
    #[arg(long)]
    pub(crate) project: String,
    /// Protected base branch.
    #[arg(long, default_value = "main")]
    pub(crate) base_branch: String,
    /// Extracted Pulp `job.json` artifact.
    #[arg(long)]
    pub(crate) artifact: PathBuf,
    /// Complete GitHub workflow-run JSON snapshot.
    #[arg(long)]
    pub(crate) run: PathBuf,
    /// GitHub pull-request JSON snapshot.
    #[arg(long = "pull-request")]
    pub(crate) pull_request: PathBuf,
    /// Complete check-runs snapshot with `complete: true`.
    #[arg(long)]
    pub(crate) checks: PathBuf,
    /// Normalized branch-protection/ruleset required-check policy snapshot.
    #[arg(long)]
    pub(crate) required_check_policy: PathBuf,
    /// Immutable GitHub artifact URL.
    #[arg(long)]
    pub(crate) artifact_url: String,
    /// GitHub workflow-run URL; must match the run snapshot.
    #[arg(long)]
    pub(crate) run_url: String,
    /// SHA-256 of the reviewed gate policy.
    #[arg(long)]
    pub(crate) policy_sha256: String,
    /// SHA-256 of the collector implementation.
    #[arg(long)]
    pub(crate) collector_sha256: String,
    /// Exact required check name; repeat for every required check.
    #[arg(long = "required-check")]
    pub(crate) required_checks: Vec<String>,
}

#[derive(Debug, Args)]
pub(crate) struct MetricsImportGithubArgs {
    /// Owner/repo slug.
    #[arg(long)]
    pub(crate) repo: String,
    /// Project key. Defaults to the repo name; an `owner/name` value is
    /// stored as the short name plus the repo.
    #[arg(long)]
    pub(crate) project: Option<String>,
    /// Workflow filename or id to list runs for.
    #[arg(long)]
    pub(crate) workflow: Option<String>,
    /// Branch/ref filter.
    #[arg(long)]
    pub(crate) branch: Option<String>,
    /// Number of recent runs to import.
    #[arg(long, default_value_t = 10)]
    pub(crate) limit: u32,
}

#[derive(Debug, Args)]
pub(crate) struct MetricsProjectArgs {
    /// Project key.
    #[arg(long)]
    pub(crate) project: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct MetricsListArgs {
    /// Project key.
    #[arg(long)]
    pub(crate) project: Option<String>,
    /// Maximum rows.
    #[arg(long, default_value_t = 20)]
    pub(crate) limit: usize,
}

#[derive(Debug, Args)]
pub(crate) struct MetricsRepeatedWorkCostArgs {
    /// Maximum shadow observations to include.
    #[arg(long, default_value_t = 1000)]
    pub(crate) limit: usize,
    /// Baseline window for shadow observations, for example `14d`.
    #[arg(long = "since", default_value = "14d")]
    pub(crate) since: String,
}

#[derive(Debug, Args)]
pub(crate) struct MetricsCompareArgs {
    /// Project key.
    #[arg(long)]
    pub(crate) project: String,
    /// Optional lane key for agent context.
    #[arg(long)]
    pub(crate) lane: Option<String>,
    /// Limit the before side to this window ending at the split, for example `7d`.
    #[arg(long)]
    pub(crate) before: Option<String>,
    /// Limit the after side to this window starting at the split, for example `7d`.
    #[arg(long)]
    pub(crate) after: Option<String>,
    /// Split point in days ago. Older rows are before; newer rows are after.
    #[arg(long = "split-days-ago", default_value_t = 7)]
    pub(crate) split_days_ago: i64,
    /// Verdict basis: load-independent `proxy` (default) or `wall-time`.
    #[arg(long, value_enum, default_value_t = MetricsBasis::Proxy)]
    pub(crate) basis: MetricsBasis,
}

/// What a metrics verdict is based on.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum MetricsBasis {
    /// Load-independent proxy counts and ratios.
    Proxy,
    /// Wall-clock p50/p90 durations (load-dependent).
    WallTime,
}

impl From<MetricsBasis> for crate::metrics::proxy::Basis {
    fn from(value: MetricsBasis) -> Self {
        match value {
            MetricsBasis::Proxy => Self::Proxy,
            MetricsBasis::WallTime => Self::WallTime,
        }
    }
}

#[derive(Debug, Args)]
pub(crate) struct MetricsTrendArgs {
    /// Project key.
    #[arg(long)]
    pub(crate) project: Option<String>,
    /// Maximum rows.
    #[arg(long, default_value_t = 20)]
    pub(crate) limit: usize,
    /// Window split in half for the verdict, for example `14d`.
    #[arg(long = "since", default_value = "14d")]
    pub(crate) since: String,
    /// Verdict basis: load-independent `proxy` (default) or `wall-time`.
    #[arg(long, value_enum, default_value_t = MetricsBasis::Proxy)]
    pub(crate) basis: MetricsBasis,
}

/// Staleness reporting shared by `summary`, `watch`, `advise` and `scorecard`.
#[derive(Debug, Args)]
pub(crate) struct MetricsFreshnessArgs {
    /// Age past which the newest imported sample makes the store STALE, for
    /// example `24h`, `90m`, `2d`. Defaults to `[metrics] stale_after`, else
    /// 24h.
    #[arg(long = "stale-after")]
    pub(crate) stale_after: Option<String>,
    /// Exit 3 when the store is STALE or has no rows for the project. Without
    /// it, staleness is reported and the exit code stays 0.
    #[arg(long = "fail-on-stale")]
    pub(crate) fail_on_stale: bool,
}

#[derive(Debug, Args)]
pub(crate) struct MetricsSummaryArgs {
    /// Project key: `owner/name` or the short repository name.
    #[arg(long)]
    pub(crate) project: Option<String>,
    /// Machine grouping: `runner` (recorded name) or `host` (physical host).
    #[arg(long = "group-by", value_enum, default_value_t = MetricsGroupBy::Runner)]
    pub(crate) group_by: MetricsGroupBy,
    #[command(flatten)]
    pub(crate) freshness: MetricsFreshnessArgs,
}

/// Machine grouping for `metrics summary`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum MetricsGroupBy {
    /// The recorded machine name (an ephemeral runner for GitHub imports).
    Runner,
    /// The physical host behind the runner.
    Host,
}

#[derive(Debug, Args)]
pub(crate) struct MetricsWatchArgs {
    /// Project key: `owner/name` or the short repository name.
    #[arg(long)]
    pub(crate) project: String,
    /// Recent window, for example `14d`.
    #[arg(long = "since", default_value = "14d")]
    pub(crate) since: String,
    /// Required status-check name; repeatable. Lanes holding one are
    /// reported as `required`, the rest as `advisory`. Defaults to
    /// `[governance] required_status_checks` from the repo config.
    #[arg(long = "required")]
    pub(crate) required: Vec<String>,
    /// Verdict basis: load-independent `proxy` (default) or `wall-time`.
    #[arg(long, value_enum, default_value_t = MetricsBasis::Proxy)]
    pub(crate) basis: MetricsBasis,
    #[command(flatten)]
    pub(crate) freshness: MetricsFreshnessArgs,
}

#[derive(Debug, Args)]
pub(crate) struct MetricsAdviseArgs {
    /// Project key: `owner/name` or the short repository name.
    #[arg(long)]
    pub(crate) project: String,
    /// Profile name used by the caller; included for agent context.
    #[arg(long)]
    pub(crate) profile: Option<String>,
    #[command(flatten)]
    pub(crate) freshness: MetricsFreshnessArgs,
}

#[derive(Debug, Subcommand)]
pub(super) enum RunSubcommand {
    /// Run an arbitrary command on one local or POSIX SSH target and store typed evidence.
    Command(RunCommandEvidenceArgs),
}

#[derive(Debug, Args)]
pub(super) struct RunCommandEvidenceArgs {
    /// Target name from `[targets.<name>]`.
    #[arg(long)]
    pub(super) target: String,
    /// Stable evidence name. Defaults to the target name.
    #[arg(long)]
    pub(super) name: Option<String>,
    /// Expected process exit code.
    #[arg(long = "expect-code", default_value_t = 0)]
    pub(super) expect_code: i32,
    /// Override the target working directory.
    #[arg(long = "target-cwd")]
    pub(super) target_cwd: Option<String>,
    /// Artifact glob relative to the target working directory. May be repeated.
    #[arg(long = "artifact")]
    pub(super) artifacts: Vec<String>,
    /// Local log file path. Defaults under Shipyard state logs.
    #[arg(long = "log-path")]
    pub(super) log_path: Option<PathBuf>,
    /// Wall-clock timeout in seconds.
    #[arg(long = "timeout-secs")]
    pub(super) timeout_secs: Option<u64>,
    /// Environment variable name to fingerprint without recording its value. May be repeated.
    #[arg(long = "env-fingerprint")]
    pub(super) env_fingerprints: Vec<String>,
    /// Command and arguments to execute after `--`.
    #[arg(required = true, trailing_var_arg = true)]
    pub(super) command: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub(super) enum WatchSubcommand {
    /// Run and watch a command on a local or POSIX SSH target.
    Local(WatchLocalArgs),
}

#[derive(Debug, Args)]
pub(super) struct WatchLocalArgs {
    /// Configured Shipyard target to run on.
    #[arg(long)]
    pub(super) target: String,
    /// Shell command to run on the target.
    #[arg(long)]
    pub(super) command: String,
    /// Override the target work directory.
    #[arg(long)]
    pub(super) target_cwd: Option<String>,
    /// Regex emitted as a milestone event when it matches an output line.
    #[arg(long = "milestone-regex")]
    pub(super) milestone_regex: Vec<String>,
    /// Regex emitted as the terminal event and used to stop the command early.
    #[arg(long = "terminal-regex")]
    pub(super) terminal_regex: Vec<String>,
    /// Write the full target output to this log path.
    #[arg(long = "log-path")]
    pub(super) log_path: Option<PathBuf>,
    /// Stop the command after this many seconds.
    #[arg(long = "timeout-secs")]
    pub(super) timeout_secs: Option<u64>,
}

#[derive(Debug, Subcommand)]
pub(super) enum RunnerCommand {
    /// Recover one exact Pulp Build and Test run that materialized zero jobs.
    #[command(name = "zero-job-recover")]
    ZeroJobRecover {
        /// Canonical owner/repository slug. Only Generous-Corp/pulp is accepted.
        #[arg(long, default_value = "Generous-Corp/pulp")]
        repo: String,
        /// Open, same-repository, steward-managed pull request to recover.
        #[arg(long)]
        pr: u64,
        /// Exact queued `pull_request` Build and Test workflow run with zero jobs.
        #[arg(long = "source-run-id")]
        source_run_id: u64,
        /// Minimum age of the source run before it is eligible.
        #[arg(long = "min-age-minutes", default_value_t = 45)]
        min_age_minutes: i64,
        /// Persist the at-most-once receipt and dispatch protected recovery.
        /// Without this flag the command is observation-only.
        #[arg(long)]
        apply: bool,
    },
    /// Process durable semantic-recovery requests with the trusted first-line worker.
    RecoveryWorker {
        /// Inspect or process at most one pending request (the default).
        #[arg(long, conflicts_with = "drain")]
        once: bool,
        /// Process a bounded snapshot of all currently pending requests.
        #[arg(long, conflicts_with = "once")]
        drain: bool,
        /// Launch the configured worker and persist its terminal receipt.
        /// Without this flag, only inspect and exact-head-revalidate requests.
        #[arg(long)]
        apply: bool,
    },
    /// One-shot health check. Exit 0 healthy, 1 stuck, 2 offline.
    Status {
        /// Self-hosted runner ID, e.g. 1763. Defaults to `runner.watchdog.runner_id`.
        #[arg(long = "runner-id")]
        runner_id: Option<u64>,
        /// Owner/repo slug. Defaults to the current git repo.
        #[arg(long)]
        repo: Option<String>,
        /// Local actions-runner directory. Defaults to `runner.watchdog.runner_dir`
        /// or `$HOME/actions-runner`.
        #[arg(long = "runner-dir")]
        runner_dir: Option<PathBuf>,
        /// Warn when a Worker has been running longer than this many minutes.
        #[arg(long = "max-job-min")]
        max_job_min: Option<i64>,
        /// Flag queued runs older than this many hours.
        #[arg(long = "max-queue-age-hours")]
        max_queue_age_hours: Option<i64>,
    },
    /// Show or cancel stale queued runs older than the threshold.
    Cleanup {
        /// Show what would be cancelled without making changes.
        #[arg(long = "dry-run", action = ArgAction::SetTrue, default_value_t = true)]
        dry_run: bool,
        /// Cancel stale queued runs (overrides --dry-run).
        #[arg(long = "fix")]
        fix: bool,
        /// Stale-queue cutoff in hours.
        #[arg(long = "stale-hours")]
        stale_hours: Option<i64>,
        /// Owner/repo slug. Defaults to the current git repo.
        #[arg(long)]
        repo: Option<String>,
        /// Forcibly kill the oldest hung Worker process. Requires --fix and
        /// two confirmation prompts; never honoured when stdin is not a TTY
        /// unless --yes is also passed.
        #[arg(long = "force-kill")]
        force_kill: bool,
        /// Bypass the two interactive confirmations for --force-kill. Intended
        /// for tests; in production this still requires --force-kill.
        #[arg(long = "yes", hide = true)]
        yes: bool,
    },
    /// Watch loop. Polls every `watch_interval_seconds` until interrupted.
    Watch {
        /// Self-hosted runner ID. Defaults to `runner.watchdog.runner_id`.
        #[arg(long = "runner-id")]
        runner_id: Option<u64>,
        /// Owner/repo slug. Defaults to the current git repo.
        #[arg(long)]
        repo: Option<String>,
        /// Local actions-runner directory.
        #[arg(long = "runner-dir")]
        runner_dir: Option<PathBuf>,
        /// Polling cadence in seconds.
        #[arg(long)]
        interval: Option<u64>,
        /// Base branch monitored by the durable fleet-liveness tick. Defaults
        /// to `runner.watchdog.fleet_base`, then the repository default branch.
        #[arg(long = "fleet-base")]
        fleet_base: Option<String>,
        /// Auto-cancel stale queued runs.
        #[arg(long = "fix")]
        fix: bool,
        /// Auto-kill hung `Runner.Worker` processes (etime above the watchdog
        /// threshold) using the same recovery sequence as `runner kill`.
        /// Implies `--fix`.
        #[arg(long = "kill-hung-workers")]
        kill_hung_workers: bool,
        /// On every tick, cancel stale GitHub Actions workflow *runs* repo-wide:
        /// runs stuck `in_progress` past the in-progress max age (hung) and runs
        /// stuck `queued` past the queued max age (orphaned). The run-level
        /// complement to `--kill-hung-workers`.
        #[arg(long = "reap-stale-runs")]
        reap_stale_runs: bool,
        /// Cancel `in_progress` runs older than this many minutes (hung).
        /// Defaults to `runner.watchdog.reap_in_progress_max_min` or ~5h.
        #[arg(long = "reap-in-progress-max-min")]
        reap_in_progress_max_min: Option<i64>,
        /// Cancel `queued` runs older than this many minutes (orphaned).
        /// Defaults to `runner.watchdog.reap_queued_max_min` or ~8h.
        #[arg(long = "reap-queued-max-min")]
        reap_queued_max_min: Option<i64>,
        /// With `--reap-stale-runs`, log what would be cancelled without
        /// cancelling anything.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Maximum number of iterations to run before exiting. Defaults to
        /// looping forever. Test hook.
        #[arg(long = "max-iterations", hide = true)]
        max_iterations: Option<u32>,
        /// Override the SIGTERM-to-SIGKILL grace window in seconds for auto-kill. Test hook.
        #[arg(long = "kill-grace-secs", hide = true)]
        kill_grace_secs: Option<u64>,
    },
    /// Explicitly kill a hung `Runner.Worker` process with full recovery
    /// sequence: snapshot, SIGTERM with grace, SIGKILL, reap children,
    /// quarantine partial build, verify Runner.Listener, optional retrigger.
    Kill {
        /// Worker PID to kill. Required unless `--history` or `--recover`.
        #[arg(long = "pid")]
        pid: Option<u32>,
        /// Free-text reason for the kill, recorded in the recovery log.
        /// Required when `--pid` is set.
        #[arg(long = "reason")]
        reason: Option<String>,
        /// After kill, immediately re-queue the killed PR's CI via
        /// `gh api .../actions/runs/<id>/rerun-failed-jobs`.
        #[arg(long = "retrigger")]
        retrigger: bool,
        /// Skip the typed "KILL" confirmation prompt. Scripted use only.
        #[arg(long = "yes")]
        yes: bool,
        /// Owner/repo slug. Defaults to the current git repo.
        #[arg(long)]
        repo: Option<String>,
        /// Local actions-runner directory. Defaults to
        /// `runner.watchdog.runner_dir` or `$HOME/actions-runner`.
        #[arg(long = "runner-dir")]
        runner_dir: Option<PathBuf>,
        /// Print recent kill events from the recovery log and exit.
        #[arg(long = "history", conflicts_with_all = ["pid", "recover"])]
        history: bool,
        /// Limit history output to the most recent N entries.
        #[arg(long = "last")]
        last: Option<usize>,
        /// Recover a previously-quarantined build by kill-event ID.
        #[arg(long = "recover", conflicts_with_all = ["pid", "history"])]
        recover: Option<String>,
        /// Override the SIGTERM-to-SIGKILL grace window in seconds. Test hook.
        #[arg(long = "grace-secs", hide = true)]
        grace_secs: Option<u64>,
        /// Override the recovery log path. Test hook.
        #[arg(long = "recovery-log", hide = true)]
        recovery_log: Option<PathBuf>,
        /// Override the quarantine root directory. Test hook.
        #[arg(long = "quarantine-root", hide = true)]
        quarantine_root: Option<PathBuf>,
        /// Skip the post-kill GitHub status-flip poll. Test hook.
        #[arg(long = "no-wait-github", hide = true)]
        no_wait_github: bool,
    },
    /// Show or set this machine's runner tag (e.g. `studio`, `m1`, `m5`).
    /// The tag names runners `<repo>-<tag>-NN`; it is stored per-box in
    /// Shipyard state and is never derived from the hostname (two laptops
    /// can share a hostname, which would collide).
    Tag {
        /// New tag to store. Omit to print the current tag.
        #[arg(long)]
        set: Option<String>,
    },
    /// Register N self-hosted GitHub Actions runners on this machine for a
    /// repo. Names continue from the highest existing `<repo>-<tag>-NN` so
    /// re-running appends capacity without collisions.
    Register {
        /// Owner/repo slug. Defaults to the current git repo.
        #[arg(long)]
        repo: Option<String>,
        /// Number of runners to register.
        #[arg(long, default_value_t = 1)]
        count: u32,
        /// Machine tag override. Defaults to the stored per-box tag.
        #[arg(long = "machine-tag")]
        machine_tag: Option<String>,
        /// Comma-separated labels override. Defaults to
        /// `self-hosted,macos,arm64,<repo>-build,<repo>-build-<tag>`.
        #[arg(long, value_delimiter = ',')]
        labels: Vec<String>,
        /// CI root holding per-runner `_work` and shared caches. Defaults to
        /// `runner.provision.ci_root` or `$HOME/actions-ci`.
        #[arg(long = "ci-root")]
        ci_root: Option<PathBuf>,
        /// Print the plan without downloading, configuring, or starting.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// List self-hosted runners across repos, grouped by machine, reconciling
    /// local runner directories against GitHub to flag orphans.
    List {
        /// Owner/repo slug. Repeatable. Defaults to repos discovered from
        /// local `actions-runner-*` dirs plus the current repo.
        #[arg(long)]
        repo: Vec<String>,
        /// Query every repo with a local runner dir on this machine.
        #[arg(long = "all-repos")]
        all_repos: bool,
    },
    /// Audit runners for host-class naming/label drift (`<repo>-<class>-NN` +
    /// `<repo>-build` / `<repo>-build-<class>`). Exit 1 when any runner drifts.
    Audit {
        /// Owner/repo slug. Repeatable. Defaults to repos discovered from
        /// local `actions-runner-*` dirs plus the current repo.
        #[arg(long)]
        repo: Vec<String>,
    },
    GateAdmit {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        lane: String,
        #[arg(long)]
        owner_pid: Option<u32>,
        #[arg(long)]
        avoid: Vec<String>,
        #[arg(long)]
        touches_compiled: bool,
    },
    GateRelease {
        #[arg(long)]
        slot: String,
    },
    GateClassify {
        #[arg(long)]
        log: PathBuf,
        #[arg(long)]
        host: String,
        #[arg(long)]
        host_load: Option<f64>,
        #[arg(long)]
        max_load: Option<f64>,
    },
    /// Report VM-slot-aware free macOS capacity across `[host_class.*]` hosts
    /// (`Σ max(0, cap − running macOS Tart VMs)`). Exit 1 if any host is unreadable.
    Capacity,
    /// Read fleet capacity, tartci supervisor freshness, and queued macOS age.
    /// Exit 1 on unreadable hosts or queued-age-with-capacity alerts.
    FleetStatus {
        /// Owner/repo slug. Defaults to the current checkout's repo.
        #[arg(long)]
        repo: Option<String>,
        /// Base branch whose merge queue should be monitored.
        #[arg(long, default_value = "main")]
        base: String,
        /// Job-name substring used to identify macOS queued work.
        #[arg(long, default_value = "macos")]
        target: String,
        /// Alert when queued macOS work is older than this and a routable slot exists.
        #[arg(long = "queued-age-threshold-secs", default_value_t = 900)]
        queued_age_threshold_secs: i64,
        /// Maximum queued and in-progress workflow runs to inspect in total
        /// (bounded to 50) for queue and capacity-owner attribution.
        #[arg(long = "queue-run-limit", default_value_t = 100)]
        queue_run_limit: u32,
        /// Alert when the queue front has no required-check progress after this
        /// age while routable fleet capacity is idle.
        #[arg(long = "merge-queue-stall-threshold-secs", default_value_t = 900)]
        merge_queue_stall_threshold_secs: i64,
        /// Alert when releasable work, measured no earlier than publication, exceeds this age.
        #[arg(long = "release-stale-threshold-secs", default_value_t = 86400)]
        release_stale_threshold_secs: i64,
    },
    /// Roll one exact Shipyard release across configured host classes and
    /// refresh each daemon. Plans only unless `--apply` is supplied.
    #[command(name = "fleet-update")]
    FleetUpdate {
        /// Exact release tag to install, for example v0.127.2.
        #[arg(long = "to", required_unless_present_any = ["clear_host", "close_stale"])]
        to: Option<String>,
        /// Governed host class to update. Repeat to define fail-stop order.
        #[arg(long = "host-class")]
        host_classes: Vec<String>,
        /// Explicitly select every configured host class in configuration order.
        #[arg(long, conflicts_with = "host_classes")]
        all_hosts: bool,
        /// Execute the rollout. Without this flag, emit the exact host plan.
        #[arg(long)]
        apply: bool,
        /// With --apply: read each selected host's installed version first and
        /// skip hosts already at or ahead of the target (reported as already
        /// current). An unreadable host fails before anything is touched.
        #[arg(long = "lagging-only")]
        lagging_only: bool,
        /// With --apply: do not run the read-only canary smoke
        /// (`runner admission-clean` on the first updated host). For an
        /// emergency rollback while GitHub itself cannot be observed; the
        /// receipt records that the smoke was skipped.
        #[arg(long = "skip-canary-smoke")]
        skip_canary_smoke: bool,
        /// Clear a host class quarantined after a failed rollback (fix the host
        /// first). A tag made terminal by that failure becomes eligible again.
        #[arg(
            long = "clear-host",
            value_name = "HOST_CLASS",
            conflicts_with_all = ["to", "apply", "all_hosts", "host_classes", "lagging_only", "skip_canary_smoke"]
        )]
        clear_host: Option<String>,
        /// Reconcile open fleet-reconcile issues against the local ledger.
        /// Dry-run unless --apply is supplied.
        #[arg(long = "close-stale", conflicts_with_all = ["to", "clear_host", "host_classes", "all_hosts", "lagging_only", "skip_canary_smoke"])]
        close_stale: bool,
    },
    /// Maintain an expiring repository-variable lease for an approved local
    /// Linux CI lane. Dry-run unless `--apply` is supplied.
    LocalLinuxLease {
        /// Owner/repo slug. Defaults to the current checkout's repo.
        #[arg(long)]
        repo: Option<String>,
        /// Checked-in CI routing profile name.
        #[arg(long, default_value = "normal-local-fast")]
        profile: String,
        /// Explicit profile path. Defaults to Shipyard's normal profile search.
        #[arg(long = "profile-file")]
        profile_file: Option<PathBuf>,
        /// Profile context containing the lease declaration.
        #[arg(long, default_value = "merge_group")]
        context: String,
        /// Profile lane containing the lease declaration.
        #[arg(long, default_value = "linux")]
        lane: String,
        /// Renew or clear the repository variable. Without this flag, print
        /// the decision without changing GitHub.
        #[arg(long)]
        apply: bool,
        /// Continue probing and renewing until interrupted.
        #[arg(long)]
        watch: bool,
        /// Seconds between watch ticks. Must be shorter than the lease TTL.
        #[arg(long = "interval-secs", default_value_t = 60)]
        interval_secs: u64,
        /// Stop after N ticks. Test hook.
        #[arg(long = "max-ticks", hide = true)]
        max_ticks: Option<u32>,
    },
    /// Prove that no superseded queued run can claim a just-in-time runner.
    ///
    /// Emits the flat, versioned verdict consumed by `TartCI` immediately before
    /// JIT registration. Apply mode may cancel only managed, exact-head-
    /// superseded workflow runs, and only on the configured mutation machine.
    AdmissionClean {
        /// Canonical owner/repo slug.
        #[arg(long)]
        repo: String,
        /// Base branch whose open pull requests and merge queue are authoritative.
        #[arg(long, default_value = "main")]
        base: String,
        /// Complete comma-separated label set the prospective runner will advertise.
        #[arg(long, value_delimiter = ',')]
        labels: Vec<String>,
        /// Cancel safely superseded compatible runs when this is the mutation authority.
        #[arg(long)]
        apply: bool,
    },
    /// Hand an exact pull-request head to the merge steward.
    ///
    /// Dry-run is the default. Apply mode writes a successful commit-status
    /// receipt on the expected head, then labels the PR as managed only after
    /// re-reading that the head is still exact.
    StewardHandoff {
        /// Owner/repo slug. Defaults to the current repository.
        #[arg(long)]
        repo: Option<String>,
        /// Pull-request number.
        #[arg(long)]
        pr: u64,
        /// Full immutable head SHA expected by the submitting agent.
        #[arg(long)]
        head: String,
        /// Durable work item identifier, such as GEN-7.
        #[arg(long = "workstream-id")]
        workstream_id: String,
        /// Durable context URL, such as a Linear issue or planning document.
        #[arg(long = "context-url")]
        context_url: Option<String>,
        /// Agent provider that owns the handed-off workstream. When omitted,
        /// Shipyard captures a supported provider from the current process.
        #[arg(long = "agent-provider", value_parser = ["codex", "claude"])]
        agent_provider: Option<String>,
        /// Durable provider session identifier used for a later targeted wake.
        #[arg(long = "agent-session-id")]
        agent_session_id: Option<String>,
        /// Optional parent/coordinator session for a swarmed workstream.
        #[arg(long = "agent-parent-session-id")]
        agent_parent_session_id: Option<String>,
        /// Optional cmux surface used only as a diagnosed fallback transport.
        #[arg(long = "agent-surface-id")]
        agent_surface_id: Option<String>,
        /// Explicitly transfer an existing exact-head receipt to a replacement
        /// provider session, incrementing its durable ownership generation.
        #[arg(long = "transfer-agent-owner")]
        transfer_agent_owner: bool,
        /// Write the receipt and managed label. Without this flag, only audit.
        #[arg(long)]
        apply: bool,
    },
    /// Audit and conservatively advance merge-on-green across repositories.
    ///
    /// Dry-run is the default. `--apply` may enqueue an exact green head,
    /// rerun a bounded transient failure, or cancel only queued runs with a
    /// provably superseded PR/merge-group head. Same-head duplicates are never
    /// cancelled. Repositories without a server-owned merge queue are admitted
    /// by a server-enforced exact-head merge when GitHub requires the
    /// app-bound approval context; otherwise they are reported as direct-merge
    /// refusals.
    Steward {
        /// Owner/repo slug. Repeatable; defaults to the current repository.
        #[arg(long)]
        repo: Vec<String>,
        /// Target branch.
        #[arg(long, default_value = "main")]
        base: String,
        /// Label that opts a PR out of stewardship.
        #[arg(long = "opt-out-label", default_value = "shipyard:no-auto-merge")]
        opt_out_label: String,
        /// Label that blocks stewardship authority while PR provenance is
        /// unresolved. Repeat to recognize additional repository vocabularies.
        #[arg(long = "provenance-blocking-label", default_value = "5·unresolved")]
        provenance_blocking_labels: Vec<String>,
        /// Reruns of an interrupted required check on one exact head: 0 or 1.
        /// One is the ceiling; the steward clamps any wider value to it.
        #[arg(
            long = "max-transient-reruns",
            default_value_t = 1,
            value_parser = clap::value_parser!(u32).range(0..=1)
        )]
        max_transient_reruns: u32,
        /// Restore queue-front priority after a narrowly proven GitHub-hosted
        /// pre-checkout infrastructure eviction. Disabled by default.
        #[arg(long = "recover-hosted-setup-eviction-priority")]
        recover_hosted_setup_eviction_priority: bool,
        /// Disable queued-run superseded-head cleanup.
        #[arg(long = "no-coalesce")]
        no_coalesce: bool,
        /// Disable bounded preemption of safe preamble-only capacity thieves.
        #[arg(long = "no-preempt-capacity")]
        no_preempt_capacity: bool,
        /// Maximum preemptions of one workflow on one immutable PR head.
        #[arg(long = "max-preemptions-per-head", default_value_t = 1)]
        max_preemptions_per_head: u32,
        /// Also arm GitHub-native auto-merge on green, unqueued, unarmed pull
        /// requests the steward itself declines to own (no management label, or
        /// no current-head handoff receipt), so one cannot sit unqueued because
        /// nothing armed it. Audit-only without `--apply`. Drafts, failing
        /// required checks, conflicts, and heads the queue ejected are never
        /// armed, and the queue-arm guard's refusals are honoured. A base with
        /// no merge queue is never armed: there an armed request survives a
        /// later push.
        #[arg(long = "arm-unqueued")]
        arm_unqueued: bool,
        /// Required check that reports exact-head approval. On a base with no
        /// merge queue, an owned, approved, CLEAN, all-green head is merged by
        /// `mergePullRequest` bound to that head only when GitHub requires this
        /// context from a bound app; otherwise it stays refused. Native
        /// auto-merge is never armed there, and any armed request is disarmed.
        #[arg(long = "approval-context", default_value = "review-verdict")]
        approval_context: String,
        /// Perform the planned mutations. Without this flag, only audit.
        #[arg(long)]
        apply: bool,
        /// Post one exact-head owner wake comment for each actionable PR.
        /// This is the B4 write; it never arms or merges.
        #[arg(long = "wake-owner")]
        wake_owner: bool,
        /// Seconds, per repository, after which an apply pass starts no new per-PR work: the
        /// remaining pull requests are reported `deferred_pass_budget` and
        /// left for the next pass, which takes them first. Keep it under any
        /// external timeout so the pass still prints its report. 0 disables.
        #[arg(long = "pass-budget-secs", default_value_t = 240)]
        pass_budget_secs: u64,
        /// Re-run a required check that `shipyard diagnose` classifies as
        /// infra (lost runner, checkout, `Install … dependencies`, package
        /// mirror, GitHub 5xx) on any open pull request: once per head and
        /// check, a second time after a 20-minute backoff, then an outage
        /// finding. Never `review-verdict`. `shadow` reports what it would
        /// re-run; `off` reads nothing. Without `--apply`, `enforce` reports
        /// as `shadow`.
        #[arg(
            long = "infra-rerun",
            default_value = "enforce",
            value_parser = ["off", "shadow", "enforce"]
        )]
        infra_rerun: String,
        /// Skip the tick-start invariants (required contexts with no
        /// producer, a base with no automatic admission, a required check
        /// that never runs, approvals that never count). They only read and
        /// report; this is the escape hatch if one misbehaves.
        #[arg(long = "no-invariants")]
        no_invariants: bool,
        /// Override the durable retry/audit ledger path. Test hook.
        #[arg(long = "ledger", hide = true)]
        ledger: Option<PathBuf>,
    },
    /// Run the steward's admission for one pull request now, because the
    /// event that made it ready arrived (its exact-head approval posted, or
    /// its last required check went green). The event is only a trigger:
    /// the head is read again and admitted through the tick's own path (live
    /// exact-head approval, final revalidation, `expectedHeadOid`), under the
    /// steward lock. A busy lock, a moved head, a repeat within
    /// `--min-interval-secs`, or anything unreadable does nothing and leaves
    /// the pull request to the next tick. Dry-run is the default. `--apply`
    /// is for the steward host and its relay only; an agent never runs it,
    /// as it never arms or enqueues a pull request itself.
    #[command(name = "steward-admit-ready")]
    StewardAdmitReady {
        /// Exact OWNER/REPO.
        #[arg(long)]
        repo: String,
        /// The pull request.
        #[arg(long)]
        pr: u64,
        /// The full head SHA the event named.
        #[arg(long)]
        head: String,
        /// Target branch.
        #[arg(long, default_value = "main")]
        base: String,
        /// One attempt per head within this many seconds (at least 30).
        #[arg(
            long = "min-interval-secs",
            default_value_t = 60,
            value_parser = clap::value_parser!(u64).range(30..)
        )]
        min_interval_secs: u64,
        /// Admit the head. Without this flag, only report.
        #[arg(long)]
        apply: bool,
    },
    /// Fleet-level tick-start invariant: every repository in the fleet list
    /// has a steward config clone with a readable `.shipyard/config.toml`.
    /// With `--heal`, clone a missing one (same remote form as the existing
    /// clones, sparse to `.shipyard` and `.github/workflows`) and add
    /// `.github/workflows` to a sparse clone that lacks it. Exits 1 when an
    /// invariant still fails.
    #[command(name = "steward-invariants")]
    StewardInvariants {
        /// The fleet list: one OWNER/REPO per line.
        #[arg(long = "fleet-repos")]
        fleet_repos: PathBuf,
        /// Directory holding one config clone per repository, by name.
        #[arg(long)]
        clones: PathBuf,
        /// Repair what can be repaired safely (clone, widen sparse checkout).
        #[arg(long)]
        heal: bool,
    },
    /// Time the steward's hottest GitHub reads through `gh` and in process,
    /// side by side, and check that both paths print the same JSON. Read-only;
    /// prints latency and parity, never response bodies.
    #[command(name = "steward-read-probe", hide = true)]
    StewardReadProbe {
        /// Exact OWNER/REPO.
        #[arg(long)]
        repo: String,
        /// An open pull request to read.
        #[arg(long)]
        pr: u64,
        /// Base branch for the merge-queue read.
        #[arg(long, default_value = "main")]
        base: String,
        /// Rounds; each round makes every read once per transport.
        #[arg(long, default_value_t = 5)]
        rounds: u32,
    },
    /// Plan, and optionally apply, the unattended carrier's mechanical
    /// actions on armed, approved pull requests: rerun a cancelled required
    /// run, re-arm a head the queue removed because its batch starved, and
    /// propose a merge-only update of a BEHIND head. Reads only GitHub facts.
    /// Plan-only unless `--apply`, which also needs `--intent` and at least
    /// one `--class`.
    Carrier {
        /// Owner/repo slug. Repeatable; defaults to the current repository.
        #[arg(long)]
        repo: Vec<String>,
        /// Target branch.
        #[arg(long, default_value = "main")]
        base: String,
        /// Action class enabled for `--apply`: `redispatch`, `rearm`, or
        /// `update_branch`.
        #[arg(long = "class")]
        class: Vec<String>,
        /// JSON file naming the actions the controller intends to apply,
        /// written before `--apply` runs.
        #[arg(long)]
        intent: Option<PathBuf>,
        /// Plan recorded carrier facts (JSON lines) instead of reading GitHub.
        #[arg(long)]
        replay: Option<PathBuf>,
        /// Local clone of a repository, as `OWNER/REPO=PATH`, where
        /// `update_branch` verifies its merge tree and own lines. Repeatable;
        /// without one, the current directory is used when its origin is that
        /// repository.
        #[arg(long = "clone", value_name = "OWNER/REPO=PATH")]
        clone: Vec<String>,
        /// Perform the intended, still-valid mutations of the enabled classes.
        #[arg(long)]
        apply: bool,
    },
    /// Watch for cloud-queued macOS jobs and drain them to a local runner when
    /// a VM slot frees up. Observe-only unless `--apply`.
    RerouteWatch {
        /// Owner/repo slug. Defaults to the current checkout's repo.
        #[arg(long)]
        repo: Option<String>,
        /// Lane/job-name substring passed to `cloud retarget --target`.
        #[arg(long, default_value = "macos")]
        target: String,
        /// Seconds between polling ticks.
        #[arg(long, default_value_t = 30)]
        interval: u64,
        /// Suppress re-routing the same PR within this many seconds.
        #[arg(long = "flap-window", default_value_t = 300)]
        flap_window: i64,
        /// Run a single tick and exit.
        #[arg(long)]
        once: bool,
        /// Stop after N ticks (mainly for testing).
        #[arg(long = "max-ticks")]
        max_ticks: Option<u32>,
        /// Actually perform reroutes (default: observe and log only).
        #[arg(long)]
        apply: bool,
    },
    /// Deregister a runner: stop its launchd service and remove it from GitHub.
    Remove {
        /// Runner name, e.g. `pulp-studio-03`.
        #[arg(long)]
        name: String,
        /// Owner/repo slug. Defaults to the current git repo.
        #[arg(long)]
        repo: Option<String>,
        /// Also delete the local `actions-runner-<name>` directory.
        #[arg(long = "purge-dir")]
        purge_dir: bool,
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Clone, Debug, Subcommand)]
pub(super) enum ShipStateCommand {
    /// List active in-flight ship states.
    List,
    /// Show a full saved state for a PR.
    Show {
        /// Pull request number.
        pr: u64,
    },
    /// Archive the active state for a PR.
    Discard {
        /// Pull request number.
        pr: u64,
        /// Repository whose record to archive. Required when more than one
        /// repository has a record for this PR number.
        #[arg(long)]
        repo: Option<String>,
    },
    /// Archive every record whose PR GitHub reports merged or closed.
    ///
    /// Dry run unless --apply. A record whose PR cannot be read (including
    /// under the name a renamed repository has now) is kept.
    Prune {
        /// Archive the listed records.
        #[arg(long)]
        apply: bool,
    },
    /// Re-fetch GitHub check state and heal stale dispatched runs.
    Reconcile {
        /// Pull request number.
        pr: Option<u64>,
        /// Reconcile every active ship-state file.
        #[arg(long = "all")]
        all: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum DaemonCommand {
    /// Start the daemon in the background by default.
    Start {
        /// Repo(s) to advertise from the daemon status endpoint.
        #[arg(long = "repo")]
        repos: Vec<String>,
        /// Run in the foreground instead of spawning a child.
        #[arg(long = "no-detach")]
        no_detach: bool,
    },
    /// Run the daemon in the foreground.
    Run {
        /// Repo(s) to advertise from the daemon status endpoint.
        #[arg(long = "repo")]
        repos: Vec<String>,
    },
    /// Ask a running daemon to shut down.
    Stop,
    /// Stop any running daemon and start a fresh one.
    Refresh {
        /// Repo(s) to advertise from the fresh daemon status endpoint.
        #[arg(long = "repo")]
        repos: Vec<String>,
    },
    /// Report daemon liveness and status.
    Status,
    /// Compare the webhook this host intends against the one GitHub holds.
    ///
    /// Exits 0 in sync, 1 warning, 2 alarm, 3 blocked on a human action.
    Reconcile {
        /// Repo(s) to reconcile. Defaults to the configured repositories.
        #[arg(long = "repo")]
        repos: Vec<String>,
    },
    /// List Shipyard webhooks that no live advertising daemon owns, and the
    /// stale local registrations that point at them. Deletes them with
    /// `--apply`; a dry run is the default.
    ///
    /// Prunable: this host's hook on a repository the running daemon does not
    /// advertise, and a peer's hook whose endpoint has answered only gateway
    /// failures for at least a day. Exits 1 when a repository could not be
    /// read or a deletion failed.
    #[command(name = "prune-webhooks")]
    PruneWebhooks {
        /// Repo(s) to scan. Defaults to the advertised and recorded repositories.
        #[arg(long = "repo")]
        repos: Vec<String>,
        /// Delete the prunable hooks and drop the stale registrations.
        #[arg(long)]
        apply: bool,
    },
    /// Manage the macOS launchd launcher that gives the daemon a stable
    /// privacy identity across updates.
    Launcher {
        #[command(subcommand)]
        command: DaemonLauncherCommand,
    },
    /// Run the daemon as a child and stay resident as its parent. The launchd
    /// agent's program; not for interactive use.
    #[command(hide = true)]
    Supervise {
        /// Shipyard binary that runs `daemon run`.
        #[arg(long = "exec", required_unless_present = "contract")]
        exec: Option<std::path::PathBuf>,
        /// Repo(s) to advertise from the daemon status endpoint.
        #[arg(long = "repo")]
        repos: Vec<String>,
        /// Print the supervise argument contract and exit.
        #[arg(long)]
        contract: bool,
        /// Prepare the daemon with this binary's spawn code and replace this
        /// process with `daemon run`. Used by the resident launcher.
        #[arg(long = "in-place")]
        in_place: bool,
    },
    /// Read each path and record the outcome. Run from launchd by
    /// `daemon launcher install`; not for interactive use.
    #[command(hide = true, name = "launcher-probe")]
    LauncherProbe {
        /// Directory to list.
        #[arg(long = "path", required = true)]
        paths: Vec<std::path::PathBuf>,
        /// Where to write the JSON outcome.
        #[arg(long)]
        result: std::path::PathBuf,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum DaemonLauncherCommand {
    /// Copy this binary to a stable path, prove from launchd that it can read
    /// the external volume(s) (approve the one-time macOS prompt if shown),
    /// then start the daemon through launchd from now on.
    Install {
        /// Volume to probe, e.g. /Volumes/Workshop. Defaults to the external
        /// volume holding the current directory.
        #[arg(long = "probe-path")]
        probe_paths: Vec<std::path::PathBuf>,
        /// Seconds to wait for the probe, including any consent prompt.
        #[arg(long = "wait-secs", default_value_t = 300)]
        wait_secs: u64,
    },
    /// Report whether the launcher is installed and active.
    Status,
    /// Stop starting the daemon through launchd. The running daemon is left
    /// alone; the next refresh spawns it directly.
    Uninstall,
}

#[derive(Debug, Subcommand)]
pub(super) enum DetachedJobCommand {
    /// Start COMMAND detached; it outlives this shell. The command line is
    /// stored: never put a secret on it.
    Start(JobStart),
    /// Block until every named job succeeded (exit 0) or one failed (4); 1 is
    /// a timeout.
    Wait {
        #[arg(required = true)]
        names: Vec<String>,
        /// Give up after this many seconds.
        #[arg(long, default_value_t = 1800)]
        timeout: u64,
        /// Return at the first job that is over, with its result.
        #[arg(long)]
        any: bool,
    },
    /// Running, recently ended and vanished jobs.
    Status,
    /// The process `start` launches.
    #[command(hide = true)]
    Supervise {
        #[arg(long)]
        run: PathBuf,
    },
}

#[derive(Debug, clap::Args)]
pub(super) struct JobStart {
    /// Letters, digits, '.', '_' or '-'. A running name is refused.
    pub(super) name: String,
    /// Stop the job after this many seconds.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub(super) deadline: Option<u64>,
    /// Message this cmux surface (`[host/]surface`) when the job ends.
    #[arg(long, value_name = "TARGET")]
    pub(super) tell: Vec<String>,
    #[arg(last = true, required = true, value_name = "COMMAND")]
    pub(super) command: Vec<String>,
}

#[derive(Debug, clap::Args)]
#[command(group(clap::ArgGroup::new("wait-target").required(true)))]
pub(super) struct WaitForArgs {
    #[arg(long, group = "wait-target", value_name = "OWNER/REPO#NUMBER")]
    pub pr: Option<String>,
    #[arg(long, group = "wait-target", value_name = "OWNER/REPO#NUMBER")]
    pub issue: Option<String>,
    #[arg(long, group = "wait-target", value_name = "OWNER/REPO@TAG")]
    pub release: Option<String>,
    /// Every check on this full head SHA of the pull request finished.
    #[arg(long, group = "wait-target", value_name = "OWNER/REPO#NUMBER@SHA")]
    pub checks: Option<String>,
    /// This workflow run finished, whatever its conclusion.
    #[arg(long, group = "wait-target", value_name = "OWNER/REPO@RUN_ID")]
    pub run: Option<String>,
    #[arg(long, value_enum)]
    pub state: Option<crate::relay::waits::PrState>,
    #[arg(long, value_name = "TEXT")]
    pub resume: String,
    #[arg(long, value_name = "SURFACE")]
    pub notify: String,
    #[arg(long, default_value_t = 24, value_parser = clap::value_parser!(u32).range(1..))]
    pub budget_hours: u32,
}

#[derive(Debug, clap::Subcommand)]
pub(super) enum AgentCommand {
    /// Watch this cmux surface for an unresolved blocker.
    Register {
        #[arg(long)]
        surface: String,
        #[arg(long)]
        goal: String,
        /// Fleet host that owns the surface. Defaults to the local relay host.
        #[arg(long)]
        host: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum OwnerCommand {
    /// Register this session as the owner of a pull request (default: the
    /// open pull request for the current branch).
    Register {
        /// Pull request number.
        #[arg(long, conflicts_with = "all")]
        pr: Option<u64>,
        /// Exact OWNER/REPO. Defaults to the `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// Re-register every pull request this host's records give to this
        /// session (same session id or cmux surface), e.g. after a restart.
        #[arg(long)]
        all: bool,
        /// Register as `shipyard pr` does right after a push: only on a host
        /// with `[relay]`, never with `SHIPYARD_OWNER_REGISTER=0`, and never an
        /// error. Needs `--pr` and `--repo`. `ghapp pr create` runs this.
        #[arg(long = "after-create", requires = "pr", requires_if("true", "repo"))]
        after_create: bool,
    },
    /// Hand a pull request to the repository's repair lane: the relay stops
    /// addressing this session and uses the configured fallbacks.
    Release {
        /// Pull request number.
        #[arg(long)]
        pr: u64,
        /// Exact OWNER/REPO. Defaults to the `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// Require the current owner record to belong to this session.
        #[arg(long = "session-id")]
        session_id: Option<String>,
        /// Treat a superseded or already-released owner as a terminal no-op.
        /// Used by fleet orphan cleanup after it has persisted RELEASING.
        #[arg(long, hide = true)]
        orphan_cleanup: bool,
    },
}

#[derive(Debug, clap::Args)]
pub(super) struct CanFinishArgs {
    /// TOML file with the gates, the sensitive paths and the limits.
    #[arg(long, value_name = "FILE")]
    pub(super) policy: std::path::PathBuf,
    /// One row of `shipyard claim kept`, as a JSON file.
    #[arg(long, value_name = "FILE")]
    pub(super) record: std::path::PathBuf,
    /// The bundle that row names, copied to this host.
    #[arg(long, value_name = "FILE")]
    pub(super) bundle: std::path::PathBuf,
}

#[derive(Debug, Subcommand)]
pub(super) enum ClaimCommand {
    /// Judge a push: exits 1 when a pushed branch's open pull request has
    /// another session's live claim, 0 otherwise (including when GitHub cannot
    /// be read). From a git pre-push hook it reads the hook's stdin; before a
    /// push with no hook, name the branch with `--branch`.
    CheckPush {
        /// The remote's name, as git passes it to the hook.
        remote: String,
        /// The remote's URL, as git passes it to the hook.
        url: String,
        /// Judge this branch instead of reading a hook's stdin. Repeatable.
        #[arg(long = "branch", value_name = "BRANCH")]
        branches: Vec<String>,
    },
    /// Claim a pull request for this session: post `repair-claim: <owner> until
    /// <time>` as the App, then record that exact comment in this worktree's
    /// own git config. The fence counts that one claim as yours in this
    /// worktree; no environment variable is needed.
    Post {
        /// The pull request.
        #[arg(long)]
        pr: u64,
        /// Exact OWNER/REPO. Defaults to the `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// The claim's owner id: `name` or `name/tag` (letters, digits, ._-).
        #[arg(long)]
        owner: String,
        /// When the claim ends: a UTC time (`2026-11-27T22:00Z`) or a duration
        /// from now (`90m`, `2h`, `1h30m`), at most 24h.
        #[arg(long)]
        until: String,
    },
    /// Publish a committed repair head as owned work while it waits for a gate.
    Pending {
        /// The pull request.
        #[arg(long)]
        pr: u64,
        /// Exact OWNER/REPO. Defaults to the `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// The committed repair head.
        #[arg(long, value_name = "SHA")]
        head: String,
        /// Why the head cannot be pushed yet.
        #[arg(long, value_parser = ["needs-host", "needs-receipt"])]
        reason: String,
        /// Gate or capacity still required.
        #[arg(long)]
        gate: String,
        /// When the pending ownership ends.
        #[arg(long)]
        until: String,
    },
    /// Keep this worktree's committed repair on this host when it cannot be
    /// pushed: store the commit durably, then announce it on the pull request.
    /// `shipyard claim retry` pushes it once every check can be read, or a
    /// repair lane picks it up with `shipyard claim resume`.
    Keep {
        /// The pull request.
        #[arg(long)]
        pr: u64,
        /// Exact OWNER/REPO. Defaults to the `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// The pull request head the repair started from.
        #[arg(long, value_name = "SHA")]
        base_head: String,
        /// What stopped the push. `push-check` says every gate and the review
        /// receipt passed at this commit and only a check before the push
        /// could not be read; only such a commit is pushed by `retry`.
        #[arg(long, value_parser = ["push-check", "needs-receipt", "needs-host"])]
        blocker: String,
        /// The gate still missing, or for `push-check` the evidence that all
        /// passed.
        #[arg(long)]
        gate: String,
    },
    /// List kept repairs as JSON. Exits 0 when one is kept, 1 when none is and
    /// 2 when a record cannot be read, so escalation can check it first.
    Kept {
        /// Only this pull request.
        #[arg(long)]
        pr: Option<u64>,
        /// Only this repository.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// End records the pull request no longer needs and post their release.
        #[arg(long)]
        apply: bool,
    },
    /// Bring the commit kept for a pull request into this worktree.
    Resume {
        /// The pull request.
        #[arg(long)]
        pr: u64,
        /// Exact OWNER/REPO. Defaults to the `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
    },
    /// Try every kept repair that is due. Pushes only a tested commit, as a
    /// plain fast-forward of the head it was made from, and keeps the rest.
    Retry,
    /// Say whether this host could finish one kept repair now, and check it out
    /// in the policy's clone. Copy the record and the bundle here first. It
    /// posts and pushes nothing. Exits 0 when the commit is ready for its
    /// gates, 1 when it is for a repair lane and 3 when it cannot begin now.
    CanFinish(CanFinishArgs),
    /// Stop keeping a pull request's commits: post the release of
    /// `repair-lane/kept` and delete the bundles.
    Drop {
        /// The pull request.
        #[arg(long)]
        pr: u64,
        /// Exact OWNER/REPO. Defaults to the `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
    },
    /// Release the claim this worktree posted: post `repair-claim-released:
    /// <owner>` and remove the worktree's record.
    Release {
        /// The pull request.
        #[arg(long)]
        pr: u64,
        /// Exact OWNER/REPO. Defaults to the `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
    },
    /// Take another owner's live claim: post `repair-claim-taken: <you> from
    /// <owner> reason=...` as `$SHIPYARD_CLAIM_OWNER`.
    Take {
        /// The owner whose claim is taken.
        #[arg(long)]
        from: String,
        /// Why the claim is taken.
        #[arg(long)]
        reason: String,
        /// The pull request. Defaults to the open one for the current branch.
        #[arg(long)]
        pr: Option<u64>,
        /// Exact OWNER/REPO. Defaults to the `origin` remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum GuardsCommand {
    /// Report whether each managed guard is installed and identical to this
    /// build's copy, and whether review-before-arm is on (the default) or
    /// off under an opt-out. Exit 1 when any guard is missing, stale, or not
    /// executable.
    Status {
        /// Guards directory. Defaults to `$SHIPYARD_GHAPP_GUARDS_DIR` or
        /// `~/.config/shipyard/guards`, where `ghapp` looks.
        #[arg(long, value_name = "DIR")]
        dir: Option<std::path::PathBuf>,
    },
    /// Install this build's guards atomically. Never overwrites a symlink.
    Install {
        /// Guards directory. Defaults to where `ghapp` looks.
        #[arg(long, value_name = "DIR")]
        dir: Option<std::path::PathBuf>,
        /// Report what would change without writing.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Turn review-before-arm off on this host, with the reason recorded
        /// in `review-before-arm.opt-out` and `switches.jsonl`. Later
        /// installs leave it off until `--opt-in-review-before-arm`.
        #[arg(
            long = "opt-out-review-before-arm",
            value_name = "REASON",
            conflicts_with_all = ["opt_in_review", "dry_run"]
        )]
        opt_out_review: Option<String>,
        /// Undo an opt-out (logged): review-before-arm is on again.
        #[arg(long = "opt-in-review-before-arm", conflicts_with = "dry_run")]
        opt_in_review: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum PinCommand {
    /// Show the currently pinned Shipyard version.
    Show,
    /// Bump the pinned Shipyard version.
    Bump {
        /// Target Shipyard version tag. Defaults to latest release.
        #[arg(long = "to")]
        target: Option<String>,
        /// Leave the pin edit in the working tree without opening a PR.
        #[arg(long = "no-pr")]
        no_pr: bool,
        /// Skip install script and version verification.
        #[arg(long = "skip-verify")]
        skip_verify: bool,
        /// Allow target versions older than the installed global binary.
        #[arg(long = "allow-downgrade")]
        allow_downgrade: bool,
        /// Allow bump when origin/main already pins >= target.
        #[arg(long = "allow-redundant")]
        allow_redundant: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum DependencyCommand {
    /// Manage the tracked Pulp release dependency.
    Pulp {
        /// Pulp dependency operation.
        #[command(subcommand)]
        command: PulpDependencyCommand,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum PulpDependencyCommand {
    /// Show the reviewed policy and current immutable lock without contacting GitHub.
    Show,
    /// Qualify the selected release and open an exact consumer pin pull request.
    Update {
        /// Write the lock in this checkout instead of opening a pull request.
        #[arg(long = "no-pr")]
        no_pr: bool,
    },
    /// Independently re-verify the tracked lock against GitHub release attestations.
    Verify,
}

#[derive(Debug, Subcommand)]
pub(super) enum ConfigCommand {
    /// Print the effective merged configuration as JSON.
    Show,
    /// List defined profiles and which one is active.
    Profiles,
    /// Switch the active project profile.
    Use {
        /// Profile name to activate.
        profile_name: String,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum AuthCommand {
    /// Inspect and prune immutable GitHub App auth generations.
    Generations {
        #[command(subcommand)]
        command: AuthGenerationsCommand,
    },
    /// Resolve the release-matched ghapp helper credentials from machine policy.
    #[command(name = "helper-argv", hide = true)]
    HelperArgv {
        /// Absolute path of the ghapp wrapper requesting credentials.
        #[arg(long)]
        wrapper: PathBuf,
        /// Exact repository installation route.
        #[arg(long)]
        repo: String,
    },
    /// Git credential helper: answer `get` with a short-lived GitHub App token
    /// for one allowed github.com repository. Set it as
    /// `credential.https://github.com.helper` with `useHttpPath = true`.
    #[command(name = "git-credential")]
    GitCredential {
        /// Action git passes: `get`, `store` or `erase`.
        action: String,
    },
    /// Show the effective GitHub auth source Shipyard will use.
    Doctor {
        /// Exact OWNER/REPO used to resolve configured auth token placeholders.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
    },
    /// Export sanitized GitHub auth config without tokens or private keys.
    Export {
        /// Write the bundle to a file instead of stdout.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Import sanitized GitHub auth config without moving secrets.
    Import {
        /// Bundle previously produced by `shipyard auth export`.
        input: PathBuf,
        /// Destination config layer.
        #[arg(long, value_enum, default_value_t = AuthConfigScope::Local)]
        scope: AuthConfigScope,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum AuthGenerationsCommand {
    /// Remove generations outside the rollback and recent-retention set.
    Prune {
        /// List deletions without removing anything.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(super) enum AuthConfigScope {
    /// Machine-global config.
    Global,
    /// Tracked project config.
    Project,
    /// Per-project local overlay config.
    Local,
}

#[derive(Debug, Subcommand)]
pub(super) enum ReleaseCanaryCommand {
    /// Rehearse the next release on a clean checkout of the base branch.
    ///
    /// Reads `[release.canary]` from the current repo's config; an absent
    /// section is a no-op. Exits 0 on pass or skip, 1 when the canary fails,
    /// 2 on an infrastructure error.
    Run {
        /// owner/name; detected from the git remote when omitted.
        #[arg(long)]
        repo: Option<String>,
        /// Branch to clone and rehearse.
        #[arg(long, default_value = "main")]
        base: String,
        /// Run at most once per UTC day (an infrastructure error retries hourly).
        #[arg(long)]
        daily: bool,
        /// Open, update or close the tracking issue. Without it, report only.
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum ChangelogCommand {
    /// Rebuild CHANGELOG.md from the configured tag graph.
    Regenerate {
        /// Exit 1 if the rendered changelog differs from the file.
        #[arg(long)]
        check: bool,
        /// Print release notes for TAG to stdout instead of writing the file.
        #[arg(long = "release-notes")]
        release_notes_tag: Option<String>,
        /// Print the rendered changelog to stdout instead of writing it.
        #[arg(long)]
        stdout: bool,
    },
    /// Alias for `changelog regenerate --check`.
    Check,
    /// Scaffold release changelog config.
    Init {
        /// Human-facing product name. Defaults to project.name or directory name.
        #[arg(long)]
        product: Option<String>,
        /// GitHub repo URL. Auto-detected from origin if omitted.
        #[arg(long = "repo-url")]
        repo_url: Option<String>,
        /// Overwrite an existing [release.changelog] section.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum BranchCommand {
    /// Apply declared governance rules to one branch, optionally creating it first.
    Apply {
        /// Create this branch from --base when it does not already exist.
        #[arg(long = "create")]
        create_name: Option<String>,
        /// Base branch used when --create is present.
        #[arg(long = "base", default_value = "main")]
        base_branch: String,
        /// Existing branch to apply rules to.
        target_branch: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum GovernanceCommand {
    /// Plan governance onboarding for one repository.
    Onboard {
        /// Repository to onboard.
        #[arg(long = "repo", value_name = "OWNER/NAME")]
        repo: String,
        /// Artifact-producing repository profile.
        #[arg(long, value_parser = ["fleet", "builder"], default_value = "fleet")]
        profile: String,
        /// Existing CI context to require. Repeatable.
        #[arg(long = "require-check")]
        require_checks: Vec<String>,
        /// Last onboarding step the plan includes.
        #[arg(long, value_parser = ["preflight", "pr", "approved", "green", "merged", "tightened", "evaluated", "verified", "handed_over", "audited", "enrolled"])]
        through: Option<String>,
        /// Alias for --through audited.
        #[arg(long, conflicts_with = "through")]
        no_enroll: bool,
        /// `[auto_merge] reviewer_signers` entry to render. Repeatable;
        /// defaults to the base's own list.
        #[arg(long = "reviewer-signer", value_name = "NAME")]
        reviewer_signers: Vec<String>,
        /// `[auto_merge] reviewer_stamp_sessions` glob to render. Repeatable;
        /// defaults to the base's own list.
        #[arg(long = "stamp-session", value_name = "GLOB")]
        stamp_sessions: Vec<String>,
        /// gh-compatible CLI used for the reads (for example ghapp or ghread).
        #[arg(long = "gh-binary", value_name = "PATH")]
        gh_binary: Option<PathBuf>,
        /// Apply through an explicitly named step, up to merged.
        #[arg(long)]
        apply: bool,
    },
    /// Report declared-vs-live governance drift per branch.
    Status {
        /// Branches to check. Defaults to main.
        #[arg(long = "branch", short = 'b')]
        branches: Vec<String>,
    },
    /// Apply declared governance rules to live state.
    Apply {
        /// Branches to apply. Defaults to main.
        #[arg(long = "branch", short = 'b')]
        branches: Vec<String>,
        /// Show what would change without writing.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Write branch protection. Without it, apply only previews.
        #[arg(long = "yes", short = 'y', conflicts_with = "dry_run")]
        yes: bool,
        /// Apply rules from a snapshot file instead of project config.
        #[arg(long = "from")]
        from_path: Option<PathBuf>,
    },
    /// Show what governance apply would change.
    Diff {
        /// Branches to check. Defaults to main.
        #[arg(long = "branch", short = 'b')]
        branches: Vec<String>,
    },
    /// Snapshot live GitHub governance state to TOML.
    Export {
        /// Branches to snapshot. Defaults to main.
        #[arg(long = "branch", short = 'b')]
        branches: Vec<String>,
        /// Write snapshot to file instead of stdout.
        #[arg(long = "output", short = 'o')]
        output: Option<PathBuf>,
    },
    /// Read-only supply-chain audit: report each profile setting as PASS,
    /// DRIFT or UNKNOWN for one or more repositories. Never writes.
    Audit {
        /// Repository to audit (owner/repo). Repeatable. Defaults to the
        /// current checkout's remote.
        #[arg(long = "repo", value_name = "OWNER/REPO")]
        repos: Vec<String>,
        /// gh-compatible CLI used for the reads (for example ghapp or ghread).
        #[arg(long = "gh-binary", value_name = "PATH")]
        gh_binary: Option<PathBuf>,
        /// Override `[project].profile` (solo, multi, custom).
        #[arg(long = "profile")]
        profile: Option<String>,
        /// Override `[governance.updates].bot` (dependabot or renovate).
        #[arg(long = "updates-bot")]
        updates_bot: Option<String>,
    },
    /// Switch governance profile and apply.
    Use {
        /// Profile to activate: solo, multi, or custom.
        profile_name: String,
        /// Skip the interactive prompt.
        #[arg(long = "yes", short = 'y')]
        yes: bool,
        /// Show the diff without applying or rewriting config.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum ReleaseBotCommand {
    /// Report `RELEASE_BOT_TOKEN` presence, drift, and recent failures.
    Status {
        /// Other repos to probe for `RELEASE_BOT_TOKEN`.
        #[arg(long = "siblings", value_name = "OWNER/REPO")]
        siblings: Vec<String>,
    },
    /// Store `RELEASE_BOT_TOKEN` and optionally verify the release chain.
    Setup {
        /// Use this PAT name instead of the per-project default.
        #[arg(long = "shared-name")]
        shared_name: Option<String>,
        /// Skip the wizard text and paste a token value you already have.
        #[arg(long = "paste")]
        paste: bool,
        /// Other repos to probe for an existing `RELEASE_BOT_TOKEN`.
        #[arg(long = "siblings", value_name = "OWNER/REPO")]
        siblings: Vec<String>,
        /// Dispatch auto-release.yml after setting the secret.
        #[arg(long = "verify", action = ArgAction::SetTrue, default_value_t = true)]
        verify: bool,
        /// Store the secret without dispatching auto-release.yml.
        #[arg(long = "no-verify")]
        no_verify: bool,
        /// Treat the secret as unset even if present.
        #[arg(long = "reconfigure")]
        reconfigure: bool,
    },
    /// Install and run the post-tag docs-sync workflow.
    Hook {
        /// Hook subcommand.
        #[command(subcommand)]
        command: ReleaseBotHookCommand,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum ReleaseBotHookCommand {
    /// Drop .github/workflows/post-tag-sync.yml into the consumer repo.
    Install {
        /// Glob of tags that should trigger the workflow.
        #[arg(long = "tag-pattern")]
        tag_pattern: Option<String>,
        /// Pinned Shipyard version the workflow installs.
        #[arg(long = "shipyard-version")]
        shipyard_version: Option<String>,
    },
    /// Execute the configured `release.post_tag_hook` for a tag.
    Run {
        /// Tag to sync. Defaults from `GITHUB_REF=refs/tags/<tag>`.
        #[arg(long = "tag")]
        tag: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(super) enum QueuePriority {
    Low,
    Normal,
    High,
}

#[derive(Debug, Subcommand)]
pub(super) enum TargetsCommand {
    /// List configured targets with reachability status.
    List,
    /// Probe a single target and report reachability.
    Test {
        /// Target name.
        name: String,
    },
    /// Add a new target to the project config.
    Add {
        /// Target name.
        name: String,
        /// Backend type for this target.
        #[arg(long)]
        backend: TargetBackend,
        /// Platform identifier, for example linux-x64.
        #[arg(long)]
        platform: Option<String>,
        /// SSH host for ssh or ssh-windows targets.
        #[arg(long)]
        host: Option<String>,
        /// Remote repo path for ssh or ssh-windows targets.
        #[arg(long = "repo-path")]
        repo_path: Option<String>,
    },
    /// Remove a target from the project config.
    Remove {
        /// Target name.
        name: String,
    },
    /// Inspect and drain the warm-pool of reusable runners.
    Warm {
        /// Warm-pool subcommand. Defaults to `status`.
        #[command(subcommand)]
        command: Option<TargetsWarmCommand>,
    },
    /// Inspect local host-pool capacity and leases.
    Pool {
        /// Host-pool subcommand. Defaults to `status`.
        #[command(subcommand)]
        command: Option<TargetsPoolCommand>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(super) enum TargetBackend {
    Local,
    Ssh,
    #[value(name = "ssh-windows")]
    SshWindows,
    Cloud,
}

impl TargetBackend {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Ssh => "ssh",
            Self::SshWindows => "ssh-windows",
            Self::Cloud => "cloud",
        }
    }
}

#[derive(Debug, Subcommand)]
pub(super) enum TargetsWarmCommand {
    /// Show live warm-pool entries.
    Status,
    /// Remove every warm-pool entry.
    Drain {
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum TargetsPoolCommand {
    /// Show configured host pools and lease state.
    Status,
    /// Remove stale host-pool lease records from Shipyard state.
    Cleanup {
        /// Show what would be removed.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Actually remove stale lease records.
        #[arg(long)]
        fix: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum QuarantineCommand {
    /// List quarantined targets.
    List,
    /// Add a target to the quarantine list.
    Add {
        /// Target name.
        target: String,
        /// Free-form note.
        #[arg(long, default_value = "")]
        reason: String,
    },
    /// Remove a target from the quarantine list.
    Remove {
        /// Target name.
        target: String,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum CloudCommand {
    /// List discovered GitHub Actions workflows.
    Workflows,
    /// Show cloud dispatch defaults and resolved workflow plans.
    Defaults,
    /// Dispatch a configured GitHub Actions workflow.
    Run(CloudRunArgs),
    /// Show tracked cloud workflow runs.
    Status {
        /// Dispatch ID to show, or `latest`.
        identifier: Option<String>,
        /// Number of records to show.
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Refresh run state from GitHub before rendering.
        #[arg(long, action = ArgAction::SetTrue)]
        refresh: bool,
        /// Preserve Python's --refresh/--no-refresh option shape.
        #[arg(long = "no-refresh", action = ArgAction::SetTrue)]
        no_refresh: bool,
    },
    /// Generalized in-flight runner handoff.
    Handoff {
        /// Handoff subcommand.
        #[command(subcommand)]
        command: CloudHandoffCommand,
    },
    /// Retarget an existing in-flight lane to a new provider.
    Retarget(CloudRetargetArgs),
    /// Add a new lane to an in-flight PR.
    #[command(name = "add-lane")]
    AddLane(CloudAddLaneArgs),
}

#[derive(Debug, Subcommand)]
pub(super) enum CloudHandoffCommand {
    /// List queued GitHub Actions runs older than a threshold.
    #[command(name = "list-stuck")]
    ListStuck {
        /// Minimum queue age. Accepts seconds or Ns/Nm/Nh suffixes.
        #[arg(long, default_value = "10m")]
        threshold: String,
        /// Owner/repo slug. Defaults to the current git repo.
        #[arg(long)]
        repo: Option<String>,
    },
    /// Cancel a queued run and redispatch its workflow with a provider override.
    Run {
        /// GitHub Actions workflow run ID.
        run_id: u64,
        /// Target runner provider.
        #[arg(long = "to")]
        provider: String,
        /// Owner/repo slug. Defaults to the current git repo.
        #[arg(long)]
        repo: Option<String>,
        /// Execute the operation.
        #[arg(long)]
        apply: bool,
        /// Force dry-run behavior.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
}

#[derive(Clone, Debug, clap::Args)]
pub(super) struct CloudRetargetArgs {
    /// PR number.
    #[arg(long)]
    pub(super) pr: u64,
    /// Target/lane name.
    #[arg(long)]
    pub(super) target: String,
    /// Runner provider for the lane.
    #[arg(long)]
    pub(super) provider: String,
    /// Workflow key.
    #[arg(long)]
    pub(super) workflow: Option<String>,
    /// Execute the operation.
    #[arg(long)]
    pub(super) apply: bool,
    /// Force dry-run behavior.
    #[arg(long = "dry-run")]
    pub(super) dry_run: bool,
    /// Hidden test hook to control the recorded run ID.
    #[arg(long, hide = true)]
    pub(super) run_id: Option<String>,
}

#[derive(Clone, Debug, clap::Args)]
// Clap models each independent rescue mode and flag as a bool.
#[allow(clippy::struct_excessive_bools)]
pub(super) struct RescueArgs {
    /// PR number whose stuck runs should be rescued. Required unless
    /// `--all-stuck` or `--superseded-merge-group`.
    #[arg(required_unless_present_any = ["all_stuck", "superseded_merge_group"])]
    pub(super) pr: Option<u64>,
    /// Rescue every stuck queued run in the repo regardless of PR.
    #[arg(long = "all-stuck", action = ArgAction::SetTrue, conflicts_with = "pr")]
    pub(super) all_stuck: bool,
    /// Runner provider to redispatch to. Omit to let resolution decide per
    /// candidate: stuck-queued runs fall back to `github-hosted` (move off the
    /// wedged runner), while re-run failed runs RE-RESOLVE the provider
    /// (local-first with overflow) so a leg that overflowed to a GPU-less
    /// hosted runner can return local. Pass `--to <provider>` to force one.
    #[arg(long = "to")]
    pub(super) provider: Option<String>,
    /// Also recover completed runs that ended cancelled / failed / timed-out
    /// (e.g. a watchdog sweep, or a flaky required leg): a `pull_request` run
    /// has its failed jobs re-run in place, keeping its merge ref, when it is
    /// the latest run of its workflow on its branch's current head (other
    /// such runs are skipped as superseded); any other run gets a dispatched
    /// replacement.
    #[arg(long = "rerun-failed", action = ArgAction::SetTrue)]
    pub(super) rerun_failed: bool,
    /// Plan the rescue without acting.
    #[arg(long = "dry-run", action = ArgAction::SetTrue)]
    pub(super) dry_run: bool,
    /// Minimum queue age for a queued run to count as stuck. Accepts seconds or Ns/Nm/Nh suffixes.
    #[arg(long, default_value = "30m")]
    pub(super) threshold: String,
    /// Owner/repo slug. Defaults to the current git repo.
    #[arg(long)]
    pub(super) repo: Option<String>,
    /// Reap superseded ("zombie") `merge_group` runs instead of rescuing a PR:
    /// an in-flight `merge_group` run whose `gh-readonly-queue/*` ref is absent
    /// from a successful `git ls-remote` validates a deleted batch and can only
    /// hold a runner. Audit-only unless `--apply`; never redispatches.
    #[arg(
        long = "superseded-merge-group",
        action = ArgAction::SetTrue,
        conflicts_with_all = ["pr", "all_stuck", "provider", "rerun_failed"]
    )]
    pub(super) superseded_merge_group: bool,
    /// Cancel the superseded `merge_group` runs the audit proves. Only valid with
    /// `--superseded-merge-group`, whose default is audit-only.
    #[arg(
        long = "apply",
        action = ArgAction::SetTrue,
        requires = "superseded_merge_group",
        conflicts_with = "dry_run"
    )]
    pub(super) apply: bool,
}

#[derive(Clone, Debug, clap::Args)]
// Clap models independent user flags as bools; unattended_fleet is an
// internal trust-context flag rather than another user-selected update mode.
#[allow(clippy::struct_excessive_bools)]
pub(super) struct UpdateArgs {
    /// Report installed/available versions without applying.
    #[arg(long = "check", action = ArgAction::SetTrue)]
    pub(super) check: bool,
    /// Install a specific tag (e.g. `v0.53.0`) instead of `latest`.
    #[arg(long = "to")]
    pub(super) to: Option<String>,
    /// Plan the upgrade without applying.
    #[arg(long = "dry-run", action = ArgAction::SetTrue)]
    pub(super) dry_run: bool,
    /// Refresh the detached daemon only after the update is installed and
    /// smoke-verified. Intended for unattended fleet rollout.
    #[arg(long = "refresh-daemon", action = ArgAction::SetTrue)]
    pub(super) refresh_daemon: bool,
    /// Require self-contained command-based auth suitable for a stripped
    /// unattended fleet environment (internal fleet-update contract).
    #[arg(long = "unattended-fleet", action = ArgAction::SetTrue, hide = true)]
    pub(super) unattended_fleet: bool,
    /// Override the install.sh URL (test hook).
    #[arg(long = "install-script-url", hide = true)]
    pub(super) install_script_url: Option<String>,
    /// Override the releases-API base URL (test hook).
    #[arg(long = "releases-api-base", hide = true)]
    pub(super) releases_api_base: Option<String>,
    /// Override the curl binary (test hook).
    #[arg(long = "curl-bin", hide = true)]
    pub(super) curl_bin: Option<PathBuf>,
    /// Override the shell binary used to pipe install.sh (test hook).
    #[arg(long = "shell-bin", hide = true)]
    pub(super) shell_bin: Option<PathBuf>,
}

#[derive(Clone, Debug, clap::Args)]
pub(super) struct CloudAddLaneArgs {
    /// PR number.
    #[arg(long)]
    pub(super) pr: u64,
    /// Target/lane name.
    #[arg(long)]
    pub(super) target: String,
    /// Runner provider for the lane. Defaults to cloud workflow/provider config.
    #[arg(long)]
    pub(super) provider: Option<String>,
    /// Workflow key.
    #[arg(long)]
    pub(super) workflow: Option<String>,
    /// Execute the operation.
    #[arg(long)]
    pub(super) apply: bool,
    /// Force dry-run behavior.
    #[arg(long = "dry-run")]
    pub(super) dry_run: bool,
    /// Hidden test hook to control the recorded run ID and bypass live gh calls.
    #[arg(long, hide = true)]
    pub(super) run_id: Option<String>,
}

#[derive(Clone, Debug, clap::Args)]
pub(super) struct CloudRunArgs {
    /// Workflow key. Defaults to configured/default workflow.
    pub(super) workflow_key: Option<String>,
    /// Git ref to dispatch. Defaults to current branch.
    pub(super) ref_name: Option<String>,
    /// Runner provider override.
    #[arg(long)]
    pub(super) provider: Option<String>,
    /// Wait for the workflow run to complete.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) wait: bool,
    /// Preserve Python's --wait/--no-wait option shape.
    #[arg(long = "no-wait", action = ArgAction::SetTrue)]
    pub(super) no_wait: bool,
    /// Generic runner selector input.
    #[arg(long = "runner-selector")]
    pub(super) runner_selector: Option<String>,
    /// Linux runner selector override.
    #[arg(long = "linux-runner-selector")]
    pub(super) linux_runner_selector: Option<String>,
    /// Windows runner selector override.
    #[arg(long = "windows-runner-selector")]
    pub(super) windows_runner_selector: Option<String>,
    /// macOS runner selector override.
    #[arg(long = "macos-runner-selector")]
    pub(super) macos_runner_selector: Option<String>,
    /// Refuse dispatch unless the remote ref resolves to this SHA or HEAD.
    #[arg(long = "require-sha")]
    pub(super) require_sha: Option<String>,
    /// Hidden test hook to bypass live dispatch/discovery.
    #[arg(long, hide = true)]
    pub(super) run_id: Option<String>,
}

#[derive(Debug, Subcommand)]
pub(super) enum WaitCommand {
    /// Wait for a release tag and manifest to be ready.
    Release {
        /// Release tag/version to wait for.
        version: String,
        /// Give up after N seconds.
        #[arg(long, default_value_t = 600.0)]
        timeout: f64,
        /// Authoritative snapshot reconciliation cadence.
        #[arg(long = "poll-interval", default_value_t = 2.0)]
        poll_interval: f64,
        /// Fail with exit 6 rather than polling after the first snapshot miss.
        #[arg(long)]
        no_fallback: bool,
        /// Hidden test hook to bypass git remote detection.
        #[arg(long, hide = true)]
        repo: Option<String>,
        /// Hidden test hook to use a local JSON snapshot file.
        #[arg(long, hide = true)]
        snapshot_file: Option<PathBuf>,
    },
    /// Wait for a PR to reach a target state.
    Pr {
        /// Pull request number.
        pr_number: u64,
        /// What PR state to wait for. `actionable` answers from the merge
        /// steward's own classification of the live head (`blocked_on`) and
        /// returns once the caller must act (a HOLD, a failed required check,
        /// a conflict, an empty diff) or may stop (owner decision, merged,
        /// closed); a reviewer, CI or the steward being the next mover is a
        /// wait. Exit 0 with `next_action` in the output; exit 1 on timeout
        /// means nothing is yours to do yet.
        #[arg(long, value_enum)]
        state: WaitPrState,
        /// Give up after N seconds.
        #[arg(long, default_value_t = 1800.0)]
        timeout: f64,
        /// Authoritative snapshot reconciliation cadence. Defaults to 30
        /// seconds, or 120 for `--state actionable`, whose snapshot is a
        /// full admission read; an actionable wait doubles its cadence while
        /// the classification is unchanged, up to 600 seconds.
        #[arg(long = "poll-interval")]
        poll_interval: Option<f64>,
        /// Fail with exit 6 rather than polling after the first snapshot miss.
        #[arg(long)]
        no_fallback: bool,
        /// Hidden test hook to bypass git remote detection.
        #[arg(long, hide = true)]
        repo: Option<String>,
        /// Hidden test hook to use a local JSON snapshot file.
        #[arg(long, hide = true)]
        snapshot_file: Option<PathBuf>,
    },
    /// Wait for a workflow run to finish.
    Run {
        /// GitHub Actions workflow run ID.
        run_id: String,
        /// Require conclusion=success.
        #[arg(long)]
        success: bool,
        /// Give up after N seconds.
        #[arg(long, default_value_t = 1800.0)]
        timeout: f64,
        /// Authoritative snapshot reconciliation cadence.
        #[arg(long = "poll-interval", default_value_t = 15.0)]
        poll_interval: f64,
        /// Fail with exit 6 rather than polling after the first snapshot miss.
        #[arg(long)]
        no_fallback: bool,
        /// Hidden test hook to bypass git remote detection.
        #[arg(long, hide = true)]
        repo: Option<String>,
        /// Hidden test hook to use a local JSON snapshot file.
        #[arg(long, hide = true)]
        snapshot_file: Option<PathBuf>,
    },
    /// Wait for a durable Shipyard queue job to finish.
    Job {
        /// Shipyard queue job identifier (`sy-*`).
        job_id: String,
        /// Require the completed job to have passed every target.
        #[arg(long)]
        success: bool,
        /// Give up after N seconds.
        #[arg(long, default_value_t = 1800.0)]
        timeout: f64,
        /// Durable queue reconciliation cadence.
        #[arg(long = "poll-interval", default_value_t = 2.0)]
        poll_interval: f64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(super) enum WaitPrState {
    Green,
    Queued,
    Red,
    Ejected,
    Merged,
    Closed,
    Actionable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(super) enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(super) enum MergeResult {
    Success,
    Failure,
}

impl Command {
    /// Whether this command should arm GitHub-native auto-merge.
    ///
    /// The inversion of `--no-arm` lives here, once, because both `ship` and
    /// `pr` feed it into `ShipCommandArgs::arm_auto_merge`. Two open-coded
    /// `!no_arm` expressions would each be a silent place for arming to
    /// default off, with nothing downstream to notice.
    ///
    /// `None` for commands that never open or adopt a pull request.
    #[must_use]
    pub(crate) const fn arm_auto_merge(&self) -> Option<ArmRequest> {
        match self {
            Self::Ship { no_arm, .. } | Self::Pr { no_arm, .. } => Some(if *no_arm {
                ArmRequest::Off
            } else {
                ArmRequest::Default
            }),
            _ => None,
        }
    }
}

/// What a `ship` or `pr` invocation asked of native auto-merge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ArmRequest {
    /// `--no-arm`: leave auto-merge alone.
    Off,
    /// Arm (the default, or `--arm`), subject to every refusal, including
    /// the queue-arm guard's review rule, which has no override.
    Default,
}

impl ArmRequest {
    /// `--no-arm`: validate only, so the ship skips its merge phase too.
    #[must_use]
    pub(crate) const fn leaves_unarmed(self) -> bool {
        matches!(self, Self::Off)
    }
}

impl MergeMethod {
    pub(super) fn gh_flag(self) -> &'static str {
        match self {
            Self::Merge => "--merge",
            Self::Squash => "--squash",
            Self::Rebase => "--rebase",
        }
    }

    /// Value accepted by GitHub's REST PUT /pulls/:n/merge `merge_method` body field.
    pub(super) fn rest_value(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Rebase => "rebase",
        }
    }
}

impl WaitPrState {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Green => "green",
            Self::Queued => "queued",
            Self::Red => "red",
            Self::Ejected => "ejected",
            Self::Merged => "merged",
            Self::Closed => "closed",
            Self::Actionable => "actionable",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(super) enum PathMode {
    Isolated,
    Shipyard,
}

impl From<PathMode> for RuntimeMode {
    fn from(value: PathMode) -> Self {
        match value {
            PathMode::Isolated => Self::Isolated,
            PathMode::Shipyard => Self::Shipyard,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::Path;

    use super::{
        AuthCommand, Cli, Command, DependencyCommand, PulpDependencyCommand, QueueHoldCommand,
        RunnerCommand, WaitCommand,
    };

    #[test]
    fn work_submit_lane_accepts_an_explicit_directory() {
        assert!(
            Cli::try_parse_from([
                "shipyard",
                "work",
                "submit-lane",
                "--lane",
                "/tmp/example-lane",
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["shipyard", "work", "submit-lane"]).is_err());
    }

    #[test]
    fn gate_admission_cli_parses_named_options() {
        for args in [
            "shipyard runner gate-admit --repo o/r --lane repair --owner-pid 42 --avoid m1 --touches-compiled",
            "shipyard runner gate-classify --log gate.log --host m3 --host-load 8 --max-load 4",
        ] {
            Cli::try_parse_from(args.split_ascii_whitespace()).expect(args);
        }
    }

    #[test]
    fn parse_from_fits_a_default_test_worker_stack() {
        // An explicit 2 MiB thread is what a test worker gets when
        // RUST_MIN_STACK is unset, whatever this process's environment says.
        let cli = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| Cli::parse_from(["shipyard", "--json", "daemon", "status"]))
            .expect("spawn a default-sized thread")
            .join()
            .expect("Cli::parse_from on a 2 MiB thread");
        assert!(matches!(cli.command, Command::Daemon { .. }));
    }

    #[test]
    fn apply_derived_needs_a_pr_and_defaults_to_dry_run() {
        let cli = Cli::try_parse_from(["shipyard", "apply-derived", "--pr", "12", "--repo", "o/r"])
            .expect("apply-derived parses");
        let Command::ApplyDerived { pr, push, repo, .. } = cli.command else {
            panic!("not apply-derived");
        };
        assert_eq!((pr, push, repo.as_deref()), (12, false, Some("o/r")));
        assert!(Cli::try_parse_from(["shipyard", "apply-derived"]).is_err());
    }

    #[test]
    fn cancel_runs_takes_a_reason_or_a_lift() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from([&["shipyard", "cancel-runs", "o/r#7"], args].concat())
        };
        let Command::CancelRuns { runs, hours, .. } =
            parse(&["--run", "1", "--run", "2", "--reason", "x"])
                .expect("cancel parses")
                .command
        else {
            panic!("not cancel-runs");
        };
        assert_eq!((runs, hours), (vec![1, 2], 6));
        assert!(parse(&["--lift", "--run", "1"]).is_ok());
        assert!(parse(&[]).is_err());
        assert!(parse(&["--lift", "--reason", "x"]).is_err());
        assert!(parse(&["--lift", "--allow-started"]).is_err());
        assert!(parse(&["--reason", "x", "--allow-started"]).is_err());
        let help = parse(&["--help"]).expect_err("display help").to_string();
        assert!(help.contains("Hours to record in the marker"), "{help}");
    }

    #[test]
    fn hold_takes_a_target_condition_and_reason() {
        let cli = Cli::try_parse_from([
            "shipyard",
            "hold",
            "o/r#7",
            "--until",
            "merged:o/r#5",
            "--reason",
            "base fix first",
            "--dry-run",
        ])
        .expect("hold parses");
        let Command::Hold {
            target,
            until,
            reason,
            placer,
            only_this_condition,
            dry_run,
        } = cli.command
        else {
            panic!("not hold");
        };
        assert_eq!(
            (target.as_str(), until.as_str(), reason.as_str()),
            ("o/r#7", "merged:o/r#5", "base fix first")
        );
        assert!(placer.is_none() && dry_run && !only_this_condition);
        assert!(Cli::try_parse_from(["shipyard", "hold", "o/r#7", "--reason", "x"]).is_err());
    }

    #[test]
    fn diagnose_accepts_the_pr_as_positional_or_flag() {
        for args in [
            &["shipyard", "diagnose", "1520", "--repo", "o/r"][..],
            &["shipyard", "diagnose", "--pr", "1520", "--repo", "o/r"][..],
        ] {
            let cli = Cli::try_parse_from(args.iter().copied()).expect("diagnose parses");
            let Command::Diagnose { pr, pr_flag, .. } = cli.command else {
                panic!("not diagnose");
            };
            assert_eq!(pr.or(pr_flag), Some(1520), "{args:?}");
        }
        assert!(Cli::try_parse_from(["shipyard", "diagnose", "1", "--pr", "2"]).is_err());
        assert!(Cli::try_parse_from(["shipyard", "diagnose", "--pr", "2", "--run", "3"]).is_err());
    }

    #[test]
    fn doctor_repo_overrides_are_available_on_both_auth_surfaces() {
        let doctor = Cli::try_parse_from([
            "shipyard",
            "doctor",
            "--rate-limit",
            "--repo",
            "Generous-Corp/pulp",
        ])
        .expect("doctor repo override");
        assert!(matches!(
            doctor.command,
            Command::Doctor {
                repo: Some(repo),
                rate_limit: true,
                ..
            } if repo == "Generous-Corp/pulp"
        ));

        let auth =
            Cli::try_parse_from(["shipyard", "auth", "doctor", "--repo", "Generous-Corp/pulp"])
                .expect("auth doctor repo override");
        assert!(matches!(
            auth.command,
            Command::Auth {
                command: AuthCommand::Doctor { repo: Some(repo) }
            } if repo == "Generous-Corp/pulp"
        ));
    }

    #[test]
    fn wait_job_parses_durable_queue_identity_and_success_requirement() {
        let cli = Cli::try_parse_from([
            "shipyard",
            "wait",
            "job",
            "sy-20260901-example",
            "--success",
            "--timeout",
            "42",
            "--poll-interval",
            "0.25",
        ])
        .expect("wait job");

        assert!(matches!(
            cli.command,
            Command::Wait {
                command: WaitCommand::Job {
                    job_id,
                    success: true,
                    timeout,
                    poll_interval,
                }
            } if job_id == "sy-20260901-example"
                && (timeout - 42.0).abs() < f64::EPSILON
                && (poll_interval - 0.25).abs() < f64::EPSILON
        ));
    }

    #[test]
    fn wait_pr_accepts_actionable_and_leaves_the_poll_interval_to_the_state() {
        let cli = Cli::try_parse_from([
            "shipyard",
            "wait",
            "pr",
            "11364",
            "--state",
            "actionable",
            "--timeout",
            "900",
        ])
        .expect("wait pr");
        assert!(matches!(
            cli.command,
            Command::Wait {
                command: WaitCommand::Pr {
                    pr_number: 11364,
                    state: super::WaitPrState::Actionable,
                    poll_interval: None,
                    ..
                }
            }
        ));
        assert_eq!(super::WaitPrState::Actionable.as_str(), "actionable");
    }

    #[test]
    fn metrics_verdicts_default_to_proxy_basis_with_wall_time_opt_out() {
        for sub in ["compare", "watch", "scorecard", "trend"] {
            let cli = Cli::try_parse_from(["shipyard", "metrics", sub, "--project", "pulp"])
                .unwrap_or_else(|error| panic!("{sub}: {error}"));
            let Command::Metrics { command } = cli.command else {
                panic!("expected metrics command");
            };
            let basis = match *command {
                super::MetricsCommand::Compare(args) => args.basis,
                super::MetricsCommand::Watch(args) | super::MetricsCommand::Scorecard(args) => {
                    args.basis
                }
                super::MetricsCommand::Trend(args) => args.basis,
                other => panic!("unexpected {other:?}"),
            };
            assert_eq!(basis, super::MetricsBasis::Proxy, "{sub}");
            let cli = Cli::try_parse_from([
                "shipyard",
                "metrics",
                sub,
                "--project",
                "pulp",
                "--basis",
                "wall-time",
            ])
            .unwrap_or_else(|error| panic!("{sub}: {error}"));
            let Command::Metrics { command } = cli.command else {
                panic!("expected metrics command");
            };
            let basis = match *command {
                super::MetricsCommand::Compare(args) => args.basis,
                super::MetricsCommand::Watch(args) | super::MetricsCommand::Scorecard(args) => {
                    args.basis
                }
                super::MetricsCommand::Trend(args) => args.basis,
                other => panic!("unexpected {other:?}"),
            };
            assert_eq!(basis, super::MetricsBasis::WallTime, "{sub}");
        }
        let record = Cli::try_parse_from([
            "shipyard",
            "metrics",
            "record",
            "--project",
            "pulp",
            "--job",
            "macos",
            "--duration",
            "1s",
            "--queued-at",
            "2026-09-01T00:00:00Z",
            "--runner-assigned",
            "false",
            "--label",
            "self-hosted",
        ])
        .expect("record proxy fields");
        let Command::Metrics { command } = record.command else {
            panic!("expected metrics command");
        };
        let super::MetricsCommand::Record(args) = *command else {
            panic!("expected record");
        };
        assert_eq!(args.runner_assigned, Some(false));
        assert_eq!(args.labels, ["self-hosted"]);
        assert!(args.queued_at.is_some());
    }

    #[test]
    fn metrics_scorecard_parses_project_and_bounded_history_window() {
        let cli = Cli::try_parse_from([
            "shipyard",
            "metrics",
            "scorecard",
            "--project",
            "pulp",
            "--since",
            "30d",
        ])
        .expect("metrics scorecard");

        let Command::Metrics { command } = cli.command else {
            panic!("expected metrics command");
        };
        let super::MetricsCommand::Scorecard(args) = *command else {
            panic!("expected metrics scorecard command");
        };
        assert_eq!(args.project, "pulp");
        assert_eq!(args.since, "30d");
    }

    #[test]
    fn pr_watch_scan_defaults_to_a_dry_run() {
        let cli = Cli::try_parse_from(["shipyard", "pr-watch", "scan", "--repo", "o/r", "--json"])
            .expect("pr-watch scan");
        assert!(cli.json);
        let Command::PrWatch { command } = cli.command else {
            panic!("expected pr-watch");
        };
        let super::PrWatchCommand::Scan(args) = *command else {
            panic!("expected scan");
        };
        assert_eq!(args.repo.as_deref(), Some("o/r"));
        assert!(!args.post_comments && !args.digest);
    }

    #[test]
    fn pr_watch_replay_parses_expectations_control_and_window() {
        let cli = Cli::try_parse_from([
            "shipyard",
            "pr-watch",
            "replay",
            "--repo",
            "o/r",
            "--since",
            "7d",
            "--tick",
            "15m",
            "--expect",
            "8933=1,3,4,5",
            "--expect",
            "8970=3",
            "--control",
            "merged-clean",
            "--until",
            "2026-09-29T06:15:00Z",
        ])
        .expect("pr-watch replay");
        let Command::PrWatch { command } = cli.command else {
            panic!("expected pr-watch");
        };
        let super::PrWatchCommand::Replay(args) = *command else {
            panic!("expected replay");
        };
        assert_eq!(args.expect, ["8933=1,3,4,5", "8970=3"]);
        assert_eq!(args.control, Some(super::PrWatchControl::MergedClean));
        assert_eq!(args.since, "7d");
        assert_eq!(args.until.as_deref(), Some("2026-09-29T06:15:00Z"));
    }

    #[test]
    fn pr_watch_digest_posts_only_when_asked() {
        let cli = Cli::try_parse_from(["shipyard", "pr-watch", "digest", "--repo", "o/r"])
            .expect("pr-watch digest");
        let Command::PrWatch { command } = cli.command else {
            panic!("expected pr-watch");
        };
        let super::PrWatchCommand::Digest(args) = *command else {
            panic!("expected digest");
        };
        assert!(!args.post);
    }

    #[test]
    fn metrics_gate_cost_parses_repeatable_events_and_window() {
        let cli = Cli::try_parse_from([
            "shipyard",
            "metrics",
            "gate-cost",
            "--repo",
            "o/r",
            "--workflow",
            "build.yml",
            "--gate-job",
            "macos",
            "--event",
            "pull_request",
            "--event",
            "merge_group",
            "--from",
            "2026-09-24T00:00:00Z",
        ])
        .expect("metrics gate-cost");
        let Command::Metrics { command } = cli.command else {
            panic!("expected metrics command");
        };
        let super::MetricsCommand::GateCost(args) = *command else {
            panic!("expected metrics gate-cost command");
        };
        assert_eq!(args.repo.as_deref(), Some("o/r"));
        assert_eq!(args.gate_job.as_deref(), Some("macos"));
        assert_eq!(args.events, ["pull_request", "merge_group"]);
        assert_eq!(args.from.as_deref(), Some("2026-09-24T00:00:00Z"));
        assert_eq!(args.since, "48h");
        assert!(
            Cli::try_parse_from([
                "shipyard",
                "metrics",
                "gate-cost",
                "--since",
                "2d",
                "--from",
                "2026-09-24T00:00:00Z",
            ])
            .is_err(),
            "--since and --from conflict"
        );
    }

    #[test]
    fn metrics_gate_cost_parses_archive_cause_source() {
        let cli = Cli::try_parse_from([
            "shipyard",
            "metrics",
            "gate-cost",
            "--repo",
            "o/r",
            "--workflow",
            "build.yml",
            "--gate-job",
            "macos",
            "--scorecard",
            "--causes-archive",
            "/var/lib/shipyard/causes",
        ])
        .expect("archive scorecard");
        let Command::Metrics { command } = cli.command else {
            panic!("expected metrics command");
        };
        let super::MetricsCommand::GateCost(args) = *command else {
            panic!("expected metrics gate-cost command");
        };
        assert_eq!(
            args.causes_archive.as_deref(),
            Some(std::path::Path::new("/var/lib/shipyard/causes"))
        );
        assert!(
            Cli::try_parse_from([
                "shipyard",
                "metrics",
                "gate-cost",
                "--scorecard",
                "--causes",
                "--causes-archive",
                "/tmp/archive",
            ])
            .is_err(),
            "live and archive causes must be explicit"
        );
    }

    #[test]
    fn sandbox_audit_exec_requires_explicit_authority_and_child() {
        let cli = Cli::try_parse_from([
            "shipyard",
            "sandbox-audit-exec",
            "--work-id",
            "audit-1",
            "--authority-sha",
            "a1b2c3",
            "--",
            "/usr/bin/true",
        ])
        .expect("sandbox audit command");
        assert!(matches!(
            cli.command,
            Command::SandboxAuditExec {
                work_id,
                authority_sha,
                worker_generation,
                command,
            } if work_id == "audit-1"
                && authority_sha == "a1b2c3"
                && worker_generation.is_none()
                && command == [std::ffi::OsString::from("/usr/bin/true")]
        ));
        assert!(Cli::try_parse_from(["shipyard", "sandbox-audit-exec"]).is_err());

        let worker = Cli::try_parse_from([
            "shipyard",
            "sandbox-audit-exec",
            "--work-id",
            "audit-1",
            "--authority-sha",
            "a1b2c3",
            "--worker-generation",
            "generation-1",
            "--",
            "/usr/bin/true",
        ])
        .expect("sandbox audit worker");
        assert!(matches!(
            worker.command,
            Command::SandboxAuditExec {
                work_id,
                authority_sha,
                worker_generation,
                command,
            } if work_id == "audit-1"
                && authority_sha == "a1b2c3"
                && worker_generation.as_deref() == Some("generation-1")
                && command == [std::ffi::OsString::from("/usr/bin/true")]
        ));
    }

    #[test]
    fn queue_hold_exec_parses_exact_scope() {
        let exec = Cli::try_parse_from([
            "shipyard",
            "queue-hold",
            "exec",
            "--purpose",
            "tartci-pool-off",
            "--host-id",
            "m1",
            "--service",
            "actions.runner.one",
            "--repo",
            "owner/repo",
            "--runner",
            "runner-one",
            "--timeout-seconds",
            "7",
            "--",
            "/usr/bin/true",
        ])
        .expect("queue-hold exec");
        assert!(matches!(
            exec.command,
            Command::QueueHold {
                command: QueueHoldCommand::Exec {
                    purpose,
                    host_id,
                    services,
                    repos,
                    runners,
                    timeout_seconds: 7,
                    command,
                }
            } if purpose == "tartci-pool-off"
                && host_id == "m1"
                && services == ["actions.runner.one"]
                && repos == ["owner/repo"]
                && runners == ["runner-one"]
                && command == [OsString::from("/usr/bin/true")]
        ));

        assert!(
            Cli::try_parse_from([
                "shipyard",
                "queue-hold",
                "exec",
                "--purpose",
                "tartci-pool-off",
                "--host-id",
                "m1",
                "--",
                "/usr/bin/true",
            ])
            .is_err(),
            "at least one exact service must be named"
        );
    }

    #[test]
    fn queue_hold_verify_parses_json_after_subcommand_arguments() {
        let verify = Cli::try_parse_from([
            "shipyard",
            "queue-hold",
            "verify",
            "--hold-id",
            "hold",
            "--generation",
            "4",
            "--host-id",
            "m1",
            "--scope-digest",
            &"a".repeat(64),
            "--owner-pid",
            "42",
            "--owner-process-start",
            &"b".repeat(64),
            "--fd",
            "9",
            "--json",
        ])
        .expect("queue-hold verify");
        assert!(verify.json);
        assert!(matches!(
            verify.command,
            Command::QueueHold {
                command: QueueHoldCommand::Verify {
                    generation: 4,
                    owner_pid: 42,
                    fd: 9,
                    ..
                }
            }
        ));
    }

    #[test]
    fn bare_queue_still_lists_local_jobs_and_drain_subcommands_parse() {
        let bare = Cli::try_parse_from(["shipyard", "queue"]).expect("bare queue");
        assert!(matches!(bare.command, Command::Queue { command: None }));

        let triage = Cli::try_parse_from([
            "shipyard",
            "queue",
            "triage",
            "--repo",
            "owner/repo",
            "--apply",
        ])
        .expect("triage");
        assert!(matches!(
            triage.command,
            Command::Queue {
                command: Some(super::QueueCommand::Triage {
                    apply: true,
                    no_prioritize_unblocking: false,
                    ..
                })
            }
        ));

        let prioritize = Cli::try_parse_from(["shipyard", "queue", "prioritize", "--pr", "10931"])
            .expect("prioritize");
        assert!(matches!(
            prioritize.command,
            Command::Queue {
                command: Some(super::QueueCommand::Prioritize {
                    pr: 10931,
                    apply: false,
                    ..
                })
            }
        ));
        assert!(Cli::try_parse_from(["shipyard", "queue", "prioritize"]).is_err());

        let resume = Cli::try_parse_from(["shipyard", "queue", "resume"]).expect("resume");
        assert!(matches!(
            resume.command,
            Command::Queue {
                command: Some(super::QueueCommand::Resume {
                    repo: None,
                    apply: false,
                    ..
                })
            }
        ));
    }

    #[test]
    fn queue_hold_revoke_parses_exact_identity_and_reason() {
        assert!(
            Cli::try_parse_from([
                "shipyard",
                "queue-hold",
                "revoke",
                "--hold-id",
                "hold",
                "--generation",
                "4",
                "--reason",
                "maintenance",
            ])
            .is_ok()
        );
    }

    #[test]
    fn dependency_pulp_commands_have_an_explicit_operation() {
        let cli = Cli::try_parse_from(["shipyard", "dependency", "pulp", "verify"])
            .expect("dependency verify command");
        assert!(matches!(
            cli.command,
            Command::Dependency {
                command: DependencyCommand::Pulp {
                    command: PulpDependencyCommand::Verify
                }
            }
        ));
        assert!(Cli::try_parse_from(["shipyard", "dependency", "pulp"]).is_err());
    }

    #[test]
    fn stacked_on_help_does_not_claim_the_steward_excuses_the_stack() {
        // The steward's carried-commit guard judges a labelled stack like any
        // other open PR (`carried_commits::unrelated` never reads the label),
        // so `--help` must not promise that the label exempts it.
        let help = std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                use clap::CommandFactory;
                let mut command = Cli::command();
                let pr = command.find_subcommand_mut("pr").expect("pr subcommand");
                let stacked_on = pr
                    .get_arguments()
                    .find(|argument| argument.get_id() == "stacked_on")
                    .expect("--stacked-on argument");
                stacked_on
                    .get_long_help()
                    .or_else(|| stacked_on.get_help())
                    .map(ToString::to_string)
                    .unwrap_or_default()
            })
            .expect("spawn help thread")
            .join()
            .expect("help thread");
        assert!(help.contains("stacked:<n>"), "{help}");
        assert!(!help.contains("never holds other pull requests"), "{help}");
        assert!(help.contains("repair-lane marker only"), "{help}");
        assert!(help.contains("like any other open pull request"), "{help}");
    }

    #[test]
    fn body_is_accepted_by_pr_next_to_body_append() {
        let pr = Cli::try_parse_from([
            "shipyard",
            "pr",
            "--body",
            "@PR-BODY.md",
            "--body-append",
            "Proxy: 3 of 9",
        ])
        .expect("pr parses");
        assert!(matches!(
            pr.command,
            Command::Pr { body: Some(ref body), body_append: Some(ref text), .. }
                if body == "@PR-BODY.md" && text == "Proxy: 3 of 9"
        ));
    }

    #[test]
    fn body_append_is_accepted_by_pr_and_ship() {
        let pr = Cli::try_parse_from(["shipyard", "pr", "--body-append", "Proxy: 3 of 9"])
            .expect("pr parses");
        assert!(matches!(
            pr.command,
            Command::Pr { body_append: Some(ref text), .. } if text == "Proxy: 3 of 9"
        ));
        let ship =
            Cli::try_parse_from(["shipyard", "ship", "--pr", "5", "--body-append", "@note.md"])
                .expect("ship parses");
        assert!(matches!(
            ship.command,
            Command::Ship { body_append: Some(ref text), .. } if text == "@note.md"
        ));
    }

    #[test]
    fn queue_observer_rejects_zero_max_polls() {
        assert!(
            Cli::try_parse_from(["shipyard", "queue-observe", "--follow", "--max-polls", "0",])
                .is_err()
        );
        assert!(
            Cli::try_parse_from(["shipyard", "queue-observe", "--follow", "--max-polls", "1",])
                .is_ok()
        );
    }

    #[test]
    fn queue_digest_defaults_to_fifteen_minute_freshness() {
        let cli = Cli::try_parse_from(["shipyard", "queue-digest"]).expect("queue digest parses");
        assert!(matches!(
            cli.command,
            Command::QueueDigest {
                stale_after_seconds: 900
            }
        ));
        let cli = Cli::try_parse_from(["shipyard", "queue-digest", "--stale-after-seconds", "30"])
            .expect("queue digest custom freshness");
        assert!(matches!(
            cli.command,
            Command::QueueDigest {
                stale_after_seconds: 30
            }
        ));
    }

    #[test]
    fn reuse_records_takes_a_target_and_defaults_the_base_to_origin_main() {
        let cli = Cli::try_parse_from(["shipyard", "reuse", "records", "--target", "mac"])
            .expect("records");
        let Command::Reuse { command } = cli.command else {
            panic!("expected reuse");
        };
        let super::ReuseCommand::Records(args) = *command else {
            panic!("expected records");
        };
        assert_eq!(
            (args.target.as_str(), args.base.as_str()),
            ("mac", "origin/main")
        );
        assert_eq!((args.sha.as_deref(), args.repo.as_deref()), (None, None));
        let cli = Cli::try_parse_from([
            "shipyard", "reuse", "records", "--target", "mac", "--sha", "abc", "--repo", "o/r",
        ])
        .expect("records with sha and repo");
        let Command::Reuse { command } = cli.command else {
            panic!("expected reuse");
        };
        let super::ReuseCommand::Records(args) = *command else {
            panic!("expected records");
        };
        assert_eq!(
            (args.sha.as_deref(), args.repo.as_deref()),
            (Some("abc"), Some("o/r"))
        );
        assert!(Cli::try_parse_from(["shipyard", "reuse", "records"]).is_err());
    }

    #[test]
    fn reuse_rederive_names_one_exact_run_and_the_sweep_is_capped() {
        let cli = Cli::try_parse_from([
            "shipyard", "reuse", "rederive", "--pr", "7", "--target", "mac", "--head", "abc",
        ])
        .expect("rederive");
        let Command::Reuse { command } = cli.command else {
            panic!("expected reuse");
        };
        let super::ReuseCommand::Rederive(args) = *command else {
            panic!("expected rederive");
        };
        assert_eq!(
            (args.pr, args.target.as_str(), args.head.as_str()),
            (7, "mac", "abc")
        );
        assert!(
            Cli::try_parse_from([
                "shipyard", "reuse", "rederive", "--pr", "7", "--target", "mac"
            ])
            .is_err(),
            "the exact head is required"
        );
        let cli = Cli::try_parse_from(["shipyard", "reuse", "rederive-sweep"]).expect("sweep");
        let Command::Reuse { command } = cli.command else {
            panic!("expected reuse");
        };
        assert!(matches!(*command, super::ReuseCommand::RederiveSweep(ref a) if a.cap == 8));
    }

    #[test]
    fn reuse_trip_is_a_dry_run_unless_applied_and_requires_a_reason() {
        let parse = |extra: &[&str]| {
            let mut argv = vec!["shipyard", "reuse", "trip", "--variable", "PULP_REUSE_LIVE"];
            argv.extend_from_slice(extra);
            Cli::try_parse_from(argv)
        };
        let cli = parse(&["--reason", "sampled re-run failed"]).expect("trip");
        let Command::Reuse { command } = cli.command else {
            panic!("expected reuse");
        };
        let super::ReuseCommand::Trip(args) = *command else {
            panic!("expected trip");
        };
        assert!(!args.apply, "a trip sends nothing unless --apply is given");
        assert_eq!(args.variable, "PULP_REUSE_LIVE");
        assert!(parse(&[]).is_err(), "a trip must say why");
        let cli = parse(&["--reason", "r", "--apply"]).expect("applied trip");
        assert!(
            matches!(cli.command, Command::Reuse { command } if matches!(*command, super::ReuseCommand::Trip(ref a) if a.apply))
        );
        assert!(
            Cli::try_parse_from(["shipyard", "reuse", "switch"]).is_err(),
            "the variable is named, never defaulted"
        );
    }

    #[test]
    fn changed_surface_trial_status_requires_explicit_exact_identity() {
        let cli = Cli::try_parse_from([
            "shipyard",
            "changed-surface-trial-status",
            "--repo",
            "owner/repo",
            "--pr",
            "42",
            "--target",
            "mac",
            "--head",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ])
        .expect("trial status command");
        assert!(matches!(
            cli.command,
            Command::ChangedSurfaceTrialStatus {
                repository,
                pull_request: 42,
                target,
                head_sha,
            } if repository == "owner/repo"
                && target == "mac"
                && head_sha == "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        ));
        assert!(
            Cli::try_parse_from([
                "shipyard",
                "changed-surface-trial-status",
                "--repo",
                "owner/repo",
                "--pr",
                "42",
                "--target",
                "mac",
            ])
            .is_err()
        );
    }

    #[test]
    fn parallel_proof_canary_defaults_to_plan_and_apply_is_explicit() {
        let planned = Cli::try_parse_from([
            "shipyard",
            "parallel-proof-canary",
            "--request",
            "/private/canary.json",
        ])
        .expect("parallel-proof canary plan");
        assert!(matches!(
            planned.command,
            Command::ParallelProofCanary { request: Some(request), apply: false, status: None, cancel: None }
                if request == Path::new("/private/canary.json")
        ));
        let applied = Cli::try_parse_from([
            "shipyard",
            "parallel-proof-canary",
            "--request",
            "/private/canary.json",
            "--apply",
        ])
        .expect("parallel-proof canary apply");
        assert!(matches!(
            applied.command,
            Command::ParallelProofCanary { apply: true, .. }
        ));
        assert!(Cli::try_parse_from(["shipyard", "parallel-proof-canary"]).is_err());
        let status =
            Cli::try_parse_from(["shipyard", "parallel-proof-canary", "--status", "job-1"])
                .expect("status without request");
        assert!(
            matches!(status.command, Command::ParallelProofCanary { status: Some(job), .. } if job == "job-1")
        );
    }

    #[test]
    fn local_linux_lease_defaults_to_trusted_merge_group_context() {
        let cli = Cli::try_parse_from(["shipyard", "runner", "local-linux-lease"])
            .expect("default local Linux lease command");
        let Command::Runner {
            command: RunnerCommand::LocalLinuxLease { context, lane, .. },
        } = cli.command
        else {
            panic!("expected local Linux lease command");
        };
        assert_eq!(context, "merge_group");
        assert_eq!(lane, "linux");
    }

    #[test]
    fn recovery_worker_is_dry_run_once_by_default_and_bounds_mode_flags() {
        let cli = Cli::try_parse_from(["shipyard", "runner", "recovery-worker"])
            .expect("default recovery worker command");
        let Command::Runner {
            command: RunnerCommand::RecoveryWorker { once, drain, apply },
        } = cli.command
        else {
            panic!("expected recovery worker command");
        };
        assert!(!once);
        assert!(!drain);
        assert!(!apply);
        assert!(
            Cli::try_parse_from(["shipyard", "runner", "recovery-worker", "--once", "--drain",])
                .is_err()
        );
    }

    #[test]
    fn zero_job_recovery_is_explicit_and_dry_run_by_default() {
        let cli = Cli::try_parse_from([
            "shipyard",
            "runner",
            "zero-job-recover",
            "--pr",
            "7882",
            "--source-run-id",
            "33439971439",
        ])
        .expect("bounded zero-job recovery");
        let Command::Runner {
            command:
                RunnerCommand::ZeroJobRecover {
                    repo,
                    pr,
                    source_run_id,
                    min_age_minutes,
                    apply,
                },
        } = cli.command
        else {
            panic!("expected zero-job recovery command");
        };
        assert_eq!(repo, "Generous-Corp/pulp");
        assert_eq!(pr, 7882);
        assert_eq!(source_run_id, 33_439_971_439);
        assert_eq!(min_age_minutes, 45);
        assert!(!apply);
    }

    #[test]
    fn pr_refuses_missing_patches_only_when_requested() {
        for (args, expected) in [
            (vec!["shipyard", "pr"], false),
            (vec!["shipyard", "pr", "--refuse-no-patch"], true),
        ] {
            let cli = Cli::try_parse_from(args).expect("parse PR options");
            assert!(matches!(
                cli.command,
                Command::Pr { refuse_no_patch, .. } if refuse_no_patch == expected
            ));
        }
    }

    /// Arming must be the DEFAULT on every route into `ship`, and `--no-arm`
    /// must be the only thing that turns it off. This asserts the RESOLVED
    /// value that reaches `ShipCommandArgs`, not merely that clap saw the
    /// flag: a regression here is silent, and pull requests simply stop being
    /// armed and sit unqueued again.
    #[test]
    fn arming_is_on_by_default_and_only_no_arm_disables_it() {
        for (argv, expected) in [
            (vec!["shipyard", "pr"], Some(super::ArmRequest::Default)),
            (
                vec!["shipyard", "pr", "--no-arm"],
                Some(super::ArmRequest::Off),
            ),
            (
                vec!["shipyard", "pr", "--arm"],
                Some(super::ArmRequest::Default),
            ),
            (vec!["shipyard", "ship"], Some(super::ArmRequest::Default)),
            (
                vec!["shipyard", "ship", "--no-arm"],
                Some(super::ArmRequest::Off),
            ),
            (
                vec!["shipyard", "ship", "--arm"],
                Some(super::ArmRequest::Default),
            ),
        ] {
            let cli = Cli::try_parse_from(argv.clone()).expect("parses");
            assert_eq!(cli.command.arm_auto_merge(), expected, "{argv:?}");
        }
    }

    /// A steward handoff is authority to enqueue, so `pr --no-arm` refuses
    /// the flags that would write one.
    #[test]
    fn no_arm_conflicts_with_a_steward_handoff() {
        assert!(super::ArmRequest::Off.leaves_unarmed());
        assert!(!super::ArmRequest::Default.leaves_unarmed());
        for flag in ["--workstream-id", "--context-url"] {
            let error = Cli::try_parse_from(["shipyard", "pr", "--no-arm", flag, "x"])
                .expect_err("--no-arm conflicts with a handoff flag");
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{flag}"
            );
        }
    }

    /// A command that never opens or adopts a pull request has no opinion, so
    /// the resolver must not claim one.
    #[test]
    fn a_command_that_owns_no_pull_request_resolves_no_arm_opinion() {
        let cli = Cli::try_parse_from(["shipyard", "status"]).expect("parses");
        assert_eq!(cli.command.arm_auto_merge(), None);
    }

    #[test]
    fn owner_register_after_create_needs_the_pull_request_and_repo() {
        assert!(Cli::try_parse_from(["shipyard", "owner", "register", "--after-create"]).is_err());
        assert!(
            Cli::try_parse_from([
                "shipyard",
                "owner",
                "register",
                "--pr",
                "7",
                "--after-create"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "shipyard",
                "owner",
                "register",
                "--pr",
                "7",
                "--repo",
                "o/r",
                "--after-create",
            ])
            .is_ok()
        );
    }

    /// The steward backstop is opt-in: its absence is the default and
    /// `--arm-unqueued` is what turns it on.
    #[test]
    fn the_steward_backstop_is_opt_in() {
        for (argv, expected) in [
            (vec!["shipyard", "runner", "steward"], false),
            (
                vec!["shipyard", "runner", "steward", "--arm-unqueued"],
                true,
            ),
        ] {
            let cli = Cli::try_parse_from(argv.clone()).expect("parses");
            let Command::Runner { command } = cli.command else {
                panic!("expected runner command for {argv:?}");
            };
            let RunnerCommand::Steward { arm_unqueued, .. } = command else {
                panic!("expected steward subcommand for {argv:?}");
            };
            assert_eq!(arm_unqueued, expected, "{argv:?}");
        }
    }

    /// One rerun per head and check is the ceiling: the flag refuses more.
    #[test]
    fn the_transient_rerun_budget_flag_refuses_more_than_one() {
        let parse = |value: &str| {
            Cli::try_parse_from([
                "shipyard",
                "runner",
                "steward",
                "--max-transient-reruns",
                value,
            ])
        };
        assert!(parse("0").is_ok());
        assert!(parse("1").is_ok());
        assert!(parse("2").is_err());
    }
}
