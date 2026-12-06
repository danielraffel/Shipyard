#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
FAKE_SHIPYARD="$TMP/shipyard"
FAKE_PYTHON="$(command -v python3)"
FAKE_LAUNCHCTL="$TMP/launchctl"
cat > "$FAKE_SHIPYARD" <<'EOF'
#!/bin/sh
exit 0
EOF
cat > "$FAKE_LAUNCHCTL" <<'EOF'
#!/bin/sh
printf '%s\n' "$*" >> "${SHIPYARD_TEST_LAUNCHCTL_LOG:?}"
exit 0
EOF
FAKE_PLUTIL="$TMP/plutil"
cat > "$FAKE_PLUTIL" <<EOF
#!$FAKE_PYTHON
import plistlib
import sys
with open(sys.argv[-1], "rb") as source:
    plistlib.load(source)
EOF
chmod +x "$FAKE_PLUTIL"
export SHIPYARD_PLUTIL_BIN="$FAKE_PLUTIL"
chmod +x "$FAKE_SHIPYARD" "$FAKE_LAUNCHCTL"
export HOME="$TMP/home" SHIPYARD_LAUNCHCTL_BIN="$FAKE_LAUNCHCTL" SHIPYARD_TEST_LAUNCHCTL_LOG="$TMP/launchctl.log"
mkdir -p "$HOME"
"$ROOT/scripts/install_merge_receipt_handoff.sh" --repo owner/repo --shipyard "$FAKE_SHIPYARD" --python "$FAKE_PYTHON" --interval 900 >"$TMP/dry"
grep -q 'action=dry-run' "$TMP/dry"
"$ROOT/scripts/install_merge_receipt_handoff.sh" --repo owner/repo --shipyard "$FAKE_SHIPYARD" --python "$FAKE_PYTHON" --interval 900 --install >"$TMP/install"
PLIST="$HOME/Library/LaunchAgents/com.danielraffel.shipyard.merge-receipt-handoff.plist"
[ -f "$PLIST" ]
"$FAKE_PLUTIL" -lint "$PLIST" >/dev/null
grep -q 'bootstrap gui/' "$TMP/launchctl.log"
grep -q 'owner/repo' "$PLIST"
grep -q -- '--base-branch' "$PLIST"
grep -q '<string>com.danielraffel.shipyard.merge-receipt-handoff</string>' "$PLIST"
PRODUCER_SCRIPT="$HOME/Library/Application Support/shipyard/merge_receipt_handoff.py"
[ -f "$PRODUCER_SCRIPT" ]
"$FAKE_PYTHON" "$PRODUCER_SCRIPT" --help >/dev/null
"$ROOT/scripts/install_merge_receipt_handoff.sh" --repo owner/repo --python "$FAKE_PYTHON" \
  --source-host m3 --source-shipyard /Users/danielraffel/.local/bin/shipyard \
  --source-state-dir '/Users/danielraffel/Library/Application Support/shipyard' \
  --interval 900 --install >"$TMP/observer-install"
OBSERVER_PLIST="$HOME/Library/LaunchAgents/com.danielraffel.shipyard.merge-receipt-observer.plist"
[ -f "$OBSERVER_PLIST" ]
"$FAKE_PLUTIL" -lint "$OBSERVER_PLIST" >/dev/null
grep -q '<string>fetch</string>' "$OBSERVER_PLIST"
grep -q '<string>m3</string>' "$OBSERVER_PLIST"
grep -q '<string>--source-shipyard</string>' "$OBSERVER_PLIST"
if grep -q '<string>export</string>' "$OBSERVER_PLIST"; then exit 1; fi
grep -q '<string>com.danielraffel.shipyard.merge-receipt-observer</string>' "$OBSERVER_PLIST"
grep -q 'merge-receipt-observer/merge_receipt_handoff.py' "$OBSERVER_PLIST"
OBSERVER_SCRIPT="$HOME/Library/Application Support/shipyard/merge-receipt-observer/merge_receipt_handoff.py"
[ -f "$OBSERVER_SCRIPT" ]
"$FAKE_PYTHON" "$OBSERVER_SCRIPT" --help >/dev/null
[ "$PRODUCER_SCRIPT" != "$OBSERVER_SCRIPT" ]
echo "merge receipt handoff installer: 2 layouts, 2 installed script checks passed"
