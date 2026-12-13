# GitHub App quota for Shipyard

Shipyard can use a GitHub App installation token instead of your ambient
`gh` login. This is useful when Shipyard needs to inspect or coordinate many
repositories and your normal authenticated user bucket of 5,000 REST API
requests per hour is too small.

The repositories do not need to be GitHub Apps. The app is just the credential
Shipyard uses. Install the app on the personal account or organization that owns
the repositories, grant the app access to those repositories, then configure
Shipyard to mint installation access tokens through a helper command.

## What limit should I expect?

GitHub documents GitHub App installation tokens as their own rate-limit bucket:

- Minimum installation-token limit: 5,000 REST requests per hour.
- GitHub Enterprise Cloud organization installation limit: 15,000 requests per
  hour.
- Non-Enterprise installations scale with repository count and, for
  organizations, user count.
- Installations with more than 20 repositories receive 50 additional requests
  per hour for each repository above 20.
- The scaled non-Enterprise limit caps at 12,500 requests per hour.

For repository-count scaling, the practical formula is:

```text
min(12,500, 5,000 + max(0, repo_count - 20) * 50)
```

That means an installation reaches the 12,500/hour cap at 170 repositories:

```text
5,000 + (170 - 20) * 50 = 12,500
```

If your personal account has more than 200 repositories and the GitHub App
installation is granted access to those repositories, it should qualify for the
12,500/hour installation-token bucket. GitHub Pro does not materially change
this calculation; the important part is that Shipyard uses a GitHub App
installation access token, not a personal access token and not a GitHub App user
access token.

GitHub's rate-limit docs are the source of truth:

- REST API rate limits:
  <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>
- Registering a GitHub App:
  <https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/registering-a-github-app>

## Caveats

Secondary rate limits still apply. A larger primary bucket does not let Shipyard
make unlimited concurrent requests, hammer one endpoint, or create content too
quickly.

The higher bucket applies only to GitHub App installation access tokens. GitHub
App user access tokens are counted against the authenticated user's normal rate
limit bucket, just like PAT-backed user automation.

The installation can only query repositories it can access. If you install the
app on selected repositories, Shipyard only gets the scaled bucket for that
installation and can only inspect those selected repositories. For quota
validation across a large personal account, install on all repositories.

Private and public repositories can both be included, but permissions still
matter. Keep permissions minimal for read-only inspection. Add write permissions
only for workflows that need them, such as cancelling or dispatching workflow
runs.

## Register the GitHub App

Create the app from GitHub:

```text
GitHub -> Settings -> Developer settings -> GitHub Apps -> New GitHub App
```

For a local private Shipyard quota helper, these settings are enough:

| Field | Value |
|---|---|
| GitHub App name | A private name, for example `shipyard-local` |
| Homepage URL | The Shipyard repo URL or your GitHub profile URL |
| Callback URL | Blank |
| Expire user authorization tokens | Leave enabled; ignored if you do not use user tokens |
| Request user authorization during installation | Disabled |
| Enable Device Flow | Disabled |
| Setup URL | Blank |
| Redirect on update | Disabled |
| Webhook Active | Disabled for quota-only local use |
| Repository permissions | Start with `Contents: Read-only`; add more only as needed |
| Subscribe to events | None for quota-only local use |
| Where can this GitHub App be installed? | `Only on this account` for a private helper |

For broader Shipyard inspection, common read-only repository permissions are:

| Permission | Suggested level |
|---|---|
| Contents | Read-only |
| Actions | Read-only, or Read & write if Shipyard must cancel/dispatch workflows |
| Administration | Read-only for repository runner inventory; Read & write whenever App-backed Shipyard must mint or remove runner registrations, including interactive `shipyard runner register/remove` |
| Checks | Read-only |
| Commit statuses | Read & write when using steward handoff/recovery; otherwise read-only |
| Issues | Read & write when using steward ownership/recovery labels |
| Pull requests | Read & write for queue stewardship; otherwise read-only |
| Metadata | Always available |

`Actions` and `Administration` are intentionally separate here. Workflow/run
inspection uses Actions, while GitHub's repository runner endpoints
(`/repos/{owner}/{repo}/actions/runners`) use Administration. Shipyard fleet
admission and recovery code reads those endpoints to bind an
observation to the configured runner and inspect its online/busy state before
it acts. Without runner read access, the safe result is unknown/defer, not
“idle” and not a broad reset. Read-only is sufficient for inspection and stale proof;
write is justified only for explicit registration mint/reclaim operations.

Organization runner-group inspection is a separate permission surface:

| Permission | Suggested level |
|---|---|
| Self-hosted runners | Read-only when an operator integration lists or verifies organization runner-group policy; Read & write only when it configures groups or removes registrations |

Repository `Actions` permission does not grant access to
`/orgs/<org>/actions/runner-groups/...`. Shipyard does not currently perform this
organization-policy comparison itself. The permission lets an App-backed
verifier deployed alongside Shipyard fail closed when a trusted group's selected
repositories, selected workflows, or live runners drift from policy. It enables one control plane to
coordinate heterogeneous capacity without confusing the providers: for example,
TartCI-managed macOS VMs on Apple Silicon, a separate Proxmox x64 Linux pool,
and native Intel macOS/Metal hardware.

If a read-oriented App rejects a low-volume steward status or label mutation
with GitHub's exact `Resource not accessible by integration` response,
Shipyard prints an explicit warning and retries that mutation with ambient
`gh` credentials only. Unattended controllers should grant the App (or their
workflow `GITHUB_TOKEN`) the write permissions above so they never depend on
an interactive user's ambient login.

After creating the app:

1. Generate a private key from the app settings page.
2. Move the `.pem` file somewhere stable and private, such as
   `~/.config/shipyard/github-apps/shipyard-local.private-key.pem`.
3. Restrict permissions:

```bash
mkdir -p ~/.config/shipyard/github-apps
chmod 700 ~/.config/shipyard ~/.config/shipyard/github-apps
chmod 600 ~/.config/shipyard/github-apps/shipyard-local.private-key.pem
```

4. Install the app on your account.
5. Choose `All repositories` if your goal is the scaled repository-count
   bucket.
6. Save the App ID and Installation ID.

When you add or raise a permission later, saving the App definition does not
update an existing installation automatically. Approve its pending permission
update, then expire or replace cached installation tokens. Tokens minted before
approval retain the old permission set and commonly fail with
`403 Resource not accessible by integration`.

The installation ID is visible in the installation URL:

```text
https://github.com/settings/installations/<installation-id>
```

## Configure Shipyard

Shipyard currently uses GitHub App installation tokens through a command helper.
Put the `[github.auth]` block in one of two places — never in the tracked
project `.shipyard/config.toml`, since it points at private-key paths and
names a command Shipyard runs. Shipyard refuses a tracked `[github.auth]`
with an error naming the file, rather than running it:

- **Global (recommended for one credential across every repo on the machine):**
  Shipyard's global config dir. Find it with `shipyard paths` (the `global_dir`
  value) — on macOS it is `~/Library/Application Support/shipyard/config.toml`.
  This is what you want when Shipyard inspects many repos from one Mac.
- **Per-repo:** `.shipyard.local/config.toml` in a single repo, if you only want
  the App credential for that one checkout.

Example:

```toml
[github.auth]
source = "command"
token_command = [
  "/Users/you/.local/bin/ghapp",
  "token",
  "--app-id",
  "123456",
  "--private-key",
  "/Users/you/.config/shipyard/github-apps/shipyard-local.private-key.pem",
  "--repo",
  "{repo_slug}",
]
refresh_skew_seconds = 60
ambient_gh_binary = "/absolute/path/to/gh"
privileged_gh_binary = "/absolute/trusted/path/to/gh"
privileged_git_binary = "/absolute/trusted/path/to/git"
```

Use the wrapper's absolute path. That keeps `shipyard auth export` explicit and
preserves tartci's separately configured `ghapp` command name.

For an installed `ghapp`, this exact eight-element command belongs in the
machine-global config reported by `shipyard paths`; project and local overlays
cannot supply or replace its credentials. Direct guarded `ghapp` commands first
validate the command grammar and exact repository route, then call the
release-matched sibling `shipyard auth helper-argv` resolver. The resolver
accepts only the wrapper path shown in `token_command[0]`, `token`, one
`--app-id` value, one absolute `--private-key` path, and the literal
`--repo {repo_slug}` placeholder. It rejects `--api-url`, `--cache-dir`,
`--installation-id`, duplicate, missing, foreign-wrapper, and unknown forms.
The wrapper decodes the resolver's bounded typed JSON without shell evaluation
and appends its own GitHub Cloud API, cache, and resolved repository arguments.
`ghapp token ...` remains the recursion-free helper mode Shipyard invokes from
that configured command. Direct mode requires a strict 0600
`ghapp.shipyard-context.json` in the same validated auth generation as the
wrapper. It binds `schema_version: 2`, `mode`, the absolute normalized
`global_dir`, generation ID, and authority identity; missing, malformed,
open-mode, oversized, FIFO, symlink, or mixed-generation contexts fail closed.
Governed fleet targets v0.134.0 and newer install this as one content-addressed
generation. A manual or non-fleet installation must provision an equivalent
release-matched wrapper, binary, and typed context; do not combine independently
copied members.

The first `token_command` element remains the fleet's configured public
`ghapp` path; tartci and host policy can continue referring to it. Under a
governed rollout that path is an atomic selector into the validated immutable
generation. Do not update its members in place or replace it with whichever
`gh` happens to be on `PATH`.

Normal CLI calls must also carry repository provenance: use `--repo`, a
`repos/OWNER/REPO/...` REST endpoint, `ghapp repo view OWNER/REPO`, a GitHub
checkout, `GH_REPO`, or an explicit `SHIPYARD_GHAPP_REPO`. Repo-less
organization or GraphQL calls should set `SHIPYARD_GHAPP_REPO` to a repository
owned by the intended installation; the wrapper otherwise fails closed.

### Generation retention

After a successful generation switch, Shipyard prunes the immutable auth
generation store. It retains the selected generation, the newest rollback
target, five newer generations, and any generation named by a pointer or state
file. `shipyard auth generations prune --dry-run` lists eligible deletions
without changing the store. Only lowercase 64-hex generation directories
directly under `~/.local/share/shipyard/auth-generations` are eligible, and
symlinks are never followed.

### Which installation a `ghapp` token is minted for

A GitHub App has one installation per account or org, and an installation
token can only see what that installation covers. `ghapp` mints its token for
the installation that covers one bound repository, chosen in this order:

1. a target the command names itself: `--repo OWNER/REPO`, a PR/issue URL,
   `ghapp repo view OWNER/REPO`, or an `api` path `repos/OWNER/REPO/...`
   (with or without a leading `/`). The path outranks the environment, because
   only the target's own installation can reach it;
2. `SHIPYARD_GHAPP_REPO` (canonical);
3. `SHIPYARD_GH_APP_REPO`, an alias for the spelling the tartci fleet renders
   into every lane environment;
4. `GH_REPO`;
5. the current checkout (`cwd:<path>`).

If `SHIPYARD_GHAPP_REPO` and `SHIPYARD_GH_APP_REPO` are both set and name
different repositories, `ghapp` refuses and names both. (`GH_REPO` is only
a lower-precedence default and never conflicts.)

An `api` call to `orgs/<org>/...` whose only binding is the current checkout,
owned by a different account, is refused before any token is minted:

```
ghapp: this request targets org Generous-Corp, but the App token would be minted for danielraffel/tartci (from cwd:/Volumes/Workshop/Code/tartci), a different installation. Bind it: GH_REPO=Generous-Corp/<some-repo> ghapp ...
```

When native `gh api` fails with `Resource not accessible by integration`, or
with HTTP 404 on a `repos/` or `orgs/` path, `ghapp` keeps gh's stderr and exit
code and appends one line naming the installation and how it was bound:

```
ghapp: token was minted for installation covering danielraffel/tartci (bound via GH_REPO); the request targeted orgs/Generous-Corp/actions/runners?per_page=1. If the target belongs to another account/org, bind with GH_REPO=Generous-Corp/<repo>. This is an identity mismatch, not proof that a permission is missing.
```

Only when the token was minted for the target's own installation does a 403
read as a missing permission:

```
ghapp: token was minted for installation covering Generous-Corp/pulp (bound via cwd:/Volumes/Workshop/Code/pulp), which is the target's own installation: the installation for Generous-Corp/pulp lacks this permission.
```

When the request names no concrete target (`api graphql`, `api rate_limit`,
a `repos/{owner}/{repo}/...` placeholder path), ghapp cannot tell which account
the refusal concerns and gives no verdict either way:

```
ghapp: token was minted for installation covering Generous-Corp/pulp (bound via GH_REPO); the account that owns what graphql touches could not be determined from the request, so this refusal is neither attributed to an identity mismatch nor to a missing permission. If that account is not Generous-Corp, bind with GH_REPO=<that-owner>/<repo> and retry.
```

Do not ask anybody to change App permissions on the strength of a 403 that
carries the identity-mismatch line; rebind and retry first. Non-`api`
subcommands keep their existing behaviour and are not annotated.

To annotate, `ghapp api` runs native gh as a child instead of replacing
itself: gh's stdin, stdout and exit code pass through unchanged, its stderr is
replayed after it exits, and `INT`/`TERM`/`HUP` sent to ghapp are forwarded to
gh. `SIGKILL` cannot be forwarded: `kill -9` of ghapp leaves gh running to
completion and leaves its `/tmp/shipyard-ghapp-api-stderr.*` capture behind.
When ghapp starts with stderr closed it falls back to a plain `exec` of gh
with no annotation, and a reader that goes away never turns gh's exit code
into `SIGPIPE`.

### Operator note: the alias activates dormant fleet calls

Honouring `SHIPYARD_GH_APP_REPO` changes what already-deployed tartci lanes do
once hosts receive a ghapp generation containing it:

- tartci's `providers/tart-macos/runner.sh` `reclaim_runner_name` and
  `sweep_lane_ghost_runners` list and `DELETE` runner registrations under an
  org runner root (`orgs/Generous-Corp/actions/runners`) through `ghapp`, with
  only `SHIPYARD_GH_APP_REPO` set. Today
  those calls fail with "exact repository provenance is required" (or bind to
  the lane's checkout) and the failure is swallowed, so they have silently done
  nothing. On org-scoped lanes (on m3: the forge lane, runner group 11, and the
  vellum lane, runner group 8) they will start to run and may delete offline
  or stale runner registrations.
- `SHIPYARD_GH_APP_REPO` now outranks `GH_REPO`. A process that sets both to
  different repositories now binds to the alias.

Review those lanes' ghost-runner sweep before rolling the generation out.
This wrapper is intentionally bound to `github.com`: repository-controlled
remotes and URLs cannot redirect the App JWT to another host. A GHES or
`*.ghe.com` deployment needs a separately reviewed wrapper and host-specific
App credentials; setting `GH_HOST` is not sufficient and fails closed here.
In a checkout with multiple remotes, run `gh repo set-default` or pass
`--repo`; Shipyard honors the resulting `remote.<name>.gh-resolved=base` marker
and otherwise refuses to guess between installations.

The privileged CLI is not a general `gh` drop-in. Its versioned
`shipyard-v1` grammar admits only the repository-aware automation surface
audited against the fleet's native `gh` 2.93 and 2.96 binaries:

| Command | Allowed subcommands |
| --- | --- |
| `api` | relative GitHub Cloud REST and GraphQL endpoints |
| `attestation` | `verify`, with a local `--bundle` only (below) |
| `auth` | `status`, `token` |
| `issue` | `list`, `view` |
| `pr` | `checks`, `close`, `create`, `list`, `merge`, `update-branch`, `view` |
| `release` | `edit`, `list`, `upload`, `view` |
| `repo` | `view` |
| `run` | `cancel`, `list`, `rerun`, `view`, `watch` |
| `secret` | `list`, `set` |
| `variable` | `set` |
| `workflow` | `list`, `run`, `view` |

The wrapper also declares the boolean and value-taking flags for this exact
surface in the same grammar table. An unknown command, subcommand, flag,
missing value, alias, or extension fails before token mint. Extend that table
only with a routing regression and security review; use ambient native `gh`
for interactive operator commands outside it.

`release upload` is a deliberately narrower publication surface than native
`gh`: it requires exactly one explicit `--repo OWNER/REPO`, one exact tag, and
one or more existing non-symlink regular-file operands. It cannot create or
delete a release or retarget a tag. The explicit `--replace-existing` flag is
the only overwrite capability; it is translated to native `--clobber` only
after the same exact-tag, repository, and stable-file checks, while native
`--clobber` remains outside the privileged grammar.
Before token mint, the wrapper opens every source through no-follow directory
descriptors, copies it into an owner-only staging directory, and rejects any
source identity change during the copy. Native `gh` receives only those stable
private snapshots under the original asset basenames.

`attestation verify` is a read-only, offline check of a local Sigstore bundle
and is the one row that never mints an App token. The wrapper accepts exactly
one local artifact path, a required `--bundle PATH`, and exactly one of
`--owner OWNER` or `--repo OWNER/REPO`, where the owner must be `danielraffel`
or `Generous-Corp`. The only other flags are `--signer-repo`,
`--signer-workflow`, `--cert-oidc-issuer`, `--cert-identity`,
`--predicate-type`, `--source-ref`, `--source-digest`,
`--deny-self-hosted-runners` and `--format json`, each at most once. With a
local bundle native `gh` fetches no attestations from the GitHub API, so it
runs with `GH_TOKEN`, `GITHUB_TOKEN` and the enterprise tokens unset and with
both `HOME` and `GH_CONFIG_DIR` pointed at an empty owner-only directory.
`GH_CONFIG_DIR` hides a login stored in `hosts.yml`; `HOME` hides the macOS
login keychain, which native `gh` reads regardless of `GH_CONFIG_DIR`. It still
downloads the Sigstore and GitHub trust roots over TUF, into that directory
(removed afterwards) unless the caller sets `XDG_CACHE_HOME`. Other caller environment, such as
`XDG_CACHE_HOME`, proxy settings and CA bundles, passes through, so the exit
status is only as trustworthy as the caller's environment and native `gh`
binary; treat it as evidence only from a trusted environment. `--custom-trusted-root` stays refused because a local
trust root would make the verdict meaningless, and `--bundle-from-oci`,
`--hostname`, `--limit`, `-R`, every short spelling and the other `attestation`
subcommands stay outside the grammar.

For an App installed on more than one account, the exact repository slug is the
routing authority. Do not put `--installation-id` in shared config and do not
export `SHIPYARD_GITHUB_APP_INSTALLATION_ID` in the wrapper. The helper looks up
`GET /repos/OWNER/REPO/installation` before minting, Shipyard caches the result
under the expanded repo-specific command, and missing or malformed repository
provenance fails closed. A deliberately repo-less administrative helper may
still use an installation id, but it must be a separate configuration.

### Migrate an existing multi-installation fleet wrapper

Use the same sequence on M1, M3, and M5; absolute paths may differ by username,
but `token_command[0]` must remain the host's configured `ghapp` wrapper path:

1. Record `shipyard paths` and the current sanitized `[github.auth]` shape with
   `shipyard auth export`. Do not copy or print a token or private key.
2. Use `shipyard runner fleet-update` to stage the release-matched helper,
   wrapper, Shipyard CLI, optional workstream provider, resolver context, and
   manifest under
   `~/.local/share/shipyard/auth-generations/<generation-id>`. The dual-mode
   wrapper preserves the audited guarded `ghapp ...` automation surface
   (including merge, queue-removal, and PR-close guards when installed) and
   adds the `ghapp token ...` helper protocol. It intentionally rejects other
   native commands, aliases, extensions, and unknown flags before minting.
   Live-evidence guards receive the same repo-routed App token
   and the same absolute native `gh` binary that the command will use, but still
   execute before the guarded command. Install the PR-close guard as an
   all-command inspector; it recognizes `pr close`, issue aliases, REST, and
   GraphQL closure shapes itself.
   Keep executable members mode `0700`; keep generation/config/cache
   directories `0700` and manifests, contexts, App keys, and cache entries
   `0600`; all must be owned by the unattended account. The wrapper invokes
   the paired helper with an
   absolute trusted Python interpreter and exports the minted token directly to
   native `gh`, keeping token material out of process argv.
   Governed `runner fleet-update` performs this publication automatically when
   each host class declares absolute `github_cli` and `github_token_helper`
   paths. `github_cli` must be named `ghapp` beside the configured `shipyard`
   binary, and the helper path must explicitly equal the frozen wrapper contract,
   `$HOME/.config/shipyard/bin/shipyard-github-app-token`; fleet rollout checks
   both before mutation. Its frozen release authority includes both exact
   source blobs. The public helper, binary, companion, and context projections
   are published to the same generation before the wrapper selector changes
   last. A wrapper process binds its actual opened generation and never rereads
   the mutable selector to find sibling members. The private recovery journal
   rolls back an unvalidated transition and rolls forward a validated or
   committed generation on the next attempt. It never deletes a published
   generation during recovery because an already-open reader may still need
   its siblings. The first transition from v0.130.x or older to a
   resolver-capable target requires an ordinary exact-tag update on each host,
   followed by migration to the exact wrapper command above; the governed fleet
   update then verifies and commits the complete state. Without that predeployment
   it refuses before download or mutation. For targets v0.134.0 and newer,
   before selecting the new generation, the new binary must resolve the staged
   wrapper against the host class's exact `shipyard_mode` and
   `shipyard_global_dir`; probe failure leaves the prior selector and validated
   generation available for recovery. Older fleet-update releases v0.100.0
   through v0.130.x used the compatible four-target, nine-line-journal
   transaction without the unavailable resolver probe; the current client does
   not target them. It preserves the existing auth configuration and never
   emits a token or private-key value in plan or result evidence.
3. Remove the fixed installation id and old single cache file from the wrapper.
   Configure the exact machine-global shape shown above, including one
   `--app-id`, one absolute `--private-key`, and literal `--repo
   {repo_slug}`. Do not add API, cache, or installation-id arguments and do not replace
   `token_command[0]` with a PATH-discovered command.
4. From a checkout of one repository in each installation, run `shipyard auth
   doctor` and `shipyard doctor --rate-limit`. This resolves the exact checkout
   remote without displaying the token. A missing/non-GitHub or ambiguous
   multi-remote checkout must fail;
   it must not reuse the previous repository's token.
5. Restart the daemon only after both installation probes pass, then repeat the
   probes through the daemon-served repository configuration. Treat the
   machine-auth generation ID, selector target, authority identity, manifest,
   and member digests as part of the rollout receipt. Rollback selects the
   validated prior generation through the governed transaction; do not copy
   individual members back in place or restore a fixed installation id as a
   multi-repository fallback.

This migration changes routing, not App permissions. A repository whose
installation already has the required Webhooks permission does not need a
permission update merely because the old wrapper selected another account's
installation.

`ambient_gh_binary` is optional and machine-specific. It supplies the direct
native GitHub CLI for the narrowly allowed personal-keyring fallback when an
App is denied a documented low-volume mutation. Shipyard removes ambient token
variables and rejects script/wrapper paths, so do not point it at a `gh` shim
that delegates to the App helper. If omitted, Shipyard scans `PATH` and skips
non-native `gh` wrappers. Update this path after importing the bundle on a
machine with a different GitHub CLI installation.

`privileged_gh_binary` and `privileged_git_binary` are separately required by
the Pulp dependency pin writer. They belong only in machine-global config and
must name trusted absolute native executables; privileged dependency operations
never discover a token recipient through `PATH`. Token-bearing Git runs only
inside a newly initialized isolated repository, excludes inherited/system/global
Git configuration, and releases its credential only to exact HTTPS
`github.com` requests. Privileged children receive a minimal allowlisted
environment rather than inherited loader, proxy, CA, trace, or tool-routing
state. App-authenticated `--delete-branch` also preflights the trusted Git path
before any merge mutation, so an older machine config fails explicitly instead
of silently leaving a branch behind.

You can also use environment variables:

```bash
export SHIPYARD_GITHUB_APP_ID=123456
export SHIPYARD_GITHUB_APP_PRIVATE_KEY_PATH="$HOME/.config/shipyard/github-apps/shipyard-local.private-key.pem"
```

Then the config can be shorter:

```toml
[github.auth]
source = "command"
token_command = [
  "/Users/you/Code/shipyard/scripts/shipyard-github-app-token",
  "--repo",
  "{repo_slug}",
]
refresh_skew_seconds = 60
```

Set `SHIPYARD_GITHUB_APP_INSTALLATION_ID` only for a separate, intentionally
repo-less helper configuration. It is a compatibility fallback and is ignored
whenever `--repo` is present.

### A separate budget for JIT runner admission

`shipyard runner admission-clean` runs before every VM a TartCI lane mints. On
the shared installation it competes with the steward, reviewers and every agent
session, so a busy hour can exhaust the installation and leave lanes refusing
to start VMs with `observation_failed`. Give admission its own installation:

```toml
[github.admission_auth]
source = "command"
token_command = [
  "/Users/you/.local/bin/ghapp",
  "token",
  "--app-id",
  "654321",
  "--private-key",
  "/Users/you/.config/shipyard/github-apps/fleet-admission.private-key.pem",
  "--repo",
  "{repo_slug}",
]
```

The table has the `[github.auth]` schema and the same placement rule: machine
global or untracked local config only. Admission makes every census with it,
including the ones before and after a cancellation, so the App needs read
access alone: Actions, Checks, Commit statuses, Contents, Metadata and Pull
requests (Administration read is optional; without it required checks come
from the evaluated rulesets). The cancellation itself, and resuming a pending
one, still use `[github.auth]`.

If the table is absent, invalid, or its helper cannot mint a token for the
repository (missing key, App not installed), admission prints one line to
stderr and uses `[github.auth]`, which is the behaviour before this table
existed.

Admission also reuses, for three minutes, the reads whose answer is fixed by
their argv: repository settings, branch rules, classic required checks, and the
check runs and statuses of a full commit SHA. The open-PR list, merge queue and
workflow runs are always read fresh. Set
`SHIPYARD_ADMISSION_READ_CACHE_SECS` in the lane's environment to change the
window (at most 600) or to `0` to turn the cache off. The cache lives under the
state dir in `runner-admission-observation/read-cache/`.

### Job-log reads

A job log is one REST request per job, so a pass that walks every failed job
of a multi-day window can spend hundreds of requests at once: one
daemon pr-watch pass read 645 logs in fourteen minutes (about
2,800 an hour) on the shared installation. Every log read through
`ReadCache::job_log` (pr-watch signatures, `shipyard landing` signatures) is
bounded:

```toml
[github.job_logs]
max_fetches_per_pass = 100   # requests one pass may send; 0 = cache only
max_fetches_per_minute = 30  # requests this process may send per minute
max_wait_seconds = 90        # wait this long for a per-minute slot, then defer
cache_max_mb = 512           # disk cache bound; least recently used evicted
max_entry_mb = 16            # larger logs are returned but not cached
missing_ttl_hours = 24       # how long a 410 is remembered (a 404: at most 1 h)
admission_auth = false       # Generous-Corp logs via [github.admission_auth]
```

A completed job's log never changes, so a log read once is served from
`<state>/job-logs/` afterwards and is never requested again while it is
cached. A read past a budget fails fast as deferred; because every fetched log
is cached, the next pass serves those from disk and spends its budget on the
next ones, so a backlog drains a bounded slice per pass and resumes where the
last one stopped. With the daemon's fifteen-minute pr-watch cadence the
defaults cap pr-watch at 400 log requests an hour per repository, and the
per-minute ceiling caps the whole process at 1,800 an hour. A 404 is
remembered for at most an hour, because GitHub answers 404 for a short while
after a job completes, before its log is uploaded. `pr-watch --no-cache` and
`--record` read every log unbudgeted, since a recording must hold every
answer.

The per-minute wait paces a pass: at the defaults one repository with a
backlog can spend about three and a half minutes waiting for slots in a
pass, so several such repositories can stretch a daemon pass past its
fifteen-minute cadence. The next pass then starts when the running one ends;
passes never overlap.

`admission_auth = true` sends Generous-Corp log requests with the
`[github.admission_auth]` credential above (its App is installed on
Generous-Corp repositories only, and needs Actions read). That moves log reads
off the shared installation, at the cost of spending admission's budget, which
JIT runner admission depends on; the per-pass and per-minute caps still apply.
A credential that cannot mint, or a 401, 429, rate-limit 403 or 403 "not
accessible by integration" on a log read, falls back to `[github.auth]`; the
`fetched` count in the `pr_watch_pass` event includes both requests.

## Validate the quota

Run:

```bash
shipyard doctor --rate-limit
```

Expected output should show:

```text
github-auth: ok command helper (github-app-installation)
REST (core): .../12500 remaining
GraphQL: .../12500 remaining
```

If the installation should inspect a runner group, mint a token with the
configured helper and use it for these probes. The helper emits JSON, so this
example extracts the token without assuming a separately installed `ghapp`
wrapper. The App must permit installation on the target organization and must
be installed there; an installation owned only by a personal account cannot
read that organization's runner groups even when it has repository access:

```bash
app_id="123456"
installation_id="987654"
private_key="/absolute/path/to/private-key.pem"
org="Generous-Corp"
group_id="3"
app_token="$(scripts/shipyard-github-app-token \
  --app-id "$app_id" \
  --installation-id "$installation_id" \
  --private-key "$private_key" \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])')"
GH_TOKEN="$app_token" gh api "orgs/$org/actions/runner-groups/$group_id"
GH_TOKEN="$app_token" gh api "orgs/$org/actions/runner-groups/$group_id/repositories"
GH_TOKEN="$app_token" gh api "orgs/$org/actions/runner-groups/$group_id/runners"
unset app_token app_id installation_id private_key org group_id
```

For `403 Resource not accessible by integration`, compare the App's requested
organization permission with the installation's approved permission, approve
any pending update, and mint a fresh token before changing to a broader
credential. Other 403 responses can be primary or secondary rate limiting;
inspect the response message and `X-RateLimit-Remaining` before changing
permissions.

To export and re-import the non-secret auth config:

```bash
shipyard auth export --output shipyard-auth.toml
shipyard auth import shipyard-auth.toml --scope local
shipyard auth doctor
shipyard doctor --rate-limit
```

In a checkout with multiple GitHub remotes, add `--repo OWNER/REPO` to either
doctor command. This explicit diagnostic override is passed to
`{repo_slug}`/`{repo_owner}`/`{repo_name}` expansion exactly; malformed slugs
are rejected, and omitting the option preserves Shipyard's ambiguity refusal.

The export contains the `[github.auth]` command configuration. It does not
include GitHub tokens, token caches, private keys, Keychain items, or
1Password sessions.

## What the merge steward spends

Every repository in `shipyard runner steward --json` reports `api_calls`: the
REST and GraphQL children that pass spawned, the reads it answered from its
pass cache, and a per-call-site breakdown. One App installation serves every
consumer on its account (the steward, reviewers, watchers, CI helpers), so when
an installation runs out compare the steward's per-pass total with the
installation's hourly use before blaming the steward. On Generous-Corp/pulp on
2026-11-08 a dry pass with 46 open pull requests spent 135 REST and 13 GraphQL
calls. An apply pass adds a few reads per pull request it acts on; at four
ticks an hour the steward spends well under 1,000 of the installation's 15,000
REST calls. See the shipyard skill's merge-steward reference for
what the steward caches and skips.

## Additional clients (the same App across several Macs)

One GitHub App installation covers every machine — the private key is the App's
credential, not a per-host secret, so the same `.pem` works on an M1, a Studio,
an M5, etc. Each additional client needs four things:

1. **Shipyard installed** (`shipyard --version`) plus `python3` and `openssl`
   (both stock on macOS — the helper signs the JWT with `openssl` and otherwise
   uses only the Python standard library, so there is nothing to `pip install`).
2. **The token helper** on disk. Either use a local Shipyard checkout's
   `scripts/shipyard-github-app-token`, or fetch the standalone script:

   ```bash
   mkdir -p ~/.config/shipyard/bin
   curl -fsSL https://raw.githubusercontent.com/danielraffel/Shipyard/main/scripts/shipyard-github-app-token \
     -o ~/.config/shipyard/bin/shipyard-github-app-token
   chmod +x ~/.config/shipyard/bin/shipyard-github-app-token
   ```

   The helper first verifies GitHub TLS with Python's configured trust store.
   Only after an actual certificate-verification failure *and* proof that the
   ambient interpreter has no explicit, loaded, or on-disk default CA store does
   it augment that same context with a platform CA file such as
   `/etc/ssl/cert.pem`. Directory-backed, pinned, and private enterprise roots
   are never broadened; certificate verification is never disabled. If neither
   source is usable, it fails closed and asks for `SSL_CERT_FILE` or a repaired
   Python installation.

3. **The same private key**, transferred securely (AirDrop/`scp` — it cannot be
   re-downloaded from GitHub). Store and lock it down exactly as above:

   ```bash
   mkdir -p ~/.config/shipyard/github-apps
   chmod 700 ~/.config/shipyard ~/.config/shipyard/github-apps
   # move shipyard-local.private-key.pem into place, then:
   chmod 600 ~/.config/shipyard/github-apps/shipyard-local.private-key.pem
   ```

4. **The `[github.auth]` block** in this machine's global config dir (find it
   with `shipyard paths`; on macOS `~/Library/Application Support/shipyard/config.toml`),
   with absolute paths to the helper and key on *this* host:

   ```toml
   [github.auth]
   source = "command"
   token_command = [
     "/Users/you/.config/shipyard/bin/shipyard-github-app-token",
     "--app-id", "<your App ID>",
     "--private-key", "/Users/you/.config/shipyard/github-apps/shipyard-local.private-key.pem",
     "--repo", "{repo_slug}",
   ]
   refresh_skew_seconds = 60
   ```

The App must be installed on the account with access to the repos you target, so
the helper's `--repo {repo_slug}` installation lookup resolves. Validate the same
way: `shipyard auth doctor` → `command helper (github-app-installation)` and
`shipyard doctor --rate-limit` → `.../12500 remaining`. `shipyard auth export`
on the first machine plus `shipyard auth import` on the next copies the
*non-secret* config shape, but you still transfer the key and adjust absolute
paths per host.
