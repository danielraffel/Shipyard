# Open security findings: `shipyard security`

One read-only page of what is open, so nobody has to walk GitHub's security
pages.

**The output is private.** It lists unfixed problems and some repositories are
public. Do not paste it into a public issue, pull request, comment or commit
message. The command prints to standard output and writes nothing to GitHub.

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

**This version reads code-scanning alerts, scan health and Dependabot alerts only.** It does not check pinned sources: the output says so, `--json` lists them in `not_covered`, and exit 0 means only that nothing is open in what was read.

| Source | Read | Reports |
|---|---|---|
| Dependabot | open alerts | package, manifest, severity, first patched version, number, URL |
| Code scanning | open alerts | grouped by rule: number, severity, path, age, URL |
| Scan health | analyses of the default branch | configurations that are broken, stale, or retired or stale |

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

## States and exit codes

Each covered source of each repository is `ok`, `partial` or `unavailable`, with the
reason. An unavailable source has `items: null`, never an empty list.
Dependabot or code scanning being disabled, a missing App permission and "no analysis
found" are all `unavailable`.

| Exit | Meaning |
|---|---|
| 0 | nothing open and every covered source read |
| 10 | something is open (`complete` says whether everything was read) |
| 9 | nothing open was found, but a covered source was unavailable or partial |
| 1 | the command could not run (no repository, bad slug, no fleet list, window not longer than the stale age) |
