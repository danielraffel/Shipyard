#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; SCRIPT="$ROOT/scripts/install_baseline_collector.sh"; TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT; fake="$TMP/python3"; printf '#!/bin/sh\nexit 0\n' > "$fake"; chmod +x "$fake"
"$SCRIPT" --python "$fake" --collector "$ROOT/scripts/collect_baseline.py" --managed-dir "$TMP/managed" --merge-receipt-source-host m3 --interval 900 >"$TMP/out"; grep -q 'action=dry-run' "$TMP/out"; grep -q 'merge_receipt_source_host=m3' "$TMP/out"; grep -q "source=$ROOT/scripts/collect_baseline.py" "$TMP/out"; grep -q "managed_collector=$TMP/managed/collect_baseline.py" "$TMP/out"; if "$SCRIPT" --python "$fake" --collector "$ROOT/scripts/collect_baseline.py" --interval 899 >/dev/null 2>&1; then exit 1; fi; grep -q -- '--merge-receipts' "$ROOT/launchd/com.danielraffel.shipyard.baseline-collector.plist.template"; grep -q -- '--merge-receipt-health' "$ROOT/launchd/com.danielraffel.shipyard.baseline-collector.plist.template"; grep -q -- '@MERGE_RECEIPT_SOURCE_HOST_ARGS@' "$ROOT/launchd/com.danielraffel.shipyard.baseline-collector.plist.template"; grep -q -- '@WRAPPER@' "$ROOT/launchd/com.danielraffel.shipyard.baseline-collector.plist.template"; echo "baseline collector installer checks passed"
grep -q "merge_receipts=$TMP/managed/merge-receipt-observer/merge-receipts.jsonl" "$TMP/out"; grep -q "merge_receipt_health=$TMP/managed/merge-receipt-observer/merge-receipts.health.json" "$TMP/out"
"$SCRIPT" --python "$fake" --collector "$ROOT/scripts/collect_baseline.py" --managed-dir "$TMP/managed" --merge-receipt-source-host m3 --merge-receipts "$TMP/custom.jsonl" --merge-receipt-health "$TMP/custom.health.json" --interval 900 >"$TMP/explicit"; grep -q "merge_receipts=$TMP/custom.jsonl" "$TMP/explicit"; grep -q "merge_receipt_health=$TMP/custom.health.json" "$TMP/explicit"
if "$SCRIPT" --python "$fake" --collector "$ROOT/scripts/collect_baseline.py" --merge-receipt-source-host 'm3;bad' --interval 900 >/dev/null 2>&1; then exit 1; fi; echo "baseline collector installer checks passed"
FAKE_LAUNCHCTL="$TMP/launchctl"; FAKE_PLUTIL="$TMP/plutil"; printf '#!/bin/sh\nexit 0\n' > "$FAKE_LAUNCHCTL"; printf '#!/bin/sh\nexit 0\n' > "$FAKE_PLUTIL"; chmod +x "$FAKE_LAUNCHCTL" "$FAKE_PLUTIL"
for layout in managed default; do
  test_home="$TMP/$layout-home"
  install_args=()
  installed_dir="$test_home/Library/Application Support/shipyard"
  if [ "$layout" = managed ]; then
    installed_dir="$TMP/installed"
    install_args=(--managed-dir "$installed_dir")
  fi
  HOME="$test_home" SHIPYARD_LAUNCHCTL_BIN="$FAKE_LAUNCHCTL" SHIPYARD_PLUTIL_BIN="$FAKE_PLUTIL" "$SCRIPT" --python "$(command -v python3)" --collector "$ROOT/scripts/collect_baseline.py" ${install_args[@]+"${install_args[@]}"} --interval 900 --install >/dev/null
  for installed_script in collect_baseline.py merge_receipt_handoff.py run_baseline_collector.py; do
    python3 -E "$installed_dir/$installed_script" --help >/dev/null
  done
done
echo "baseline collector installer: 2 layouts, 6 installed script checks passed"
