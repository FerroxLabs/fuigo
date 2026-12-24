#!/usr/bin/env bash
# shellcheck disable=SC1003,SC2016,SC2034 # in_* variables are read by name in common.sh; jq and awk programs
# The gate, review, redact and post steps of the review action, with stub `fuigo` and `gh`, plus the rules action.yml
# must keep. Offline; run it directly. BASH_UNDER_TEST=<bash 3.2> runs the action's scripts under another bash.
# shellcheck source=common.sh
. "$(dirname "${BASH_SOURCE[0]}")/common.sh"
fixtures=$ACTION/test/fixtures

echo '# action.yml'
yml=$ACTION/action.yml
check 'control: the file has run lines' test "$(grep -c '^ *run: ' "$yml")" -ge 6
refute 'every run line is one fixed command' grep -vE '^      run: bash "\$GITHUB_ACTION_PATH/(run\.sh" [a-z]+|post\.sh")$' <(grep -E '^ *(- )?run:' "$yml")
refute 'every uses is pinned to a commit sha' grep -vE 'uses: [a-z/-]+@[0-9a-f]{40} # v' <(grep -E '^ *(- )?uses:' "$yml")
awk '/^    - /{ on = ($0 == "    - id: review") } on' "$yml" > "$T/review.step"
check 'control: the review step was found' grep -q 'run.sh" review' "$T/review.step"
refute 'the review step names no token' grep -iE 'token|secrets\.' "$T/review.step"
for limit in max_diff_mb=10 max_export_mb=1024; do
  check "the documented limit is the real one ($limit)" grep -qx "$limit" "$ACTION/run.sh"
done
check 'the README names both limits' grep -q '10 MB of diff or 1 GB of files' "$ACTION/README.md"
for n in 1 2; do
  awk -v want="$n" '/^```yaml/ { n++; on = 1; next } /^```/ { on = 0 } on && n == want' "$ACTION/README.md" > "$T/recipe"
  check "recipe $n: both jobs have a time limit" test "$(grep -c '^    timeout-minutes: [0-9]' "$T/recipe")" = 2
  check "recipe $n: one run per pull request, the newest wins" test \
    "$(grep -cE '^concurrency:|^  cancel-in-progress: true|^  group: .*pull_request.number' "$T/recipe")" = 3
  check "recipe $n: another label does not cancel a review" grep -q "group: .*label.name != 'fuigo-review' && github.run_id" "$T/recipe"
done

# A review root as prepare leaves it, with the stub installed.
prepared() {
  new_runner
  rm -rf "$T/disk"
  make_event opened
  root=$(mktemp -d /tmp/fuigo-review.XXXXXX); echo "$root" >> "$roots_made"
  mkdir -p "$root/pr" "$root/in" "$root/home" "$runner_temp/fuigo-bin/bin"
  cp "$fixtures/pr.diff" "$root/in/pr.diff"
  echo 'ROOT-RULES' > "$root/in/guides.md"
  cp "$STUBS/fuigo-stub" "$runner_temp/fuigo-bin/bin/fuigo"
  jq '{text: "", structuredOutput: .}' "$fixtures/findings.json" > "$T/answer.json"
}
# arg_after <flag>: the value that follows the flag in the recorded argv.
arg_after() { tr '\n\0' ' \n' < "$T/fuigo.argv" | awk -v f="$1" 'hit { print; exit } $0 == f { hit = 1 }'; }
has_arg() { tr '\n\0' ' \n' < "$T/fuigo.argv" | grep -qxF -- "$1"; }

echo '# 5. the model step: argv and environment'
prepared
in_model=some-model
extra_env=(GITHUB_TOKEN="$TOKEN" GH_TOKEN="$TOKEN" "INPUT_GITHUB-TOKEN=$TOKEN" ACTIONS_RUNTIME_TOKEN="$TOKEN"
  ACTIONS_ID_TOKEN_REQUEST_TOKEN="$TOKEN" FUIGO_FOLDER_TRUST=0)
step_ok 'review succeeds' review
check 'the skill gets the diff file' has_arg "/review high --diff-file $root/in/pr.diff --max-findings 10"
for flag in --trust --yolo --dangerously-skip-permissions --permission-mode --allow; do refute "no $flag" has_arg "$flag"; done
check 'read-only tools' test "$(arg_after --tools)" = read_file,grep,list_dir
arg_after --json-schema > "$T/schema"
check 'the schema is JSON text, not a path' jq -e 'type == "object"' "$T/schema"
for r in /proc /sys "$T/home" "$runner_temp" "$workspace" "$T/runner"; do
  check "Read is denied under $r" has_arg "Read($r/**)"
  check "Grep is denied under $r" has_arg "Grep($r/**)"
done
refute 'no macOS alias on Linux' has_arg 'Read(/System/Volumes/**)'
check 'the working folder is under /tmp' test "$(arg_after --cwd)" = "$root/pr"
check 'the rules are the guides file' test "$(arg_after --rules)" = ROOT-RULES
check 'the model input is passed' test "$(arg_after -m)" = some-model
check 'control: the model key reaches fuigo' grep -qx "FUIGO_API_KEY=$KEY" "$T/fuigo.env"
refute 'no GitHub token reaches fuigo under any name' grep -F "$TOKEN" "$T/fuigo.env"
check 'the folder trust check cannot be switched off' grep -qx FUIGO_FOLDER_TRUST=1 "$T/fuigo.env"
check 'a fresh FUIGO_HOME' grep -qx "FUIGO_HOME=$root/home" "$T/fuigo.env"
# The runner would execute the stub's `::error::` line: it must come after stop-commands and before the resume line.
check 'workflow commands in model output are off' awk '
  /^::stop-commands::/ { t = substr($0, 18); next }
  t != "" && $0 == "::" t "::" { t = ""; next }
  /^::error::from-the-model$/ { seen = 1; if (t == "") bad = 1 }
  END { exit !(seen && !bad) }' "$T/log"

echo '# 5b. other spellings of the same folders'
prepared; runner_os=macOS; mkdir "$T/disk"; ln -s "$T/disk" "$T/home/link"; fake_home=$T/home/link
step_ok 'review succeeds' review
runner_os=
for r in /System/Volumes /.vol /.nofollow /.resolve "$T/home/link" "$T/disk"; do
  check "Read is denied under $r" has_arg "Read($r/**)"
  check "Grep is denied under $r" has_arg "Grep($r/**)"
done

echo '# the model run fails'
prepared; echo 3 > "$T/fuigo.rc"
step_fails 'a failed run' review 'exit code 3'
prepared; echo '{"text":"","structuredOutputError":"output does not match"}' > "$T/answer.json"
step_fails 'no structured output' review 'Fuigo returned no findings'
check 'the reason is in the log' grep -q 'output does not match' "$T/log"
prepared; : > "$T/answer.json"
step_fails 'no output at all' review 'Fuigo returned no findings'

echo '# 2. redaction'
prepared
jq --arg k "leak $KEY and $TOKEN" '{structuredOutput: (.summary = $k | .findings[0].body = $k | .findings[0][$k] = 1)}' \
  "$fixtures/findings.json" > "$T/answer.json"
step_ok 'review succeeds' review
check 'control: the answer holds the key' grep -qF "$KEY" "$root/out.json"
step_ok 'redact succeeds' redact
check 'the values are replaced' test "$(jq -r .summary "$handoff/findings.json")" = 'leak [redacted] and [redacted]'
refute 'neither value is in the artifact' grep -rqF -e "$KEY" -e "$TOKEN" "$handoff"
check 'the artifact names the commit' jq -e '.number == 7 and (.head_sha | length == 40)' "$handoff/meta.json"

echo '# 3. the gate'
gate_is() { # <name> <go> <notice text>
  go=
  rc_of step gate
  if [ "$(cat "$T/rc")" = 0 ] && [ "$go" = "$2" ] && { [ -z "$3" ] || grep -E '^::(notice|warning)::' "$T/log" | grep -qF -- "$3"; }; then
    ok "$1"
  else bad "$1"; sed 's/^/     | /' "$T/log"; fi
}
for mode in review post; do
  new_runner; in_mode=$mode
  make_event opened; gate_is "$mode: a same-repo PR runs" true ''
  make_event opened '' stranger/r; gate_is "$mode: a fork PR is skipped with the notice" '' 'Fork PR: secrets are not available'
  make_event labeled bug; gate_is "$mode: another label is skipped" '' 'Another label'
  make_event labeled fuigo-review; gate_is "$mode: the label runs" true ''
  event_name=pull_request_target
  make_event labeled fuigo-review stranger/r; gate_is "$mode: the fork recipe runs" true ''
  make_event labeled bug stranger/r; gate_is "$mode: the fork recipe skips another label" '' 'Another label'
  make_event synchronize '' stranger/r; step_fails "$mode: pull_request_target without a label event" gate 'only on the labeled event'
done
runner_environment=self-hosted
make_event labeled fuigo-review stranger/r; gate_is 'a self-hosted runner warns on the fork recipe' true 'ephemeral'
runner_environment=
new_runner; make_event opened; event_name=workflow_run; step_fails 'another event' gate 'pull_request and pull_request_target events only'
new_runner; runner_os=Windows; step_fails 'Windows' gate 'does not support Windows'; runner_os=
new_runner; in_effort='high --comment'; step_fails 'a bad effort' gate effort
new_runner; in_max_findings='10 --fix'; step_fails 'a bad max-findings' gate max-findings
new_runner; in_fail_on=always; step_fails 'a bad fail-on' gate fail-on
check 'the later steps depend on the gate' test "$(grep -cE "if: steps.gate.outputs.go == 'true' && inputs.mode == '(review|post)'" "$yml")" = 6

# The artifact as the post job downloads it.
posted() {
  new_runner
  in_mode=post in_fail_on=${fail_on:-never}
  make_event "${1:-opened}" "${2:-}"
  mkdir "$runner_temp/fuigo-review-in"
  cp "$fixtures/findings.json" "$fixtures/pr.diff" "$runner_temp/fuigo-review-in/"
  jq '{number: .pull_request.number, head_sha: .pull_request.head.sha}' "$T/event.json" > "$runner_temp/fuigo-review-in/meta.json"
  findings=$runner_temp/fuigo-review-in/findings.json
}
body() { jq -e "$1" "$T/gh.body.1"; }

echo '# 1 and 6. placement'
posted
step_ok 'post succeeds' post
check 'one review, as a comment, on the head commit' body '.event == "COMMENT" and (.commit_id | test("^0*2$"))'
check 'one call' test "$(wc -l < "$T/gh.argv" | tr -d ' ')" = 1
check 'the in-hunk findings are inline, the Important one first' body '[.comments[] | [.path, .line, .side]] ==
  [["src/a.rs", 3, "RIGHT"], ["src/with space.rs", 1, "RIGHT"], ["src/a.rs", 23, "RIGHT"]]'
check 'a range inside one hunk is a multi-line comment' body '.comments[2] | .start_line == 22 and .start_side == "RIGHT"'
check 'a suggestion is a suggestion block with a longer fence' body '.comments[0].body | test("\n````suggestion\nlet s = \"```\";\n````$")'
check 'the rest is in the review text' body '.body as $b | ["outside the hunk", "escapes the repo", "absolute path", "range over two hunks?", "line from a fake header"]
  | map(. as $t | $b | contains($t)) == [true, true, true, false, true]'
check 'a range over two hunks is a one-line comment without a suggestion block' body '.comments[1] | has("start_line") | not'
check 'malformed findings are counted, not posted' body '.body | contains("2 malformed finding(s) left out.")'
refute 'mentions and slash commands are broken' grep -E '@octocat|(^|\\n)/merge' "$T/gh.body.1"
check 'control: the mention text is there' grep -q 'octocat' "$T/gh.body.1"
check 'not_checked is shown' body '.body | contains("**Not checked:** callers")'
refute 'fuigo never runs in the post job' test -e "$T/fuigo.argv"
refute 'the model key is dropped from the environment' grep -F "$KEY" "$T/gh.env"
check 'control: the token reaches gh' grep -qx "GH_TOKEN=$TOKEN" "$T/gh.env"

posted
echo '{"findings":[],"summary":"Clean.","not_checked":""}' > "$findings"
step_ok 'no findings' post
check 'says so, with no inline comments' body '.comments == [] and (.body | contains("No findings."))'

posted
jq '.findings[0] as $f | .findings = [range(70) | $f | .title = "t\(.)" | .body = ("x" * 9000)]' "$findings" > "$T/many"; cp "$T/many" "$findings"
step_ok 'too many findings' post
check 'the review stays inside the GitHub limits' body '(.comments | length) == 50 and all(.comments[]; .body | length < 65536)
  and (.body | length < 65536 and contains("20 more finding(s) left out."))'

echo '# GitHub refuses the inline comments'
posted; : > "$T/gh.refuse"
step_ok 'post retries once' post
check 'with everything in the review text' jq -e '.comments == [] and (.body | contains("off by one"))' "$T/gh.body.2"

posted; : > "$T/gh.refuse"
jq '.findings[0] as $f | .findings = [range(30) | $f | .title = "t\(.)" | .body = ("x" * 4000)] | .not_checked = "NOT-CHECKED-KEPT"' "$findings" > "$T/big"; cp "$T/big" "$findings"
step_ok 'post retries with more text than fits' post
check 'whole findings only, Not checked kept, the omitted count is true' jq -e '
  ([.body | scan("x{4000}")] | length) as $n
  | (.body | length) <= 60000 and $n > 0 and $n < 30 and (.body | contains("NOT-CHECKED-KEPT"))
    and (.body | contains("\(30 - $n) more finding(s) did not fit"))' "$T/gh.body.2"

echo '# a wrong artifact'
posted; echo '{"number":8,"head_sha":"x"}' > "$runner_temp/fuigo-review-in/meta.json"
step_fails 'another commit' post 'belongs to another commit'
posted; echo '{"findings":"x"}' > "$findings"; step_fails 'a wrong shape' post 'does not match schema.json'
posted; rm "$findings"; step_fails 'a missing file' post 'has no findings.json'
refute 'nothing was posted' test -e "$T/gh.argv"

echo '# 4. fail-on'
fail_on=important
posted; step_fails 'an Important finding fails the job' post '1 Important finding(s)'
check 'after the review is posted' test -e "$T/gh.body.1"
posted; jq '.findings |= map(select(type != "object" or .grade != "important"))' "$findings" > "$T/rest"; cp "$T/rest" "$findings"
step_ok 'without one it passes' post
fail_on=never
posted; step_ok 'never: an Important finding passes' post

echo '# 7. the label'
posted labeled 'fuigo/review now'; in_label='fuigo/review now'
step_ok 'post in label mode' post
check 'removes the label, after the review' test "$(tail -n 1 "$T/gh.argv")" = 'api --method DELETE repos/o/r/issues/7/labels/fuigo%2Freview%20now'
check 'control: the review came first' grep -q 'method POST' <(head -n 1 "$T/gh.argv")
posted
step_ok 'post without a label' post
refute 'removes nothing' grep -q DELETE "$T/gh.argv"
refute 'no PR text ran' test -e "$T/pwned"

finish
