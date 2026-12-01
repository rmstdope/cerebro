#!/usr/bin/env bash
#
# Proves `scripts/epic-evidence` (cb-zeih.9): an epic's rolled-up evidence, read from each piece's
# committed `.cerebro/evidence/<id>.json` on the default branch, with every piece's state, the
# components the pieces touched, those touched by more than one, and a version that changes whenever
# any of it does. `bd` is a stub holding a board in a file; git is real.
#
#     bash tests/epic-evidence.sh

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
  show)
    [[ -e "$STUB_DIR/show-fails" ]] && { echo "bd: database is locked" >&2; exit 1; }
    jq --arg id "$1" '[ .[] | select(.id == $id) ]' "$board" ;;
  children)
    [[ -e "$STUB_DIR/children-fails" ]] && { echo "bd: database is locked" >&2; exit 1; }
    jq --arg id "$1" '[ .[] | select(.parent == $id) ]' "$board" ;;
  *) echo "epic-evidence stub: unexpected bd $sub" >&2; exit 1 ;;
esac
STUB
chmod +x "$stub/bd"

consumer="$(consumer_new ee --origin --link epic-evidence consumer-root root-hints.sh epic-family.sh \
  default-branch brief-lib.sh)"
up="$work_dir/ee-up"

cat > "$stub/board.json" <<'JSON'
[
  {"id":"ee-e","status":"open","issue_type":"epic","title":"Ship the thing",
   "description":"Why it exists.\n\n## Outcome\nThe thing works end to end.\n\n## Scope\nIn: all of it."},
  {"id":"ee-e.1","status":"closed","issue_type":"task","title":"First piece","parent":"ee-e"},
  {"id":"ee-e.2","status":"closed","issue_type":"task","title":"Second piece","parent":"ee-e"},
  {"id":"ee-e.3","status":"closed","issue_type":"task","title":"Old piece","parent":"ee-e"},
  {"id":"ee-e.4","status":"closed","issue_type":"epic","title":"Child epic","parent":"ee-e",
   "metadata":{"epic_approved":"abc"}},
  {"id":"ee-e.5","status":"open","issue_type":"task","title":"Unfinished","parent":"ee-e"},
  {"id":"ee-e.6","status":"closed","issue_type":"task","title":"Broken","parent":"ee-e"},
  {"id":"ee-e.7","status":"open","issue_type":"event","title":"audit","parent":"ee-e"}
]
JSON

evidence() {   # evidence <id> <title> <component>...
  local id="$1" title="$2"
  shift 2
  jq -n --arg title "$title" --args '{version: 1, title: $title, decisions: [], unverified: [],
    sections: {outcome: [{text: "It works.", source: "producer",
      link: {label: "Open the pull request", url: "https://example.org/pr"}}]},
    checked: {version: 1, facts: {components: {items: $ARGS.positional, proof: "proof/components.txt"}}}}' "$@"
}
mkdir -p "$up/.cerebro/evidence"
evidence ee-e.1 "First piece" . scripts > "$up/.cerebro/evidence/ee-e.1.json"
evidence ee-e.2 "Second piece" scripts fleet-view/src > "$up/.cerebro/evidence/ee-e.2.json"
echo '{"version": 2' > "$up/.cerebro/evidence/ee-e.6.json"
git_q -C "$up" add .cerebro/evidence
git_q -C "$up" commit -q -m evidence
git_q -C "$up" push -q origin HEAD

run() {
  status=0
  out="$(cd "$consumer" && STUB_DIR="$stub" PATH="$stub:$PATH" \
    bash .cerebro/cerebro/scripts/epic-evidence "$@" 2>"$work_dir/err")" || status=$?
  err="$(cat "$work_dir/err")"
}
state_of() { jq -r --arg id "$1" '.pieces[] | select(.id == $id) | .state' <<<"$out"; }

run ee-e
[ "$status" -eq 0 ] || fail "the rollup exited $status: $err"
[ "$(jq -r '.epic | "\(.id)|\(.title)|\(.outcome)"' <<<"$out")" = "ee-e|Ship the thing|The thing works end to end." ] \
  || fail "the epic reads: $(jq -c .epic <<<"$out")"
[ "$(jq -r '[.pieces[].id] | join(" ")' <<<"$out")" = "ee-e.1 ee-e.2 ee-e.3 ee-e.4 ee-e.5 ee-e.6" ] \
  || fail "the pieces are: $(jq -c '[.pieces[].id]' <<<"$out")"
pass "reads the epic's outcome and every member of its family, past events"

[ "$(state_of ee-e.1)/$(state_of ee-e.2)" = "ready/ready" ] || fail "delivered pieces: $(state_of ee-e.1)/$(state_of ee-e.2)"
[ "$(jq -r '.pieces[0].evidence.title' <<<"$out")" = "First piece" ] || fail "a ready piece carries no evidence"
[ "$(state_of ee-e.3)" = none ] || fail "a closed piece with no evidence is $(state_of ee-e.3)"
[ "$(state_of ee-e.4)" = none ] || fail "a closed child epic is $(state_of ee-e.4)"
[ "$(jq -r '.pieces[3].kind' <<<"$out")" = epic ] || fail "a child epic is not marked as one"
[ "$(state_of ee-e.5)" = waiting ] || fail "an open piece is $(state_of ee-e.5)"
[ "$(state_of ee-e.6)" = unreadable ] || fail "malformed evidence is $(state_of ee-e.6)"
[ -n "$(jq -r '.pieces[5].error // empty' <<<"$out")" ] || fail "an unreadable piece says nothing about why"
[ "$(jq -c '[.pieces[] | .approved]' <<<"$out")" = '[false,false,false,true,false,false]' ] \
  || fail "approved is: $(jq -c '[.pieces[] | .approved]' <<<"$out")"
pass "each piece is ready, none, waiting or unreadable"

[ "$(jq -c '.components' <<<"$out")" = '[{"name":".","pieces":["ee-e.1"]},{"name":"fleet-view/src","pieces":["ee-e.2"]},{"name":"scripts","pieces":["ee-e.1","ee-e.2"]}]' ] \
  || fail "the components are: $(jq -c .components <<<"$out")"
[ "$(jq -c '.shared' <<<"$out")" = '[{"name":"scripts","pieces":["ee-e.1","ee-e.2"]}]' ] \
  || fail "the shared components are: $(jq -c .shared <<<"$out")"
pass "lists each component with the pieces that touched it, and those touched by more than one"

first="$(jq -r .version <<<"$out")"
[[ "$first" =~ ^[0-9a-f]{64}$ ]] || fail "the version is not a sha256: $first"
run ee-e --version
[ "$status" -eq 0 ] && [ "$out" = "$first" ] || fail "--version printed $out, not $first"
run ee-e
[ "$(jq -r .version <<<"$out")" = "$first" ] || fail "the same evidence gave another version"
evidence ee-e.3 "Old piece" docs > "$up/.cerebro/evidence/ee-e.3.json"
git_q -C "$up" add .cerebro/evidence
git_q -C "$up" commit -q -m more
git_q -C "$up" push -q origin HEAD
run ee-e
[ "$(state_of ee-e.3)" = ready ] || fail "evidence pushed since is not read: $(state_of ee-e.3)"
[ "$(jq -r .version <<<"$out")" != "$first" ] || fail "new evidence left the version unchanged"
pass "the version is stable for the same evidence and changes with new evidence on the default branch"

jq 'map(if .id == "ee-e.5" then .status = "closed" else . end)' "$stub/board.json" > "$stub/b" && mv "$stub/b" "$stub/board.json"
before="$(jq -r .version <<<"$out")"
run ee-e
[ "$(jq -r .version <<<"$out")" != "$before" ] || fail "a piece closing left the version unchanged"
pass "a piece changing state changes the version"

jq 'map(if .id == "ee-e" then .description = "Just a description." else . end)' "$stub/board.json" > "$stub/b" && mv "$stub/b" "$stub/board.json"
run ee-e
[ "$(jq -r .epic.outcome <<<"$out")" = "Just a description." ] || fail "no Outcome heading: $(jq -r .epic.outcome <<<"$out")"
pass "an epic with no Outcome heading shows its whole description"

for fault in show children; do
  : > "$stub/$fault-fails"; run ee-e; rm -f "$stub/$fault-fails"
  [ "$status" -eq 1 ] && [ -z "$out" ] && [ -n "$err" ] || fail "a failed bd $fault: exit $status, out [$out]"
done
run ee-e.1
[ "$status" -eq 1 ] && [ -z "$out" ] || fail "a task given as the epic: exit $status, out [$out]"
run ee-e
pieces="$(jq '.pieces | length' <<<"$out")"
git -C "$consumer" update-ref -d refs/remotes/origin/main
git -C "$consumer" remote set-url origin "$work_dir/nowhere.git"
run ee-e
[ "$status" -eq 1 ] && [ -z "$out" ] && [ -n "$err" ] || fail "an unreadable default branch: exit $status, out [$out]"
pass "exits 1 with nothing on stdout when the board or the default branch cannot be read"

run ee-e --count
[ "$status" -eq 0 ] && [ "$out" = "$pieces" ] || fail "--count: exit $status, printed [$out], not $pieces"
: > "$stub/children-fails"; run ee-e --count; rm -f "$stub/children-fails"
[ "$status" -eq 1 ] && [ -z "$out" ] || fail "--count on a failed bd children: exit $status, out [$out]"
pass "--count prints how many pieces the epic has without reading the default branch"

for args in "" "--version" "--count" "ee-e --verbose" "ee-e --version more" "ee-e --count more"; do
  # shellcheck disable=SC2086 # the arguments are word-split on purpose
  run $args
  [ "$status" -eq 2 ] || fail "epic-evidence $args exited $status, not 2"
done
pass "a malformed call exits 2"

suite_passed
