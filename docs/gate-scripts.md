# Gate script path resolution

`shipyard pr` runs two repository gate scripts before handing off to
`shipyard ship`:

- `skill_sync_check.py` — hard-fails when a mapped path was touched
  without a `SKILL.md` update.
- `version_bump_check.py` — rewrites per-surface version files.

It also needs to read the versioning config: `versioning.json`.

Shipyard's own repo keeps these under `scripts/`. Pulp keeps them
under `tools/scripts/`. Other consumer repos may keep them elsewhere
(or outside the repo entirely).

## Resolution order

For each file, `shipyard pr` tries these sources in order and uses the
first one that exists:

1. **Environment variable.** Highest priority; absolute or
   repo-root-relative path.

   | Script                  | Env var                         |
   |-------------------------|---------------------------------|
   | `skill_sync_check.py`   | `SHIPYARD_SKILL_SYNC_SCRIPT`    |
   | `version_bump_check.py` | `SHIPYARD_VERSION_BUMP_SCRIPT`  |
   | `versioning.json`       | `SHIPYARD_VERSIONING_CONFIG`    |

2. **`.shipyard/config.toml`** (per-repo override).

   ```toml
   [validation]
   skill_sync_script   = "tools/ci/skill_sync.py"
   version_bump_script = "tools/ci/version_bump.py"
   versioning_config   = "tools/ci/versioning.json"
   ```

3. **`tools/scripts/<file>`** — common CI-tooling layout.

4. **`scripts/<file>`** — Shipyard's own default.

## Error behavior

If a file can't be resolved, `shipyard pr` exits with code 2 and
prints every path it probed plus the override knobs. An env-var or
config override pointing to a missing path is a hard error — it will
not silently fall through to the defaults, because a broken override
almost always hides a typo or a stale path rather than an intentional
"fall back."

## Repositories without these gates

A repository that has no skill-sync or versioning gates at all (for example
tartci) declares that in `.shipyard/config.toml`:

```toml
[validation]
pr_gates = false
```

`shipyard init` writes this key when the repository has neither a skill-sync
nor a version-bump script: none in a default directory, none named by an
environment variable, and none named by the config `init` is replacing. It
leaves the key out otherwise.

`shipyard pr` then skips both gates, says so, and goes straight to
`shipyard ship`. Only an explicit boolean `false` does this; a missing key,
`true`, or a string keeps the gates, and a missing script still fails as
described below. The opt-out is a declaration, never a fallback: a repository
that has gates and has lost a script must not ship silently.

It is honoured only from a layer the repository controls: the tracked
`.shipyard/config.toml`, or a local overlay a branch has committed. Set in the
machine-global config (which applies to every repository on the host) or in
an untracked `.shipyard.local/config.toml`, `pr_gates` is refused with exit 2
and the file is named, because either could switch off a gated repository's
gates without any change to that repository. An opt-out in a repository whose
gate scripts resolve is refused too: "no gates" and "gate scripts present"
contradict each other.

## Precedence between env var and config

Env wins. This mirrors every other Shipyard config lever so a
one-shot CI override (`SHIPYARD_SKILL_SYNC_SCRIPT=... shipyard pr`)
works without editing committed config.

## Size ratchet gate

Repositories can make file growth a required validation stage with
`shipyard gate size-ratchet --base origin/main`. The gate reads the tracked
`[size_ratchet]` table from `.shipyard/config.toml`, compares physical lines in
each changed text file, and ignores binary and deleted files.

```toml
[size_ratchet]
limit = 1000
growth = 0
include = ["**/*"]
exclude = ["**/fixtures/**", "**/generated/**", "**/*lock*"]

[[size_ratchet.exceptions]]
path = "path/to/reviewed-hotspot.cpp"
max_loc = 1200
reason = "tracked decomposition plan"
```

The settings are read from the merge base, so a pull request cannot raise its
own limit, and a repository with no `[size_ratchet]` table there has not opted
in: the gate passes and says nothing was checked (with `--json`, one document with
`"opted_in": false`, no findings and the reason). The default limit is 1000
lines and the default growth allowance is zero.
Crossing the limit fails, and so does growing an already-over-limit file by more
than the growth allowance. A shrink passes (unless the file stays above its
exception ceiling) and prints a hint to lower its ceiling. An exception is a reviewed path and
reason in repository configuration. An exception's `max_loc` binds even when it
is below the limit. Binary is decided from the file's content (a NUL byte in
its first 8000 bytes), never from `.gitattributes`; a binary replaced by text
is measured as a new file. The comparison names one resolved head and is
repository-wide whatever `diff.relative` says, and a path that is not valid
UTF-8 is refused. A `port_hook` key is refused: a verifier hook runs code the
change can influence. Each
finding is followed by a labelled hint with a copyable
`[[size_ratchet.exceptions]]` block (write the real reason before using it).

Add the command to a repository's `[validation]` command when opting in. Keep
the table out of repositories that are still in the canary phase.
