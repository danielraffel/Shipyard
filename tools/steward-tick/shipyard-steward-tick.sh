#!/bin/bash
# Single admission writer: run Shipyard's steward locally for each repo.
# Shipyard re-checks exact-head approval before every enqueue/arm and fails
# closed; gh must resolve to the ghapp wrapper so arms are guarded and ledgered.
# Repos run one after another, sharing one steward state lock, unless
# SHIPYARD_STEWARD_PARALLEL=1 opts in to scoped-lock passes (see below).
set -uo pipefail
export PATH="$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
case "$(command -v gh)" in "$HOME/.local/bin/gh") ;; *) echo "refusing: gh is not the ghapp wrapper" >&2; exit 2;; esac
log_dir="$HOME/Library/Logs/shipyard-steward-tick"
stamp=$(date -u +%Y%m%dT%H%M%SZ)
# Run the tick under ShipyardLauncher.app once this host activated it
# (tools/shipyard-launcher/README.md). launchd starts this script with
# /bin/bash, so every Shipyard it runs is attributed to bash for macOS privacy
# consent. exec keeps the job's pid and makes the launcher bundle that
# identity; the launcher then runs this same installed file as its child, with
# SHIPYARD_LAUNCHER_APP set so it does not route again. Only the installed copy
# routes (the launcher runs nothing else), and only when the launcher answers
# --launcher-active; otherwise the tick runs directly, as before. Each repo
# line in summary.log says launcher=app or launcher=direct.
# SHIPYARD_STEWARD_LAUNCHER=off turns it off.
launcher_exe="$HOME/.local/libexec/ShipyardLauncher.app/Contents/MacOS/shipyard-launcher"
launcher_record="$HOME/.local/share/shipyard/launcher/activation.json"
tick_installed="$HOME/.local/libexec/shipyard-steward-tick.sh"
launcher_path=direct
# launcher_fallback REASON DETAIL: the launcher is activated on this host but
# the tick runs directly, the path that raises privacy prompts. Never silent:
# besides the launcher=direct line, one `launcher-fallback ... FINDING` line,
# which drain-watch turns into a launcher_fallback finding (and an issue when
# it persists into a second run).
launcher_fallback() {
  echo "$stamp launcher-fallback reason=$(printf '%s' "${1:-unknown}" | head -c 60 | tr -c 'A-Za-z0-9_-' '_') FINDING detail=$(printf '%s' "$2" | head -c 160 | tr '\n ' '__')" >> "$log_dir/summary.log"
}
# launcher_check: one bounded --launcher-active; sets launcher_rc, launcher_out.
launcher_check() {
  launcher_rc=0
  launcher_out=$(/usr/bin/python3 -c '
import subprocess, sys
try:
    run = subprocess.run(sys.argv[2:], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                         stdin=subprocess.DEVNULL, timeout=float(sys.argv[1]))
except subprocess.TimeoutExpired:
    sys.exit(124)
except OSError:
    sys.exit(126)
sys.stdout.buffer.write(run.stdout)
sys.exit(run.returncode)
' "${SHIPYARD_STEWARD_LAUNCHER_TIMEOUT_S:-45}" "$launcher_exe" --launcher-active 2>/dev/null) || launcher_rc=$?
}
launcher_is_active() {
  [ "$launcher_rc" = 0 ] && [ "$(printf '%s' "$launcher_out" | jq -r '.active' 2>/dev/null)" = true ]
}
if [ -n "${SHIPYARD_LAUNCHER_APP:-}" ]; then
  launcher_path=app
elif [ -n "${SHIPYARD_LAUNCHER_FALLBACK:-}" ]; then
  # The launcher refused to run this file under its identity (its bytes are
  # not the ones fleet-deploy bound) and handed it to plain /bin/bash. Do not
  # route again.
  echo "$stamp launcher=direct reason=$SHIPYARD_LAUNCHER_FALLBACK" >> "$log_dir/summary.log"
  launcher_fallback "${SHIPYARD_LAUNCHER_FALLBACK%%:*}" "$SHIPYARD_LAUNCHER_FALLBACK"
elif [ "${SHIPYARD_STEWARD_LAUNCHER:-on}" != off ] && [ -f "$launcher_record" ] && [ -x "$launcher_exe" ] \
  && [ "$(cd "$(dirname "$0")" 2>/dev/null && pwd -P)/$(basename "$0")" \
     = "$(cd "$(dirname "$tick_installed")" 2>/dev/null && pwd -P)/$(basename "$tick_installed")" ]; then
  # The launcher's own verdict: the activation record names this exact bundle
  # and a grant still in place (rechecked without a prompt). Only exit 0 with
  # "active": true routes; anything else runs the tick directly.
  # The check is bounded (SHIPYARD_STEWARD_LAUNCHER_TIMEOUT_S, default 45 s,
  # like Shipyard's own): a hung launcher is killed and counts as not active,
  # so it can never stall the steward.
  launcher_check
  # A recheck that got no answer (grant_unknown...) is asked once more after
  # SHIPYARD_STEWARD_LAUNCHER_RETRY_S (default 5 s) before falling back: a
  # transient failure must not move the tick onto the prompt-raising path.
  # Not when the probe hit its deadline ("no access report within"): its
  # launcher copy may still be stuck, and a retry would leave a second one.
  if ! launcher_is_active \
    && printf '%s' "$launcher_out" | jq -e '.reason // "" | startswith("grant_unknown") and (contains("no access report within") | not)' >/dev/null 2>&1; then
    sleep "${SHIPYARD_STEWARD_LAUNCHER_RETRY_S:-5}"
    launcher_check
  fi
  if launcher_is_active; then
    # execfail: if the exec itself fails, keep going directly instead of exiting.
    shopt -s execfail
    exec "$launcher_exe" --launcher-script steward-tick "$@"
    shopt -u execfail
    launcher_rc=exec_failed
  fi
  if [ "$launcher_rc" = 124 ]; then
    launcher_why="timed out after ${SHIPYARD_STEWARD_LAUNCHER_TIMEOUT_S:-45}s"
  else
    launcher_why=$(printf '%s' "$launcher_out" | jq -r '.reason // empty' 2>/dev/null)
  fi
  echo "$stamp launcher=direct reason=not_active rc=$launcher_rc: $(printf '%s' "${launcher_why:-$launcher_out}" | head -c 160 | tr '\n' ' ')" >> "$log_dir/summary.log"
  case "$launcher_rc" in
    exec_failed) launcher_class=exec_failed ;;
    124) launcher_class=timed_out ;;
    *) launcher_class=$(printf '%s' "${launcher_why:-rc_$launcher_rc}" | sed 's/[^A-Za-z0-9_-].*//'); launcher_class=${launcher_class:-rc_$launcher_rc} ;;
  esac
  launcher_fallback "$launcher_class" "rc=$launcher_rc ${launcher_why:-$launcher_out}"
elif [ "${SHIPYARD_STEWARD_LAUNCHER:-on}" != off ] && [ -f "$launcher_record" ] && [ ! -x "$launcher_exe" ] \
  && [ "$(cd "$(dirname "$0")" 2>/dev/null && pwd -P)/$(basename "$0")" \
     = "$(cd "$(dirname "$tick_installed")" 2>/dev/null && pwd -P)/$(basename "$tick_installed")" ]; then
  # Activated, but the launcher's executable is gone.
  echo "$stamp launcher=direct reason=launcher_missing" >> "$log_dir/summary.log"
  launcher_fallback launcher_missing "$launcher_exe is not executable"
elif [ "${SHIPYARD_STEWARD_LAUNCHER:-on}" != off ] && [ ! -e "$launcher_record" ] \
  && compgen -G "$launcher_record.demoted-*" >/dev/null \
  && [ "$(cd "$(dirname "$0")" 2>/dev/null && pwd -P)/$(basename "$0")" \
     = "$(cd "$(dirname "$tick_installed")" 2>/dev/null && pwd -P)/$(basename "$tick_installed")" ]; then
  # A recheck found the grant gone and demoted the record: every tick now runs
  # directly until the owner grants Full Disk Access again and --activate runs.
  launcher_demoted=$(ls -1t "$launcher_record".demoted-* 2>/dev/null | head -1)
  echo "$stamp launcher=direct reason=grant_revoked_demoted" >> "$log_dir/summary.log"
  launcher_fallback grant_revoked_demoted "record demoted to $launcher_demoted; grant Full Disk Access, then --activate"
fi
# Config-only sparse clones live on the internal disk: a launchd job that opens
# a path on /Volumes blocks in the kernel waiting on an invisible privacy prompt.
clones="${SHIPYARD_STEWARD_CLONES_DIR:-$HOME/.local/share/shipyard-steward}"
# Evidence retention: per-tick JSON stays live for SHIPYARD_STEWARD_LIVE_DAYS
# days (default 3), then is bundled by UTC day. Bundled ticks stay for
# SHIPYARD_STEWARD_ARCHIVE_RETENTION_DAYS days (default 180). Archive problems
# are logged to archive.log, never to summary.log, and never fail the tick.
# Deploy merged fleet scripts first (this tick, the deploy script, the reviewer
# pass-runner): copied by hand, they drifted for days with nothing noticing
# (2026-11-12). It acts at most every 10 minutes, installs only what validates,
# logs "fleet-deploy" lines here, and never fails the tick. The new tick takes
# effect on the next run. SHIPYARD_FLEET_DEPLOY=off turns it off.
# It runs detached in its own session: the pass-runner installer's self-tests
# take minutes, and waiting on them ate the tick's admission budget
# (2026-11-13, about 4 minutes). launchd ends the job's process group when
# the tick exits, so the deploy is started with setsid to outlive it; its own
# lock stops two deploys overlapping.
fleet_deploy="$HOME/.local/libexec/shipyard-fleet-deploy.sh"
if [ -x "$fleet_deploy" ]; then
  FLEET_DEPLOY_LOG="$log_dir/summary.log" /usr/bin/python3 -c '
import os, sys
if os.fork():
    sys.exit(0)
os.setsid()
if os.fork():
    os._exit(0)
fd = os.open(os.devnull, os.O_RDWR)
for n in (0, 1, 2):
    os.dup2(fd, n)
os.execv("/bin/bash", ["bash", sys.argv[1]])
' "$fleet_deploy" || true
fi
# The tick previously pinned its own Shipyard build; a hand pin silently missed
# merged steward fixes (2026-11-08: #1165), so it now follows the fleet release.
# Use the fleet-updated Shipyard (tartci tool-freshness keeps ~/.local/bin/shipyard on the
# latest release), not a hand-pinned build; fall back to the old pin only if it is missing.
steward_bin="$HOME/.local/bin/shipyard"
[ -x "$steward_bin" ] || steward_bin="$clones/bin/shipyard"
steward_ver=$("$steward_bin" --version 2>/dev/null | awk '{print $2}')
# The fleet repo list is shared with the standing reviewer brief, so one file
# decides what is admitted and reviewed.
repos=()
while IFS= read -r line; do
  case "$line" in ''|'#'*) continue ;; esac
  repos+=("$line")
done < "$clones/fleet-repos.txt"

# Tick-start invariants. The fleet-level one runs here: every fleet row has a
# config clone with a readable .shipyard/config.toml, and --heal clones a
# missing one in the existing clones' remote form (fleet-ssh was listed with no
# clone and skipped on every tick, 2026-11-12). Each repository's pass then
# reports its own invariants in its JSON (`repos[].invariants`). Only actions
# (heals) are logged line by line; a standing incident is one summary token per
# tick, never repeated detail. SHIPYARD_STEWARD_INVARIANTS=0 turns both off.
invariant_args=()
if [ "${SHIPYARD_STEWARD_INVARIANTS:-1}" = "0" ]; then
  invariant_args=(--no-invariants)
  echo "$stamp fleet invariants=off" >> "$log_dir/summary.log"
elif "$steward_bin" runner steward-invariants --help >/dev/null 2>&1; then
  fleet_out="$log_dir/fleet-invariants-$stamp.json"
  "$steward_bin" runner steward-invariants --json --heal \
    --fleet-repos "$clones/fleet-repos.txt" --clones "$clones" >"$fleet_out" 2>"$fleet_out.err"
  echo "$stamp fleet invariants=$(jq -r '.summary // "ERROR"' "$fleet_out" 2>/dev/null || echo ERROR)" >> "$log_dir/summary.log"
  jq -r --arg stamp "$stamp" '.invariants[]? | .repo as $r | .healed[]? | "\($stamp) \($r) healed: \(.)"' \
    "$fleet_out" >> "$log_dir/summary.log" 2>/dev/null || true
fi

steward_one() {
  local repo=$1 dir="$clones/${1#*/}" out rc waiting
  out="$log_dir/${repo//\//_}-$stamp.json"
  git -C "$dir" pull -q --ff-only >/dev/null 2>&1 \
    || echo "$stamp $repo config refresh failed; using last checkout" >> "$log_dir/summary.log"
  # A pass with an exhausted REST budget reads zero PRs and reports a clean, empty pass
  # (2026-11-09 12:19Z: Vellum showed prs=0 errors=[] while #276 waited). Skip it loudly.
  local rest
  rest=$(GH_REPO="$repo" "$HOME/.local/bin/ghapp" api rate_limit --jq .resources.core.remaining 2>/dev/null || echo "")
  if [ -n "$rest" ] && [ "$rest" -lt 300 ] 2>/dev/null; then
    echo "$stamp $repo skipped=rest_exhausted remaining=$rest" >> "$log_dir/summary.log"
    return 0
  fi
  local t0=$SECONDS
  (cd "$dir" && timeout 840 "$steward_bin" runner steward --repo "$repo" --base main --arm-unqueued --apply --json --pass-budget-secs 600 ${scoped_args[@]+"${scoped_args[@]}"} ${invariant_args[@]+"${invariant_args[@]}"}) >"$out" 2>"$out.err"
  rc=$?
  local took=$((SECONDS - t0))
  # Three outcomes: a completed pass (rc 0, or rc 1 when it only refused some
  # PRs; pr_refused names them, since repos[].errors does not count them; read_deferred names PRs the pass could not read) prints counts; a pass that could not take the steward lock (a gate
  # VM's admission check held it) is a skip; anything else is an ERROR line.
  if [ -s "$out" ]; then
    # A PR error is a transient read failure (HTTP 5xx, a timeout, an unreadable
    # approval) or a policy refusal. The pass may name the kind (`error_kind`:
    # read | policy); an older binary does not, so fall back to the error text.
    # Failing closed on an unread PR is right, but it is not a refusal: those PRs
    # go to read_deferred=, and only real refusals go to pr_refused=.
    counts=$(jq -r '
      def deferred: .error != null and (.error_kind == "read" or (.error_kind == null and ((.error|tostring)|test("HTTP 50[0-9]|timed out|unreadable|cannot read|read failed"))));
      def awaiting_review: (.blocked_on == "no_verdict" or .blocked_on == "awaiting_review" or ((.blocked_on // "") | tostring | startswith("awaiting_review:")));
      def names(f): [. as $root | $root.repos[]?.prs[]? | select(f) | "#\(.number)"] | join(",") | if . == "" then "0" else . end;
      . as $root | ([.repos[]?.errors[]?]|length) as $e |
      "enqueued=\([.repos[]?.prs[]?|select((.mutation // "")|tostring|test("enqueued|merged_exact_head"))]|length) waiting_approval=\([.repos[]?.prs[]?|select(.mutation == "waiting_head_approval" or awaiting_review)]|length) errors=\($e) pr_refused=\($root|names(.error != null and (deferred|not) and (awaiting_review|not))) read_deferred=\($root|names(deferred))"' "$out" 2>/dev/null || echo "ERROR unreadable-output")
    # A pass whose only per-PR outcome is waiting for review or a transient
    # read remains a successful tick even when the steward returns rc=1.
    # Repository-level causes (`repos[].exit_reasons`: repo_errors, rate_limited,
    # uncertain_mutations, cancellation_errors, unclassified) keep rc=1. Only a
    # pass whose reasons are all `pr_errors:` (covered by pr_refused/read_deferred
    # above) is normalized; an older binary that names no reason keeps rc=1.
    pr_only_reasons=$(jq -r '[.repos[]?.exit_reasons[]? | tostring] as $r | if ($r|length) > 0 and ($r | all(startswith("pr_errors:"))) then 1 else 0 end' "$out" 2>/dev/null || echo 0)
    if [ "$rc" = 1 ] && [[ "$counts" == *"errors=0 pr_refused=0"* ]] && [ "$pr_only_reasons" = 1 ]; then rc=0; fi
    # ok, FAIL:<id>,<id>, or off when the pass reported none (an older binary,
    # --no-invariants, or a repository it could not observe).
    invariants=$(jq -r '[.repos[]? | select(has("invariants"))] as $r | if ($r|length)==0 then "off" else ([$r[].invariants[] | select(.ok==false and (.skipped|not)) | .id + (if (.fix_hint_token // "") != "" then "(" + (.fix_hint_token | gsub("[ ;]+";"_")) + ")" else "" end)] | if length==0 then "ok" else "FAIL:"+join(",") end) end' "$out" 2>/dev/null || echo ERROR)
    oldest=$(jq -r '[.repos[]?.blocked_summary?.oldest[]?|"#\(.number):\(.blocked_on):\(.age_minutes)m"]|join(",")' "$out" 2>/dev/null || true)
    # Base-level episodes: one required check failing the same test on 3+ open PRs.
    red_everywhere=$(jq -r '[.repos[]?.red_everywhere?.groups[]?]|length' "$out" 2>/dev/null || echo ERROR)
    # Recovery store fill after this pass pruned dead requests: active/limit,
    # with !FULL when it cannot take another request, or off when recovery is
    # disabled. A full store silently skips recovery for every red PR.
    recovery_store=$(jq -r '[.repos[]? | select(has("recovery_store")) | .recovery_store | if (.error // "") != "" then "ERROR" elif .active >= .limit then "\(.active)/\(.limit)!FULL" else "\(.active)/\(.limit)" end] | if length==0 then "off" else join(",") end' "$out" 2>/dev/null || echo ERROR)
    # Jobs GitHub never gave a runner (`mq_stall`, report only): the queue
    # head's merge-group job (mq_stall=), approved PR heads' required jobs
    # (pr_stall=), shadow's would_cancel (stall_act=) and an unread
    # detection (stall_error=unread). Each is printed only when non-empty;
    # an older binary prints none.
    stall_field() {
      jq -r --arg key "$1" '[.repos[]?.mq_stall?.summary?[$key][]? | tostring | gsub("[[:space:];=]+";"_")] | join(",")' "$out" 2>/dev/null || true
    }
    mq_stall=$(stall_field mq_stall)
    pr_stall=$(stall_field pr_stall)
    stall_act=$(stall_field act)
    stall_error=$(stall_field errors)
    # Heads merged over advisory checks that were red or pending (GitHub
    # UNSTABLE, [auto_merge] unstable_advisory_checks): logged, never a gate.
    advisory_not_green=$(jq -r '[.repos[]?.prs[]? | . as $pr | (.mutation // "" | tostring | split(",")[] | select(startswith("advisory_not_green:")) | "#\($pr.number):" + (ltrimstr("advisory_not_green:") | gsub("[[:space:][:cntrl:];=]+";"_")))] | join(",")' "$out" 2>/dev/null || true)
    # Heads enqueued while a check the base names in `[auto_merge]
    # must_not_be_red` was still unfinished: the wait ran out.
    unfinished=$(jq -r '[.repos[]?.prs[]? | . as $pr | (.mutation // "" | tostring | split(",")[] | select(startswith("unfinished_not_waited_for:")) | "#\($pr.number):" + (ltrimstr("unfinished_not_waited_for:") | gsub("[[:space:][:cntrl:];=]+";"_")))] | join(",")' "$out" 2>/dev/null || true)
    # Rows held by `shipyard:hold`: #<n>:<manual|structured|unknown>[:<cond>]:<outcome>,
    # where outcome is manual, holding, unread, label_gone, not_open, would_lift,
    # would_close, lifted or lift_failed (`structured_holds`).
    # Printed only when non-empty; an older binary or `off` prints none.
    holds=$(jq -r '[.repos[]?.prs[]? | select(.structured_hold != null) | . as $pr | .structured_hold | "#\($pr.number):\(.kind)" + (if .condition then ":" + .condition else "" end) + ":" + (.outcome | split(":")[0]) | gsub("[[:space:][:cntrl:];=,]+";"_")] | join(",")' "$out" 2>/dev/null || true)
    local page_undelivered
    page_undelivered=$(jq -r '[.repos[]?.dwell?.overdue[]? | select(.page_undelivered != null) | "#\(.pr):level\(.level):\(.page_undelivered | gsub("[[:space:][:cntrl:];=,]+";"_"))"] | join(",")' "$out" 2>/dev/null || true)
    # Stall alarm. A head the steward would admit (approved and green:
    # decision arm_merge_queue, no error) that sits in a non-error wait past
    # SHIPYARD_STEWARD_STALL_MINUTES (default 30) reads errors=0, so a wedge
    # looks healthy (Pulp, 2026-12-15: four heads at waiting_base_mergeability
    # for 90 minutes). On a merge-queue repo where nothing in this pass is
    # admitted or queued, nothing can start a merge group: queue_stalled:<min>
    # (the oldest wait). Otherwise each such head is pr_stalled:#<n>:<min>m.
    # Either way an ERROR line names the heads and what they wait on.
    local stall_minutes="${SHIPYARD_STEWARD_STALL_MINUTES:-30}" stalled stalls=""
    case "$stall_minutes" in ''|*[!0-9]*) stall_minutes=30 ;; esac
    stalled=$(jq -r --argjson limit "$stall_minutes" '
      def age: (.since // "" | tostring | sub("\\.[0-9]+"; "") | sub("\\+00:00$"; "Z")
                | (try fromdateiso8601 catch null)) as $t
               | if $t == null then null else ((now - $t) / 60 | floor) end;
      [.repos[]? as $r | $r.prs[]?
        | select((.decision.action // "") == "arm_merge_queue" and .error == null)
        | select((.blocked_on // "") as $b | ["admitted", "queued", "ready", "draft"] | index($b) | not)
        | select(((.mutation // "") | tostring | test("enqueued|merged_exact_head")) | not)
        | {n: .number, b: (.blocked_on // .mutation // "unknown" | tostring | gsub("[[:space:];=,]+"; "_")), m: age, q: ($r.merge_queue == true)}
        | select(.m != null and .m >= $limit)] as $s
      | ([.repos[]? as $r | $r.prs[]? | select(((.blocked_on // "") == "admitted" or (.blocked_on // "") == "queued")
            or ((.mutation // "") | tostring | test("enqueued|merged_exact_head")))] | length) as $moving
      | if ($s | length) == 0 then ""
        elif ($s[0].q and $moving == 0) then
          "queue_stalled:\([$s[].m] | max) \([$s[] | "#\(.n):\(.b):\(.m)m"] | join(","))"
        else
          "pr_stalled:\([$s[] | "#\(.n):\(.m)m"] | join(",")) \([$s[] | "#\(.n):\(.b):\(.m)m"] | join(","))"
        end' "$out" 2>/dev/null || true)
    if [ -n "$stalled" ]; then
      stalls="${stalled%% *}"
    fi
    echo "$stamp $repo rc=$rc $counts took=${took}s ver=$steward_ver launcher=$launcher_path invariants=$invariants red_everywhere=$red_everywhere recovery_store=$recovery_store${oldest:+ oldest=$oldest}${mq_stall:+ mq_stall=$mq_stall}${pr_stall:+ pr_stall=$pr_stall}${stall_act:+ stall_act=$stall_act}${stall_error:+ stall_error=$stall_error}${advisory_not_green:+ advisory_not_green=$advisory_not_green}${unfinished:+ unfinished_not_waited_for=$unfinished}${holds:+ holds=$holds}${page_undelivered:+ page_undelivered=$page_undelivered}${stalls:+ stalls=$stalls}" >> "$log_dir/summary.log"
    if [ -n "$stalls" ]; then
      local stall_kind="${stalls%%:*}" stall_rest="${stalls#*:}"
      [ "$stall_kind" = queue_stalled ] && stall_rest="${stall_rest}m"
      echo "$stamp $repo ERROR stalls=$stall_kind:$stall_rest prs=${stalled#* }" >> "$log_dir/summary.log"
    fi
    # Stall classifier is a read-only, shadow-first census. It consumes this
    # exact tick and writes only local evidence/dispatch intent; it never runs
    # PR code or performs admission/review effects.
    stall_classifier="${SHIPYARD_STALL_CLASSIFIER_SCRIPT:-$clones/deploy/Shipyard/tools/metrics/stall_classifier.py}"
    if [ "${SHIPYARD_STALL_CLASSIFIER:-on}" != off ] && [ -f "$stall_classifier" ]; then
      /usr/bin/python3 -I "$stall_classifier" --tick "$out" --summary "$log_dir/summary.log" \
        --state-dir "${SHIPYARD_STALL_CLASSIFIER_STATE:-$HOME/.local/share/shipyard-steward/stall-classifier}" \
        >/dev/null 2>>"$log_dir/stall-classifier.err" || true
    fi
  elif grep -q "another steward apply pass is already running" "$out.err" 2>/dev/null; then
    echo "$stamp $repo skipped=lock_busy" >> "$log_dir/summary.log"
  else
    echo "$stamp $repo ERROR rc=$rc $(head -c 160 "$out.err" 2>/dev/null | tr '\n' ' ')" >> "$log_dir/summary.log"
  fi
}

# Cadence tiers. By default every pass takes the one steward state lock, so
# repos are visited one after another and a tick lasts as long as all its
# passes together (the parallel opt-in below changes only the dispatch). Repos that land work are visited on every tick; the repos listed
# in fleet-repos-cold.txt (one per line, same form as fleet-repos.txt, which
# stays the list of what is admitted and reviewed) are due after a wake or
# when SHIPYARD_STEWARD_COLD_INTERVAL_S (default 1200) have passed since their
# last visit. Wakes rank first within the SHIPYARD_STEWARD_COLD_PER_TICK cap
# (default 2). Each group is ordered by oldest visit first. Without the
# file, or with SHIPYARD_STEWARD_COLD=off, every repo is visited every tick.
cold_file="${SHIPYARD_STEWARD_COLD_FILE:-$clones/fleet-repos-cold.txt}"
cold_interval="${SHIPYARD_STEWARD_COLD_INTERVAL_S:-1200}"
cold_per_tick="${SHIPYARD_STEWARD_COLD_PER_TICK:-2}"
cold_state="$clones/cold-visits"
cold_wake="$clones/cold-wake"
case "$cold_interval" in ''|*[!0-9]*) cold_interval=1200 ;; esac
case "$cold_per_tick" in ''|*[!0-9]*) cold_per_tick=2 ;; esac
# A repository can become ready without an approval arriving: when the last
# required check turns green after the approval, nothing requests a wake, and
# the wake the approval left may already be consumed. Ask GitHub once per
# account (one GraphQL request, one point) which open pull requests of the cold
# repositories can merge now, and wake a repository when one can that could not
# at the previous probe. A failed or partial answer wakes nothing and forgets
# nothing. The record keeps the state GitHub gave: the steward may wait on
# UNSTABLE (an optional check still runs) and admit the same head once it is
# CLEAN, so that step is news too. SHIPYARD_STEWARD_COLD_PROBE=off turns it off.
cold_ready="$clones/cold-ready"
probe_cold_owner() {
  local owner=$1 query='' i=0 repo out key answer ready unknown
  shift
  for repo in "$@"; do
    query="$query r$i: repository(owner: \"$owner\", name: \"${repo#*/}\") { nameWithOwner pullRequests(states: OPEN, first: 50, orderBy: {field: UPDATED_AT, direction: DESC}) { nodes { number isDraft headRefOid mergeStateStatus } } }"
    i=$((i + 1))
  done
  cold_probe_requests=$((cold_probe_requests + 1))
  # gh exits nonzero when one repository is unreadable but still prints the
  # others, so the answer decides, not the exit code.
  out=$(GH_REPO="$1" timeout 30 "$HOME/.local/bin/ghapp" api graphql -f query="{$query }" 2>/dev/null </dev/null)
  for repo in "$@"; do
    key="$cold_ready/${repo//\//_}"
    answer=$(jq -r --arg repo "$repo" '
      [.data[]? | select(. != null and ((.nameWithOwner // "") | ascii_downcase) == ($repo | ascii_downcase))][0]
      | if (.pullRequests.nodes | type) != "array" or any(.pullRequests.nodes[]; . == null) then error("unread") else . end
      | "read", (.pullRequests.nodes[] | select(.isDraft == false)
        | if (.mergeStateStatus | IN("CLEAN", "UNSTABLE", "HAS_HOOKS")) then "ready \(.number) \(.headRefOid) \(.mergeStateStatus)"
          elif .mergeStateStatus == "UNKNOWN" then "unknown \(.number) \(.headRefOid) " else empty end)' <<<"$out" 2>/dev/null) || answer=
    if [ -z "$answer" ]; then
      cold_probe_unread=$((cold_probe_unread + 1))
      continue
    fi
    ready=$(sed -n 's/^ready //p' <<<"$answer")
    # GitHub answers UNKNOWN while it recomputes mergeability, for example after
    # main moved. That is not news about the pull request: keep what was known,
    # with its state.
    unknown=$(sed -n 's/^unknown //p' <<<"$answer")
    if [ -n "$unknown" ] && [ -s "$key" ]; then
      ready=$(printf '%s\n%s\n' "$ready" "$(grep -f <(sed 's/^/^/' <<<"$unknown") "$key")" | sed '/^$/d')
    fi
    if [ -n "$ready" ] && { [ ! -s "$key" ] || grep -qvxF -f "$key" <<<"$ready"; }; then
      # Not recorded unless the wake was written, so a failure is tried again.
      { mkdir -p "$cold_wake" && touch "$cold_wake/${repo//\//_}"; } 2>/dev/null || continue
      cold_probe_woke=$((cold_probe_woke + 1))
    fi
    { mkdir -p "$cold_ready" && printf '%s\n' "$ready" | sed '/^$/d' > "$key.tmp" && mv -f "$key.tmp" "$key"; } 2>/dev/null || true
  done
}
cold_probe_requests=0
cold_probe_unread=0
cold_probe_woke=0
if [ "${SHIPYARD_STEWARD_COLD:-on}" != off ] && [ "${SHIPYARD_STEWARD_COLD_PROBE:-on}" != off ] && [ -f "$cold_file" ]; then
  cold_repos=()
  for repo in "${repos[@]}"; do
    if grep -qxF -- "$repo" "$cold_file" 2>/dev/null; then cold_repos+=("$repo"); fi
  done
  while IFS= read -r owner; do
    [ -n "$owner" ] || continue
    owned=()
    for repo in "${cold_repos[@]}"; do
      if [ "${repo%%/*}" = "$owner" ]; then owned+=("$repo"); fi
    done
    probe_cold_owner "$owner" "${owned[@]}"
  done < <(printf '%s\n' ${cold_repos[@]+"${cold_repos[@]}"} | sed 's,/.*,,' | sort -u)
fi
now_epoch=$(date +%s)
hot_repos=()
due_lines=()
cold_total=0
for repo in "${repos[@]}"; do
  if [ "${SHIPYARD_STEWARD_COLD:-on}" != off ] && [ -f "$cold_file" ] && grep -qxF -- "$repo" "$cold_file" 2>/dev/null; then
    cold_total=$((cold_total + 1))
    repo_key="${repo//\//_}"
    visit="$cold_state/$repo_key"
    wake="$cold_wake/$repo_key"
    last=$(cat "$visit" 2>/dev/null || echo 0)
    case "$last" in ''|*[!0-9]*) last=0 ;; esac
    # The system Bash can miss a wake within the same second as a visit.
    if [ -f "$wake" ] && { [ ! -e "$visit" ] || [ -n "$(find "$wake" -newer "$visit" -print)" ]; }; then
      due_lines+=("0 $last $repo")
    elif [ $((now_epoch - last)) -ge "$cold_interval" ]; then
      due_lines+=("1 $last $repo")
    fi
  else
    hot_repos+=("$repo")
  fi
done
cold_visit=()
cold_woken=0
if [ "${#due_lines[@]}" -gt 0 ]; then
  while IFS=' ' read -r rank last repo; do
    cold_visit+=("$repo")
    if [ "$rank" = 0 ]; then
      cold_woken=$((cold_woken + 1))
    fi
  done < <(printf '%s\n' "${due_lines[@]}" | sort -k1,1n -k2,2n | head -n "$cold_per_tick")
fi
if [ "$cold_total" -gt 0 ]; then
  echo "$stamp cadence hot=${#hot_repos[@]} cold_visited=${#cold_visit[@]} cold_deferred=$((cold_total - ${#cold_visit[@]})) cold_woken=$cold_woken probe_requests=$cold_probe_requests probe_woke=$cold_probe_woke probe_unread=$cold_probe_unread" >> "$log_dir/summary.log"
fi

# Parallel passes (default off): SHIPYARD_STEWARD_PARALLEL=1 runs up to
# SHIPYARD_STEWARD_PARALLEL_JOBS (default 2, at most 3) single-repository
# passes at once. Every pass of an opted-in tick gets --scoped-lock, even when
# only one runs at a time, and passes of different repositories merge their
# saves into the one ledger (Shipyard docs: "Parallel passes").
# The installed binary must declare --scoped-lock: the tick can be deployed
# before the binary. The probe is bounded (SHIPYARD_STEWARD_PROBE_TIMEOUT_S,
# default 20) and must exit 0 with --scoped-lock as an option declaration in
# clap's option column, not a longer option or a description mentioning it.
# Anything else keeps the sequential tick and logs why.
scoped_args=()
parallel_jobs=1
if [ "${SHIPYARD_STEWARD_PARALLEL:-0}" = 1 ]; then
  probe_timeout="${SHIPYARD_STEWARD_PROBE_TIMEOUT_S:-20}"
  case "$probe_timeout" in ''|*[!0-9]*|0) probe_timeout=20 ;; esac
  steward_help=$(timeout "$probe_timeout" "$steward_bin" runner steward --help 2>/dev/null)
  probe_rc=$?
  if [ "$probe_rc" -ne 0 ]; then
    echo "$stamp parallel=off reason=probe_failed rc=$probe_rc" >> "$log_dir/summary.log"
  elif grep -Eq '^ {2,6}(-[[:alnum:]], )?--scoped-lock[[:space:]]*$' <<<"$steward_help"; then
    scoped_args=(--scoped-lock)
    # Normalize before any numeric test: digits only, no leading zeros, and
    # anything longer than one digit is above the cap.
    parallel_jobs="${SHIPYARD_STEWARD_PARALLEL_JOBS:-2}"
    case "$parallel_jobs" in ''|*[!0-9]*) parallel_jobs=2 ;; esac
    parallel_jobs="${parallel_jobs#"${parallel_jobs%%[!0]*}"}"
    if [ -z "$parallel_jobs" ]; then parallel_jobs=1
    elif [ "${#parallel_jobs}" -gt 1 ] || [ "$parallel_jobs" -gt 3 ]; then parallel_jobs=3
    fi
    echo "$stamp parallel=on jobs=$parallel_jobs" >> "$log_dir/summary.log"
  else
    echo "$stamp parallel=off reason=binary_lacks_scoped_lock" >> "$log_dir/summary.log"
  fi
fi

visit_repo() {
  local repo=$1 started=
  # Stamped before the pass reads GitHub and put in place after it, so a wake
  # that arrives while the pass runs is newer than the visit and stays due.
  if [ -n "${cold_visit[*]-}" ] && printf '%s\n' "${cold_visit[@]}" | grep -qxF -- "$repo"; then
    started="$cold_state/.${repo//\//_}.tmp"
    mkdir -p "$cold_state" 2>/dev/null && date +%s > "$started" 2>/dev/null || started=
  fi
  steward_one "$repo"
  if [ -n "$started" ]; then
    mv -f "$started" "$cold_state/${repo//\//_}" 2>/dev/null || true
  fi
}

# A pass reads its installation's REST budget before it starts and spends it
# while it runs, so two passes on one installation could both see a budget only
# one may spend. A GitHub App installation is per account: passes of one owner
# never overlap, and each still reads the budget after the previous pass of
# that owner has finished, as in the sequential tick. A pending repo whose
# owner is busy waits without holding up repos of other owners.
pending=()
for repo in ${hot_repos[@]+"${hot_repos[@]}"} ${cold_visit[@]+"${cold_visit[@]}"}; do
  [ -d "$clones/${repo#*/}/.git" ] || { echo "$stamp $repo missing config clone at $clones/${repo#*/}" >> "$log_dir/summary.log"; continue; }
  if [ "$parallel_jobs" -gt 1 ]; then
    pending+=("$repo")
  else
    # Sequential: every repo's pass takes the same steward state lock.
    visit_repo "$repo"
  fi
done
if [ "${#pending[@]}" -gt 0 ]; then
  # bash 3.2: no associative arrays and no `wait -n`. Parallel indexed arrays
  # hold the running workers; each is reaped with its own `wait` so a worker
  # that dies before writing its summary line is still logged.
  run_pids=() run_repos=()
  reap_workers() {
    local i rc keep_pids=() keep_repos=()
    for i in ${run_pids[@]+"${!run_pids[@]}"}; do
      if kill -0 "${run_pids[$i]}" 2>/dev/null; then
        keep_pids+=("${run_pids[$i]}"); keep_repos+=("${run_repos[$i]}")
      else
        wait "${run_pids[$i]}"; rc=$?
        [ "$rc" -eq 0 ] || echo "$stamp ${run_repos[$i]} worker exited rc=$rc" >> "$log_dir/summary.log"
      fi
    done
    run_pids=(${keep_pids[@]+"${keep_pids[@]}"})
    run_repos=(${keep_repos[@]+"${keep_repos[@]}"})
  }
  owner_busy() {
    local r
    for r in ${run_repos[@]+"${run_repos[@]}"}; do
      [ "${r%%/*}" = "${1%%/*}" ] && return 0
    done
    return 1
  }
  while [ "${#pending[@]}" -gt 0 ] || [ "${#run_pids[@]}" -gt 0 ]; do
    reap_workers
    rest_pending=()
    for repo in ${pending[@]+"${pending[@]}"}; do
      if [ "${#run_pids[@]}" -lt "$parallel_jobs" ] && ! owner_busy "$repo"; then
        visit_repo "$repo" &
        run_pids+=("$!"); run_repos+=("$repo")
      else
        rest_pending+=("$repo")
      fi
    done
    pending=(${rest_pending[@]+"${rest_pending[@]}"})
    [ "${#pending[@]}" -gt 0 ] || [ "${#run_pids[@]}" -gt 0 ] || break
    sleep 1
  done
fi
wait

# Optional fleet report publication. It is bounded and never fails the tick.
if [ -n "${SHIPYARD_FLEET_REPORT_ISSUE:-}" ]; then
  fleet_report_timeout="${SHIPYARD_FLEET_REPORT_TIMEOUT_S:-120}"
  fleet_report_repo="${SHIPYARD_FLEET_REPORT_ISSUE%%#*}"
  fleet_report_dir="$clones/${fleet_report_repo#*/}"
  if [ -d "$fleet_report_dir" ]; then
    (cd "$fleet_report_dir" && timeout "$fleet_report_timeout" "$steward_bin" fleet-report \
      --publish-issue "$SHIPYARD_FLEET_REPORT_ISSUE" >/dev/null 2>>"$log_dir/fleet-report.err") \
      || echo "$stamp fleet-report publish failed issue=$SHIPYARD_FLEET_REPORT_ISSUE" >> "$log_dir/summary.log"
  else
    timeout "$fleet_report_timeout" "$steward_bin" fleet-report \
      --publish-issue "$SHIPYARD_FLEET_REPORT_ISSUE" >/dev/null 2>>"$log_dir/fleet-report.err" \
      || echo "$stamp fleet-report publish failed issue=$SHIPYARD_FLEET_REPORT_ISSUE" >> "$log_dir/summary.log"
  fi
fi

archive_old_tick_files() {
  local live_days="${SHIPYARD_STEWARD_LIVE_DAYS:-3}"
  local archive_days="${SHIPYARD_STEWARD_ARCHIVE_RETENTION_DAYS:-180}"
  local today cutoff_day archive_dir candidates work file day list archive tmp stage listing base deletions archive_failed=0
  archive_dir="$log_dir/archive"
  candidates=$(mktemp "${TMPDIR:-/tmp}/shipyard-steward-tick-candidates.XXXXXX") || {
    echo "$stamp evidence archive failed: cannot create candidate list" >> "$log_dir/archive.log"
    return 0
  }
  work=$(mktemp -d "${TMPDIR:-/tmp}/shipyard-steward-tick-archive.XXXXXX") || {
    rm -f "$candidates"
    echo "$stamp evidence archive failed: cannot create temporary directory" >> "$log_dir/archive.log"
    return 0
  }
  if ! find "$log_dir" -type f -name '*.json*' ! -path "$archive_dir/*" -mtime +"$live_days" -print >"$candidates"; then
    rm -f "$candidates"
    find "$work" -type f -delete 2>/dev/null || true
    find "$work" -depth -type d -empty -delete 2>/dev/null || true
    echo "$stamp evidence archive failed: cannot list candidates" >> "$log_dir/archive.log"
    return 0
  fi
  today=$(date -u +%Y%m%d)
  # Archive a UTC day only once every file of that day has left the live
  # window, so each day is bundled once instead of being rebuilt every tick.
  cutoff_day=$(date -u -v-"$((live_days + 1))"d +%Y%m%d 2>/dev/null) || cutoff_day=""
  while IFS= read -r file; do
    [ -n "$file" ] || continue
    if ! day=$(date -u -r "$(stat -f %m "$file")" +%Y%m%d 2>/dev/null); then
      archive_failed=1
      echo "$stamp evidence archive failed: cannot determine UTC day for $(basename "$file")" >> "$log_dir/archive.log"
      continue
    fi
    [ "$day" = "$today" ] && continue
    if [ -n "$cutoff_day" ] && [ ! "$day" \< "$cutoff_day" ]; then
      continue
    fi
    list="$work/$day.list"
    printf '%s\n' "$file" >> "$list"
  done < "$candidates"
  rm -f "$candidates"

  if ! mkdir -p "$archive_dir"; then
    find "$work" -type f -delete 2>/dev/null || true
    find "$work" -depth -type d -empty -delete 2>/dev/null || true
    echo "$stamp evidence archive failed: cannot create archive directory" >> "$log_dir/archive.log"
    return 0
  fi
  find "$archive_dir" -type f -name '.ticks-*.tar.gz.tmp.*' -delete 2>/dev/null || true
  deletions="$work/deletions"
  for list in "$work"/*.list; do
    [ -f "$list" ] || continue
    day=${list##*/}
    day=${day%.list}
    archive="$archive_dir/ticks-$day.tar.gz"
    tmp="$archive_dir/.ticks-$day.tar.gz.tmp.$$"
    stage="$work/$day"
    mkdir "$stage" 2>/dev/null || true
    if [ -f "$archive" ] && ! tar -xzf "$archive" -C "$stage"; then
      rm -f "$tmp"
      archive_failed=1
      echo "$stamp evidence archive failed day=$day: cannot extract existing archive" >> "$log_dir/archive.log"
      continue
    fi
    while IFS= read -r file; do
      [ -f "$file" ] || continue
      base=${file##*/}
      if ! cp "$file" "$stage/$base"; then
        rm -f "$tmp"
        archive_failed=1
        echo "$stamp evidence archive failed day=$day: cannot stage $base" >> "$log_dir/archive.log"
        continue 2
      fi
    done < "$list"
    if ! tar -czf "$tmp" -C "$stage" .; then
      rm -f "$tmp"
      archive_failed=1
      echo "$stamp evidence archive failed day=$day: tar failed" >> "$log_dir/archive.log"
      continue
    fi
    listing="$work/$day.listing"
    if ! tar -tzf "$tmp" > "$listing"; then
      rm -f "$tmp"
      archive_failed=1
      echo "$stamp evidence archive failed day=$day: archive verification failed" >> "$log_dir/archive.log"
      continue
    fi
    while IFS= read -r file; do
      [ -f "$file" ] || continue
      base=${file##*/}
      if ! grep -Fqx "./$base" "$listing" && ! grep -Fqx "$base" "$listing"; then
        rm -f "$tmp"
        archive_failed=1
        echo "$stamp evidence archive failed day=$day: missing member $base" >> "$log_dir/archive.log"
        continue 2
      fi
    done < "$list"
    if ! mv "$tmp" "$archive"; then
      rm -f "$tmp"
      archive_failed=1
      echo "$stamp evidence archive failed day=$day: cannot install archive" >> "$log_dir/archive.log"
      continue
    fi
    cat "$list" >> "$deletions"
  done
  # Do not delete any live evidence until every archive in this pass has been
  # installed and verified. A later-day failure must leave earlier-day sources
  # available for the next retry alongside their installed archive.
  if [ "$archive_failed" -eq 0 ] && [ -f "$deletions" ]; then
    while IFS= read -r file; do
      [ -n "$file" ] && rm -f "$file"
    done < "$deletions"
  fi
  find "$archive_dir" -type f -name 'ticks-*.tar.gz' -mtime +"$archive_days" -delete 2>/dev/null || true
  find "$work" -type f -delete 2>/dev/null || true
  find "$work" -depth -type d -empty -delete 2>/dev/null || true
}

archive_old_tick_files

# Drain and fault watch (docs/drain-watch.md): stalled drains, stale HOLDs, stuck
# repair claims and new pass-runner fault signatures, from local files only. It
# announces each finding once as a `drain-watch` line in summary.log and, when a
# finding persists into a second run, files one issue via ghapp. Detached like
# the others; its own lock; exits 0 whatever happens. SHIPYARD_DRAIN_WATCH=off
# turns it off.
drain_watch="${SHIPYARD_DRAIN_WATCH_SCRIPT:-$clones/deploy/Shipyard/tools/metrics/drain_watch.py}"
if [ "${SHIPYARD_DRAIN_WATCH:-on}" != "off" ] && [ -f "$drain_watch" ]; then
  /usr/bin/python3 -c '
import os, sys
if os.fork():
    sys.exit(0)
os.setsid()
if os.fork():
    os._exit(0)
fd = os.open(os.devnull, os.O_RDWR)
for n in (0, 1, 2):
    os.dup2(fd, n)
os.execv("/usr/bin/python3", ["python3", "-I", sys.argv[1], "--tick", "--log-dir", sys.argv[2]])
' "$drain_watch" "$log_dir" || true
fi

# Release notify (docs/release-watchdog.md): the release watchdog keeps every
# blocked release in an open `release-blocked` issue; this messages the lead
# sessions in tools/metrics/release-notify-targets.txt (or the host's
# ~/.config/shipyard/release-notify-targets) over cmux when one opens, changes
# its failing step or closes. At most one GitHub read per 10 minutes, its own
# lock, exits 0 whatever happens; stderr goes to release-notify.err. Detached
# like the others. SHIPYARD_RELEASE_NOTIFY=off turns it off.
release_notify="${SHIPYARD_RELEASE_NOTIFY_SCRIPT:-$clones/deploy/Shipyard/tools/metrics/release_notify.py}"
if [ "${SHIPYARD_RELEASE_NOTIFY:-on}" != "off" ] && [ -f "$release_notify" ]; then
  /usr/bin/python3 -c '
import os, sys
if os.fork():
    sys.exit(0)
os.setsid()
if os.fork():
    os._exit(0)
fd = os.open(os.devnull, os.O_RDWR)
os.dup2(fd, 0)
os.dup2(fd, 1)
try:
    efd = os.open(os.path.join(sys.argv[2], "release-notify.err"), os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
except OSError:
    efd = fd
os.dup2(efd, 2)
os.execv("/usr/bin/python3", ["python3", "-I", sys.argv[1], "--tick", "--log-dir", sys.argv[2]])
' "$release_notify" "$log_dir" || true
fi

# Daily loss report (docs/metrics.md, "Daily loss report"): episodes, agent-free
# resolution and per-day series from the live and archived tick JSON. The script
# itself gates to one run per UTC day, takes its own lock, writes
# loss-report-YYYYMMDD.{json,md} here plus one `loss-report` line in summary.log,
# and exits 0 whatever happens. It runs from the deploy clone fleet-deploy keeps
# at origin/main, detached the same way as fleet-deploy so the tick never waits
# on it. SHIPYARD_LOSS_REPORT=off turns it off.
loss_report="${SHIPYARD_LOSS_REPORT_SCRIPT:-$clones/deploy/Shipyard/tools/metrics/loss_report.py}"
# SHIPYARD_PR_METRICS=off drops the end-to-end per-PR metrics (their GitHub reads, capped per run).
# The cap is one shared total per run (about 3 reads per PR; closed PRs are cached across days, so
# after warm-up a day reads only new or changed PRs). It runs once per UTC day.
pr_metrics_repos="${SHIPYARD_PR_METRICS_REPOS:-Generous-Corp/pulp,Generous-Corp/vellum,danielraffel/Shipyard,danielraffel/tartci,danielraffel/fleet-handbook}"
pr_metrics_cap="${SHIPYARD_PR_METRICS_READ_CAP:-1500}"
pr_metrics_args=()
if [ "${SHIPYARD_PR_METRICS:-on}" != "off" ]; then
  pr_metrics_args=(--e2e-cache "$log_dir/pr-metrics-cache" --repos "$pr_metrics_repos" --read-cap "$pr_metrics_cap")
fi
if [ "${SHIPYARD_LOSS_REPORT:-on}" != "off" ] && [ -f "$loss_report" ]; then
  /usr/bin/python3 -c '
import os, sys
if os.fork():
    sys.exit(0)
os.setsid()
if os.fork():
    os._exit(0)
fd = os.open(os.devnull, os.O_RDWR)
os.dup2(fd, 0)
os.dup2(fd, 1)
# stderr goes to loss-report.err so a failing report leaves a trace
try:
    efd = os.open(os.path.join(sys.argv[2], "loss-report.err"), os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
except OSError:
    efd = fd
os.dup2(efd, 2)
os.execv("/usr/bin/python3", ["python3", "-I", sys.argv[1], "--daily", "--log-dir", sys.argv[2]] + sys.argv[3:])
' "$loss_report" "$log_dir" ${pr_metrics_args[@]+"${pr_metrics_args[@]}"} || true
fi

# Release-readiness canary (`[release.canary]` in a repo's .shipyard/config.toml):
# rehearses the NEXT version on a clean clone of main and opens, updates or
# closes one issue per repo. `--daily` makes the command itself run at most once
# per UTC day per repo (stamp file in the Shipyard state dir), so this every-
# 5-minutes hook is cheap; a repo without the section is a no-op. Only results
# that did something (pass, fail, error) reach summary.log as a `release-canary`
# line. Detached like the others since a rehearsal can take many minutes; the
# command takes its own per-repo lock. SHIPYARD_RELEASE_CANARY=off turns it off.
#
# A rehearsal outlives the tick, and once the tick's launcher exits macOS
# attributes a detached process to itself: the Shipyard release under its
# auth-generations path, a new privacy identity after every install. So when
# this tick runs under the launcher, each rehearsal runs through the launcher,
# spawned with the responsibility disclaim: the launcher bundle is then its
# own responsible process and the Shipyard it runs inherits it. The deadline
# is kept by that spawner, not by `timeout` (which would become the identity).
# When the disclaim is unavailable the rehearsal runs directly, as before, with
# one `launcher-fallback ... FINDING` line.
canary_launcher=
if [ "$launcher_path" = app ] && [ -x "$launcher_exe" ] && [ "$steward_bin" = "$HOME/.local/bin/shipyard" ]; then
  canary_launcher=$launcher_exe
fi
# disclaim_run SECONDS ARGV...: posix_spawn ARGV as its own responsible
# process, wait at most SECONDS (TERM, then KILL), exit with its status. Exits
# 125 and prints SHIPYARD_DISCLAIM_UNAVAILABLE, having run nothing, when the
# disclaim cannot be set.
disclaim_run_py='
import ctypes, os, signal, sys, time
seconds, argv = float(sys.argv[1]), sys.argv[2:]
def unavailable(why):
    print(f"SHIPYARD_DISCLAIM_UNAVAILABLE {why}", flush=True)
    sys.exit(125)
try:
    libc = ctypes.CDLL(None)
    attr = ctypes.c_void_p()
    if libc.posix_spawnattr_init(ctypes.byref(attr)) != 0:
        unavailable("posix_spawnattr_init")
    if libc.responsibility_spawnattrs_setdisclaim(ctypes.byref(attr), 1) != 0:
        unavailable("responsibility_spawnattrs_setdisclaim")
except (OSError, AttributeError) as error:
    unavailable(type(error).__name__)
args = (ctypes.c_char_p * (len(argv) + 1))(*[os.fsencode(a) for a in argv], None)
env = [os.fsencode(f"{k}={v}") for k, v in os.environ.items()]
envp = (ctypes.c_char_p * (len(env) + 1))(*env, None)
pid = ctypes.c_int()
if libc.posix_spawn(ctypes.byref(pid), os.fsencode(argv[0]), None, ctypes.byref(attr), args, envp) != 0:
    unavailable("posix_spawn")
end = time.monotonic() + seconds
while True:
    done, status = os.waitpid(pid.value, os.WNOHANG)
    if done:
        sys.exit(os.WEXITSTATUS(status) if os.WIFEXITED(status) else 128 + os.WTERMSIG(status))
    if time.monotonic() >= end:
        os.kill(pid.value, signal.SIGTERM)
        time.sleep(5)
        try:
            os.kill(pid.value, signal.SIGKILL)
        except ProcessLookupError:
            pass
        os.waitpid(pid.value, 0)
        sys.exit(124)
    time.sleep(1)
'
if [ "${SHIPYARD_RELEASE_CANARY:-on}" != "off" ] && "$steward_bin" release-canary run --help >/dev/null 2>&1; then
  /usr/bin/python3 -c '
import os, sys
if os.fork():
    sys.exit(0)
os.setsid()
if os.fork():
    os._exit(0)
fd = os.open(os.devnull, os.O_RDWR)
for n in (0, 1, 2):
    os.dup2(fd, n)
os.execv("/bin/bash", ["bash", "-c", sys.argv[1], "release-canary"] + sys.argv[2:])
' '
  bin=$1 clones=$2 log=$3 stamp=$4 launcher=$5 run_py=$6; shift 6
  for repo in "$@"; do
    [ -d "$clones/${repo#*/}/.git" ] || continue
    via=direct out=
    if [ -n "$launcher" ]; then
      out=$(cd "$clones/${repo#*/}" && /usr/bin/python3 -c "$run_py" 3600 "$launcher" release-canary run --repo "$repo" --daily --apply 2>&1)
      case "$out" in
        SHIPYARD_DISCLAIM_UNAVAILABLE*)
          echo "$stamp launcher-fallback reason=disclaim_unavailable FINDING detail=release-canary_$(printf "%s" "${out#SHIPYARD_DISCLAIM_UNAVAILABLE }" | head -c 80 | tr -c "A-Za-z0-9_-" "_")" >> "$log/summary.log"
          out= ;;
        *) via=app ;;
      esac
    fi
    if [ "$via" = direct ]; then
      out=$(cd "$clones/${repo#*/}" && timeout 3600 "$bin" release-canary run --repo "$repo" --daily --apply 2>&1)
    fi
    line=$(printf "%s\n" "$out" | tail -n 1)
    case "$line" in
      "release-canary status=skipped"*|"") ;;
      *) echo "$stamp $repo $line launcher=$via" >> "$log/summary.log" ;;
    esac
  done
' "$steward_bin" "$clones" "$log_dir" "$stamp" "$canary_launcher" "$disclaim_run_py" "${repos[@]}" || true
fi
