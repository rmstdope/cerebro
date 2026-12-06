#!/usr/bin/env bash
#
# BRD-12, as far as a script can follow it: once the pieces of an agreed epic have merged, the
# family comes due, Psylocke is handed it with its members, and her pass settles it. A SYSTEM suite
# (.cerebro/test-architecture.md): one board walked by the real `close-parents',
# `verifier-epic-candidates', `epic-family-members' and `verifier-pass-epic-family'. Each script's
# own cases are in its own suite; this proves what one leaves on the board the next one reads.
#
# The judgement against the epic's outcome, made with the navigator, is the agent following prose
# (agents/verifier.md), and prose gets no suite (CLAUDE.md). Starting her session is the fleet
# view's (tests/fleet-role-triggers.sh).
#
# Stubbed: `bd', one JSON file per bead. `set-state' files an event bead under the bead it changes,
# as the real one does.
#
#     bash tests/verification-epic-family.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

consumer="$(consumer_new epicfamily --link consumer-root close-parents verifier-epic-candidates \
  epic-family-members verifier-pass-epic-family)"
stubs="$work_dir/stubs"
beads="$work_dir/beads"
mkdir -p "$stubs" "$beads"

cat > "$stubs/bd" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
dir="$BEADS"
args=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    -C|--actor) shift 2 ;;
    *) args+=("$1"); shift ;;
  esac
done
set -- "${args[@]}"
cmd="$1"
shift
all() { jq -s 'sort_by(.id)' "$dir"/*.json; }
edit() {
  local file="$dir/$1.json"
  shift
  jq "$@" "$file" > "$file.new"
  mv "$file.new" "$file"
}
case "$cmd" in
  list)
    statuses="" exclude=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --status) statuses="$2"; shift 2 ;;
        --exclude-type) exclude="$2"; shift 2 ;;
        *) shift ;;
      esac
    done
    all | jq --arg s "$statuses" --arg x "$exclude" '($s | split(",")) as $want
      | map(select((.status as $st | $want | index($st)) and .issue_type != $x))' ;;
  children) all | jq --arg p "$1" 'map(select(.parent == $p))' ;;
  show) jq -s . "$dir/$1.json" ;;
  close) edit "$1" '.status = "closed"' ;;
  set-state)
    id="$1" label="${2/=/:}"
    edit "$id" --arg l "$label" '.labels += [$l]'
    jq -n --arg id "$id.event" --arg p "$id" \
      '{id: $id, parent: $p, issue_type: "event", status: "closed", labels: []}' > "$dir/$id.event.json" ;;
  update)
    id="$1"
    shift
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --set-metadata) edit "$id" --arg k "${2%%=*}" --arg v "${2#*=}" '.metadata[$k] = $v'; shift 2 ;;
        --remove-label) edit "$id" --arg l "$2" '.labels -= [$l]'; shift 2 ;;
        *) echo "bd stub: unexpected update argument $1" >&2; exit 1 ;;
      esac
    done ;;
  dolt) ;;
  *) echo "bd stub: unexpected command $cmd" >&2; exit 1 ;;
esac
STUB
chmod +x "$stubs/bd"

# bead <id> <type> <status> [<parent>]
bead() {
  jq -n --arg id "$1" --arg type "$2" --arg status "$3" --arg parent "${4:-}" \
    '{id: $id, issue_type: $type, status: $status, parent: $parent, labels: [], metadata: {}}' \
    > "$beads/$1.json"
}

run() {
  local script="$1"
  shift
  PATH="$stubs:$PATH" BEADS="$beads" bash "$consumer/.cerebro/cerebro/scripts/$script" "$@"
}

# A piece merges: its bead closes, and its parents close where nothing under them is open.
merge_piece() {
  PATH="$stubs:$PATH" BEADS="$beads" bd close "$1"
  run close-parents "$1" 7 >/dev/null || fail "close-parents failed for $1"
}

due() {
  run verifier-epic-candidates || fail "verifier-epic-candidates failed"
}

# The agreement (label and outcome) is set up as a real epic has it; nothing on this path reads it,
# so this suite does not prove that only an agreed epic comes due.
bead ep epic open
jq '.labels = ["ux:agreed"]
    | .acceptance_criteria = "## Outcome\nthe whole works\n\n## Success criteria\n- it does"' \
  "$beads/ep.json" > "$beads/ep.new" && mv "$beads/ep.new" "$beads/ep.json"
bead ep.1 task open ep
bead ep.2 task open ep

merge_piece ep.1
got="$(due)"
[ -z "$got" ] || fail "due with a piece still open: '$got'"
pass "the family is not due while a piece is open"

merge_piece ep.2
got="$(due)"
[ "$got" = ep ] || fail "after the last piece merged, due was '$got', not ep"
pass "the family comes due once its last piece merges"

# An event bead under a piece is bookkeeping, never a member of the family.
bead ep.1.event event closed ep.1
members="$(run epic-family-members "$got")" || fail "epic-family-members failed"
[ "$members" = $'ep.1\nep.2' ] || fail "handed members '$members', not ep.1 and ep.2"
pass "Psylocke is handed the family with its members"

sha="0123456789abcdef0123456789abcdef01234567"
run verifier-pass-epic-family "$got" --sha "$sha" || fail "verifier-pass-epic-family failed"
for id in ep ep.1 ep.2; do
  jq -e --arg sha "$sha" '.status == "closed" and (.labels | index("verification:passed") != null)
      and .metadata.verified_at == $sha' "$beads/$id.json" >/dev/null \
    || fail "$id is not closed and passed at the sha: $(cat "$beads/$id.json")"
done
got="$(due)"
[ -z "$got" ] || fail "still due after the pass: '$got'"
pass "her pass settles the epic and every piece, and the family is no longer due"

suite_passed
