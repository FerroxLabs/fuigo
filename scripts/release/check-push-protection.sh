#!/usr/bin/env bash
# scripts/release/check-push-protection.sh <commit> <remote-url> <ref>
#   Release-day publish step, run only on the publish GO: pushes <commit> (the real public squash from
#   public-squash.sh) to <ref> on <remote-url> and reports whether GitHub push protection accepted it.
#   It never bypasses push protection and never touches an allowlist: a rejection is fixed in the tree
#   (split the fixture, see check-token-leaks.py) and the squash is rebuilt.
# Before pushing it runs the offline leak guard on the commit's tree, so a known token shape fails here,
# with nothing sent. On a rejection it prints each flagged secret type and path:line (never the unblock
# URLs, which are the bypass route) and exits 1.
# Exit: 0 accepted, 1 rejected by push protection or the leak guard, 2 usage or other push failure.
#   check-push-protection.sh --parse-selftest   checks the rejection parser on a canned GH013 message.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)

# Reads a git push transcript on stdin; prints "TYPE<TAB>path:line<TAB>commit" per flagged location.
parse_rejection() {
  sed 's/^remote: *//' | awk '
    /^[[:space:]]*—— .* —/ { t=$0; sub(/^[[:space:]]*—— /,"",t); sub(/ —.*$/,"",t); next }
    /^[[:space:]]*- commit: / { c=$NF; next }
    /^[[:space:]]*path: / && t != "" { print t "\t" $NF "\t" c }'
}

if [ "${1:-}" = "--parse-selftest" ]; then
  sample=$(printf '%s\n' \
    'remote: error: GH013: Repository rule violations found for refs/heads/x.' \
    'remote: - GITHUB PUSH PROTECTION' \
    'remote:     - Push cannot contain secrets' \
    'remote:       —— Slack API Token ————————————————————————' \
    'remote:        locations:' \
    'remote:          - commit: 1111111111111111111111111111111111111111' \
    'remote:            path: crates/a/src/x.rs:12' \
    'remote:          - commit: 1111111111111111111111111111111111111111' \
    'remote:            path: fuzz/seeds/s:1' \
    'remote:        https://github.com/o/r/security/secret-scanning/unblock-secret/abc' \
    'remote:       —— Google OAuth Access Token ——————————————' \
    'remote:          - commit: 2222222222222222222222222222222222222222' \
    'remote:            path: b.rs:3')
  got=$(printf '%s\n' "$sample" | parse_rejection)
  want=$(printf 'Slack API Token\tcrates/a/src/x.rs:12\t1111111111111111111111111111111111111111\nSlack API Token\tfuzz/seeds/s:1\t1111111111111111111111111111111111111111\nGoogle OAuth Access Token\tb.rs:3\t2222222222222222222222222222222222222222')
  [ "$got" = "$want" ] && { echo "parse-selftest: ok"; exit 0; }
  echo "parse-selftest: FAIL"; printf 'got:\n%s\n' "$got"; exit 1
fi

[ $# -eq 3 ] || { echo "usage: check-push-protection.sh <commit> <remote-url> <ref> | --parse-selftest" >&2; exit 2; }
commit=$(git rev-parse --verify "$1^{commit}") || exit 2
remote=$2; ref=$3
case "$remote" in *xai-org*) echo "refusing: $remote is upstream, never a publish target" >&2; exit 2 ;; esac
case "$ref" in refs/heads/*) ;; *) echo "ref must be a full refs/heads/... name" >&2; exit 2 ;; esac

python3 -I "$here/check-token-leaks.py" "$commit" >&2 || { echo "REJECTED (offline leak guard): nothing was pushed" >&2; exit 1; }

log=$(mktemp "${TMPDIR:-/tmp}/push-protection.XXXXXX"); trap 'rm -f "$log"' EXIT
if git push --porcelain "$remote" "$commit:$ref" > "$log" 2>&1; then
  echo "ACCEPTED: $commit -> $ref"
  exit 0
fi
if grep -qE 'GH013|Push cannot contain secrets|secret-scanning' "$log"; then
  echo "REJECTED by push protection: nothing landed. Flagged (type, path:line, commit):"
  parse_rejection < "$log" | sed 's/^/  /'
  echo "Fix: split each fixture in the tree, rebuild the squash, rerun. Never use the unblock URLs."
  exit 1
fi
echo "push failed (not push protection):" >&2
grep -v 'unblock-secret' "$log" >&2
exit 2
