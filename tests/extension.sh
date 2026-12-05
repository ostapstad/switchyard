#!/usr/bin/env bash
# Tests the Tinycast/Raycast extension (extension/dist) against the simulated PC
# and a proxy: every command rendered with a stand-in for the host's @raycast/api.
# Needs: cargo build, and `npm install && npm run build` in extension/.
set -euo pipefail
cd "$(dirname "$0")/.."
[ -d extension/node_modules/react-test-renderer ] || { echo "run: (cd extension && npm install)"; exit 1; }
# The simulated PC and proxy, as tests/e2e.sh starts them (its setup, up to the proxy's start).
setup=$(mktemp)
trap 'rm -f "$setup"' EXIT
sed -n '1,/proxy did not start/p' tests/e2e.sh | sed -e 's/^trap .*//' -e "s|^cd \"\$(dirname \"\$0\")/..\"|cd '$PWD'|" > "$setup"
echo 'trap "kill \$MOCK \$PROXY 2>/dev/null" EXIT' >> "$setup"
echo 'node extension/test/extension.test.js' >> "$setup"
bash "$setup" 2>&1 | grep -v "deprecated"
