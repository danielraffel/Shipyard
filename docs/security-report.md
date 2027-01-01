# Open security findings: `shipyard security`

One read-only page of what is open, so nobody has to walk GitHub's security
pages.

**The output is private.** It lists unfixed problems and some repositories are
public. Do not paste it into a public issue, pull request, comment or commit
message. The command prints to standard output and writes nothing to GitHub.

```bash
shipyard security                                  # the origin repository
shipyard security --repo O/A --repo O/B            # several
shipyard security --json                           # shipyard-security-report/v1
```

Reads use the App credential Shipyard is configured with.

## Sources

**This version reads code-scanning alerts only.** It does not check scan health, Dependabot alerts and pinned sources: the output says so, `--json` lists them in `not_covered`, and exit 0 means only that nothing is open in what was read.

| Source | Read | Reports |
|---|---|---|
| Code scanning | open alerts | grouped by rule: number, severity, path, age, URL |

## States and exit codes

Each covered source of each repository is `ok`, `partial` or `unavailable`, with the
reason. An unavailable source has `items: null`, never an empty list.
Code scanning being disabled, a missing App permission and "no analysis
found" are all `unavailable`.

| Exit | Meaning |
|---|---|
| 0 | nothing open and every covered source read |
| 10 | something is open (`complete` says whether everything was read) |
| 9 | nothing open was found, but a covered source was unavailable or partial |
| 1 | the command could not run (no repository, bad slug) |
