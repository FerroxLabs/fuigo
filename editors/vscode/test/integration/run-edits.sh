#!/bin/bash
# Extension-host test of the edit write path (no agent needed): VS Code headless under xvfb.
# usage (from editors/vscode, after `npm run build && npm run compile-tests`): test/integration/run-edits.sh [run-dir]
set -euo pipefail
HERE=$(cd "$(dirname "$0")/../.." && pwd)
R=$(realpath -m "${1:-$HERE/.vscode-test/run-edits}")
rm -rf "$R"; mkdir -p "$R/home/vscode-user" "$R/work"
cd "$HERE"
node out-test/test/integration/runTest.js download
HOME=$R/home SUITE=edits timeout 600 xvfb-run -a node out-test/test/integration/runTest.js run "$R/work"
