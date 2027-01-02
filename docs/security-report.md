# Open security findings: `shipyard security`

One read-only page of what is open, so nobody has to walk GitHub's security
pages.

**The output is private.** It lists unfixed problems and some repositories are
public. Do not paste it into a public issue, pull request, comment or commit
message. The command prints to standard output and writes nothing to GitHub.
The only file it ever keeps is the [scheduled gather](#scheduled-gather)'s, on
a host that opts in.

```bash
shipyard security                                  # the origin repository
shipyard security --repo O/A --repo O/B            # several
shipyard security --fleet                          # the steward's fleet list
shipyard security --json                           # shipyard-security-report/v1
```

`--fleet` reads `$SHIPYARD_STEWARD_FLEET_REPOS`, else
`~/.local/share/shipyard-steward/fleet-repos.txt`, and fails when it is absent.
Reads use the App credential Shipyard is configured with.

## Sources

| Source | Read | Reports |
|---|---|---|
| Dependabot | open alerts | package, manifest, severity, first patched version, number, URL |
| Code scanning | open alerts | grouped by rule: number, severity, path, age, URL |
| Scan health | analyses of the default branch | configurations that are broken, stale, or retired or stale |
| Pinned sources | `tools/deps/manifest.json` on the default branch, looked up in [OSV](https://osv.dev) | advisories per pin |

### Scan health

A configuration is one `(tool, analysis_key, category, environment)`, and its
newest analysis is its state. An older failure behind a newer success is not
broken. Configurations are told apart by the values as GitHub sends them, not
by the shortened text the report shows.

- `broken`: the newest analysis has an error.
- `stale`: no analysis for more than `--stale-days` (7).
- `retired or stale`: stale while another configuration of the same tool still
  reports inside the window. GitHub keeps showing the last failed record of a
  retired configuration, but a single matrix leg that silently stopped looks
  the same, so it still counts as open.

Busy repositories keep a very long history, so the read covers a window of
`--history-days` (14, which must exceed `--stale-days`). It stops after the page
that reaches past the window and reports `ok`, noting that configurations silent
for longer than that are not listed. Records on that last page are judged even
when they are older. If `--max-analysis-pages` (30 pages of 100) runs out before
the window is covered, the source is `partial` and says how far back it read.

### Pinned sources

A commit pin is looked up by commit; a `git-tag` or `github_release` pin by tag
and repository (and by commit too when the row has one). A `git-branch` row is
looked up when its `version` is a full commit. Other floating refs, URL
snapshots and `kind: none` rows are **not checked**. A lookup requires a
recognized HTTPS repository URL. Repositories owned by
`Generous-Corp` or `danielraffel` are skipped and never sent to OSV.

After three failed requests in a row the rest of that repository's pins are not
asked, and are reported as failed lookups.

OSV coverage is incomplete, including for some versions known to lack security
fixes. An empty answer is reported as **no advisory found**, which is not a
statement that the pin is safe.

An advisory that has been assessed can be recorded on its manifest row. It is
then listed as reviewed instead of open. `id` matches the OSV id or an alias,
and an entry without a reason is ignored.

```json
"advisories_reviewed": [{"id": "CVE-2030-0001", "reason": "the affected feature is not built"}]
```

## States and exit codes

`--json` names the sources read in `covers` and any not read in `not_covered`,
which is empty.

Each source of each repository is `ok`, `partial` or `unavailable`, with the
reason. An unavailable source has `items: null`, never an empty list.
Dependabot or code scanning being disabled, a missing App permission and "no
analysis found" are all `unavailable` here (the saved result tells the disabled
cases apart). A missing manifest is `ok` with a note.

| Exit | Meaning |
|---|---|
| 0 | nothing open and every source read |
| 10 | something is open (`complete` says whether everything was read) |
| 9 | nothing open was found, but a source was unavailable or partial |
| 1 | the command could not run (no repository, bad slug, no fleet list, window not longer than the stale age) |

## Scheduled gather

A host can keep its own recent result, so it can be read without waiting and
without the network. Machine-global config, off by default:

```toml
[security.delivery]
enabled = true
repos = ["OWNER/REPO"]     # default: the repositories the daemon serves
interval_hours = 24        # 1 to 168
remind_days = 7            # 0 turns reminders off
```

The running daemon asks every five minutes whether a repository is due. Each
host gathers for itself. Intervals begin at an offset taken from the host name,
so hosts do not all read at once. When a source was partial or unavailable the
repository is read again after an hour: at most three reads per gather interval
(`interval_hours`), the first included.

Results are kept in `<state>/security/<owner>__<repo>.json`, readable by the
owner only. They hold the full report, so treat them as private.

A feature that GitHub says is off (Dependabot alerts disabled, code scanning
not enabled, no analysis found) is saved as **not set up**, which is not an
outage and is not retried. A plain "Not Found" or a refused permission is
`unavailable`.

## Telling the lead

The same pass tells a repository's `[relay.repo."OWNER/REPO"] lead` when there
is something new. Gathering and sending are separate: any opted-in host
gathers, and only the host whose machine tag is `[merge_queue]
mutation_machine` sends, with `[relay]` enabled and in `send` mode.

A message holds the repository, counts of new findings per source, the names of
sources that are not readable or not set up, and the command to run. It holds
no alert number, package, advisory id or URL.

- A finding is new until a message carrying it is taken by the relay. A shadow,
  disabled, non-owner or failed send marks nothing, so it stays pending.
- An alert or advisory is forgotten only after its source was read to the end
  without it. A scan is forgotten only when its configuration is seen healthy,
  because a silent one leaves the history window.
- A source that was partial or unavailable is reported once, after two reads in
  a row failed, including when it has never been read. It is reported again
  only after it has been read successfully and fails twice again. **Not set
  up** is reported once, at once.
- The relay taking a message does not show that the lead read it. When findings
  already told are still open `remind_days` after the last message it took, one
  reminder gives the counts still open, and again every `remind_days`. Any other
  message restarts the count. A reminder uses only a saved result less than three
  days old, counts only what its latest read lists, and says when a source was
  not fully read.
- A failed send is retried at most once an hour from the saved result, without
  reading GitHub. `--last` shows the last error. A missing lead is an error;
  each repository gets its own message even when leads are shared.

```bash
shipyard security --deliver --dry-run     # reads now; writes and sends nothing
```

It prints, per repository, the message, where it would go or why it would not,
and any source still waiting for its second failed read. Repositories default
to `[security.delivery] repos`.

## `shipyard security --last`

```bash
shipyard security --last                   # every saved repository
shipyard security --last --repo O/A --json
```

Reads the saved files only and prints counts and age, never finding details.

| Status | Meaning |
|---|---|
| `open` | something was open |
| `clear` | every source read, nothing open |
| `incomplete` | nothing open in what was read, and not everything was read |
| `stale` | older than three days, or dated in the future |
| `missing` | nothing saved yet |
| `unreadable` | the saved file cannot be used |
| `not_listed` | not one of the repositories this host gathers |

Exit 10 when something was open at the last gather (however old), 0 only when
every repository is `clear`, 9 otherwise. A host that has not opted in prints
one line and exits 9; `--json` has `opted_in: false`, which a caller that wants
to stay silent there should test.
