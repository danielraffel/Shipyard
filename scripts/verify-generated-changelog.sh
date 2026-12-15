#!/usr/bin/env bash
# Prove that a pull request's CHANGELOG.md is what the generator writes.
#
# `.shipyard/config.toml` declares CHANGELOG.md a generated path, which lets the
# size guard count its lines separately. That is sound only if the committed
# file is regenerable from the tags, so this step fails on any drift. Pull
# requests that do not change CHANGELOG.md have nothing to prove and pass.
set -euo pipefail

git fetch --no-tags origin main:refs/remotes/origin/main
if ! git diff --name-only origin/main...HEAD | grep -qx 'CHANGELOG.md'; then
    echo "CHANGELOG.md is unchanged; nothing to verify."
    exit 0
fi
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
