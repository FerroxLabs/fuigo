#!/usr/bin/env bash
# The `post` job of the Fuigo review action: turns the review job's artifact into one pull request review.
#
# It holds the write token and no model. The artifact is data from a model that read a stranger's code: only jq and awk
# read it, a finding is posted inline only on a line the diff shows, and the event is always COMMENT.
set -euo pipefail
# Log handling (stop-commands), annotate, die and event.
# shellcheck source=run.sh
. "$(dirname "${BASH_SOURCE[0]}")/run.sh"
drop_env_secrets '_API_KEY$'

number=$(event .pull_request.number) head=$(event .pull_request.head.sha)
matches "$number" '^[0-9]+$' 'the event has no pull request number'
for file in findings.json pr.diff meta.json; do
  [ -f "$REVIEW_HANDOFF/$file" ] || die "the review artifact has no $file"
done
jq -e --argjson n "$number" --arg h "$head" '.number == $n and .head_sha == $h' "$REVIEW_HANDOFF/meta.json" > /dev/null ||
  die 'the review artifact belongs to another commit'
jq -e '(.findings | type == "array") and (.summary | type == "string") and (.not_checked | type == "string")' \
  "$REVIEW_HANDOFF/findings.json" > /dev/null || die 'the review artifact does not match schema.json'

work=$(mktemp -d "$RUNNER_TEMP/fuigo-post.XXXXXX")

# The lines GitHub accepts a comment on: path, line and hunk for every added or context line. Hunk lengths come from
# the header, so a line of PR text that looks like a diff header stays text.
# shortcut: a path git quotes (control character, quote, backslash) gets no inline comments; decode it if one matters.
LC_ALL=C awk '
  old > 0 || new > 0 {
    c = substr($0, 1, 1)
    if (c == "+" || c == " ") { if (path != "") print path "\t" line "\t" hunk; line++; new-- }
    if (c == "-" || c == " ") old--
    next
  }
  /^diff --git / { path = "" }
  /^\+\+\+ b\// { path = substr($0, 7); sub(/\t$/, "", path) }
  /^@@ -[0-9]+(,[0-9]+)? \+[0-9]+(,[0-9]+)? @@/ {
    n = split($2, a, ","); old = n > 1 ? a[2] + 0 : 1
    n = split($3, b, ","); new = n > 1 ? b[2] + 0 : 1
    line = substr(b[1], 2) + 0; hunk++
  }
' "$REVIEW_HANDOFF/pr.diff" |
  jq -Rn 'reduce (inputs | split("\t")) as $l ({}; .[$l[0]][$l[1]] = $l[2])' > "$work/lines.json"

# shellcheck disable=SC2016 # a jq program
payload='
  # A bot comment must not ping people or command other bots: break @mentions and lines that start with a slash.
  def inert: gsub("@"; "@​") | gsub("(?<a>^|\n)(?<b>[ \t]*)/"; "\(.a)\(.b)​/");
  def clip($n): if length > $n then .[:$n] + "…" else . end;
  def one_line: gsub("[\r\n]+"; " ");
  def fenced($info): (("`" * ([3, ([scan("`+") | length] | max // 0) + 1] | max))) as $f | "\($f)\($info)\n\(.)\n\($f)";
  def valid: type == "object"
    and (.grade | IN("important", "pre-existing", "nit")) and (.confidence | IN("verified", "likely"))
    and ([.path, .title, .body] | all(type == "string"))
    and ([.line, .start_line // 1] | all(type == "number" and . >= 1 and floor == .))
    and (.suggestion == null or (.suggestion | type == "string"));
  def grade: {"important": "Important", "pre-existing": "Pre-existing", "nit": "Nit"}[.grade];
  def text: "**\(grade)** (\(.confidence)): \(.title | one_line | clip(200) | inert)\n\n\(.body | clip(4000) | inert)";
  def code($info): if .suggestion == null then "" else "\n\n" + (.suggestion | clip(8000) | fenced($info)) end;

  $lines[0] as $lines
  | (.findings | length) as $total
  | [.findings[] | select(valid)] as $ok
  | ($ok | sort_by({"important": 0, "pre-existing": 1, "nit": 2}[.grade]) | .[:50]) as $shown
  | [$shown[] | . as $f
      | (if $inline then $lines[$f.path] // {} else {} end) as $l
      | $l[$f.line | tostring] as $hunk
      | ($f.start_line // $f.line) as $start
      | $f + {
          inline: ($hunk != null),
          whole: ($start <= $f.line and $l[$start | tostring] == $hunk),
          start: $start
        }] as $placed
  | {
      commit_id: $head,
      event: "COMMENT",
      comments: [$placed[] | select(.inline)
        | {path, line, side: "RIGHT", body: (text + code(if .whole and (.suggestion | length) <= 8000 then "suggestion" else "" end))}
          + (if .whole and .start < .line then {start_line: .start, start_side: "RIGHT"} else {} end)],
      body: (
        # Whole findings go in until the body is full; the closing notes keep their room, and the omitted count is true.
        ($placed | map(select(.inline | not)
          | "`\(.path | one_line | gsub("`"; "") | clip(300)):\(.line)`\n\n\(text)\(code(""))")) as $blocks
        | (["## Fuigo review", (.summary | clip(4000) | inert)]
          + (if $total == 0 then ["No findings."] else [] end)) as $top
        | ((if .not_checked == "" then [] else ["**Not checked:** \(.not_checked | clip(2000) | inert)"] end)
          + (if $total > ($ok | length) then ["\($total - ($ok | length)) malformed finding(s) left out."] else [] end)
          + (if ($ok | length) > 50 then ["\(($ok | length) - 50) more finding(s) left out."] else [] end)) as $notes
        | (60000 - ([$top + $notes | .[] | length + 2] | add) - 200) as $room
        | (reduce $blocks[] as $b ({used: 0, taken: [], full: false};
            if .full or .used + ($b | length) + 2 > $room then .full = true
            else .used += ($b | length) + 2 | .taken += [$b] end)) as $fit
        | (($blocks | length) - ($fit.taken | length)) as $dropped
        | $top + $fit.taken + $notes
          + (if $dropped > 0 then ["\($dropped) more finding(s) did not fit in the review text and are left out."] else [] end)
        | join("\n\n") | clip(60000))
    }'
post_review() {
  jq --slurpfile lines "$work/lines.json" --arg head "$head" --argjson inline "$1" "$payload" \
    "$REVIEW_HANDOFF/findings.json" > "$work/review.json"
  gh api --method POST "repos/$GITHUB_REPOSITORY/pulls/$number/reviews" --input "$work/review.json" \
    > /dev/null 2> "$work/error"
}

if ! post_review true; then
  cat "$work/error"
  # GitHub refuses the whole review when it cannot place one comment (it shortens very large diffs, for example).
  grep -q 'HTTP 422' "$work/error" || die 'could not post the review'
  annotate warning 'GitHub refused the inline comments: posting the findings in the review text.'
  post_review false || { cat "$work/error"; die 'could not post the review'; }
fi

if [ "$(event .action)" = labeled ]; then
  # New commits need a maintainer to add the label again.
  gh api --method DELETE "repos/$GITHUB_REPOSITORY/issues/$number/labels/$(jq -rn --arg l "$REVIEW_LABEL" '$l | @uri')" > /dev/null ||
    annotate warning "could not remove the '$REVIEW_LABEL' label"
fi

if [ "$REVIEW_FAIL_ON" = important ]; then
  # Counted before validation: a malformed Important finding still fails the job.
  important=$(jq '[.findings[] | select(type == "object" and .grade == "important")] | length' "$REVIEW_HANDOFF/findings.json")
  [ "$important" = 0 ] || die "$important Important finding(s); fail-on is 'important'."
fi
