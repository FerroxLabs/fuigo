# shellcheck shell=bash disable=SC2016,SC2034
# Shared by prepare_test.sh and post_test.sh: a fake runner, stub `npm`, `fuigo` and `gh`, and `step`, which runs a step
# exactly as action.yml declares it (its `env:` and its `run:`), so action.yml is under test too. No network.
set -euo pipefail
ACTION=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
BASH_UNDER_TEST=${BASH_UNDER_TEST:-bash}
T=$(mktemp -d "${TMPDIR:-/tmp}/fuigo-action-test.XXXXXX")
T=$(cd "$T" && pwd -P)
roots_made=$T/review-roots; : > "$roots_made"
cleanup_test() {
  local dir
  while IFS= read -r dir; do case $dir in /tmp/fuigo-review.??????) rm -rf -- "$dir" ;; esac; done < "$roots_made"
  rm -rf -- "${T:?}"
}
trap cleanup_test EXIT

TOKEN=ghs"_"FAKEtokenFAKEtokenFAKEtoken0123 # split, so that secret scanners do not report it
TOKEN_B64=$(printf 'x-access-token:%s' "$TOKEN" | base64 | tr -d '\n')
KEY=fuigo-FAKEproviderKey0123456789
failures=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1"; failures=$((failures + 1)); }
# check <name> <command...>: the command must succeed. refute: it must fail.
check() { local n=$1; shift; if "$@" > /dev/null 2>&1; then ok "$n"; else bad "$n"; fi; }
refute() { local n=$1; shift; if "$@" > /dev/null 2>&1; then bad "$n"; else ok "$n"; fi; }
finish() { echo "$failures failure(s)"; [ "$failures" = 0 ]; }

REAL_GIT=$(command -v git)
STUBS=$T/stubs
mkdir "$STUBS"
# git: records argv and whether the token arrived through the environment, then runs the real one.
cat > "$STUBS/git" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "$T/git.argv"
[ -z "\${GIT_CONFIG_VALUE_1:-}" ] || printf '%s\n' "\$GIT_CONFIG_VALUE_1" >> "$T/git.env"
exec "$REAL_GIT" "\$@"
EOF
# npm: installs the fuigo stub into --prefix and records what it could see.
cat > "$STUBS/npm" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$@" > "$T/npm.argv"; pwd > "$T/npm.cwd"; env > "$T/npm.env"
for d in /tmp/fuigo-review.*/pr; do ls -A "\$d"; done > "$T/npm.pr"
while [ \$# -gt 0 ]; do [ "\$1" != --prefix ] || prefix=\$2; shift; done
mkdir -p "\$prefix/bin"; cp "$STUBS/fuigo-stub" "\$prefix/bin/fuigo"
EOF
# fuigo: records argv (NUL-separated), env and cwd, and prints \$T/answer.json with the exit code in \$T/fuigo.rc.
cat > "$STUBS/fuigo-stub" <<EOF
#!/usr/bin/env bash
printf '%s\0' "\$@" > "$T/fuigo.argv"; env > "$T/fuigo.env"; pwd > "$T/fuigo.cwd"
echo '::error::from-the-model' >&2
cat "$T/answer.json"; exit "\$(cat "$T/fuigo.rc" 2> /dev/null || echo 0)"
EOF
# gh: records argv and the --input body of each call; fails the first call when \$T/gh.refuse exists.
cat > "$STUBS/gh" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "$T/gh.argv"; env > "$T/gh.env"
n=\$(wc -l < "$T/gh.argv" | tr -d ' ')
while [ \$# -gt 0 ]; do [ "\$1" != --input ] || cp "\$2" "$T/gh.body.\$n"; shift; done
if [ -e "$T/gh.refuse" ] && [ "\$n" = 1 ]; then echo "gh: Unprocessable Entity (HTTP 422)" >&2; exit 1; fi
echo '{}'
EOF
chmod +x "$STUBS"/*

# A runner: HOME, RUNNER_TEMP, workspace and runner folder as sibling trees.
new_runner() {
  rm -rf "${T:?}/home" "$T/runner" "$T"/*.argv "$T"/*.env "$T"/npm.* "$T"/fuigo.* "$T"/gh.* "$T/log"
  mkdir -p "$T/home" "$T/runner/_temp" "$T/runner/_work/r/r"
  fake_home=$T/home runner_temp=$T/runner/_temp workspace=$T/runner/_work/r/r runner_workspace=$T/runner/_work/r
  event_name=pull_request
  in_mode=review in_model='' in_effort=high in_max_findings=10 in_fail_on=never in_fuigo_version=''
  in_github_token=$TOKEN in_timeout_secs=900 in_max_turns=40 in_label=fuigo-review
  root='' handoff='' go='' extra_env=()
}

# The value of one expression action.yml uses in an `env:` line; an unknown one fails the test.
expression() {
  local name
  case $1 in
    inputs.*) name=in_${1#inputs.}; name=${name//-/_}; printf '%s' "${!name}" ;;
    github.action_ref) printf %s "${action_ref:-v1.0.52}" ;;
    runner.temp) printf '%s' "$runner_temp" ;;
    steps.prepare.outputs.root) printf '%s' "$root" ;;
    *) echo "unknown expression $1" >&2; return 1 ;;
  esac
}

# step <id>: runs that step of action.yml; its log is $T/log, its exit code is returned.
step() {
  local id=$1 line name value expr run rc=0 envs=()
  awk -v id="$id" '/^    - /{ on = ($0 == "    - id: " id) } on' "$ACTION/action.yml" > "$T/step"
  while IFS= read -r line; do
    name=${line%%:*} value=${line#*: }
    case $value in
      '${{ '*)
        expr=${value#'${{ '}
        value=$(expression "${expr%%' }}'*}")${expr#*' }}'} ;;
    esac
    envs+=("${name// /}=$value")
  done < <(grep -E '^        [A-Z_]+: ' "$T/step")
  run=$(sed -n 's/^      run: //p' "$T/step")
  [ -n "$run" ] || { echo "no step $id"; return 99; }
  : > "$T/output"
  (cd "$workspace" 2> /dev/null || cd /
    # A caller's `env:` (the model key) reaches every step. ${a[@]+...}: an empty array is unset to bash 3.2.
    env -i PATH="$STUBS:$PATH" HOME="$fake_home" RUNNER_TEMP="$runner_temp" RUNNER_WORKSPACE="$runner_workspace" \
      RUNNER_OS="${runner_os:-Linux}" RUNNER_ENVIRONMENT="${runner_environment:-github-hosted}" \
      GITHUB_WORKSPACE="$workspace" GITHUB_EVENT_PATH="$T/event.json" GITHUB_EVENT_NAME="$event_name" \
      GITHUB_REPOSITORY=o/r GITHUB_SERVER_URL="file://$T/origin" GITHUB_OUTPUT="$T/output" \
      GITHUB_ACTION_PATH="$ACTION" FUIGO_API_KEY="$KEY" ${extra_env[@]+"${extra_env[@]}"} "${envs[@]}" \
      "$BASH_UNDER_TEST" --noprofile --norc -eo pipefail -c "${run/#bash /\"$BASH_UNDER_TEST\" }") > "$T/log" 2>&1 || rc=$?
  ! grep -q '^root=' "$T/output" || { root=$(sed -n 's/^root=//p' "$T/output"); echo "$root" >> "$roots_made"; }
  ! grep -q '^handoff=' "$T/output" || handoff=$(sed -n 's/^handoff=//p' "$T/output")
  ! grep -q '^go=' "$T/output" || go=$(sed -n 's/^go=//p' "$T/output")
  return "$rc"
}
rc_of() { local rc=0; "$@" || rc=$?; echo "$rc" > "$T/rc"; }
# step_fails <name> <id> <text>: the step exits 1 with an ::error:: that holds <text>.
step_fails() {
  rc_of step "$2"
  if [ "$(cat "$T/rc")" = 1 ] && grep '^::error::' "$T/log" | grep -qF -- "$3"; then ok "$1"; else bad "$1"; sed 's/^/     | /' "$T/log"; fi
}
step_ok() { rc_of step "$2"; if [ "$(cat "$T/rc")" = 0 ]; then ok "$1"; else bad "$1"; sed 's/^/     | /' "$T/log"; fi; }

# event <action> [label] [head repo]: the payload, with a title, body and branch name that a shell must never run.
make_event() {
  jq -n --arg a "$1" --arg l "${2:-}" --arg r "${3:-o/r}" --arg b "${base_sha:-$(printf '%040d' 1)}" \
    --arg h "${head_sha:-$(printf '%040d' 2)}" --arg evil "\$(touch $T/pwned)\`touch $T/pwned\`\";touch $T/pwned;\"" '
    {action: $a, pull_request: {number: 7, title: $evil, body: $evil, base: {sha: $b},
      head: {sha: $h, ref: $evil, repo: {full_name: $r}}}}
    + (if $l == "" then {} else {label: {name: $l}} end)' > "$T/event.json"
}
