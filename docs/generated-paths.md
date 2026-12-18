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

Each entry accepts the following keys.

| Key | Value |
|---|---|
| `path` or `dir` | Exactly one of them. An exact repository-relative path: ASCII, no leading or trailing `/`, no empty, `.` or `..` segment, no `\`, `*`, `?`, `[` or `]`. `path` names one file. `dir` names a directory and covers files beneath it at any depth. |
| `proof_check` | Non-empty name of a required status check on the default branch. |
| `proof_step` | Non-empty name of the step in that check's job that does the verification. |
| `proof_inputs` | Non-empty array of exact paths, no repeats: every file the job runs or reads to reach that step. |
| `exclude` | Optional array of directory-relative glob strings. Only `dir` entries accept it. Omit it or use `[]` to exclude nothing. |

Each glob matches the whole path relative to `dir`, with exact ASCII case.
`*` matches zero or more characters in one segment, `?` matches one, and a
whole `**` segment matches zero or more segments. `record.json` matches only
at the directory root. `**/record.json` also matches at any depth. Patterns
must be ASCII and must not contain a drive prefix, `\`, `[`, `]`, NUL, or an
empty, `.` or `..` segment. A slash at either end creates an empty segment.
Consecutive stars are allowed only as a whole `**` segment.

Validity is judged per entry. An entry that breaks a rule is refused: it
exempts nothing, Shipyard prints why, and the other entries still apply.
Entries refuse each other, and both are refused, when they name the same
`path` or `dir` (ignoring ASCII case), when one `dir` lies inside another, or
when a `path` lies inside a `dir`. A `dir` entry is refused when a proof input
lies beneath its directory and is not listed in `generated_index_inputs`. A
`dir` entry is also refused if an `exclude` pattern matches any declared proof
input beneath it, including an index input. This check ignores ASCII case.

`generated_index_inputs` is an optional array of unique strings. A name that is
not in some valid entry's `proof_inputs` is refused on its own.

Only a malformed table as a whole exempts nothing at all: `generated_paths`
that is not an array, or `generated_index_inputs` that is not an array of
unique strings.

## Which changed files are exempt

A changed file is exempt when all of these hold:

- it is a non-executable regular file (mode `100644`) on every side that exists;
- it is not a proof input;
- it is added or modified, and it is named by a `path` entry or lies beneath a
  `dir` entry's directory without matching that entry's `exclude` patterns.

Deleted files and type changes are never exempt. Paths compare exactly; a different letter case does not
match.

A `path` entry whose file is absent at the head, such as one declared ahead of
the change that adds it, is skipped and reported. The other entries still
apply. A `path` entry whose file is present but is not a non-executable regular
file is skipped and reported the same way.

## What voids every exemption

Any of these in the pull request voids every declaration for that pull
request, and every line counts:

- a change to `.shipyard/config.toml`, `.github/workflows/`, `.github/actions/`,
  or `.github` or `.github/workflows` itself;
- a change to any proof input, except an additive change to an index input
  (below);
- an added file whose directory is the same as, above, or below the directory
  of a `path` entry, a `dir` entry's directory, or any proof input. An added
  non-executable regular file at a `path` entry or beneath a `dir` entry's
  directory is exempt from this rule, including a file matched by `exclude`.

Adding, modifying, or deleting a regular file matched by `exclude` leaves the
declarations in effect. Its lines follow the normal size count and its diff
stays in the review packet. The rules for governance paths, proof inputs and
file modes still apply.

Governance paths, proof inputs, and related directories compare without
regard to ASCII case. Declared output coverage and `exclude` matching use
exact case. A changed path with non-ASCII characters voids the exemption.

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

## Platform records

Use one declaration for all platform record directories when the proof checks
every generated unit manifest. Keep each hand-written `record.json` counted.

```toml
[review]
generated_index_inputs = ["platform-records/index.json"]

[[review.generated_paths]]
dir = "platform-records"
exclude = ["**/record.json"]
proof_check = "verify-platform-records"
proof_step = "Compare unit manifests with the exporter"
proof_inputs = ["tools/verify-platform-records.py", "platform-records/index.json"]
```

Adding `platform-records/linux-arm64/record.json` and its unit manifests needs
no new declaration. The record and the additive index change count. The unit
manifests are exempt when the declaration's proof applies.

## Who checks the proof

The size guard runs before the head is pushed, so it cannot see check results.
It also requires the local `origin/<base>` to match the remote default branch
tip. At review time the fleet reviewer confirms that `proof_check` is a required
check and that both the check and `proof_step` passed at the exact pull request
head. A `dir` declaration asserts that the proof verifies every file it can
exempt beneath that directory.

## Reporting

The terminal and the pull request body's **PR size** section print the
excluded lines, the number of exempt files and the proof check names. The
terminal also lists counted files that match `exclude`. Exempt files still
count toward the reviewer packet's limit of 150 changed files.

## Readers

- Shipyard size guard: `src/pr/generated_paths.rs`.
- Fleet reviewer packet builder: `declared_generated_paths` in fleet-handbook
  `scripts/pass-runner/review-workspace.py`. Both readers must support `dir`,
  `exclude`, and `generated_index_inputs` before a repository uses them.
