# Generated paths

A repository can declare files that a required check verifies byte for byte,
such as exporter output or snapshots. Shipyard's pull request size guard leaves
their lines out of the count. The fleet reviewer reads them as metadata instead
of line by line. This page is the schema both readers implement. A field or
rule that only one of them honors is a bug.

## Where declarations are read

Declarations come only from `.shipyard/config.toml` on the repository's default
branch, at the pull request's base. A branch that adds or edits a declaration
gets nothing from it. The machine-global config and the local overlay never
declare generated paths.

## Schema

```toml
[review]
# Optional. Proof inputs that are JSON indexes (see "Index inputs").
generated_index_inputs = ["records/index.json"]

# A single file.
[[review.generated_paths]]
path = "snapshots/report.json"
proof_check = "verify-snapshots"
proof_step = "Compare snapshots with the exporter"
proof_inputs = ["tools/verify-snapshots.py", ".github/workflows/snapshots.yml"]

# Every file beneath a directory, at any depth.
[[review.generated_paths]]
dir = "records"
proof_check = "verify-records"
proof_step = "Compare records with the exporter"
proof_inputs = ["tools/verify-records.py", "records/index.json"]
```

`generated_paths` may also be one inline array of tables under `[review]`.

Each entry has exactly four keys:

| Key | Value |
|---|---|
| `path` or `dir` | Exactly one of them. An exact repository-relative path: ASCII, no leading or trailing `/`, no empty, `.` or `..` segment, no `\`, `*`, `?`, `[` or `]`. `path` names one file. `dir` names a directory and covers every file beneath it. |
| `proof_check` | Non-empty name of a required status check on the default branch. |
| `proof_step` | Non-empty name of the step in that check's job that does the verification. |
| `proof_inputs` | Non-empty array of exact paths, no repeats: every file the job runs or reads to reach that step. |

No two entries may name the same `path` or `dir`.

`generated_index_inputs` is an optional array. Each item must appear in some
entry's `proof_inputs`, and may appear once.

A `dir` entry may not hold a proof input beneath its directory unless that
input is listed in `generated_index_inputs`. Such a file would be both exempt
output and an input to its own proof.

Any violation makes the whole declaration malformed. A malformed declaration
exempts nothing, and Shipyard prints the reason.

## Which changed files are exempt

A changed file is exempt when all of these hold:

- it is a non-executable regular file (mode `100644`) on every side that exists;
- it is not a proof input;
- it is modified and named by a `path` entry, or it is added or modified and
  lies beneath a `dir` entry's directory.

An added file at a `path` entry is not exempt. Deleted files and type changes
are never exempt. Paths compare exactly; a different letter case does not
match.

A `path` entry whose file is absent at the head, such as one declared ahead of
the change that adds it, is skipped and reported. The other entries still
apply. A `path` entry whose file is present but is not a non-executable regular
file voids every exemption.

## What voids every exemption

Any of these in the pull request voids every declaration for that pull
request, and every line counts:

- a change to `.shipyard/config.toml`, `.github/workflows/`, `.github/actions/`,
  or `.github` or `.github/workflows` itself;
- a change to any proof input, except an additive change to an index input
  (below);
- an added file whose directory is the same as, above, or below the directory
  of a `path` entry, a `dir` entry's directory, or any proof input. An added
  regular file beneath a `dir` entry's directory is exempt from this rule,
  because it is declared output.

These comparisons ignore ASCII case. A path with non-ASCII characters voids
the exemption.

## Index inputs

A new generated record usually needs a new entry in an index the proof reads,
so the index is a proof input. An index input listed in
`generated_index_inputs` keeps the exemption when its change only adds entries:

- the file is modified (not added, deleted or retyped) and stays mode `100644`;
- it parses as JSON at the merge base and at the head;
- the head equals the merge base except that one JSON object gains new
  members, and every member it already had keeps its exact value.

Anything else voids, as for any other proof input: a changed or removed entry,
a change to an array, members added to two objects, a format-only change, or a
file that does not parse. The index's own changed lines still count.

## Who checks the proof

The size guard runs before the head is pushed, so it cannot see check results.
It also requires the local `origin/<base>` to match the remote default branch
tip. At review time the fleet reviewer confirms that `proof_check` is a required
check and that both the check and `proof_step` passed at the exact pull request
head. A `dir` declaration asserts that the proof verifies every file beneath the
directory. Declare one only when that is true.

## Reporting

The terminal and the pull request body's **PR size** section print the
excluded lines, the number of exempt files and the proof check names. Exempt
files still count toward the reviewer packet's limit of 150 changed files.

## Readers

- Shipyard size guard: `src/pr/generated_paths.rs`.
- Fleet reviewer packet builder: `declared_generated_paths` in fleet-handbook
  `scripts/pass-runner/review-workspace.py`. It must read `dir` and
  `generated_index_inputs` before a repository uses them. Until then it treats
  a `dir` entry as malformed and turns its own exemption off for the whole
  repository.
