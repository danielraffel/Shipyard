#!/usr/bin/env python3
"""Reject new hardcoded fleet identities in non-test Rust source."""

from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
ALLOWLIST = {
    "src/repo_profile.rs": "compatibility profiles are the single policy boundary",
}
PATTERN = re.compile(r"Generous-Corp/|(?:^|[^A-Za-z])(m1|m3|m5|m5s|macmini|studio)(?:[^A-Za-z]|$)|fleet-handbook")

def main() -> int:
    failures = []
    diff = subprocess.run(
        ["git", "diff", "--unified=0", "origin/main", "--", "src"],
        cwd=ROOT, capture_output=True, text=True, check=False,
    ).stdout
    current = None
    line_number = 0
    for line in diff.splitlines():
        if line.startswith("+++ b/"):
            current = line[6:]
            line_number = 0
        elif line.startswith("@@"):
            line_number = int(line.split("+")[1].split(",")[0].split()[0])
        elif line.startswith("+") and not line.startswith("+++") and current:
            if "/tests/" not in current and not current.endswith("_tests.rs") and not current.endswith("/tests.rs") and current not in ALLOWLIST and PATTERN.search(line[1:]):
                failures.append(f"{current}:{line_number}: {line[1:].strip()}")
            line_number += 1
        elif line and not line.startswith("-"):
            line_number += 1
    if failures:
        print("hardcoded repository or fleet host in non-test source:", file=sys.stderr)
        print("\n".join(failures), file=sys.stderr)
        return 1
    print("portability source selftest: PASS")
    return 0

if __name__ == "__main__":
    raise SystemExit(main())
