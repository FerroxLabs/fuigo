#!/usr/bin/env bash
# The `review` job of the Fuigo review action: run.sh gate|prepare|review|redact|cleanup (see action.yml).
#
# The boundary: no credential is readable while the model runs. `prepare` holds the GitHub token and no model key, and
# leaves no credential on disk; `review` holds the model key and no GitHub token. PR text is only ever data: no title,
# body or branch name is read at all, file names and contents never reach a command line, and nothing from the PR runs.
# Must work in bash 3.2 (macOS runners).
set -euo pipefail
# Limits on what `prepare` downloads and writes, so that a pull request cannot fill the disk (README.md names them).
max_diff_mb=10
max_export_mb=1024
max_history_mb=5120
# One stream, so that the stop-commands line below is always read before any output it covers.
exec 2>&1

# The runner executes `::command::` lines found in a step's log. Git, tar, npm and model output can carry PR text, so
# commands stay off except inside annotate().
stop=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
echo "::stop-commands::$stop"
trap 'echo "::$stop::"' EXIT
annotate() { printf '::%s::\n::%s::%s\n::stop-commands::%s\n' "$stop" "$1" "$2" "$stop"; }
die() { annotate error "$1"; exit 1; }
event() { jq -r "$1" "$GITHUB_EVENT_PATH"; }
output() { printf '%s=%s\n' "$1" "$2" >> "$GITHUB_OUTPUT"; }
matches() { [[ $1 =~ $2 ]] || die "$3"; }

# A caller's step `env:` reaches every step of a composite action, so each step drops the secrets it has no use for.
drop_env_secrets() {
  local name
  for name in $(compgen -e | grep -E "$1" || true); do unset "$name"; done
}

# Decides whether this event gets a review (`go=true`). Both modes run it, so the post job skips when review did.
gate() {
  [ "${RUNNER_OS:-}" != Windows ] ||
    die 'The Fuigo review action does not support Windows runners yet: use a Linux or macOS runner.'
  # shellcheck disable=SC2153 # set by action.yml
  matches "$REVIEW_MODE" '^(review|post)$' "mode must be 'review' or 'post'"
  matches "$REVIEW_FAIL_ON" '^(never|important)$' "fail-on must be 'never' or 'important'"
  matches "$REVIEW_EFFORT" '^(low|medium|high|xhigh|max|quick|standard|deep)$' 'effort is not a known level'
  matches "$REVIEW_MAX_FINDINGS" '^([1-9][0-9]*|all)$' "max-findings must be a number or 'all'"
  matches "$REVIEW_MAX_TURNS" '^[1-9][0-9]*$' 'max-turns must be a positive number'
  matches "$REVIEW_TIMEOUT" '^[1-9][0-9]*$' 'timeout-secs must be a positive number'

  local action
  action=$(event .action)
  case $GITHUB_EVENT_NAME in
    pull_request) ;;
    pull_request_target)
      # Untrusted code next to a secret: only a maintainer's label may start it, whatever the workflow's `on:` says.
      [ "$action" = labeled ] || die 'Under pull_request_target this action runs only on the labeled event (see README, fork recipe).' ;;
    *) die 'This action runs on pull_request and pull_request_target events only.' ;;
  esac
  if [ "$action" = labeled ] && [ "$(event .label.name)" != "$REVIEW_LABEL" ]; then
    annotate notice "Another label was added; only '$REVIEW_LABEL' starts a review."
    return
  fi
  if [ "$GITHUB_EVENT_NAME" = pull_request ] && [ "$(event .pull_request.head.repo.full_name)" != "$GITHUB_REPOSITORY" ]; then
    annotate notice "Fork PR: secrets are not available to pull_request runs; a maintainer can add the '$REVIEW_LABEL' label (see README, fork recipe)"
    return
  fi
  if [ "$GITHUB_EVENT_NAME" = pull_request_target ] && [ "${RUNNER_ENVIRONMENT:-}" != github-hosted ]; then
    annotate warning 'Reviewing a fork PR on a self-hosted runner: use an ephemeral runner. Files outside the denied folders are readable to the model.'
  fi
  output go true
}

# The permission check compares the path the model gives and that path with its links resolved, so a root that is itself
# a link needs both spellings.
add_root() {
  local physical
  physical=$(cd "$1" 2> /dev/null && pwd -P) || physical=$1
  roots+=("${1%/}")
  [ "$physical" = "$1" ] || roots+=("${physical%/}")
}

# Fills `roots`, the trees the model may not read. Fails closed on any value that would make a deny rule miss silently.
deny_roots() {
  local name value root
  roots=(/proc /sys)
  # macOS shows the whole disk again under these, and resolving links does not lead back to the normal path.
  [ "${RUNNER_OS:-}" != macOS ] || roots+=(/System/Volumes /.vol /.nofollow /.resolve)
  for name in HOME RUNNER_TEMP GITHUB_WORKSPACE RUNNER_WORKSPACE; do
    value=${!name:-}
    case $value in
      /*) ;;
      *) die "$name is not set to an absolute path" ;;
    esac
    # The runner's own folder: its `.credentials` live there on a self-hosted runner.
    if [ "$name" = RUNNER_WORKSPACE ]; then value=$(dirname "$(dirname "$value")"); fi
    add_root "$value"
    for root in "${roots[@]}"; do
      # `--deny` splits on commas; the others are glob or rule syntax.
      case $root in *[]\*\?\[{}\(\),\\]* | *$'\n'*) die "$name holds a character that a deny rule cannot carry" ;; esac
    done
  done
  # `value` is now the runner folder, worked out from the work folder. A runner set up with another work folder keeps its
  # credentials somewhere else, where no deny rule covers them.
  if [ "${RUNNER_ENVIRONMENT:-}" != github-hosted ] && [ ! -e "$value/.runner" ]; then
    die "There is no .runner file in $value, so the runner's own credentials could be readable to the model. Set the runner up with its default work folder (_work, inside the runner's folder)."
  fi
}

under_root() {
  local root
  for root in "${roots[@]}"; do
    case $1/ in "$root"/*) return 0 ;; esac
  done
  return 1
}

# Git's own view of persisted checkout credentials, NUL-separated (scope, origin, key\nvalue), for every
# repository in the workspace. The runner user's own config is listed too but never changed: on a self-hosted runner that
# would be permanent, and the model cannot read the home folder. A caller's `actions/checkout` may have left one; where differs per version.
cred_re='^(http\..*\.extraheader|includeif\..*\.path)$'
list_persisted() {
  local rc=0
  # safe.directory: a repository owned by another user must be listed, not skipped.
  git -c safe.directory='*' -C "$1" config --show-scope --show-origin -z --get-regexp "$cred_re" > "$2" || rc=$?
  [ "$rc" -le 1 ] || die 'could not read the git config of the workspace'
}
workspace_repos() {
  [ ! -d "$GITHUB_WORKSPACE" ] || find "$GITHUB_WORKSPACE" -name .git -prune -print0
}

scrub_persisted() {
  local repo scope origin entry key value list=$git_dir/persisted
  while IFS= read -r -d '' repo; do
    repo=${repo%/.git}
    list_persisted "${repo:-/}" "$list"
    while IFS= read -r -d '' scope && IFS= read -r -d '' origin && IFS= read -r -d '' entry; do
      case $scope in local | worktree) ;; *) continue ;; esac
      key=${entry%%$'\n'*} value=${entry#*$'\n'}
      case $key:$value in
        includeif.*:*/../*) ;;
        includeif.*:"$RUNNER_TEMP"/* | includeif.*:"$GITHUB_WORKSPACE"/*) rm -f -- "$value" ;;
      esac
      echo "removing the git config entry $key ($origin)"
      git -c safe.directory='*' -C "${repo:-/}" config "--$scope" --unset-all "$key" || true
    done < "$list"
  done < <(workspace_repos)
}

assert_no_credential() {
  local repo scope origin entry list=$git_dir/persisted
  while IFS= read -r -d '' repo; do
    repo=${repo%/.git}
    list_persisted "${repo:-/}" "$list"
    while IFS= read -r -d '' scope && IFS= read -r -d '' origin && IFS= read -r -d '' entry; do
      case $scope in
        local | worktree) echo "left in $origin: ${entry%%$'\n'*}"; die 'persisted credentials remain in the workspace (see the log above)' ;;
      esac
    done < "$list"
  done < <(workspace_repos)
  has_no_token "$REVIEW_ROOT" || die 'persisted credentials remain in the review folder'
  has_no_token "$GITHUB_WORKSPACE/.git/config" || die 'persisted credentials remain in the git config of the workspace'
  has_no_token "$HOME/.gitconfig" ||
    die "persisted credentials remain: the git config of the runner user holds this job's GitHub token. Remove that entry from $HOME/.gitconfig, or the earlier step that writes it, and run the job again."
}
has_no_token() {
  local rc=0
  [ -e "$1" ] || return 0
  grep -rqF -f <(printf '%s\n%s\n' "$token" "$auth") "$1" || rc=$?
  # 1 is "no match"; an unreadable file (2) proves nothing.
  [ "$rc" = 1 ]
}

# Git with the token in this one command's environment: never in argv, never in a config file. The empty value first
# clears a header that the runner user's own config sets for the same server; GitHub refuses two.
fetching_git() {
  local key="http.$GITHUB_SERVER_URL/.extraheader"
  GIT_TERMINAL_PROMPT=0 GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0="$key" GIT_CONFIG_VALUE_0='' GIT_CONFIG_KEY_1="$key" \
    GIT_CONFIG_VALUE_1="AUTHORIZATION: basic $auth" git --git-dir="$git_dir" "$@"
}
# limited_git <MB> <git arguments>: no file that git or a fetch it starts writes can pass the limit.
limited_git() {
  (
    ulimit -f "$(($1 * 1024))"
    shift
    fetching_git "$@"
  )
}
# write_limited <file> <MB> <what> <git arguments>: the output, cut off and refused above the limit. The files git
# downloads for it have the export limit.
write_limited() {
  local file=$1 mb=$2 what=$3 rc=0
  shift 3
  limited_git "$max_export_mb" "$@" | head -c "$((mb * 1048576 + 1))" > "$file" || rc=$?
  if [ "$(wc -c < "$file")" -gt "$((mb * 1048576))" ]; then
    die "This pull request is too large to review: its $what over $mb MB."
  fi
  [ "$rc" = 0 ] || die "Git could not prepare this pull request (see the log above), most likely because its files are over $max_export_mb MB."
}

prepare() {
  local token=$REVIEW_GITHUB_TOKEN auth version git_dir number base head path roots guides size
  unset REVIEW_GITHUB_TOKEN
  drop_env_secrets '(_API_KEY|_TOKEN|_SECRET)$'
  [ -n "$token" ] || die 'github-token is empty'
  auth=$(printf 'x-access-token:%s' "$token" | base64 | tr -d '\n')

  version=$REVIEW_FUIGO_VERSION
  if [ -z "$version" ] && [[ $REVIEW_ACTION_REF =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then version=$REVIEW_ACTION_REF; fi
  version=${version#v}
  matches "$version" '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$' \
    'set fuigo-version to a version such as 1.0.52: the action is not pinned to a release tag'
  number=$(event .pull_request.number) base=$(event .pull_request.base.sha) head=$(event .pull_request.head.sha)
  matches "$number" '^[0-9]+$' 'the event has no pull request number'
  matches "$base $head" '^[0-9a-f]{40,64} [0-9a-f]{40,64}$' 'the event has no base and head commit'

  # Under /tmp because the deny rules cover whole trees, RUNNER_TEMP included, and cannot be carved out.
  deny_roots
  REVIEW_ROOT=$(mktemp -d /tmp/fuigo-review.XXXXXX)
  output root "$REVIEW_ROOT"
  if under_root "$REVIEW_ROOT" || under_root "$(cd "$REVIEW_ROOT" && pwd -P)"; then
    die "$REVIEW_ROOT lies inside a folder the model may not read (HOME, RUNNER_TEMP, the workspace or the runner's folder)"
  fi
  mkdir "$REVIEW_ROOT/pr" "$REVIEW_ROOT/in" "$REVIEW_ROOT/home"

  # Before any PR content is on disk, so that a PR's .npmrc cannot redirect the registry.
  (cd "$RUNNER_TEMP" && npm install --global --prefix "$RUNNER_TEMP/fuigo-bin" --no-audit --no-fund "fuigo@$version")

  git_dir=$(mktemp -d "$RUNNER_TEMP/fuigo-git.XXXXXX")
  scrub_persisted

  git init -q --bare --template= "$git_dir"
  # Outranks the PR's own .gitattributes, which could otherwise hide a file from the diff or the export, or run a
  # filter that the runner's git config defines (git-lfs does).
  mkdir -p "$git_dir/info"
  echo '* !diff -export-ignore -export-subst -filter -text -ident !working-tree-encoding' > "$git_dir/info/attributes"
  git --git-dir="$git_dir" config remote.origin.url "$GITHUB_SERVER_URL/$GITHUB_REPOSITORY"
  limited_git "$max_history_mb" fetch -q --no-tags --filter=blob:none origin "$base" "+refs/pull/$number/head:refs/fuigo/head" ||
    die "Could not fetch the pull request (see the log above; the history limit is $max_history_mb MB)."
  [ "$(git --git-dir="$git_dir" rev-parse refs/fuigo/head)" = "$head" ] ||
    die 'The pull request got new commits after this event: start the review again.'

  write_limited "$REVIEW_ROOT/in/pr.diff" "$max_diff_mb" 'diff is' \
    -c core.quotePath=false -c diff.noprefix=false -c diff.mnemonicPrefix=false \
    diff --no-color --no-ext-diff --no-textconv -M -U3 "$base...$head"
  write_limited "$git_dir/export.tar" "$max_export_mb" 'files are' archive --format=tar "$head"
  tar -xf "$git_dir/export.tar" -C "$REVIEW_ROOT/pr"
  rm -f -- "$git_dir/export.tar"

  # REVIEW.md from the base commit, root first: a PR cannot rewrite the rules it is reviewed by.
  fetching_git diff -z --no-renames --name-only "$base...$head" | tr '\0' '\n' > "$git_dir/changed"
  git --git-dir="$git_dir" ls-tree -r -z --name-only --full-tree "$base" | tr '\0' '\n' > "$git_dir/base-files"
  LC_ALL=C awk '
    base == 0 { while (1) { if (!sub(/\/[^\/]*$/, "")) $0 = ""; dirs[$0]; if ($0 == "") next } }
    /^(.*\/)?REVIEW\.md$/ { dir = $0; if (!sub(/\/REVIEW\.md$/, "", dir)) dir = ""; if (dir in dirs) print gsub(/\//, "/") "\t" $0 }
  ' base=0 "$git_dir/changed" base=1 "$git_dir/base-files" | sort -n | cut -f2- > "$git_dir/guides"
  guides=$REVIEW_ROOT/in/guides.md
  : > "$guides"
  while IFS= read -r path; do
    fetching_git show "$base:$path" > "$git_dir/guide"
    # One command-line argument holds at most 128 KiB on Linux.
    size=$(cat "$guides" "$git_dir/guide" | wc -c)
    if [ "$size" -gt 100000 ]; then annotate warning 'The REVIEW.md files are over 100 KB together: the deepest ones are left out.'; break; fi
    { printf '# Review rules from %s\n\n' "$path"; cat "$git_dir/guide"; echo; } >> "$guides"
  done < "$git_dir/guides"

  assert_no_credential
}

review() {
  local roots root args
  deny_roots
  # The order and spelling are the ones tested against the real binary in
  # crates/codegen/fuigo-pager-bin/tests/headless_review_skill.rs: change both together.
  args=(
    -p "/review $REVIEW_EFFORT --diff-file $REVIEW_ROOT/in/pr.diff --max-findings $REVIEW_MAX_FINDINGS"
    --cwd "$REVIEW_ROOT/pr"
  )
  if [ -s "$REVIEW_ROOT/in/guides.md" ]; then args+=(--rules "$(cat "$REVIEW_ROOT/in/guides.md")"); fi
  args+=(--tools "read_file,grep,list_dir")
  for root in "${roots[@]}"; do args+=(--deny "Read($root/**)" --deny "Grep($root/**)"); done
  args+=(
    --json-schema "$(cat "$GITHUB_ACTION_PATH/schema.json")" --output-format json
    --no-session-persistence --no-auto-update
    --max-turns "$REVIEW_MAX_TURNS" --timeout "$REVIEW_TIMEOUT"
  )
  if [ -n "$REVIEW_MODEL" ]; then args+=(-m "$REVIEW_MODEL"); fi

  local rc=0
  cd "$REVIEW_ROOT/pr"
  # FUIGO_FOLDER_TRUST=1 keeps the trust check on (a 0 in the caller's env would load the PR's own skills and hooks).
  env -u GITHUB_TOKEN -u GH_TOKEN -u GITHUB_ENTERPRISE_TOKEN -u GH_ENTERPRISE_TOKEN -u INPUT_GITHUB-TOKEN \
    -u ACTIONS_RUNTIME_TOKEN -u ACTIONS_ID_TOKEN_REQUEST_TOKEN -u ACTIONS_ID_TOKEN_REQUEST_URL \
    FUIGO_HOME="$REVIEW_ROOT/home" FUIGO_FOLDER_TRUST=1 \
    "$RUNNER_TEMP/fuigo-bin/bin/fuigo" "${args[@]}" > "$REVIEW_ROOT/out.json" || rc=$?
  if [ "$rc" != 0 ] || ! jq -e '.structuredOutput | type == "object"' "$REVIEW_ROOT/out.json" > /dev/null; then
    jq -r '.structuredOutputError // .error // .text // empty' "$REVIEW_ROOT/out.json" || true
    die "Fuigo returned no findings (exit code $rc); its message is in the log above."
  fi
}

# A backstop, not the boundary: an exact match misses an encoded key.
redact() {
  local handoff
  handoff=$(mktemp -d "$RUNNER_TEMP/fuigo-review-out.XXXXXX")
  jq '
    ([env | to_entries[] | select(.key | test("(_API_KEY|_TOKEN|_SECRET)$"; "i")) | .value | select(length >= 16)]
      | unique | sort_by(-length)) as $secrets
    | def clean: reduce $secrets[] as $s (.; split($s) | join("[redacted]"));
    .structuredOutput
    | walk(if type == "string" then clean elif type == "object" then with_entries(.key |= clean) else . end)
  ' "$REVIEW_ROOT/out.json" > "$handoff/findings.json"
  cp "$REVIEW_ROOT/in/pr.diff" "$handoff/pr.diff"
  event '{number: .pull_request.number, head_sha: .pull_request.head.sha}' > "$handoff/meta.json"
  output handoff "$handoff"
}

# RUNNER_TEMP is emptied after the job; /tmp is not, and the next job's model may read there.
cleanup() {
  case $REVIEW_ROOT in /tmp/fuigo-review.??????) rm -rf -- "$REVIEW_ROOT" ;; esac
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  case ${1:-} in
    gate | prepare | review | redact | cleanup) "$1" ;;
    *) die 'usage: run.sh gate|prepare|review|redact|cleanup' ;;
  esac
fi
