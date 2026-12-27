#!/usr/bin/env bash
# Prove that a pull request's CHANGELOG.md is what the generator writes.
#
# Declaring CHANGELOG.md a generated path in `[review] generated_paths` lets the
# size guard count its lines separately. That is sound only if the committed
# file matches the tag history and published releases (`changelog check` allows
# only the newest version's link to be missing). Pull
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
status=0
report="$(cargo run --quiet --locked --bin shipyard -- changelog check --json)" || status=$?
echo "$report"
if [[ "$status" == 0 ]] && printf '%s' "$report" | python3 -c 'import json,sys; sys.exit(1 if json.load(sys.stdin)["drift"] is not False else 0)'; then
    echo "CHANGELOG.md matches the tag history and published releases."
    exit 0
fi
echo "Could not verify that CHANGELOG.md matches the generator output for the tag history and published releases." >&2
exit 1
