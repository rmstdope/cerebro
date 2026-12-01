#!/usr/bin/env bash
#
# Proves `scripts/close-parents` (cb-kaey): after a bead is closed, each parent whose family has no
# open member left is closed too, walking up. The family rule is epic-family.sh's, answered row by
# row against tests/lib/epic-family.json in tests/ship.sh, which runs the same walk.
#
# `bd` is a stub holding a board in a file.
#
#     bash tests/close-parents.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

stub="$work_dir/stub"
mkdir -p "$stub"
cat > "$stub/bd" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
board="$STUB_DIR/board.json"
[[ "$1" != -C ]] || shift 2
sub="$1"; shift
case "$sub" in
  show) jq --arg id "$1" '[ .[] | select(.id == $id) ]' "$board" ;;
  children)
    [[ -e "$STUB_DIR/children-fails" ]] && { echo "bd: database is locked" >&2; exit 1; }
    jq --arg id "$1" '[ .[] | select(.parent == $id) ]' "$board" ;;
  update)
    id="$1"; shift
    [[ "$*" == *"--add-label epic:review"* ]] || { echo "close-parents stub: unexpected bd update $*" >&2; exit 1; }
    [[ -e "$STUB_DIR/update-fails" ]] && { echo "bd: update refused" >&2; exit 1; }
    jq --arg id "$id" 'map(if .id == $id then .labels = ((.labels // []) + ["epic:review"] | unique) else . end)' "$board" > "$board.tmp"
    mv "$board.tmp" "$board" ;;
  close)
    [[ -e "$STUB_DIR/close-fails" ]] && { echo "bd: close refused" >&2; exit 1; }
    printf '%s|%s\n' "$1" "$3" >> "$STUB_DIR/closed"
    jq --arg id "$1" 'map(if .id == $id then .status = "closed" else . end)' "$board" > "$board.tmp"
    mv "$board.tmp" "$board" ;;
  *) echo "close-parents stub: unexpected bd $sub" >&2; exit 1 ;;
esac
STUB
chmod +x "$stub/bd"

consumer="$(consumer_new repo --link close-parents consumer-root root-hints.sh epic-family.sh \
  review-needed project-conf candidate-label-policy.sh)"

# A bead closed under a feature under an epic; an open event under each is no member of a family.
family() {
  rm -f "$stub/closed" "$stub"/*-fails
  cat > "$stub/board.json" <<'JSON'
[
  {"id":"cp-e","status":"open","issue_type":"epic"},
  {"id":"cp-e.1","status":"open","issue_type":"feature","parent":"cp-e"},
  {"id":"cp-e.2","status":"open","issue_type":"event","parent":"cp-e"},
  {"id":"cp-e.1.1","status":"closed","issue_type":"task","parent":"cp-e.1"},
  {"id":"cp-e.1.2","status":"open","issue_type":"event","parent":"cp-e.1"},
  {"id":"cp-lone","status":"closed","issue_type":"task"}
]
JSON
}

run() {
  status=0
  out="$(cd "$consumer" && STUB_DIR="$stub" PATH="$stub:$PATH" \
    bash .cerebro/cerebro/scripts/close-parents "$@" 2>"$work_dir/err")" || status=$?
  err="$(cat "$work_dir/err")"
}
closed() { cat "$stub/closed" 2>/dev/null || true; }

family; run cp-e.1.1 42
[ "$status" -eq 0 ] || fail "the walk exited $status: $err"
[ "$out" = $'closed cp-e.1\nclosed cp-e' ] || fail "the walk said: $out"
[ "$(closed)" = $'cp-e.1|All children closed; last was cp-e.1.1, delivered in PR #42\ncp-e|All children closed; last was cp-e.1, delivered in PR #42' ] \
  || fail "the parents were closed as: $(closed)"
pass "closes every parent whose last open member that was, past open events, naming the pull request"

family; run cp-e.1.1
[ "$(closed | sed -n 1p)" = "cp-e.1|All children closed; last was cp-e.1.1" ] || fail "without a pull request: $(closed)"
pass "names no pull request when given none"

family
jq '. + [{"id":"cp-e.3","status":"in_progress","issue_type":"task","parent":"cp-e"}]' "$stub/board.json" > "$stub/b" && mv "$stub/b" "$stub/board.json"
run cp-e.1.1
[ "$status" -eq 0 ] && [ "$out" = $'closed cp-e.1\nopen cp-e: cp-e.3' ] || fail "an open member: exit $status, $out"
pass "stops at a parent with an open member and names it"

family; run cp-lone
[ "$status" -eq 0 ] && [ -z "$out" ] && [ -z "$(closed)" ] || fail "no parent: exit $status, $out"
pass "says nothing for a bead with no parent"

for fault in children close; do
  family; : > "$stub/$fault-fails"; run cp-e.1.1
  [ "$status" -eq 1 ] && [ -z "$(closed)" ] && [ -n "$err" ] || fail "a failed bd $fault: exit $status, $out / $err"
done
pass "exits 1, saying why, when the family cannot be read or a parent cannot be closed"

# An epic waits on the navigator's review of its rolled-up evidence (cb-zeih.9) when impl_review
# covers epics: labelled epic:review, left open, and the walk stops there. A feature still closes.
printf 'impl_review critical\n' > "$consumer/.cerebro/project.conf"
family; run cp-e.1.1 42
[ "$status" -eq 0 ] && [ "$out" = $'closed cp-e.1\nreview cp-e' ] || fail "an epic under review: exit $status, $out / $err"
[ "$(closed)" = "cp-e.1|All children closed; last was cp-e.1.1, delivered in PR #42" ] || fail "the epic was closed: $(closed)"
jq -e '.[] | select(.id == "cp-e") | .status == "open" and (.labels | index("epic:review"))' "$stub/board.json" >/dev/null \
  || fail "the epic is not open and labelled epic:review: $(cat "$stub/board.json")"
pass "an epic due a review is labelled epic:review and left open; the walk stops there"

family; : > "$stub/update-fails"; run cp-e.1.1
[ "$status" -eq 1 ] && [ -n "$err" ] || fail "a failed label write: exit $status, $out"
pass "exits 1 when the epic's review label cannot be written"

printf 'impl_review sometimes\n' > "$consumer/.cerebro/project.conf"
family; run cp-e.1.1
[ "$status" -eq 1 ] && [ -z "$(closed)" ] && [ -n "$err" ] \
  || fail "an unanswerable review question: exit $status, closed $(closed)"
pass "a parent whose review question cannot be answered is neither closed nor labelled"
rm -f "$consumer/.cerebro/project.conf"

family
for args in "" "cp-e.1.1 seven" "cp-e.1.1 42 more" "--help"; do
  # shellcheck disable=SC2086 # the arguments are word-split on purpose
  run $args
  [ "$status" -eq 2 ] && [ -z "$(closed)" ] || fail "close-parents $args exited $status, not 2"
done
pass "a malformed call exits 2"

suite_passed
