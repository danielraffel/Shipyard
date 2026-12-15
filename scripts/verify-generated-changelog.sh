#!/usr/bin/env bash
# Prove that a pull request's CHANGELOG.md is what the generator writes.
#
# Declaring CHANGELOG.md a generated path in `[review] generated_paths` lets the
# size guard count its lines separately. That is sound only if the committed
# file is regenerable from the tags, so this step fails on any drift. Pull
# requests that do not change CHANGELOG.md have nothing to prove and pass.
set -euo pipefail

git fetch --no-tags origin main:refs/remotes/origin/main
# --quiet exits 0 for no change and 1 for a change; any other status is a git
# failure, which must stop the step rather than read as "unchanged".
status=0
git diff --quiet origin/main...HEAD -- CHANGELOG.md || status=$?
case "$status" in
    0)
        echo "CHANGELOG.md is unchanged; nothing to verify."
        exit 0
        ;;
    1) ;;
    *)
        echo "git diff failed (status $status); cannot tell whether CHANGELOG.md changed." >&2
        exit "$status"
        ;;
esac
git fetch --tags --force origin
report="$(cargo run --quiet --locked --bin shipyard -- changelog check --json)"
echo "$report"
# `changelog check` exits 0 on drift; the verdict is the `drift` field.
if printf '%s' "$report" | python3 -c 'import json,sys; sys.exit(1 if json.load(sys.stdin)["drift"] is not False else 0)'; then
    echo "CHANGELOG.md matches the tags."
else
    echo "CHANGELOG.md differs from what the generator writes from the tags." >&2
    exit 1
fi
