//! The push claim fence: refuse a push to a pull-request branch while another
//! session holds a live `repair-claim:` on that pull request.
//!
//! This is coordination, not security. Every claim comment posts as the same
//! App, so an owner is only a name, and `git push --no-verify` skips the hook
//! that calls this. The fence therefore fails open, loudly, when GitHub cannot
//! be read within its deadline: refusing every repair push during a GitHub
//! incident would buy no protection. Ordinary pushes opt in with
//! `SHIPYARD_CLAIM_FENCE=on`. Repair lanes always read claims and fail closed
//! when those reads fail. See `docs/claim-fence.md`.
//!
//! One check runs without the switch: a repair lane (an owner whose signer is
//! in [`REPAIR_LANE_SIGNERS`]) never claims or pushes a pull request carrying a
//! fleet hold label ([`crate::merge_steward::excluded_admission_label`]:
//! `owner-decision`, `superseded`, `PARKED/*` and the
//! [`crate::pr_watch::flags::HOLD_LABELS`]), and it fails closed when the
//! labels cannot be read. A deliberate hold is a hard hold under the autonomy
//! contract, not claim coordination; Generous-Corp/pulp#13127 (2026-11-30) was
//! a held security fix the repair lane pushed over.
//!
//! A repair lane's claim binds only other repair lanes. A pusher that is not
//! a repair lane (the pull request's owner, a human) passes it with a note:
//! a repair lane helps a pull request and never outranks its owner, who was
//! otherwise locked out of their own pull request until the claim expired
//! (Generous-Corp/pulp#13127 and #13146, 2026-11-30). Any other claim still
//! binds every pusher.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::work_claim::{ClaimProof, HeldClaim, held_claims_in_records};

/// The opt-in switch for pushes that do not identify as repair lanes.
pub(crate) const SWITCH_ENV: &str = "SHIPYARD_CLAIM_FENCE";
/// The claim owner this session wrote in its own `repair-claim:`.
pub(crate) const OWNER_ENV: &str = "SHIPYARD_CLAIM_OWNER";
/// How long to wait before the one retry of a failed read.
pub(crate) const RETRY_DELAY: Duration = Duration::from_secs(2);
/// The whole check, every read and the retry included, ends by then.
pub(crate) const DEADLINE: Duration = Duration::from_secs(15);
/// A claim whose time is unreadable ends this long after it was posted.
pub(crate) const UNREADABLE_TIME_LIFETIME_HOURS: i64 = 4;
/// After this instant, an exported owner name does not prove a legacy claim.
pub(crate) const CLAIM_NAME_CUTOFF: &str = "2027-01-11T00:00:00Z";

/// The same record shape `shipyard advance` reads comments in.
const COMMENT_RECORD_JQ: &str = ".[] | {id: .id, type: .user.type, login: .user.login, association: .author_association, at: .created_at, edited: (.updated_at != .created_at), body: .body}";

/// A GitHub read scoped to a repository: `(repo, gh argv, timeout)`.
pub(crate) type Read<'a> = &'a dyn Fn(&str, &[String], Duration) -> Result<String, String>;
/// A GitHub write scoped to a repository: `(repo, gh argv)`.
pub(crate) type Write<'a> = &'a dyn Fn(&str, &[String]) -> Result<String, String>;

/// Everything the fence reads from outside.
pub(crate) struct FenceIo<'a> {
    pub(crate) read: Read<'a>,
    pub(crate) sleep: &'a dyn Fn(Duration),
    /// Time spent since the check started.
    pub(crate) elapsed: &'a dyn Fn() -> Duration,
    pub(crate) now: DateTime<Utc>,
}

/// Who is pushing, and whether the fence is on.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct FenceEnv {
    /// `SHIPYARD_CLAIM_OWNER`, when set.
    pub(crate) owner: Option<String>,
    /// `SHIPYARD_CLAIM_FENCE=on`.
    pub(crate) enabled: bool,
    /// The claims `shipyard claim post` recorded in this worktree's own git
    /// config. Each exempts exactly one claim comment.
    pub(crate) records: Vec<ClaimRecord>,
    /// Digests of proof files held by this worktree.
    pub(crate) proofs: Vec<ClaimProofRecord>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ClaimProofRecord {
    pub(crate) repo: String,
    pub(crate) pr: u64,
    pub(crate) digest: String,
}

/// The signers fleet-pass runs the repair and operator passes as
/// (`SHIPYARD_CLAIM_OWNER` is `<signer>/<tag>`). A pusher or claimer whose
/// owner names one of them is a repair lane, which a hold label stops.
pub(crate) const REPAIR_LANE_SIGNERS: [&str; 2] = ["repair-lane", "drain-operator"];

/// Whether `owner` (`<signer>` or `<signer>/<tag>`) is a repair lane.
pub(crate) fn is_repair_lane(owner: &str) -> bool {
    let signer = owner.split('/').next().unwrap_or_default().trim();
    REPAIR_LANE_SIGNERS
        .iter()
        .any(|lane| signer.eq_ignore_ascii_case(lane))
}

/// The longest claim `shipyard claim post` writes.
pub(crate) const MAX_POST_HOURS: i64 = 24;

/// What `shipyard claim post` remembers about the claim it posted, in the
/// worktree-scoped git config entry [`ClaimRecord::key`]:
/// `<owner> <until> <comment-id>`.
///
/// It names one comment, so it matches one claim: the one this worktree's
/// session posted. Another session that claims under the same owner name
/// posts another comment, which the record does not match.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ClaimRecord {
    /// `OWNER/REPO`, lowercase.
    pub(crate) repo: String,
    pub(crate) pr: u64,
    pub(crate) owner: String,
    pub(crate) until: String,
    pub(crate) comment_id: u64,
}

/// The config name prefix every record shares; `--get-regexp` reads them.
pub(crate) const RECORD_KEY_PATTERN: &str = r"^shipyard\.claim\..*\.record$";

impl ClaimRecord {
    /// `shipyard.claim.<owner>/<repo>#<pr>.record`. Git splits a name at its
    /// first and last dot, so the subsection is `claim.<owner>/<repo>#<pr>`
    /// and a repository name with dots still reads back. Subsections are
    /// case-sensitive, so the slug is lowercase.
    pub(crate) fn key(repo: &str, pr: u64) -> String {
        format!("shipyard.claim.{}#{pr}.record", repo.to_ascii_lowercase())
    }

    pub(crate) fn value(&self) -> String {
        format!("{} {} {}", self.owner, self.until, self.comment_id)
    }

    /// Read one `<key> <value>` line of `git config --get-regexp` output.
    pub(crate) fn parse(line: &str) -> Option<Self> {
        let (key, value) = line.trim().split_once(char::is_whitespace)?;
        let slug = key
            .strip_prefix("shipyard.claim.")?
            .strip_suffix(".record")?;
        let (repo, pr) = slug.rsplit_once('#')?;
        let mut fields = value.split_whitespace();
        let record = Self {
            repo: repo.to_ascii_lowercase(),
            pr: pr.parse().ok()?,
            owner: fields.next()?.to_owned(),
            until: fields.next()?.to_owned(),
            comment_id: fields.next()?.parse().ok()?,
        };
        fields.next().is_none().then_some(record)
    }

    /// Whether this record names `claim` on `repo#pr`: the same pull
    /// request, owner and comment.
    fn names(&self, repo: &str, pr: u64, claim: &HeldClaim) -> bool {
        self.repo == repo.to_ascii_lowercase()
            && self.pr == pr
            && self.owner == claim.owner
            && self.comment_id == claim.comment_id
    }
}

impl ClaimProofRecord {
    fn matches(&self, repo: &str, pr: u64, digest: &str) -> bool {
        self.repo.eq_ignore_ascii_case(repo) && self.pr == pr && self.digest == digest
    }
}

impl FenceEnv {
    /// Whether this session pushes as a repair lane ([`is_repair_lane`]).
    pub(crate) fn repair_lane(&self) -> bool {
        self.owner.as_deref().is_some_and(is_repair_lane)
    }

    /// Whether this pusher ranks as a repair lane against another repair
    /// lane's claim: its owner names a repair signer, or this worktree
    /// recorded a claim under one (a lane that posted with `claim post` but
    /// did not export [`OWNER_ENV`] still yields to another lane's claim).
    /// Every other pusher outranks a repair-lane claim; see [`judge`].
    fn ranks_as_repair_lane(&self) -> bool {
        self.repair_lane()
            || self
                .records
                .iter()
                .any(|record| is_repair_lane(&record.owner))
    }

    pub(crate) fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Self {
        let owner = env(OWNER_ENV)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let enabled = env(SWITCH_ENV).is_some_and(|value| value.trim().eq_ignore_ascii_case("on"));
        Self {
            owner,
            enabled,
            records: Vec::new(),
            proofs: Vec::new(),
        }
    }
}

/// The fence's answer for one push.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Fence {
    /// No foreign live claim on any pushed branch's open pull request.
    Allow,
    /// The fence is off (the default).
    Disabled,
    /// A foreign live claim: the text says whose and how to proceed.
    Refuse(String),
    /// GitHub could not be read in time; the push goes ahead.
    FailOpen(String),
}

impl Fence {
    /// The line to print on stderr, if any.
    pub(crate) fn message(&self) -> Option<String> {
        match self {
            Self::Allow | Self::Disabled => None,
            Self::Refuse(text) => Some(text.clone()),
            Self::FailOpen(reason) => Some(format!(
                "claim-fence: could not read claims ({reason}); pushing without the check"
            )),
        }
    }
}

/// A check's answer and the warnings it raised on the way.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Outcome {
    pub(crate) fence: Fence,
    pub(crate) notes: Vec<String>,
}

/// Judge a push of `branches` to `repo`.
pub(crate) fn check_push(
    io: &FenceIo<'_>,
    env: &FenceEnv,
    repo: &str,
    branches: &[String],
) -> Outcome {
    check_push_with_proofs(io, env, repo, branches, &|_, _| Vec::new())
}

pub(crate) fn check_push_with_proofs(
    io: &FenceIo<'_>,
    env: &FenceEnv,
    repo: &str,
    branches: &[String],
    read_claim_proofs: &dyn Fn(&str, u64) -> Vec<ClaimProofRecord>,
) -> Outcome {
    let mut notes = Vec::new();
    if env.repair_lane()
        && let Some(refusal) = hold_refusal(io, env, repo, branches)
    {
        return Outcome {
            fence: Fence::Refuse(refusal),
            notes,
        };
    }
    if !env.enabled && !env.repair_lane() {
        return Outcome {
            fence: Fence::Disabled,
            notes,
        };
    }
    let fence = match judge(io, env, repo, branches, read_claim_proofs, &mut notes) {
        Fence::FailOpen(reason) if env.repair_lane() => Fence::Refuse(format!(
            "claim-fence: cannot verify live repair claims ({reason}); repair push refused"
        )),
        other => other,
    };
    Outcome { fence, notes }
}

/// A repair lane's push to a held pull request: the refusal text, or `None`
/// when no pushed branch's open pull request carries a hold label. Read right
/// before the push, so a label added after the lane claimed the pull request
/// still stops it. Fails closed: a repair push waits for a readable GitHub
/// rather than risk a held pull request.
fn hold_refusal(
    io: &FenceIo<'_>,
    env: &FenceEnv,
    repo: &str,
    branches: &[String],
) -> Option<String> {
    let owner = env.owner.as_deref().unwrap_or_default();
    for branch in branches {
        let prs = match open_prs(io, repo, branch) {
            Ok(prs) => prs,
            Err(reason) => return Some(unreadable_hold(repo, branch, owner, &reason)),
        };
        for pr in prs {
            match hold_label_on(io, repo, pr) {
                Ok(Some(label)) => return Some(held_push_refusal(env, repo, branch, pr, &label)),
                Ok(None) => {}
                Err(reason) => return Some(unreadable_hold(repo, branch, owner, &reason)),
            }
        }
    }
    None
}

fn unreadable_hold(repo: &str, branch: &str, owner: &str, reason: &str) -> String {
    format!(
        "claim-fence: hold-label: refusing repair-lane push by {owner} to {repo} {branch}: \
         could not read whether its pull request carries a hold label ({reason}). A repair \
         lane does not push without that read; try again in a later pass."
    )
}

/// The refusal for a repair lane's push to `repo#pr`, which carries `label`.
/// The lane's claim is not released here (a hook posts nothing): the text
/// names how to release it, or it expires at its own time.
fn held_push_refusal(env: &FenceEnv, repo: &str, branch: &str, pr: u64, label: &str) -> String {
    let owner = env.owner.as_deref().unwrap_or_default();
    let release = if env
        .records
        .iter()
        .any(|record| record.repo == repo.to_ascii_lowercase() && record.pr == pr)
    {
        format!("run `shipyard claim release --repo {repo} --pr {pr}`")
    } else {
        format!("post `repair-claim-released: {owner}` on it, or let the claim expire")
    };
    format!(
        "claim-fence: hold-label: refusing repair-lane push by {owner} to {repo} {branch}: \
         pull request #{pr} carries `{label}`, a deliberate hold only its owner pushes to.\n\
         claim-fence: hold-label: do not push; release this lane's claim ({release}) with \
         the reason `{label}`, and take the next entry."
    )
}

/// A repair lane may not claim (`post`) or take (`take`) a claim on a pull
/// request with a fleet hold label, and does neither when the labels cannot
/// be read. Any other owner passes without a read.
fn refuse_held_claim(io: &FenceIo<'_>, repo: &str, pr: u64, owner: &str) -> Result<(), TakeError> {
    if !is_repair_lane(owner) {
        return Ok(());
    }
    match hold_label_on(io, repo, pr) {
        Ok(None) => Ok(()),
        Ok(Some(label)) => Err(TakeError(format!(
            "hold-label: {owner} cannot claim {repo}#{pr}: it carries `{label}`, a deliberate \
             hold only its owner pushes to. The repair lane leaves it alone."
        ))),
        Err(reason) => Err(TakeError(format!(
            "hold-label: {owner} cannot claim {repo}#{pr}: its labels could not be read \
             ({reason}); a repair lane does not claim without that read"
        ))),
    }
}

/// The first fleet hold label on `repo#pr`: the same set that denies
/// admission ([`crate::merge_steward::excluded_admission_label`]), so the
/// repair lane and the steward never disagree on what a hold is.
pub(crate) fn hold_label_on(
    io: &FenceIo<'_>,
    repo: &str,
    pr: u64,
) -> Result<Option<String>, String> {
    let raw = read_retry(
        io,
        repo,
        &[
            "api".to_owned(),
            format!("repos/{repo}/issues/{pr}/labels?per_page=100"),
            "--jq".to_owned(),
            ".[].name".to_owned(),
        ],
    )?;
    let labels: Vec<String> = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    Ok(crate::merge_steward::excluded_admission_label(&labels))
}

fn judge(
    io: &FenceIo<'_>,
    env: &FenceEnv,
    repo: &str,
    branches: &[String],
    read_claim_proofs: &dyn Fn(&str, u64) -> Vec<ClaimProofRecord>,
    notes: &mut Vec<String>,
) -> Fence {
    let lifetime = chrono::Duration::hours(UNREADABLE_TIME_LIFETIME_HOURS);
    // Noted only when the whole push is allowed.
    let mut superseded = Vec::new();
    // Pull requests whose claims were decided, for the optional diagnostics.
    let mut examined: Vec<(String, u64)> = Vec::new();
    for branch in branches {
        let prs = match open_prs(io, repo, branch) {
            Ok(prs) => prs,
            Err(reason) => return Fence::FailOpen(reason),
        };
        for pr in prs {
            let proofs = read_claim_proofs(repo, pr);
            let comments = match read_comments(io, repo, pr) {
                Ok(comments) => comments,
                Err(reason) => return Fence::FailOpen(reason),
            };
            let held = held_claims_in_records(&comments);
            for claim in held
                .iter()
                .filter(|claim| crate::work_claim::claim_expiry(&claim.until).is_none())
            {
                notes.push(match claim.expires(Some(lifetime)) {
                    Some(end) => format!(
                        "claim-fence: comment {} claims for {} with an unreadable time `{}`; it counts until {} ({UNREADABLE_TIME_LIFETIME_HOURS}h after it was posted)",
                        claim.comment_id, claim.owner, claim.until, end.to_rfc3339()
                    ),
                    None => format!(
                        "claim-fence: comment {} claims for {} with an unreadable time `{}` and no readable post time; it counts as live",
                        claim.comment_id, claim.owner, claim.until
                    ),
                });
            }
            let live: Vec<&HeldClaim> = held
                .iter()
                .filter(|claim| claim.live_at(io.now, Some(lifetime)))
                .collect();
            if !live.is_empty() {
                examined.push((repo.to_owned(), pr));
            }
            for record in env
                .records
                .iter()
                .filter(|record| record.repo == repo.to_ascii_lowercase() && record.pr == pr)
            {
                if !live.iter().any(|claim| record.names(repo, pr, claim)) {
                    notes.push(format!(
                        "claim-fence: this worktree's claim record for {repo}#{pr} names comment {} by {}, \
                         which is not a live claim (expired, released, taken, or claimed again); it counts \
                         for nothing. `shipyard claim release --repo {repo} --pr {pr}` drops the record and \
                         posts a release only while that comment still holds the claim.",
                        record.comment_id, record.owner
                    ));
                }
            }
            let foreign = live
                .iter()
                .filter(|claim| !claim_is_owned(env, &proofs, repo, pr, claim, io.now, notes));
            // A repair lane helps a pull request and never outranks its
            // owner: a repair-lane claim binds only another repair lane.
            // Every other foreign claim binds every pusher.
            for claim in foreign {
                if is_repair_lane(&claim.owner) && !env.ranks_as_repair_lane() {
                    superseded.push(superseded_note(env, repo, pr, claim));
                } else {
                    return Fence::Refuse(refusal(repo, branch, pr, claim));
                }
            }
        }
    }
    notes.append(&mut superseded);
    // Optional diagnostics come last, from what is left of the deadline: they
    // never spend the time a later ref's claim check needs, and a failed read
    // here changes nothing.
    for (repo, pr) in examined {
        if let Some(metadata) = head_commit_identity(io, &repo, pr) {
            notes.push(format!(
                "claim-fence: metadata of the head commit {repo}#{pr} has on GitHub now, before this push lands (a trailer the committing session wrote, not proof of who pushed): {metadata}"
            ));
        }
    }
    Fence::Allow
}

fn claim_is_owned(
    env: &FenceEnv,
    proofs: &[ClaimProofRecord],
    repo: &str,
    pr: u64,
    claim: &HeldClaim,
    now: chrono::DateTime<Utc>,
    notes: &mut Vec<String>,
) -> bool {
    let record = env
        .records
        .iter()
        .find(|record| record.names(repo, pr, claim));
    match &claim.proof {
        ClaimProof::Digest(digest) => {
            let owned = env
                .proofs
                .iter()
                .chain(proofs)
                .any(|proof| proof.matches(repo, pr, digest));
            if record.is_some() && !owned {
                notes.push(format!(
                    "claim-fence: this worktree has no matching proof for {repo}#{pr} comment {}",
                    claim.comment_id
                ));
            }
            owned
        }
        ClaimProof::Invalid => false,
        ClaimProof::Missing => {
            if record.is_some() {
                return true;
            }
            if env.owner.as_deref() == Some(claim.owner.as_str())
                && (now < claim_name_cutoff() || is_repair_lane(&claim.owner))
            {
                if now < claim_name_cutoff() {
                    notes.push(
                        "claim-fence: this claim should be posted with `shipyard claim post`"
                            .to_owned(),
                    );
                }
                return true;
            }
            false
        }
    }
}

fn claim_name_cutoff() -> chrono::DateTime<Utc> {
    chrono::DateTime::parse_from_rfc3339(CLAIM_NAME_CUTOFF)
        .expect("valid claim name cutoff")
        .with_timezone(&Utc)
}

fn head_commit_identity(io: &FenceIo<'_>, repo: &str, pr: u64) -> Option<String> {
    let head = read_retry(
        io,
        repo,
        &[
            "api".to_owned(),
            format!("repos/{repo}/pulls/{pr}"),
            "--jq".to_owned(),
            ".head.sha".to_owned(),
        ],
    )
    .ok()?;
    let sha = head.trim();
    if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let message = read_retry(
        io,
        repo,
        &[
            "api".to_owned(),
            format!("repos/{repo}/commits/{sha}"),
            "--jq".to_owned(),
            ".commit.message".to_owned(),
        ],
    )
    .ok()?;
    commit_trailer_identity(&message)
}

/// The `Agent-Identity` trailer of a commit message: one `Key: value` line in
/// the message's final paragraph (a paragraph made only of trailers), whose
/// value is the canonical `agent= session= host= provider=` form. A matching
/// line in the subject or body, a second trailer, or a malformed value is
/// not an identity.
pub(crate) fn commit_trailer_identity(message: &str) -> Option<String> {
    let message = message.trim_end();
    let last = message.rsplit("\n\n").next()?;
    // A message with no blank line is only a subject: it has no trailers.
    if last.len() == message.len() {
        return None;
    }
    let mut found = None;
    for line in last.lines() {
        let (key, value) = line.split_once(": ")?;
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return None;
        }
        if key.eq_ignore_ascii_case("Agent-Identity") {
            if found.is_some() {
                return None;
            }
            found = Some(value);
        }
    }
    let value = found?;
    crate::work_claim::parse_identity_fields(value)?;
    Some(format!("Agent-Identity: {value}"))
}

/// The note for a push that goes ahead over a repair lane's live claim. The
/// fence posts nothing for the lane: it runs before the push lands, and a
/// release by name could end another session's claim under the same name.
///
/// The pusher is never checked to be the owner, only not to be a repair lane.
/// With [`OWNER_ENV`] unset, the note also warns a repair lane that lost its
/// owner export: before, its own claim refused it, which is how a missing
/// export was noticed; now it would pass every lane's claim.
fn superseded_note(env: &FenceEnv, repo: &str, pr: u64, claim: &HeldClaim) -> String {
    let mut note = format!(
        "claim-fence: a pusher that is not a repair lane supersedes repair-lane claim {owner} \
         on {repo}#{pr} until {until} (comment {id}): a repair lane never outranks a pull \
         request's owner, so the push goes ahead. The claim stays until the lane releases it \
         or it expires; the lane's next push must start from the moved head.",
        owner = claim.owner,
        until = claim.until,
        id = claim.comment_id,
    );
    if env.owner.is_none() {
        note.push_str("\nclaim-fence: ");
        note.push_str(OWNER_ENV);
        note.push_str(
            " is unset. If you are a repair lane, your owner export is missing: do not push.",
        );
    }
    note
}

/// When a claim ends, in words: an unreadable time counts from its comment.
fn claim_end(claim: &HeldClaim) -> String {
    let lifetime = chrono::Duration::hours(UNREADABLE_TIME_LIFETIME_HOURS);
    claim.expires(Some(lifetime)).map_or_else(
        || "the holder corrects its unreadable time".to_owned(),
        claim_time,
    )
}

/// No override is named here: a refusal points only at the take.
fn refusal(repo: &str, branch: &str, pr: u64, claim: &HeldClaim) -> String {
    let identity = claim.identity.as_ref().map_or_else(String::new, |id| {
        format!(
            " claimant marker (text on the comment; unverified, GitHub timestamps cannot rule out an edit in the second it was posted) agent={} session={} host={} provider={}",
            id.agent, id.session, id.host, id.provider
        )
    });
    format!(
        "claim-fence: refusing push to {repo} {branch}: pull request #{pr} has a live \
         repair claim by {owner} until {until} (comment {id}).{identity}\n\
         claim-fence: comment on the pull request and wait for the holder; or push again after \
         {ends}; if the holder is gone, take it over with `shipyard claim take --repo {repo} \
         --pr {pr} --from {owner} --reason \"...\"`, then push again (owner names can collide).",
        owner = claim.owner,
        until = claim.until,
        ends = claim_end(claim),
        id = claim.comment_id,
        identity = identity,
    )
}

/// One read, retried once after [`RETRY_DELAY`] when it fails, all inside
/// what is left of [`DEADLINE`].
fn read_retry(io: &FenceIo<'_>, repo: &str, args: &[String]) -> Result<String, String> {
    let remaining = || DEADLINE.saturating_sub((io.elapsed)());
    let out_of_time = || format!("the check passed its {}s deadline", DEADLINE.as_secs());
    if remaining().is_zero() {
        return Err(out_of_time());
    }
    let first = match (io.read)(repo, args, remaining()) {
        Ok(out) => return Ok(out),
        Err(error) => error,
    };
    if remaining() <= RETRY_DELAY {
        return Err(format!("{first} (no time left to retry)"));
    }
    (io.sleep)(RETRY_DELAY);
    if remaining().is_zero() {
        return Err(out_of_time());
    }
    (io.read)(repo, args, remaining()).map_err(|error| format!("{error} (after one retry)"))
}

pub(crate) fn open_prs(io: &FenceIo<'_>, repo: &str, branch: &str) -> Result<Vec<u64>, String> {
    let owner = repo.split('/').next().unwrap_or_default();
    let path = format!(
        "repos/{repo}/pulls?state=open&head={}",
        query_escape(&format!("{owner}:{branch}"))
    );
    let raw = read_retry(
        io,
        repo,
        &[
            "api".to_owned(),
            path,
            "--jq".to_owned(),
            ".[].number".to_owned(),
        ],
    )?;
    raw.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            line.trim()
                .parse::<u64>()
                .map_err(|_| format!("unexpected pull request number {line:?}"))
        })
        .collect()
}

fn read_comments(io: &FenceIo<'_>, repo: &str, pr: u64) -> Result<Vec<Value>, String> {
    let raw = read_retry(
        io,
        repo,
        &[
            "api".to_owned(),
            "--paginate".to_owned(),
            format!("repos/{repo}/issues/{pr}/comments"),
            "--jq".to_owned(),
            COMMENT_RECORD_JQ.to_owned(),
        ],
    )?;
    raw.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line).map_err(|error| format!("malformed comment record: {error}"))
        })
        .collect()
}

/// Percent-encode a query value, keeping what GitHub's `head` filter reads
/// plainly (`owner:branch/with/slashes`).
fn query_escape(value: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~:/".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

/// The branches a pre-push hook's stdin names
/// (`<local ref> <local sha> <remote ref> <remote sha>` per line).
pub(crate) fn pushed_branches(stdin: &str) -> Vec<String> {
    let mut branches: Vec<String> = stdin
        .lines()
        .filter_map(|line| line.split_whitespace().nth(2))
        .filter_map(|remote_ref| remote_ref.strip_prefix("refs/heads/"))
        .map(str::to_owned)
        .collect();
    branches.sort();
    branches.dedup();
    branches
}

/// Why a take was not posted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TakeError(pub(crate) String);

/// Take `from`'s live claim on `repo#pr`: post
/// `repair-claim-taken: <owner> from <from> reason=<reason>` through `write`
/// and read the posted comment back from the response.
#[allow(clippy::too_many_arguments)]
pub(crate) fn take(
    io: &FenceIo<'_>,
    write: Write<'_>,
    env: &FenceEnv,
    repo: &str,
    pr: u64,
    from: &str,
    reason: &str,
    proof_digest: Option<&str>,
) -> Result<(ClaimRecord, String), TakeError> {
    let owner = env.owner.as_deref().ok_or_else(|| {
        TakeError(format!(
            "{OWNER_ENV} is unset: set it to the name the claim should pass to"
        ))
    })?;
    for (name, value) in [(OWNER_ENV, owner), ("--from", from)] {
        if !crate::owner_registry::safe_value(value) || value.len() > 64 {
            return Err(TakeError(format!(
                "{name} must be one plain token (letters, digits, ._:/@+-), at most 64 bytes"
            )));
        }
    }
    if owner == from {
        return Err(TakeError(format!("{from} is already you")));
    }
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    if reason.is_empty() {
        return Err(TakeError(
            "--reason must say why the claim is taken".to_owned(),
        ));
    }
    if reason.len() > 300 {
        return Err(TakeError("--reason is longer than 300 bytes".to_owned()));
    }
    refuse_held_claim(io, repo, pr, owner)?;
    let comments = read_comments(io, repo, pr).map_err(TakeError)?;
    let lifetime = chrono::Duration::hours(UNREADABLE_TIME_LIFETIME_HOURS);
    let live: Vec<HeldClaim> = held_claims_in_records(&comments)
        .into_iter()
        .filter(|claim| claim.live_at(io.now, Some(lifetime)))
        .collect();
    let taken = live.iter().find(|claim| claim.owner == from);
    if taken.is_none() {
        let held = if live.is_empty() {
            "none".to_owned()
        } else {
            live.iter()
                .map(|claim| claim.owner.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(TakeError(format!(
            "{from} holds no live claim on {repo}#{pr} (live: {held}); nothing to take"
        )));
    }
    let take_line = format!("repair-claim-taken: {owner} from {from} reason={reason}");
    let proof_line =
        proof_digest.map(|digest| format!("<!-- repair-claim-proof: sha256:{digest} -->"));
    let body = proof_line.as_ref().map_or_else(
        || take_line.clone(),
        |proof| format!("{take_line}\n{proof}"),
    );
    let expected = proof_line.as_deref().map_or_else(
        || vec![take_line.as_str()],
        |proof| vec![take_line.as_str(), proof],
    );
    let (comment_id, url) = post_comment(write, repo, pr, &body, &expected)?;
    let record = ClaimRecord {
        repo: repo.to_ascii_lowercase(),
        pr,
        owner: owner.to_owned(),
        until: taken.expect("checked above").until.clone(),
        comment_id,
    };
    Ok((record, format!("{take_line}\nposted: {url}")))
}

/// An owner id both claim checkers read the same way: Pulp's
/// `prepush_claim_check.py` reads `[A-Za-z0-9_.-]+(/[A-Za-z0-9_.-]+)?`, a
/// narrower grammar than this crate's, so a posted claim keeps to it.
pub(crate) fn claim_owner_ok(owner: &str) -> bool {
    let part = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    };
    owner.len() <= 64
        && match owner.split_once('/') {
            Some((left, right)) => part(left) && part(right),
            None => part(owner),
        }
}

/// `--until`: a time this crate's claim grammar reads, or a duration from
/// `now` (`90m`, `2h`, `1h30m`), at most [`MAX_POST_HOURS`] ahead.
pub(crate) fn parse_until(text: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
    let text = text.trim();
    let duration = {
        let (hours, rest) = match text.split_once('h') {
            Some((hours, rest)) => (hours.parse::<i64>().ok(), rest),
            None => (Some(0), text),
        };
        let minutes = match rest.strip_suffix('m') {
            Some(minutes) => minutes.parse::<i64>().ok(),
            None if rest.is_empty() => Some(0),
            None => None,
        };
        match (hours, minutes) {
            (Some(hours), Some(minutes)) if !text.is_empty() && !text.starts_with('m') => {
                Some(chrono::Duration::minutes(hours * 60 + minutes))
            }
            _ => None,
        }
    };
    let until = match duration {
        Some(duration) => now + duration,
        None => crate::work_claim::claim_expiry(text).ok_or_else(|| {
            format!("--until {text:?} is neither a UTC time (2026-11-27T22:00Z) nor a duration (90m, 2h, 1h30m)")
        })?,
    };
    if until <= now {
        return Err(format!("--until {text:?} is not in the future"));
    }
    if until > now + chrono::Duration::hours(MAX_POST_HOURS) {
        return Err(format!(
            "--until {text:?} is more than {MAX_POST_HOURS}h away; claim less and post again"
        ));
    }
    Ok(until)
}

/// The claim time in the one spelling both checkers read:
/// `YYYY-MM-DDTHH:MM:SSZ`, never `+00:00` (Pulp reads that as unreadable,
/// which it counts as live for ever).
pub(crate) fn claim_time(until: DateTime<Utc>) -> String {
    until.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Post `body` as a comment on `repo#pr` through `write` and check that the
/// posted body carries `line` (a guard may stamp the comment). Returns the
/// comment's id and URL.
pub(crate) fn post_line(
    write: Write<'_>,
    repo: &str,
    pr: u64,
    line: &str,
) -> Result<(u64, String), TakeError> {
    post_comment(write, repo, pr, line, &[line])
}

fn post_comment(
    write: Write<'_>,
    repo: &str,
    pr: u64,
    body: &str,
    lines: &[&str],
) -> Result<(u64, String), TakeError> {
    let response = write(
        repo,
        &[
            "api".to_owned(),
            format!("repos/{repo}/issues/{pr}/comments"),
            "--raw-field".to_owned(),
            format!("body={body}"),
        ],
    )
    .map_err(|error| TakeError(format!("posting failed: {error}")))?;
    let posted: Value = serde_json::from_str(response.trim())
        .map_err(|error| TakeError(format!("the comment's response was unreadable: {error}")))?;
    let posted_body = posted.get("body").and_then(Value::as_str).unwrap_or("");
    if !lines.iter().all(|line| {
        posted_body
            .lines()
            .any(|posted_line| posted_line.trim() == *line)
    }) {
        return Err(TakeError(
            "the posted comment is missing a requested line; check the pull request".to_owned(),
        ));
    }
    let id = posted
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| TakeError("the posted comment has no id".to_owned()))?;
    let url = posted
        .get("html_url")
        .and_then(Value::as_str)
        .unwrap_or("(no url)")
        .to_owned();
    Ok((id, url))
}

/// Post `repair-claim: <owner> until <time>` on `repo#pr` and return the
/// record that names it. Refused while another owner holds a live claim
/// there: that is what `shipyard claim take` is for.
#[cfg(test)]
pub(crate) fn post(
    io: &FenceIo<'_>,
    write: Write<'_>,
    repo: &str,
    pr: u64,
    owner: &str,
    until: DateTime<Utc>,
) -> Result<(ClaimRecord, String), TakeError> {
    post_with_proof(io, write, repo, pr, owner, until, None)
}

/// Post a claim, optionally carrying the local proof digest.
pub(crate) fn post_with_proof(
    io: &FenceIo<'_>,
    write: Write<'_>,
    repo: &str,
    pr: u64,
    owner: &str,
    until: DateTime<Utc>,
    // The new claim's digest, and the proofs this worktree already holds.
    proof: Option<(&str, &[ClaimProofRecord])>,
) -> Result<(ClaimRecord, String), TakeError> {
    if !claim_owner_ok(owner) {
        return Err(TakeError(
            "--owner must be `name` or `name/tag` of letters, digits and ._-, at most 64 bytes"
                .to_owned(),
        ));
    }
    refuse_held_claim(io, repo, pr, owner)?;
    let comments = read_comments(io, repo, pr).map_err(TakeError)?;
    let lifetime = chrono::Duration::hours(UNREADABLE_TIME_LIFETIME_HOURS);
    if let Some(other) = held_claims_in_records(&comments)
        .into_iter()
        .find(|claim| claim.live_at(io.now, Some(lifetime)) && claim.owner != owner)
    {
        return Err(TakeError(format!(
            "{owner} cannot claim {repo}#{pr}: {} holds it until {} (comment {}). \
             To take it over, run `shipyard claim take --repo {repo} --pr {pr} --from {} --reason \"...\"`.",
            other.owner, other.until, other.comment_id, other.owner
        )));
    }
    // The same name is not enough either: a new post would replace the proof
    // of the worktree that holds the claim.
    let held = proof.map_or(&[][..], |(_, held)| held);
    if let Some(other) = held_claims_in_records(&comments).into_iter().find(|claim| {
        claim.live_at(io.now, Some(lifetime))
            && match &claim.proof {
                ClaimProof::Missing => false,
                ClaimProof::Invalid => true,
                ClaimProof::Digest(digest) => {
                    !held.iter().any(|proof| proof.matches(repo, pr, digest))
                }
            }
    }) {
        return Err(TakeError(format!(
            "another worktree holds the claim {owner} on {repo}#{pr} until {} (comment {}). Push \
             from there, claim under another name after it ends, or take it over under another \
             name with `shipyard claim take --repo {repo} --pr {pr} --from {owner} --reason \"...\"`",
            other.until, other.comment_id
        )));
    }
    let until = claim_time(until);
    let line = format!("repair-claim: {owner} until {until}");
    let proof_line =
        proof.map(|(digest, _)| format!("<!-- repair-claim-proof: sha256:{digest} -->"));
    let body = proof_line
        .as_ref()
        .map_or_else(|| line.clone(), |proof| format!("{line}\n{proof}"));
    let expected = proof_line
        .as_deref()
        .map_or_else(|| vec![line.as_str()], |proof| vec![line.as_str(), proof]);
    let (comment_id, url) = post_comment(write, repo, pr, &body, &expected)?;
    let record = ClaimRecord {
        repo: repo.to_ascii_lowercase(),
        pr,
        owner: owner.to_owned(),
        until,
        comment_id,
    };
    Ok((record, format!("{line}\nposted: {url}")))
}

/// Release the claim `record` names: post `repair-claim-released: <owner>`
/// only while that exact comment still holds the claim. A stale record (the
/// claim expired into another session's re-claim under the same name, was
/// released, or was taken) posts nothing, since a release by name would end
/// someone else's claim; the caller just drops the record. A later comment by
/// the same owner, such as `pending-head:`, carries the claim's proof on; one
/// of `proofs` then shows that the claim is still this worktree's.
pub(crate) fn release(
    io: &FenceIo<'_>,
    write: Write<'_>,
    repo: &str,
    record: &ClaimRecord,
    proofs: &[ClaimProofRecord],
) -> Result<String, TakeError> {
    let comments = read_comments(io, repo, record.pr).map_err(TakeError)?;
    let held = held_claims_in_records(&comments);
    let mine = |claim: &HeldClaim| {
        record.names(repo, record.pr, claim)
            || claim.owner == record.owner
                && matches!(&claim.proof, ClaimProof::Digest(digest)
                    if proofs.iter().any(|proof| proof.matches(repo, record.pr, digest)))
    };
    if !held.iter().any(mine) {
        return Ok(format!(
            "comment {} no longer holds {}'s claim on {repo}#{}; posted nothing and dropped this worktree's record",
            record.comment_id, record.owner, record.pr
        ));
    }
    let line = format!("repair-claim-released: {}", record.owner);
    let (_, url) = post_line(write, repo, record.pr, &line)?;
    Ok(format!("{line}\nposted: {url}"))
}

#[cfg(test)]
mod tests;
