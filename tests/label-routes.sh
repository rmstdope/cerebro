#!/usr/bin/env bash
#
# Proves that every named hand-off in `scripts/candidate-label-policy.sh` sends a bead to the queue
# meant to take it, and to no other (cb-q6yb). The writers (`producer-park`, `reopen-failed`, and the
# three hand-offs agents apply by hand through `route_flags_for`) and the four queues
# (`stage-candidates`, `assignable-beads`, `second-look-beads`) are run for
# real against one board,
# held by a `bd` that applies every write: each case asks the readers about the bead the writer has
# just changed, not about a fixture written to look like it. A writer and a reader that disagree
# about a label strand the bead, and every one of the four fixes this suite stands for (cb-b26a,
# cb-lcfq, cb-0elv.1, cb-0elv.5) was such a disagreement.
#
#     bash tests/label-routes.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

consumer="$(consumer_new repo --copy)"
scripts="$consumer/.cerebro/cerebro/scripts"
stub="$work_dir/stub"
mkdir -p "$stub"

# A board in one JSON file and a `bd` that keeps it: `show`, `list` and `ready` read it; `update`,
# `unclaim`, `reopen` and `set-state` change it the way bd does for the flags these scripts pass.
# `--if-assignee` and `--if-status` are honoured, since producer-park's writes are guarded by them.
cat > "$stub/bd" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
board="$STUB_DIR/board.json"
while [[ $# -gt 0 ]]; do
  case "$1" in
    -C|--actor) shift 2 ;;
    --readonly) shift ;;
    *) break ;;
  esac
done
sub="$1"; shift
edit() {
  local tmp="$board.tmp"
  jq "$@" "$board" > "$tmp" && mv "$tmp" "$board"
}
case "$sub" in
  show)
    jq --arg id "$1" '[ .[] | select(.id == $id) ]' "$board" ;;
  list)
    status=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --status) status="$2"; shift 2 ;;
        *) shift ;;
      esac
    done
    jq --arg status "$status" '[ .[] | select($status == "" or .status == $status) ]' "$board" ;;
  ready)
    with=(); without=(); unassigned=false; exclude_type=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --label) with+=("$2"); shift 2 ;;
        --exclude-label) without+=("$2"); shift 2 ;;
        --exclude-type) exclude_type="$2"; shift 2 ;;
        -n) shift 2 ;;
        --unassigned) unassigned=true; shift ;;
        *) shift ;;
      esac
    done
    json_list() { printf '%s\n' "$@" | jq -R . | jq -s 'map(select(. != ""))'; }
    jq --argjson with "$(json_list ${with[@]+"${with[@]}"})" \
       --argjson without "$(json_list ${without[@]+"${without[@]}"})" \
       --argjson unassigned "$unassigned" --arg exclude_type "$exclude_type" '
      [ .[] | select(.status == "open") | select(.issue_type != $exclude_type)
        | (.labels // []) as $ls
        | select(all($with[]; . as $l | $ls | index($l)))
        | select(any($without[]; . as $l | $ls | index($l)) | not)
        | select(($unassigned | not) or ((.assignee // "") == "")) ]' "$board" ;;
  update)
    id="$1"; shift
    filter='.'; if_assignee=""; if_status=""; guarded=false; notes=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --remove-label) filter="$filter | .labels = ((.labels // []) - [\"$2\"])"; shift 2 ;;
        --add-label) filter="$filter | .labels = (((.labels // []) - [\"$2\"]) + [\"$2\"])"; shift 2 ;;
        --assignee) filter="$filter | .assignee = \"$2\""; shift 2 ;;
        --priority) filter="$filter | .priority = $2"; shift 2 ;;
        --priority=*) filter="$filter | .priority = ${1#--priority=}"; shift ;;
        --if-assignee) if_assignee="$2"; guarded=true; shift 2 ;;
        --if-status) if_status="$2"; shift 2 ;;
        --append-notes) notes="$2"; shift 2 ;;
        --set-metadata) shift 2 ;;
        *) shift ;;
      esac
    done
    current="$(jq -c --arg id "$id" '.[] | select(.id == $id)' "$board")"
    if $guarded && [[ "$(jq -r '.assignee // ""' <<<"$current")" != "$if_assignee" ]]; then exit 13; fi
    if [[ -n "$if_status" && "$(jq -r '.status' <<<"$current")" != "$if_status" ]]; then exit 13; fi
    edit --arg id "$id" "map(if .id == \$id then ($filter) else . end)"
    edit --arg id "$id" --arg notes "$notes" 'map(if .id == $id and $notes != "" then .notes = ((.notes // "") + $notes) else . end)' ;;
  unclaim)
    id="$1"; shift
    if [[ "${1:-}" == --if-assignee ]]; then
      current="$(jq -r --arg id "$id" '.[] | select(.id == $id) | .assignee // ""' "$board")"
      if [[ "$current" != "$2" ]]; then exit 13; fi
    fi
    edit --arg id "$id" 'map(if .id == $id then .assignee = "" | .status = "open" else . end)' ;;
  reopen)
    edit --arg id "$1" 'map(if .id == $id then .status = "open" else . end)' ;;
  set-state)
    key="${2%%=*}"; value="${2#*=}"
    edit --arg id "$1" --arg key "$key" --arg value "$value" '
      map(if .id == $id
          then .labels = ([ (.labels // [])[] | select(startswith($key + ":") | not) ] + [$key + ":" + $value])
          else . end)' ;;
  dolt) ;;
  *) echo "label-routes stub: unexpected bd $sub" >&2; exit 1 ;;
esac
STUB
chmod +x "$stub/bd"

with_board() {
  printf '%s' "$1" > "$stub/board.json"
}

bd_env() {
  STUB_DIR="$stub" PATH="$stub:$PATH" "$@"
}

# Which queues offer the bead: the names of the readers whose output carries it, space-separated.
offered_by() {
  local id="$1" out queues=""
  out="$(bd_env bash "$scripts/stage-candidates" ux)" || fail "stage-candidates failed"
  jq -e --arg id "$id" 'any(.[]; .id == $id)' <<<"$out" >/dev/null && queues="$queues ux"
  out="$(bd_env bash "$scripts/assignable-beads")" || fail "assignable-beads failed"
  jq -e --arg id "$id" 'any(.[]; .id == $id)' <<<"$out" >/dev/null && queues="$queues producer"
  out="$(bd_env bash "$scripts/second-look-beads")" || fail "second-look-beads failed"
  grep -qxF "$id" <<<"$out" && queues="$queues verifier"
  printf '%s' "${queues# }"
}

sha="0123456789abcdef0123456789abcdef01234567"

# A hand-off an agent applies by hand, as its skill's snippet does: the named transitions' flags.
# The transitions are one word, or several separated by spaces (`"unpark send_to_ux"`).
apply_route() {
  local id="$1" transitions="$2"
  shift 2
  # shellcheck disable=SC2086 # the transitions are word-split on purpose
  bd_env bash -c 'source "$1/candidate-label-policy.sh" && route_flags_for $2 && bd update "$3" "${route_flags[@]}" "${@:4}"' \
    _ "$scripts" "$transitions" "$id" "$@" || fail "route_flags_for $transitions refused"
}

# The navigator's unpark (`agents/orchestrator.md`, *Unpark it*): the named `unpark` hand-off, so
# where an unparked bead goes is decided by the labels the park left under it.
unpark() {
  apply_route "$1" unpark
}

# --- producer-park: a UX question goes to the UX queue and nowhere else ----------------------------

for labels in '["ux:agreed","planned"]' '["ux:none","planned"]'; do
  with_board '[{"id":"cb-x","status":"in_progress","assignee":"Storm","priority":1,"issue_type":"task","labels":'"$labels"'}]'
  bd_env "$scripts/producer-park" Storm cb-x ux "The mockup omits the empty state" >/dev/null \
    || fail "producer-park refused a UX question on $labels"
  got="$(offered_by cb-x)"
  [[ "$got" == "ux" ]] || fail "a bead parked for a UX question ($labels) is offered by [$got], not by the UX queue alone"
done
pass "producer-park ux: an agreed or an invisible bead goes to the UX queue alone"

# --- producer-park: a scope question goes to the navigator, in no fleet queue ----------------------

with_board '[{"id":"cb-x","status":"in_progress","assignee":"Storm","priority":1,"issue_type":"task","labels":["ux:agreed","planned"]}]'
bd_env "$scripts/producer-park" Storm cb-x scope "The API contract is undecided" >/dev/null \
  || fail "producer-park refused a scope question"
got="$(offered_by cb-x)"
[[ -z "$got" ]] || fail "a bead parked for a scope question is offered by [$got]; it is the navigator's"
unpark cb-x
got="$(offered_by cb-x)"
[[ "$got" == "producer" ]] || fail "a scope-parked bead the navigator unparks is offered by [$got], not by the producer queue alone"
pass "producer-park scope: the bead waits for the navigator, and goes back to a producer when unparked"

# --- reopen-failed: a plan fault goes back to the UX queue -----------------------------------------

for labels in '["ux:agreed","planned"]' '["ux:none","planned"]'; do
  with_board '[{"id":"cb-x","status":"closed","assignee":"Storm","priority":2,"issue_type":"task","labels":'"$labels"'}]'
  bd_env "$scripts/reopen-failed" cb-x --sha "$sha" --notes "The banner never appears" --fault plan >/dev/null \
    || fail "reopen-failed refused a plan fault on $labels"
  got="$(offered_by cb-x)"
  [[ "$got" == "ux" ]] || fail "a plan-fault reopen of $labels is offered by [$got], not by the UX queue alone"
done
pass "reopen-failed plan: an agreed or an invisible bead goes to the UX queue alone"

# --- reopen-failed: a build fault goes back to a producer, a second look's mark gone ----------------

with_board '[{"id":"cb-x","status":"closed","assignee":"Storm","priority":2,"issue_type":"task","labels":["ux:agreed","planned","second-look","verdict:stale"]}]'
bd_env "$scripts/reopen-failed" cb-x --sha "$sha" --notes "The count is off by one" --fault build >/dev/null \
  || fail "reopen-failed refused a build fault"
got="$(offered_by cb-x)"
[[ "$got" == "producer" ]] || fail "a build-fault reopen is offered by [$got], not by the producer queue alone"
pass "reopen-failed build: the bead goes to the producer queue alone"

# --- reopen-failed: a bug goes back to the builders' queue, whatever fault was named -----------------------

for fault in plan build; do
  with_board '[{"id":"cb-x","status":"closed","assignee":"Bishop","priority":2,"issue_type":"bug","labels":["bugfix"]}]'
  bd_env "$scripts/reopen-failed" cb-x --sha "$sha" --notes "It still crashes" --fault "$fault" >/dev/null 2>&1 \
    || fail "reopen-failed refused a bug with --fault $fault"
  got="$(offered_by cb-x)"
  [[ "$got" == "producer" ]] || fail "a bug reopened with --fault $fault is offered by [$got], not by the builders' queue alone"
done
pass "reopen-failed on a bug: the bead goes to the builders' queue alone, plan or build"

# --- Cerebro's send-back: a parked bead goes to the UX queue, whatever stage label it carried -------

for labels in '["ux:agreed","planned","human","pause:kept"]' '["ux:none","human"]'; do
  with_board '[{"id":"cb-x","status":"open","assignee":"","priority":1,"issue_type":"task","labels":'"$labels"'}]'
  apply_route cb-x "unpark send_to_ux"
  got="$(offered_by cb-x)"
  [[ "$got" == "ux" ]] || fail "a parked $labels bead Cerebro sends back is offered by [$got], not by the UX queue alone"
done
pass "unpark send_to_ux by hand: a parked bead goes to the UX queue alone"

# --- the UX agent's park: the navigator's, then back to the UX queue when unparked -----------------

with_board '[{"id":"cb-x","status":"open","assignee":"Xavier","priority":1,"issue_type":"task","labels":[]}]'
apply_route cb-x park_for_ui_decision --assignee ""
got="$(offered_by cb-x)"
[[ -z "$got" ]] || fail "a bead parked for a UI decision is offered by [$got]; it is the navigator's"
unpark cb-x
got="$(offered_by cb-x)"
[[ "$got" == "ux" ]] || fail "a UI-decision park the navigator unparks is offered by [$got], not by the UX queue alone"
pass "park_for_ui_decision by hand: the navigator's, then the UX queue's alone when unparked"

# --- the escalation (`beads-workflow`, *Escalating*): the navigator's, then back where it came from -

for case in 'task|["ux:agreed","planned"]|producer' 'bug|["bugfix"]|producer'; do
  IFS='|' read -r type labels queue <<<"$case"
  with_board '[{"id":"cb-x","status":"in_progress","assignee":"Storm","priority":1,"issue_type":"'"$type"'","labels":'"$labels"'}]'
  apply_route cb-x park_for_navigator --if-assignee Storm
  bd_env bd unclaim cb-x --if-assignee Storm || fail "the escalation's guarded unclaim refused its own claim"
  got="$(offered_by cb-x)"
  [[ -z "$got" ]] || fail "an escalated $type is offered by [$got]; it is the navigator's"
  unpark cb-x
  got="$(offered_by cb-x)"
  [[ "$got" == "$queue" ]] || fail "an escalated $type the navigator unparks is offered by [$got], not by the $queue queue alone"
done
pass "park_for_navigator by hand: an escalated bead is the navigator's, then its builder queue's alone when unparked"

# --- a guarded escalation leaves another builder's claim alone ---------------------------------------

board='[{"id":"cb-x","status":"in_progress","assignee":"Rogue","priority":1,"issue_type":"task","labels":["ux:agreed","planned"]}]'
with_board "$board"
if bd_env bash -c 'source "$1/candidate-label-policy.sh" && route_flags_for park_for_navigator && bd update cb-x "${route_flags[@]}" --if-assignee Storm' _ "$scripts"; then
  fail "the escalation's update applied under another builder's claim"
fi
if bd_env bd unclaim cb-x --if-assignee Storm; then
  fail "the escalation's unclaim released another builder's claim"
fi
[[ "$(jq -c . "$stub/board.json")" == "$(jq -c . <<<"$board")" ]] \
  || fail "a guarded escalation under another builder's claim changed the bead: $(cat "$stub/board.json")"
pass "a guarded escalation leaves another builder's claim alone"

# --- the merge gate: the navigator merges; unparked, a producer finishes it -------------------------

with_board '[{"id":"cb-x","status":"in_progress","assignee":"Storm","priority":1,"issue_type":"task","labels":["ux:agreed","planned"]}]'
apply_route cb-x park_for_merge --if-assignee Storm
bd_env bd unclaim cb-x
got="$(offered_by cb-x)"
[[ -z "$got" ]] || fail "a bead parked at the merge gate is offered by [$got]; it is the navigator's"
jq -e '.[0].labels | index("planned")' "$stub/board.json" >/dev/null \
  || fail "the merge-gate park took the plan off; the producer who finishes it needs it"
unpark cb-x
got="$(offered_by cb-x)"
[[ "$got" == "producer" ]] || fail "a merge-gate park the navigator unparks is offered by [$got], not by the producer queue alone"
pass "park_for_merge by hand: the navigator's, plan kept, then a producer's when unparked"

# --- the second-look hand-back: the verifier's alone, until a fresh verdict clears it ---------------

for labels in '["ux:agreed","planned","verification:failed"]' '["ux:none","planned","verification:failed"]'; do
  with_board '[{"id":"cb-x","status":"in_progress","assignee":"Storm","priority":0,"issue_type":"task","labels":'"$labels"'}]'
  apply_route cb-x hand_to_verifier --if-assignee Storm
  bd_env bd unclaim cb-x
  got="$(offered_by cb-x)"
  [[ "$got" == "verifier" ]] || fail "a $labels bead handed to the verifier is offered by [$got], not by the verifier alone"
  apply_route cb-x fresh_verdict
  got="$(offered_by cb-x)"
  [[ "$got" != *verifier* ]] || fail "a fresh verdict left a $labels bead on the verifier's list [$got]"
done
pass "hand_to_verifier by hand: the verifier's alone, and off her list once she records a verdict"

# --- the UX stage's record (`ux-deliver`): the producer's, whatever way the bead reached UX ---------
#
# A fresh bead, one a producer sent back, and one a failed verification sent back all land in the
# producer queue alone: a `needs-ui-decision` or `plan:revise` left behind keeps the bead a UX
# candidate for ever.

for labels in '[]' '["needs-ui-decision"]' '["plan:revise","verification:failed"]'; do
  with_board '[{"id":"cb-x","status":"open","assignee":"Xavier","priority":1,"issue_type":"task","labels":'"$labels"'}]'
  apply_route cb-x agree_experience --assignee "" --if-assignee Xavier
  got="$(offered_by cb-x)"
  [[ "$got" == "producer" ]] || fail "a $labels bead recorded by the UX stage is offered by [$got], not by the producer queue alone"
done
pass "agree_experience by hand: a bead the UX stage records goes to the producer queue alone"

# --- ship: a bead being shipped is in no queue; returned, its builder's; parked, nobody's -----------

for case in 'task|["ux:agreed","planned"]|producer' 'task|["ux:none","planned"]|producer' 'bug|["bugfix"]|producer'; do
  IFS='|' read -r type labels queue <<<"$case"
  board='[{"id":"cb-x","status":"in_progress","assignee":"Storm","priority":1,"issue_type":"'"$type"'","labels":'"$labels"'}]'
  with_board "$board"
  apply_route cb-x hand_to_ship --assignee ship --if-assignee Storm
  got="$(offered_by cb-x)"
  [[ -z "$got" ]] || fail "a $type handed to ship is offered by [$got]; it is ship's"
  jq -e '.[0].labels | index("shipping")' "$stub/board.json" >/dev/null || fail "hand_to_ship added no shipping label"
  apply_route cb-x return_from_ship --if-assignee ship
  bd_env bd unclaim cb-x --if-assignee ship || fail "the return's guarded unclaim refused ship's claim"
  got="$(offered_by cb-x)"
  [[ "$got" == "$queue" ]] || fail "a $type ship returns is offered by [$got], not by the $queue queue alone"
  jq -e '.[0].labels | index("shipping") | not' "$stub/board.json" >/dev/null || fail "a return left shipping on"

  with_board "$board"
  apply_route cb-x hand_to_ship --assignee ship --if-assignee Storm
  apply_route cb-x park_from_ship --if-assignee ship
  bd_env bd unclaim cb-x --if-assignee ship || fail "the park's guarded unclaim refused ship's claim"
  got="$(offered_by cb-x)"
  [[ -z "$got" ]] || fail "a $type ship parks is offered by [$got]; it is the navigator's"
  unpark cb-x
  got="$(offered_by cb-x)"
  [[ "$got" == "$queue" ]] || fail "a ship park the navigator unparks is offered by [$got], not by the $queue queue alone"
done
pass "hand_to_ship, return_from_ship, park_from_ship: no queue while shipping, then the builder's or the navigator's"

# --- a drawing on its way to main: nobody's until merged, then the producer's (cb-8pdv) -------------

drawing_label=mockup:shipping
handed() {
  with_board '[{"id":"cb-x","status":"open","assignee":"Xavier","priority":1,"issue_type":"task","labels":'"$1"'}]'
  apply_route cb-x hand_drawing_to_ship --assignee ship --if-assignee Xavier
}
has_label() { jq -e --arg l "$1" '.[0].labels | index($l) != null' "$stub/board.json" >/dev/null; }

for labels in '[]' '["ux:agreed","planned"]' '["plan:revise","verification:failed"]'; do
  handed "$labels"
  got="$(offered_by cb-x)"
  [[ -z "$got" ]] || fail "a $labels bead whose drawing is shipping is offered by [$got]; it is ship's"
  has_label "$drawing_label" || fail "hand_drawing_to_ship added no $drawing_label"
  ! has_label needs-ui-decision && ! has_label plan:revise \
    || fail "hand_drawing_to_ship left an answered question's label on a $labels bead"
  apply_route cb-x "unpark agree_experience" --assignee "" --if-assignee ship
  got="$(offered_by cb-x)"
  [[ "$got" == "producer" ]] || fail "a $labels bead whose drawing merged is offered by [$got], not by the producer queue alone"
  ! has_label "$drawing_label" || fail "the record left $drawing_label on"
done
pass "hand_drawing_to_ship: no queue until merged; recorded, the producer's alone"

for labels in '[]' '["needs-ui-decision"]' '["plan:revise","verification:failed"]'; do
  handed "$labels"
  apply_route cb-x park_drawing --assignee "" --if-assignee ship
  got="$(offered_by cb-x)"
  [[ -z "$got" ]] || fail "a parked drawing on $labels is offered by [$got]; it is the navigator's"
  has_label "$drawing_label" || fail "a parked drawing lost $drawing_label, so a merge could not finish it"
  apply_route cb-x unpark
  got="$(offered_by cb-x)"
  [[ "$got" == "ux" ]] || fail "a parked drawing on $labels the navigator unparks is offered by [$got], not by the UX queue alone"
done
pass "park_drawing: the navigator's; unparked unmerged, the UX queue's"

for transition in park_for_ui_decision send_to_ux revise_plan agree_experience; do
  with_board '[{"id":"cb-x","status":"open","assignee":"","priority":1,"issue_type":"task","labels":["mockup:shipping"]}]'
  apply_route cb-x "$transition"
  ! has_label "$drawing_label" || fail "$transition left a pending drawing on the bead"
done
pass "a newer UX decision cancels a pending drawing"

# --- the epic gate (cb-lsbk.1): both queues answer tests/lib/epic-gate.json ---------------------------

queue_ids() {
  jq -r '[.[].id] | join(" ")'
}
gate_table="$repo_root/tests/lib/epic-gate.json"
cases="$(jq '[.[] | select(has("_") | not)] | length' "$gate_table")"
for ((i = 0; i < cases; i++)); do
  name="$(jq -r --argjson i "$i" '[.[] | select(has("_") | not)][$i].name' "$gate_table")"
  row="$(jq -c --argjson i "$i" '[.[] | select(has("_") | not)][$i]' "$gate_table")"
  if [[ "$(jq -r '.epic_ux' <<<"$row")" == true ]]; then
    printf 'epic_ux on\n' > "$consumer/.cerebro/project.conf"
  else
    rm -f "$consumer/.cerebro/project.conf"
  fi
  with_board "$(jq -c '.beads' <<<"$row")"
  want="$(jq -r '.ux | join(" ")' <<<"$row")"
  got="$(bd_env bash "$scripts/stage-candidates" ux | queue_ids)" || fail "$name: stage-candidates failed"
  [[ "$got" == "$want" ]] || fail "$name: the UX queue offers [$got], not [$want]"
  want="$(jq -r '.producer | join(" ")' <<<"$row")"
  got="$(bd_env bash "$scripts/assignable-beads" | queue_ids)" || fail "$name: assignable-beads failed"
  [[ "$got" == "$want" ]] || fail "$name: the producer queue offers [$got], not [$want]"
done
rm -f "$consumer/.cerebro/project.conf"
pass "the epic gate: both queues answer every row of tests/lib/epic-gate.json"

with_board '[{"id":"eg-a","status":"open","assignee":"Xavier","priority":2,"issue_type":"epic","labels":[]},
             {"id":"eg-a.1","status":"open","assignee":"","priority":2,"issue_type":"task","labels":["ux:agreed"]}]'
printf 'epic_ux on\n' > "$consumer/.cerebro/project.conf"
got="$(offered_by eg-a.1)"
[[ -z "$got" ]] || fail "a child under an epic being designed is offered by [$got]"
apply_route eg-a agree_experience --assignee "" --if-assignee Xavier
got="$(offered_by eg-a.1)"
[[ "$got" == "producer" ]] || fail "a child whose epic the UX stage recorded is offered by [$got], not by the producer queue alone"
got="$(offered_by eg-a)"
[[ -z "$got" ]] || fail "an agreed epic is offered by [$got]"
rm -f "$consumer/.cerebro/project.conf"
pass "agree_experience on an epic releases its children to the producer queue"

with_board '[{"id":"eg-a","status":"open","assignee":"","priority":2,"issue_type":"epic","labels":["ux:agreed"]},
             {"id":"eg-a.1","status":"open","assignee":"Xavier","priority":2,"issue_type":"task","labels":[]},
             {"id":"eg-a.2","status":"open","assignee":"","priority":2,"issue_type":"task","labels":[]}]'
printf 'epic_ux on\n' > "$consumer/.cerebro/project.conf"
apply_route eg-a.1 hand_drawing_to_ship --assignee ship --if-assignee Xavier
got="$(offered_by eg-a.2)"
[[ -z "$got" ]] || fail "a piece whose sibling's drawing is being merged is offered by [$got]"
apply_route eg-a.1 agree_experience --assignee "" --if-assignee ship
got="$(offered_by eg-a.2)"
[[ "$got" == "ux" ]] || fail "a piece whose sibling's drawing merged is offered by [$got], not by the UX queue"
rm -f "$consumer/.cerebro/project.conf"
pass "the family lock (cb-lsbk.6): a sibling's drawing holds the family until it merges"

# --- the epic stage's breakdown (cb-lsbk.2): a part marked behind the scenes, or back in view -------

printf 'epic_ux on\n' > "$consumer/.cerebro/project.conf"
with_board '[{"id":"eg-a","status":"open","assignee":"Xavier","priority":2,"issue_type":"epic","labels":[]},
             {"id":"eg-a.1","status":"open","assignee":"","priority":2,"issue_type":"task","labels":["needs-ui-decision","plan:revise"]}]'
apply_route eg-a.1 nothing_to_see
! jq -e '.[] | select(.id == "eg-a.1") | .labels | index("needs-ui-decision") != null' "$stub/board.json" >/dev/null \
  || fail "nothing_to_see left a designer's question on a part with nothing to see"
! jq -e '.[] | select(.id == "eg-a.1") | .labels | index("plan:revise") != null' "$stub/board.json" >/dev/null \
  || fail "nothing_to_see left a revision request on a part with nothing to see"
got="$(offered_by eg-a.1)"
[[ -z "$got" ]] || fail "a part marked nothing to see under an epic being designed is offered by [$got]"
apply_route eg-a agree_experience --assignee "" --if-assignee Xavier
got="$(offered_by eg-a.1)"
[[ "$got" == "producer" ]] || fail "a part with nothing to see, its epic agreed, is offered by [$got], not by the producer queue alone"
pass "nothing_to_see: held while its epic is designed, then a producer's"

with_board '[{"id":"eg-a","status":"open","assignee":"Xavier","priority":2,"issue_type":"epic","labels":[]},
             {"id":"eg-a.1","status":"open","assignee":"","priority":2,"issue_type":"task","labels":["ux:none","planned"]}]'
apply_route eg-a.1 something_to_see
got="$(offered_by eg-a.1)"
[[ -z "$got" ]] || fail "a part brought back into view under an epic being designed is offered by [$got]"
apply_route eg-a agree_experience --assignee "" --if-assignee Xavier
got="$(offered_by eg-a.1)"
[[ "$got" == "ux" ]] || fail "a part brought back into view, its epic agreed, is offered by [$got], not by the UX queue alone"
rm -f "$consumer/.cerebro/project.conf"
pass "something_to_see: held while its epic is designed, then the UX queue's"

# --- a child sends its epic back to the epic stage (cb-lsbk.4) ---------------------------------------

family='[{"id":"eg-a","status":"open","assignee":"","priority":2,"issue_type":"epic","labels":["ux:agreed"]},
         {"id":"eg-a.1","status":"in_progress","assignee":"Storm","priority":2,"issue_type":"task","labels":["ux:agreed","planned"]},
         {"id":"eg-a.2","status":"open","assignee":"","priority":2,"issue_type":"task","labels":["ux:agreed"]},
         {"id":"eg-a.3","status":"in_progress","assignee":"Rogue","priority":2,"issue_type":"task","labels":["ux:agreed","planned"]}]'
printf 'epic_ux on\n' > "$consumer/.cerebro/project.conf"
with_board "$family"
bd_env "$scripts/producer-park" Storm eg-a.1 epic "The family's outcome leaves out the empty board" >/dev/null \
  || fail "producer-park refused to send a child's epic back"
jq -e '.[] | select(.id == "eg-a") | (.notes // "") | startswith("## Sent back to the epic stage, ") and contains("From eg-a.1 (Storm): The family")' \
  "$stub/board.json" >/dev/null || fail "the epic sent back carries no dated note naming the part: $(cat "$stub/board.json")"
jq -e '.[] | select(.id == "eg-a.1") | (.notes // "") | startswith("## Sent its epic back") and contains("eg-a went back")' \
  "$stub/board.json" >/dev/null || fail "the part that sent its epic back carries no pointer to it: $(cat "$stub/board.json")"
got="$(offered_by eg-a)"
[[ "$got" == "ux" ]] || fail "an epic sent back is offered by [$got], not by the UX queue alone"
got="$(offered_by eg-a.2)"
[[ -z "$got" ]] || fail "an unstarted child of an epic sent back is offered by [$got]"
got="$(offered_by eg-a.1)"
[[ -z "$got" ]] || fail "the child that sent its epic back is offered by [$got] before the epic is re-agreed"
jq -e '.[] | select(.id == "eg-a.3") | .status == "in_progress" and .assignee == "Rogue" and (.labels | index("planned") != null)' \
  "$stub/board.json" >/dev/null || fail "an in-progress child was touched: $(cat "$stub/board.json")"
apply_route eg-a agree_experience
for id in eg-a.1 eg-a.2; do
  got="$(offered_by "$id")"
  [[ "$got" == "producer" ]] || fail "$id, its epic re-agreed, is offered by [$got], not by the producer queue alone"
done
pass "producer-park epic: the epic goes back to UX, unstarted children are held, in-progress ones left alone, re-agreeing releases them"

with_board "$family"
apply_route eg-a send_epic_back
got="$(offered_by eg-a)"
[[ "$got" == "ux" ]] || fail "an epic sent back by hand is offered by [$got], not by the UX queue alone"
pass "send_epic_back by hand: the epic is the UX queue's alone"

with_board '[{"id":"eg-a","status":"open","assignee":"","priority":2,"issue_type":"epic","labels":["ux:agreed"]},
             {"id":"eg-a.1","status":"open","assignee":"Xavier","priority":2,"issue_type":"task","labels":["needs-ui-decision"]}]'
apply_route eg-a send_epic_back
apply_route eg-a.1 hold_for_epic --assignee "" --if-assignee Xavier
got="$(offered_by eg-a.1)"
[[ -z "$got" ]] || fail "a piece whose UX session sent its epic back is offered by [$got]"
apply_route eg-a agree_experience
got="$(offered_by eg-a.1)"
[[ "$got" == "ux" ]] || fail "a piece whose epic was re-agreed is offered by [$got], not by the UX queue alone"
pass "a UX session sends its epic back: the piece is held, then the UX queue's once the epic is re-agreed"

for case in 'off|epic|' 'on|task|' 'on|epic|Xavier' 'on|epic|ship'; do
  IFS='|' read -r gate type holder <<<"$case"
  if [[ "$gate" == on ]]; then printf 'epic_ux on\n' > "$consumer/.cerebro/project.conf"; else rm -f "$consumer/.cerebro/project.conf"; fi
  board='[{"id":"eg-a","status":"open","assignee":"'"$holder"'","priority":2,"issue_type":"'"$type"'","labels":["ux:agreed"]},
          {"id":"eg-a.1","status":"in_progress","assignee":"Storm","priority":2,"issue_type":"task","labels":["ux:agreed","planned"]}]'
  with_board "$board"
  if bd_env "$scripts/producer-park" Storm eg-a.1 epic "wrong" >/dev/null 2>&1; then
    fail "producer-park sent back a $type parent held by [$holder] with epic_ux $gate"
  fi
  [[ "$(jq -c . "$stub/board.json")" == "$(jq -c . <<<"$board")" ]] \
    || fail "a refused epic send-back (epic_ux $gate, parent $type held by [$holder]) changed the board"
done
pass "producer-park epic refuses with the gate off, with no epic above the bead, or with the epic held, and writes nothing"

printf 'epic_ux on\n' > "$consumer/.cerebro/project.conf"
with_board '[{"id":"eg-a","status":"open","assignee":"","priority":2,"issue_type":"epic","labels":["plan:revise"]},
             {"id":"eg-a.1","status":"in_progress","assignee":"Storm","priority":2,"issue_type":"task","labels":["ux:agreed","planned"]}]'
bd_env "$scripts/producer-park" Storm eg-a.1 epic "The breakdown misses a part" >/dev/null \
  || fail "producer-park refused an epic already back in its stage"
jq -e '.[] | select(.id == "eg-a") | .labels == ["plan:revise"]' "$stub/board.json" >/dev/null \
  || fail "an epic already back in its stage had its labels changed: $(cat "$stub/board.json")"
jq -e '.[] | select(.id == "eg-a") | (.notes // "") | startswith("## Sent back to the epic stage, ") and contains("From eg-a.1 (Storm): The breakdown misses a part")' \
  "$stub/board.json" >/dev/null || fail "an epic already back in its stage was not given the note: $(cat "$stub/board.json")"
jq -e '.[] | select(.id == "eg-a.1") | .status == "open" and .assignee == "" and (.labels | index("planned") | not)' \
  "$stub/board.json" >/dev/null || fail "the part that found it was not parked: $(cat "$stub/board.json")"
got="$(offered_by eg-a)"
[[ "$got" == "ux" ]] || fail "an epic already back in its stage is offered by [$got], not by the UX queue alone"
rm -f "$consumer/.cerebro/project.conf"
pass "producer-park epic on an epic already back in its stage: the note alone, and the part parks"

# --- several transitions in one call: every one's flags; one unknown name refuses them all ----------

if out="$(bd_env bash -c 'source "$1/candidate-label-policy.sh"; route_flags_for unpark send_to_xu; s=$?; echo "${#route_flags[@]}"; exit $s' _ "$scripts" 2>/dev/null)"; then
  fail "route_flags_for accepted a list holding a transition it does not name"
fi
[[ "$out" == 0 ]] || fail "route_flags_for refused a list but left $out flags set; a caller ignoring the status would write half a change"
if bd_env bash -c 'source "$1/candidate-label-policy.sh" && route_flags_for' _ "$scripts" 2>/dev/null; then
  fail "route_flags_for accepted no transition at all"
fi
pass "route_flags_for refuses an empty list, or one holding an unknown name, leaving no flags"

# --- a hand-off with no name is refused, so a typo cannot apply an empty label change --------------

if bd_env bash -c 'source "$1/candidate-label-policy.sh" && route_flags_for send_to_xu' _ "$scripts" 2>/dev/null; then
  fail "route_flags_for accepted a transition it does not name"
fi
pass "route_flags_for refuses a transition it does not name"

suite_passed
