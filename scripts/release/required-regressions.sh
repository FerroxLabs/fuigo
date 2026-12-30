#!/usr/bin/env bash
# The regressions a release must pass. Every cargo call names the same packages: calls with different
# packages pick different features and rebuild the same crates again and again.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
built=$(mktemp)
trap 'rm -f "$built"' EXIT

packages=()
for p in config-types extra-ca hooks mcp memory sampler secrets shell shell-base telemetry tools update workflow; do
  packages+=(-p "fuigo-$p")
done
integration=(--test credential_redirects --test fluxrouter_cache_bypass --test p86_configured_credentials_stay_out_of_children)
# The packages' own tests compile one at a time: side by side they need over 20 GB, the largest alone 14.5.
cargo test --locked "${packages[@]}" "${integration[@]}" --no-run
CARGO_BUILD_JOBS=1 cargo test --locked "${packages[@]}" --lib "${integration[@]}" --no-run --message-format=json > "$built"

# run PACKAGE TARGET [FILTER]: "lib" is the package's own tests. No matching test is a failure, not a pass.
run() {
  local package=fuigo-$1 target=$2 filter=${3:-} found dir out
  found=$(python3 -I - "$built" "$package" "$target" <<'PY'
import json, os, sys
built, package, target = sys.argv[1:]
hits = set()
for line in open(built):
    if not line.startswith("{"):
        continue
    item = json.loads(line)
    if item.get("reason") != "compiler-artifact" or not item.get("executable") or not item["profile"]["test"]:
        continue
    folder = os.path.dirname(item["manifest_path"])
    name = "lib" if "lib" in item["target"]["kind"] else item["target"]["name"]
    if os.path.basename(folder) == package and name == target:
        hits.add(folder + "\t" + item["executable"])
if len(hits) != 1:
    sys.exit(f"{package} {target}: {len(hits)} test programs found, expected one")
print(hits.pop())
PY
  )
  dir=${found%%$'\t'*}
  echo "== $package $target $filter"
  out=$(mktemp)
  (cd "$dir" && CARGO_MANIFEST_DIR=$dir CARGO_PKG_NAME=$package "${found#*$'\t'}" ${filter:+"$filter"} --test-threads=1) 2>&1 | tee "$out"
  if ! grep -qE '^test result: ok\. [1-9][0-9]* passed' "$out"; then
    echo "::error::$package $target $filter: no test ran"
    exit 1
  fi
  rm -f "$out"
}

for p in extra-ca shell-base update workflow secrets telemetry memory config-types; do run "$p" lib; done
for p in shell tools mcp hooks; do run "$p" lib t05_; done
# Credential redirects: a credential-bearing client must not follow a redirect to another origin.
run extra-ca credential_redirects
run sampler credential_redirects
run mcp lib http_policy::
# Ambient and configured credentials never reach a child process: bash tool, hooks, stdio MCP, LSP,
# the persistent-shell scrub and the config loader's registration.
for p in shell tools mcp hooks; do run "$p" lib p86_; done
run tools lib default_shell_policy_
run shell p86_configured_credentials_stay_out_of_children
for p in shell tools; do run "$p" lib t04_; done
run sampler lib actor::request_task::tests
run sampler lib execution_budget
# Release-time proof that Fuigo still sends Flux Router's cache opt-out; no pull-request run covers it.
run sampler fluxrouter_cache_bypass
run shell lib recall_finalization_tests
run shell lib settled_recall_can_complete
python3 -m unittest discover -s scripts/memory-bench -p test_stream_parser.py
