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

def _brace_delta(line: str) -> int:
    """Count Rust braces without counting braces inside strings or comments."""
    code = re.sub(r'"(?:\\.|[^"\\])*"', '""', line)
    code = re.sub(r"'(?:\\.|[^'\\])*'", "''", code)
    return code.split("//", 1)[0].count("{") - code.split("//", 1)[0].count("}")


def inline_test_lines(path: Path) -> set[int]:
    """Return source lines inside inline ``#[cfg(test)]`` modules."""
    try:
        lines = path.read_text().splitlines()
    except OSError:
        return set()
    test_lines: set[int] = set()
    index = 0
    while index < len(lines):
        if not re.match(r"\s*#\[cfg\(test\)\]", lines[index]):
            index += 1
            continue
        module = index + 1
        while module < len(lines) and (
                not lines[module].strip()
                or lines[module].lstrip().startswith("//")
                or lines[module].lstrip().startswith("#[")
        ):
            module += 1
        if module == len(lines) or not re.search(
                r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+[A-Za-z_][A-Za-z0-9_]*\s*\{",
                lines[module],
        ):
            index += 1
            continue
        depth = _brace_delta(lines[module])
        cursor = module
        while cursor < len(lines) and depth > 0:
            test_lines.add(cursor + 1)
            cursor += 1
            if cursor < len(lines):
                depth += _brace_delta(lines[cursor])
        index = cursor
    return test_lines


def main() -> int:
    failures = []
    diff_result = subprocess.run(
        ["git", "diff", "--unified=0", "origin/main", "--", "src"],
        cwd=ROOT, capture_output=True, text=True, check=False,
    )
    if diff_result.returncode != 0:
        detail = diff_result.stderr.strip() or "git diff returned a non-zero status"
        print(f"portability source selftest: cannot inspect origin/main: {detail}", file=sys.stderr)
        return 2
    diff = diff_result.stdout
    current = None
    line_number = 0
    test_line_cache: dict[str, set[int]] = {}
    for line in diff.splitlines():
        if line.startswith("+++ b/"):
            current = line[6:]
            line_number = 0
        elif line.startswith("@@"):
            line_number = int(line.split("+")[1].split(",")[0].split()[0])
        elif line.startswith("+") and not line.startswith("+++") and current:
            if current not in test_line_cache:
                test_line_cache[current] = inline_test_lines(ROOT / current)
            in_test = line_number in test_line_cache[current]
            if (not in_test and "/tests/" not in current and not current.endswith("_tests.rs")
                    and not current.endswith("/tests.rs") and current not in ALLOWLIST
                    and PATTERN.search(line[1:])):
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
