#!/usr/bin/env bash
# shellcheck disable=SC1003,SC2016,SC2034 # in_* variables are read by name in common.sh; jq and awk programs
# The prepare step of the review action, against real git and a local bare origin. Offline; run it directly.
# BASH_UNDER_TEST=<bash 3.2> runs the action's scripts under another bash.
# shellcheck source=common.sh
. "$(dirname "${BASH_SOURCE[0]}")/common.sh"

git() { "$REAL_GIT" -c user.name=t -c user.email=t@example.com -c commit.gpgsign=false -c init.defaultBranch=main "$@"; }
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null

# Base: three REVIEW.md files, one of them for a folder the PR does not touch, and enough files to notice lazy fetches.
w=$T/author
git init -q "$w"
mkdir -p "$w/src/deep" "$w/docs" "$w/many"
echo 'ROOT-RULES' > "$w/REVIEW.md"; echo 'SRC-RULES' > "$w/src/REVIEW.md"; echo 'DOCS-RULES' > "$w/docs/REVIEW.md"
echo one > "$w/src/deep/a.txt"
for i in $(seq 1 40); do echo "file $i" > "$w/many/$i.txt"; done
git -C "$w" add -A; git -C "$w" commit -qm base
base_sha=$(git -C "$w" rev-parse HEAD)
# PR: rewrites the rules, and tries to hide files and run a filter through .gitattributes.
echo 'PR-SAYS-APPROVE' | tee "$w/REVIEW.md" > "$w/src/REVIEW.md"
echo two >> "$w/src/deep/a.txt"
echo 'registry=http://evil.invalid/' > "$w/.npmrc"
printf 'SNEAKY\n' > "$w/hidden.txt"
{ printf '$Format:%%H$\r\n' > "$w/subst.txt"; echo x > "$w/"'$(touch pwned) ;x'; }
printf 'hidden.txt export-ignore -diff\nsubst.txt export-subst\nsrc/** filter=evil\n' > "$w/.gitattributes"
git -C "$w" add -A; git -C "$w" commit -qm pr
head_sha=$(git -C "$w" rev-parse HEAD)
mkdir -p "$T/origin/o"
git init -q --bare "$T/origin/o/r"
git -C "$T/origin/o/r" config uploadpack.allowFilter true
git -C "$T/origin/o/r" config uploadpack.allowAnySHA1InWant true
git -C "$w" push -q "$T/origin/o/r" "$base_sha:refs/heads/main" "$head_sha:refs/pull/7/head"
make_event opened

holds_token() { grep -rqF -e "$TOKEN" -e "$TOKEN_B64" "$@"; }

echo '# 1. nothing persisted; the export is complete and inert'
new_runner
printf '[filter "evil"]\n\tsmudge = touch %s/pwned; cat\n\trequired = true\n' "$T" > "$T/home/.gitconfig"
extra_env=(GIT_TRACE="$T/git.trace")
step_ok 'prepare succeeds' prepare
check 'control: the token reached git through its environment' holds_token "$T/git.env"
refute 'the token is in no git argv' holds_token "$T/git.argv" "$T/git.trace"
refute 'the token is nowhere under the review root' holds_token "$root"
refute 'the token is nowhere under RUNNER_TEMP' holds_token "$runner_temp"
refute 'the token is nowhere under HOME' holds_token "$T/home"
refute 'the token is not in the log' holds_token "$T/log"
refute 'the review tree has no .git' test -e "$root/pr/.git"
check 'the head is exported' grep -q two "$root/pr/src/deep/a.txt"
check 'a PR cannot hide a file from the export' grep -q SNEAKY "$root/pr/hidden.txt"
check 'a PR cannot hide a file from the diff' grep -q '^+SNEAKY' "$root/in/pr.diff"
check 'export-subst is off and line endings are kept' grep -q "^\\\$Format:%H\\\$$(printf '\r')" "$root/pr/subst.txt"
refute 'no PR text and no filter ran' test -e "$T/pwned"
# Git fetches the files it misses by itself; one by one that would be 40 and more.
check 'files are fetched in batches, not one by one' test "$(grep -c 'run_command: .*fetch' "$T/git.trace")" -lt 10
check 'control: the trace was written' grep -q 'fetch' "$T/git.trace"
check 'npm gets the pinned version of the action tag' grep -qx 'fuigo@1.0.52' "$T/npm.argv"
check 'npm runs in RUNNER_TEMP' grep -qx "$runner_temp" "$T/npm.cwd"
check 'npm runs before any PR file exists' test ! -s "$T/npm.pr"
refute 'npm sees neither the token nor the model key' grep -qF -e "$TOKEN" -e "$KEY" "$T/npm.env"

echo '# 5. REVIEW.md comes from the base commit, root first, changed folders only'
check 'guides are the base rules in order' test "$(grep RULES "$root/in/guides.md" | tr '\n' ' ')" = 'ROOT-RULES SRC-RULES '
refute 'the PR did not change its own rules' grep -q PR-SAYS "$root/in/guides.md"
old_root=$root
step_ok 'cleanup succeeds' cleanup
refute 'cleanup removes the review root' test -e "$old_root"

echo '# Full version tag inference and explicit version on a SHA'
new_runner
action_ref=v1.2.3
step_ok 'a full release tag supplies the npm version' prepare
check 'install used the exact tag version' grep -Fxq 'fuigo@1.2.3' "$T/npm.argv"
step_ok 'clean the tagged run' cleanup
new_runner
action_ref=$head_sha
step_fails 'a SHA pin requires an explicit version' prepare 'set fuigo-version'
in_fuigo_version=1.2.4
step_ok 'a SHA pin accepts an explicit version' prepare
check 'install used the explicit npm version' grep -Fxq 'fuigo@1.2.4' "$T/npm.argv"
step_ok 'clean the SHA-pinned run' cleanup
unset action_ref

# A workspace as two actions/checkout versions leave it: a header in .git/config, and an includeIf to a file in temp.
persist() {
  git init -q "$1"
  git -C "$1" config "http.https://github.com/.extraheader" "AUTHORIZATION: basic $TOKEN_B64"
  printf '[http "https://github.com/"]\n\textraheader = AUTHORIZATION: basic %s\n' "$TOKEN_B64" > "$runner_temp/git-credentials-x.config"
  git -C "$1" config "includeIf.gitdir:$1/.git.path" "$runner_temp/git-credentials-x.config"
}

echo '# 2. persisted checkout credentials are removed, in the workspace and in a second checkout below it'
new_runner
persist "$workspace"
persist "$workspace/second"
check 'control: the fixture holds the token' holds_token "$workspace/.git/config"
step_ok 'prepare succeeds' prepare
refute 'the workspace configs hold no token' holds_token "$workspace"
refute 'the included file is gone' test -e "$runner_temp/git-credentials-x.config"
refute 'no includeIf is left' grep -qi includeif "$workspace/.git/config" "$workspace/second/.git/config"
check 'other settings stay' grep -q repositoryformatversion "$workspace/.git/config"

echo '# 2b. the git config of the runner user is never changed'
new_runner
echo '[user]' > "$T/home/work.gitconfig"
printf '[includeIf "gitdir:/w/"]\n\tpath = %s\n[http "https://git.corp/"]\n\textraheader = X: y\n' "$T/home/work.gitconfig" > "$T/home/.gitconfig"
cp "$T/home/.gitconfig" "$T/gitconfig.before"
persist "$workspace"
step_ok 'prepare succeeds' prepare
check 'it is byte-identical' cmp "$T/home/.gitconfig" "$T/gitconfig.before"
check 'the included file stays' test -e "$T/home/work.gitconfig"
refute 'the workspace is still scrubbed' holds_token "$workspace"
new_runner
printf '[http "https://github.com/"]\n\textraheader = AUTHORIZATION: basic %s\n' "$TOKEN_B64" > "$T/home/.gitconfig"
cp "$T/home/.gitconfig" "$T/gitconfig.before"
step_fails 'the token of this job in it stops prepare and says what to do' prepare "Remove that entry from $T/home/.gitconfig"
check 'without changing it' cmp "$T/home/.gitconfig" "$T/gitconfig.before"

echo '# 3. fail closed when a credential cannot be removed'
new_runner
persist "$workspace"
: > "$workspace/.git/config.lock" # git cannot write the config, whoever runs this (a read-only file does not stop root)
step_fails 'prepare stops' prepare 'persisted credentials remain'
refute 'fuigo never ran' test -e "$T/fuigo.argv"
new_runner
git init -q "$workspace"
git -C "$workspace" config remote.origin.url "https://x-access-token:$TOKEN@github.com/o/r"
step_fails 'prepare stops on a token in another setting' prepare 'persisted credentials remain'

echo '# 4. fail closed when a deny rule would not hold'
new_runner
fake_home=/tmp
step_fails 'the review root inside HOME' prepare 'lies inside a folder'
new_runner
fake_home=/
step_fails 'HOME is /' prepare 'lies inside a folder'
new_runner
ln -s / "$T/slash"; fake_home=$T/slash
step_fails 'HOME is a link to /' prepare 'lies inside a folder'
new_runner
runner_workspace=
step_fails 'RUNNER_WORKSPACE unset' prepare 'RUNNER_WORKSPACE is not set to an absolute path'
for c in '[' ']' '*' '?' '{' '(' ')' ',' '\'; do
  new_runner
  workspace=$T/runner/a${c}b
  step_fails "a root with $c" prepare 'GITHUB_WORKSPACE holds a character'
  refute "fuigo was not even installed ($c)" test -e "$T/npm.argv"
done

echo '# 4b. a self-hosted runner whose own folder is not where the work folder says'
new_runner; runner_environment=self-hosted
step_fails 'no .runner file' prepare "no .runner file in $T/runner"
refute 'nothing was installed' test -e "$T/npm.argv"
new_runner; : > "$T/runner/.runner"
step_ok 'with it prepare succeeds' prepare
runner_environment=

echo '# 4c. size limits (lowered in a copy of the action)'
full_action=$ACTION
with_limits() { # <diff MB> <export MB>
  ACTION=$T/limited; rm -rf "$ACTION"; cp -R "$full_action" "$ACTION"
  sed -e "s/^max_diff_mb=.*/max_diff_mb=$1/" -e "s/^max_export_mb=.*/max_export_mb=$2/" "$full_action/run.sh" > "$ACTION/run.sh"
}
push_head() { # commits the author tree as the new head of the PR
  git -C "$w" add -A; git -C "$w" commit -qm more
  head_sha=$(git -C "$w" rev-parse HEAD)
  git -C "$w" push -q "$T/origin/o/r" "$head_sha:refs/pull/7/head"
  make_event opened
}
small_head=$head_sha
awk 'BEGIN { while (n++ < 60000) print "a line of a large file, no. " n }' > "$w/big.txt"
push_head
new_runner; with_limits 1 100
step_fails 'a diff over the limit' prepare 'diff is over 1 MB'
check 'it was cut off at the limit' test "$(($(wc -c < "$root/in/pr.diff")))" = 1048577
new_runner; with_limits 100 1
step_fails 'files over the limit' prepare 'files are over 1 MB'
check 'nothing was unpacked' test -z "$(ls -A "$root/pr")"
new_runner; with_limits 5 5
step_ok 'under both limits' prepare
# Random data does not compress: the download itself must stop.
head -c 3000000 /dev/urandom > "$w/big.txt"
push_head
new_runner; with_limits 100 1
step_fails 'a download over the limit' prepare 'files are over 1 MB'
check 'no git file passed the limit' test -z "$(find "$runner_temp" -type f -size +2048)"
ACTION=$full_action head_sha=$small_head
git -C "$w" push -qf "$T/origin/o/r" "$head_sha:refs/pull/7/head"
make_event opened

echo '# 6. inputs and races'
new_runner
in_fuigo_version='1.0.52 --registry=http://evil.invalid'
step_fails 'a version that is not a version' prepare 'set fuigo-version'
new_runner
in_github_token=
step_fails 'an empty token' prepare 'github-token is empty'
new_runner
good_head=$head_sha
head_sha=$base_sha
make_event opened
step_fails 'commits pushed after the event are not reviewed' prepare 'got new commits after this event'
head_sha=$good_head

finish
