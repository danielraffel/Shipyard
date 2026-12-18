#!/bin/bash
set -eu
export LC_ALL=C

repo="${1:-}"
repo_pattern='^[A-Za-z0-9]+(-[A-Za-z0-9]+)*/[A-Za-z0-9._-]+$'
if [ "$#" -ne 1 ] || [[ ! "$repo" =~ $repo_pattern || "$repo" == *..* || "$repo" == */. ]]; then
  echo "Usage: request-cold-wake.sh <owner/repo>" >&2
  exit 2
fi

clones="${SHIPYARD_STEWARD_CLONES_DIR:-$HOME/.local/share/shipyard-steward}"
mkdir -p -- "$clones/cold-wake"
touch -- "$clones/cold-wake/${repo//\//_}"
