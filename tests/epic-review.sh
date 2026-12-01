#!/usr/bin/env bash
#
# Proves `scripts/epic-review` (cb-zeih.9): the navigator's decision on an epic's rolled-up
# evidence. An approval is saved only for the version of the evidence the navigator read, and only
# when every piece can be reviewed; it closes the epic and walks on up. A send-back reopens exactly
# the pieces named, through `reopen-failed`, and leaves the epic open with the finding in its notes.
# Every refusal writes nothing. `bd` is a stub over a board file; git is real.
#
#     bash tests/epic-review.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

stub="$work_dir/stub"
mkdir -p "$stub"
cat > "$stub/bd" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
board="$STUB_DIR/board.json"
args=()
while [[ $# -gt 0 ]]; do
  case "$1" in -C|--actor) shift 2 ;; *) args+=("$1"); shift ;; esac
done
set -- "${args[@]}"
sub="$1"; shift
write() { jq "$@" "$board" > "$board.tmp" && mv "$board.tmp" "$board"; }
if [[ "$sub" != show && "$sub" != children ]]; then
  printf '%s\n' "$sub $*" >> "$STUB_DIR/writes"
  [[ -e "$STUB_DIR/$sub-fails" ]] && { echo "bd: $sub refused" >&2; exit 1; }
  if [[ -e "$STUB_DIR/fail-match" && "$sub $*" == *"$(cat "$STUB_DIR/fail-match")"* ]]; then
    echo "bd: $sub $* refused" >&2; exit 1
  fi
fi
case "$sub" in
  show) jq --arg id "$1" '[ .[] | select(.id == $id) ]' "$board" ;;
  children) jq --arg id "$1" '[ .[] | select(.parent == $id) ]' "$board" ;;
  update)
    id="$1"; shift
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --add-label) write --arg id "$id" --arg l "$2" 'map(if .id == $id then .labels = ((.labels // []) + [$l] | unique) else . end)'; shift 2 ;;
        --remove-label) write --arg id "$id" --arg l "$2" 'map(if .id == $id then .labels = ((.labels // []) - [$l]) else . end)'; shift 2 ;;
        --set-metadata) write --arg id "$id" --arg k "${2%%=*}" --arg v "${2#*=}" 'map(if .id == $id then .metadata[$k] = $v else . end)'; shift 2 ;;
        --append-notes) write --arg id "$id" --arg n "$2" 'map(if .id == $id then .notes = ((.notes // "") + $n) else . end)'; shift 2 ;;
        --assignee) write --arg id "$id" --arg a "$2" 'map(if .id == $id then .assignee = $a else . end)'; shift 2 ;;
        --priority=*) write --arg id "$id" --argjson p "${1#--priority=}" 'map(if .id == $id then .priority = $p else . end)'; shift ;;
        --if-status)
          jq -e --arg id "$id" --arg s "$2" '.[] | select(.id == $id) | .status == $s' "$board" >/dev/null \
            || { echo "bd: $id is not $2" >&2; exit 1; }
          shift 2 ;;
        *) echo "epic-review stub: unexpected update flag $1" >&2; exit 1 ;;
      esac
    done ;;
  close) write --arg id "$1" 'map(if .id == $id then .status = "closed" else . end)' ;;
  reopen) write --arg id "$1" 'map(if .id == $id then .status = "open" else . end)' ;;
  set-state|dolt) ;;
  *) echo "epic-review stub: unexpected bd $sub" >&2; exit 1 ;;
esac
STUB
chmod +x "$stub/bd"

consumer="$(consumer_new er --origin --link epic-review epic-evidence reopen-failed consumer-root \
  root-hints.sh epic-family.sh default-branch brief-lib.sh candidate-label-policy.sh review-needed project-conf)"
printf 'impl_review epics\n' > "$consumer/.cerebro/project.conf"

board() {
  rm -f "$stub/writes" "$stub"/*-fails "$stub/fail-match"
  cat > "$stub/board.json" <<'JSON'
[
  {"id":"er-top","status":"open","issue_type":"epic","title":"Top"},
  {"id":"er-e","status":"open","issue_type":"epic","title":"The epic","parent":"er-top",
   "labels":["epic:review"],"description":"## Outcome\nIt works."},
  {"id":"er-e.1","status":"closed","issue_type":"task","title":"One","parent":"er-e","labels":["ux:agreed","planned"]},
  {"id":"er-e.2","status":"closed","issue_type":"task","title":"Two","parent":"er-e","labels":["ux:agreed","planned"]},
  {"id":"er-e.3","status":"closed","issue_type":"task","title":"Three","parent":"er-e","labels":["ux:agreed","planned"]},
  {"id":"er-other","status":"closed","issue_type":"task","title":"Elsewhere"}
]
JSON
}
set_board() { jq "$1" "$stub/board.json" > "$stub/b" && mv "$stub/b" "$stub/board.json"; }
field() { jq -r --arg id "$1" ".[] | select(.id == \$id) | $2" "$stub/board.json"; }
writes() { cat "$stub/writes" 2>/dev/null || true; }

run() {
  status=0
  out="$(cd "$consumer" && STUB_DIR="$stub" PATH="$stub:$PATH" \
    bash .cerebro/cerebro/scripts/epic-review "$@" 2>"$work_dir/err")" || status=$?
  err="$(cat "$work_dir/err")"
}
version() { (cd "$consumer" && STUB_DIR="$stub" PATH="$stub:$PATH" bash .cerebro/cerebro/scripts/epic-evidence er-e --version); }

# --- approve ------------------------------------------------------------------------------------

board; v="$(version)"; run approve er-e "$v"
[ "$status" -eq 0 ] || fail "an approval of the version read exited $status: $err"
[ "$(field er-e .status)" = closed ] || fail "the approved epic is $(field er-e .status)"
[ "$(field er-e '.labels | index("epic:review")')" = null ] || fail "the approved epic kept epic:review"
[ "$(field er-e .metadata.epic_approved)" = "$v" ] || fail "the approval records $(field er-e .metadata.epic_approved)"
[ "$(field er-top .status)" = open ] && [ "$(field er-top '.labels | index("epic:review")')" != null ] \
  || fail "the walk did not go on up: er-top is $(field er-top .status), labels $(field er-top .labels)"
[ "$(tail -n 1 <<<"$out")" = pushed ] || fail "the last line is not pushed: $out"
pass "approve records the version read, closes the epic, walks on up to the next epic's review and pushes"

board; v="$(version)"; : > "$stub/dolt-fails"; run approve er-e "$v"
[ "$status" -eq 0 ] && [ "$(tail -n 1 <<<"$out")" = unpushed ] && [ "$(field er-e .status)" = closed ] \
  || fail "a failed push: exit $status, $out"
pass "a failed push still saves the approval and says unpushed"

board; v="$(version)"; set_board 'map(if .id == "er-e.2" then .title = "Renamed" else . end)'
run approve er-e "$v"
[ "$status" -eq 4 ] && [ -z "$(writes)" ] && [ "$(field er-e .status)" = open ] || fail "a changed rollup: exit $status, writes $(writes)"
pass "evidence that changed since it was read is answered 4, with nothing written"

board; set_board 'map(if .id == "er-e" then .labels = [] else . end)'; v="$(version)"; run approve er-e "$v"
[ "$status" -eq 4 ] && [ -z "$(writes)" ] || fail "an epic not waiting: exit $status, writes $(writes)"
board; set_board 'map(if .id == "er-e" then .status = "closed" else . end)'; v="$(version)"; run approve er-e "$v"
[ "$status" -eq 4 ] && [ -z "$(writes)" ] || fail "a closed epic: exit $status, writes $(writes)"
pass "an epic no longer waiting on its review is answered 4, with nothing written"

board; set_board 'map(if .id == "er-e.3" then .status = "open" else . end)'; v="$(version)"; run approve er-e "$v"
[ "$status" -eq 5 ] && [ -z "$(writes)" ] || fail "a piece not ready: exit $status, writes $(writes)"
mkdir -p "$work_dir/er-up/.cerebro/evidence"
echo 'not json' > "$work_dir/er-up/.cerebro/evidence/er-e.1.json"
git_q -C "$work_dir/er-up" add .cerebro/evidence
git_q -C "$work_dir/er-up" commit -q -m broken
git_q -C "$work_dir/er-up" push -q origin HEAD
board; v="$(version)"; run approve er-e "$v"
[ "$status" -eq 5 ] && [ -z "$(writes)" ] || fail "an unreadable piece: exit $status, writes $(writes)"
git_q -C "$work_dir/er-up" rm -q .cerebro/evidence/er-e.1.json
git_q -C "$work_dir/er-up" commit -q -m mended
git_q -C "$work_dir/er-up" push -q origin HEAD
pass "a piece that is waiting or unreadable is answered 5, with nothing written"

board; v="$(version)"; : > "$stub/close-fails"; run approve er-e "$v"
[ "$status" -eq 1 ] && [ -n "$err" ] && [ "$(field er-e '.labels | index("epic:review")')" != null ] \
  || fail "a failed close: exit $status, labels $(field er-e .labels)"
[ "$(field er-e .status)" = open ] || fail "a failed close left the epic $(field er-e .status)"
pass "a failed close exits 1, the epic still waiting on the same approval"

board; v="$(version)"; : > "$stub/update-fails"; run approve er-e "$v"
[ "$status" -eq 1 ] && [ "$(field er-e .status)" = open ] && [ "$(field er-e '.labels | index("epic:review")')" != null ] \
  || fail "a failed record: exit $status, the epic $(field er-e .status), labels $(field er-e .labels)"
rm -f "$stub/update-fails"; run approve er-e "$v"
[ "$status" -eq 0 ] && [ "$(field er-e .status)" = closed ] || fail "the retry of a failed record: exit $status: $err"
pass "an approval whose record fails leaves the epic open and waiting, and a retry saves it"

board; v="$(version)"; printf -- '--remove-label epic:review' > "$stub/fail-match"; run approve er-e "$v"
[ "$status" -eq 0 ] && [ "$(field er-e .status)" = closed ] && [ "$(field er-e .metadata.epic_approved)" = "$v" ] && [ -n "$err" ] \
  || fail "a label left behind: exit $status, the epic $(field er-e .status), err $err"
pass "a closed and recorded approval whose label cannot come off is saved, with the label named on stderr"

# --- send-back ----------------------------------------------------------------------------------

printf 'The two pieces disagree on the label.\n' > "$work_dir/finding"
board; run send-back er-e "$work_dir/finding" er-e.1 er-e.3
[ "$status" -eq 0 ] || fail "a send-back exited $status: $err"
[ "$(field er-e.1 .status)/$(field er-e.2 .status)/$(field er-e.3 .status)" = "open/closed/open" ] \
  || fail "the pieces are $(field er-e.1 .status)/$(field er-e.2 .status)/$(field er-e.3 .status)"
[ "$(field er-e.1 .priority)" = 0 ] && [ "$(field er-e.1 .assignee)" = "" ] || fail "a piece was not reopened as a failed verification is"
[[ "$(field er-e.1 .notes)" == *"The two pieces disagree on the label."* ]] || fail "the piece carries no finding: $(field er-e.1 .notes)"
[ "$(field er-e .status)" = open ] && [ "$(field er-e '.labels | index("epic:review")')" = null ] \
  || fail "the epic after a send-back: $(field er-e .status), labels $(field er-e .labels)"
notes="$(field er-e .notes)"
[[ "$notes" == *"## Sent back by the navigator"* && "$notes" == *"er-e.1, er-e.3"* && "$notes" == *"The two pieces disagree on the label."* ]] \
  || fail "the epic's note: $notes"
[ "$(tail -n 1 <<<"$out")" = pushed ] || fail "the last line is not pushed: $out"
pass "send-back reopens exactly the pieces named at P0 and notes the epic, which stays open"

board; printf 'reopen er-e.3' > "$stub/fail-match"; run send-back er-e "$work_dir/finding" er-e.1 er-e.3
[ "$status" -eq 6 ] && [ "$(field er-e.1 .status)/$(field er-e.3 .status)" = "open/closed" ] \
  && [ "$(grep '^reopened ' <<<"$out")" = "reopened er-e.1" ] && [ "$(tail -n 1 <<<"$out")" = pushed ] \
  && [ "$(field er-e '.labels | index("epic:review")')" != null ] \
  || fail "a send-back failing at its second piece: exit $status, out $out"
pass "a send-back that fails after reopening a piece exits 6, names what it reopened and pushes it"

board; printf 'reopen er-e.1' > "$stub/fail-match"; run send-back er-e "$work_dir/finding" er-e.1 er-e.3
[ "$status" -eq 1 ] && [ "$(field er-e.1 .status)/$(field er-e.3 .status)" = "closed/closed" ] \
  || fail "a send-back failing at its first piece: exit $status, out $out"
pass "a send-back that fails before reopening anything exits 1"

board; printf 'update er-e.1 --assignee' > "$stub/fail-match"; run send-back er-e "$work_dir/finding" er-e.1 er-e.3
[ "$status" -eq 6 ] && [ "$(field er-e.1 .status)/$(field er-e.3 .status)" = "open/closed" ] \
  && [ "$(grep '^reopened ' <<<"$out")" = "reopened er-e.1" ] && [ "$(tail -n 1 <<<"$out")" = pushed ] \
  || fail "a first piece left half-reopened: exit $status, out $out"
pass "a piece left open by a reopen that failed partway is named and pushed, exit 6"

board; printf -- '--remove-label epic:review' > "$stub/fail-match"; run send-back er-e "$work_dir/finding" er-e.1 er-e.3
[ "$status" -eq 6 ] && [ "$(grep -c '^reopened ' <<<"$out")" = 2 ] || fail "a send-back whose note fails: exit $status, out $out"
pass "a send-back whose epic cannot be noted after its pieces reopened exits 6, naming them"

printf '  \n' > "$work_dir/blank"
board; run send-back er-e "$work_dir/blank" er-e.1
[ "$status" -eq 2 ] && [ -z "$(writes)" ] || fail "a blank finding: exit $status, writes $(writes)"
for pieces in "er-other" "er-e.1 er-other" "er-top" ""; do
  board
  # shellcheck disable=SC2086 # the pieces are word-split on purpose
  run send-back er-e "$work_dir/finding" $pieces
  [ "$status" -eq 2 ] && [ -z "$(writes)" ] || fail "send-back of [$pieces]: exit $status, writes $(writes)"
done
board; set_board '. + [{"id":"er-e.9","status":"closed","issue_type":"epic","title":"Inner","parent":"er-e"}]'
run send-back er-e "$work_dir/finding" er-e.9
[ "$status" -eq 2 ] && [ -z "$(writes)" ] || fail "a child epic: exit $status, writes $(writes)"
board; set_board 'map(if .id == "er-e.2" then .status = "open" else . end)'
run send-back er-e "$work_dir/finding" er-e.2
[ "$status" -eq 2 ] && [ -z "$(writes)" ] || fail "an open piece: exit $status, writes $(writes)"
pass "a blank finding, or a piece that is not a closed member of the family, is refused with 2 and nothing written"

board; set_board 'map(if .id == "er-e" then .labels = [] else . end)'
run send-back er-e "$work_dir/finding" er-e.1
[ "$status" -eq 4 ] && [ -z "$(writes)" ] || fail "an epic not waiting: exit $status, writes $(writes)"
pass "a send-back for an epic no longer waiting is answered 4, with nothing written"

for args in "" "approve er-e" "approve er-e short" "send-back er-e" "maybe er-e x"; do
  board
  # shellcheck disable=SC2086 # the arguments are word-split on purpose
  run $args
  [ "$status" -eq 2 ] && [ -z "$(writes)" ] || fail "epic-review $args exited $status, not 2"
done
pass "a malformed call exits 2"

suite_passed
