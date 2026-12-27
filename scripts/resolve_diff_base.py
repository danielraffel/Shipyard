#!/usr/bin/env python3
"""Print the base the versioning gates diff a change against.

The gates diff two-dot, so the base must be a commit HEAD contains. Diffed
against a newer `origin/main`, HEAD reports every commit main gained since as
its own change: once version-at-land bumps `Cargo.toml` on main, the gates
fail with "Version files are owned by version-at-land" or ask for a skill
update. The other way round, a skill update on main hides a missing one.

So the base is the merge base with `origin/<base>`. A `workflow_dispatch` or
the pre-push hook has the bare branch head, and that is where it left main. A
`pull_request` run has GitHub's merge of the head into the base, and that is
the base's tip at the time of the merge; main can move on before the run
fetches it.

usage: resolve_diff_base.py --event EVENT [--base-ref REF] [--default-branch main]
"""
from __future__ import annotations

import argparse
import subprocess
import sys


def resolve(event: str, base_ref: str, default_branch: str, cwd: str | None = None) -> str:
    branch = (base_ref if event == "pull_request" else "") or default_branch
    result = subprocess.run(
        ["git", "merge-base", f"origin/{branch}", "HEAD"],
        cwd=cwd,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0 or not result.stdout.strip():
        raise SystemExit(
            f"cannot find where HEAD left origin/{branch}: {result.stderr.strip()}"
        )
    return result.stdout.strip()


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--event", required=True)
    parser.add_argument("--base-ref", default="")
    parser.add_argument("--default-branch", default="main")
    args = parser.parse_args(argv)
    print(resolve(args.event, args.base_ref, args.default_branch))
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
