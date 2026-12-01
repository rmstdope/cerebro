#!/usr/bin/env bash
#
# Proves `scripts/plan-review` (cb-zeih.7): whether a builder may build its plan or must park it for
# the navigator, the park itself, and the navigator's approval or amendment, which the fleet view
# runs. Against a `bd` that keeps one board in a JSON file, so each case reads what the script wrote.
#
#     bash tests/plan-review.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

c="$(consumer_new plan --copy)"
script="$c/.cerebro/cerebro/scripts/plan-review"
stub="$work_dir/stub"
mkdir -p "$stub"

cat > "$stub/bd" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
board="$STUB_DIR/board.json"
echo "$*" >> "$STUB_DIR/calls"
while [[ $# -gt 0 ]]; do
  case "$1" in
    -C|--actor) shift 2 ;;
    --readonly) shift ;;
    *) break ;;
  esac
done
sub="$1"; shift
[[ ! -e "$STUB_DIR/fail-$sub" ]] || { echo "bd $sub: refused" >&2; exit 1; }
edit() { jq "$@" "$board" > "$board.tmp" && mv "$board.tmp" "$board"; }
case "$sub" in
  show) jq --arg id "$1" '[ .[] | select(.id == $id) ]' "$board" ;;
  list)
    parent=""; label=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --parent) parent="$2"; shift 2 ;;
        --label) label="$2"; shift 2 ;;
        *) shift ;;
      esac
    done
    jq --arg parent "$parent" --arg label "$label" '[ .[] | del(.design)
      | select($parent == "" or .parent == $parent)
      | select($label == "" or ((.labels // []) | index($label))) ]' "$board" ;;
  update)
    echo update >> "$STUB_DIR/updates"
    id="$1"; shift
    current="$(jq -c --arg id "$id" '.[] | select(.id == $id)' "$board")"
    args=(--arg id "$id"); filter='.'; n=0
    while [[ $# -gt 0 ]]; do
      n=$((n + 1))
      case "$1" in
        --add-label) args+=(--arg "a$n" "$2"); filter="$filter | .labels = (((.labels // []) - [\$a$n]) + [\$a$n])"; shift 2 ;;
        --remove-label) args+=(--arg "a$n" "$2"); filter="$filter | .labels = ((.labels // []) - [\$a$n])"; shift 2 ;;
        --design-file) args+=(--rawfile "a$n" "$2"); filter="$filter | .design = \$a$n"; shift 2 ;;
        --set-metadata) args+=(--arg "k$n" "${2%%=*}" --arg "a$n" "${2#*=}"); filter="$filter | .metadata[\$k$n] = \$a$n"; shift 2 ;;
        --append-notes) args+=(--arg "a$n" "$2"); filter="$filter | .notes = ((.notes // \"\") + \$a$n)"; shift 2 ;;
        --if-assignee) [[ "$(jq -r '.assignee // ""' <<<"$current")" == "$2" ]] || exit 13; shift 2 ;;
        *) shift ;;
      esac
    done
    edit "${args[@]}" "map(if .id == \$id then ($filter) else . end)" ;;
  unclaim)
    id="$1"; shift
    [[ "${1:-}" != --if-assignee || "$(jq -r --arg id "$id" '.[] | select(.id == $id) | .assignee // ""' "$board")" == "$2" ]] || exit 13
    edit --arg id "$id" 'map(if .id == $id then .assignee = "" | .status = "open" else . end)' ;;
  dolt) ;;
  *) echo "plan-review stub: unexpected bd $sub" >&2; exit 1 ;;
esac
STUB
chmod +x "$stub/bd"

plan=$'## Context\nWhy.\n\n## Increments\n1. First.\n'
board() {
  # board <design> <labels> [metadata] [status] [assignee]
  jq -n --arg design "$1" --argjson labels "$2" --argjson metadata "${3:-{\}}" \
    --arg status "${4:-in_progress}" --arg assignee "${5:-Storm}" \
    '[{id: "cb-x", issue_type: "task", status: $status, assignee: $assignee, design: $design,
       labels: $labels, metadata: $metadata}]' > "$stub/board.json"
  rm -f "$stub/calls" "$stub"/fail-*
}
run() { (cd "$c" && STUB_DIR="$stub" PATH="$stub:$PATH" bash "$script" "$@"); }
labels() { jq -c '.[0].labels' "$stub/board.json"; }
hash_of() { printf '%s' "$1" | git hash-object --stdin; }
declare_review() { printf 'plan_review %s\nimpl_review none\n' "$1" > "$c/.cerebro/project.conf"; }

# --- check: build unless a review is declared and this wording was not approved ---------------------

declare_review none
board "$plan" '["ux:agreed","planned"]'
[[ "$(run check cb-x)" == build ]] || fail "a plan with no review declared is built"
declare_review all
[[ "$(run check cb-x)" == review ]] || fail "a declared plan review with no approval asks for review"
board "$plan" '["ux:agreed","planned","plan:approved"]' "{\"plan_approved\":\"$(hash_of "$plan")\"}"
[[ "$(run check cb-x)" == build ]] || fail "a plan approved at its current wording is built"
board "$plan more" '["ux:agreed","planned","plan:approved"]' "{\"plan_approved\":\"$(hash_of "$plan")\"}"
[[ "$(run check cb-x)" == review ]] || fail "a plan changed after its approval asks for review again"
board "$plan" '["ux:agreed","planned"]'
touch "$stub/fail-show"
if out="$(run check cb-x 2>/dev/null)"; then fail "a failed board read answered [$out]"; fi
[[ -z "${out:-}" ]] || fail "a failed board read printed an answer: [$out]"
pass "check: build when no review is due or this wording was approved; review otherwise; no answer on a failed read"

# --- park: the navigator's, released, with the plan kept ---------------------------------------------

board "$plan" '["ux:agreed","planned","plan:approved"]'
run park Storm cb-x >/dev/null || fail "park refused its own claim"
[[ "$(labels)" == '["ux:agreed","planned","plan:review"]' ]] || fail "park left labels $(labels)"
jq -e '.[0] | .status == "open" and .assignee == "" and (.metadata.paused_at | test("^20"))' "$stub/board.json" >/dev/null \
  || fail "park did not release the claim and date the pause: $(cat "$stub/board.json")"
grep -q 'dolt push$' "$stub/calls" || fail "park did not push"

board "$plan" '["ux:agreed","planned"]' '{}' in_progress Rogue
if run park Storm cb-x 2>/dev/null; then fail "park applied under another builder's claim"; fi
[[ "$(labels)" == '["ux:agreed","planned"]' ]] || fail "a refused park changed the labels: $(labels)"

board "" '["ux:agreed","planned"]'
set +e; run park Storm cb-x >/dev/null 2>&1; status=$?; set -e
[[ $status == 1 && "$(labels)" == '["ux:agreed","planned"]' ]] || fail "a park with no plan wrote or exited $status"
pass "park: plan:review on, claim released and dated; refused under another claim or with no plan"

# --- approve: exactly the wording shown, or nothing ---------------------------------------------------

shown="$work_dir/shown"
printf '%s' "$plan" > "$shown"
board "$plan" '["ux:agreed","planned","plan:review"]' '{}' open ""
run approve cb-x --shown "$shown" >/dev/null || fail "approve refused the plan shown"
[[ "$(labels)" == '["ux:agreed","planned","plan:approved"]' ]] || fail "approve left labels $(labels)"
[[ "$(jq -r '.[0].metadata.plan_approved' "$stub/board.json")" == "$(hash_of "$plan")" ]] || fail "approve recorded the wrong hash"
[[ "$(run check cb-x)" == build ]] || fail "an approved plan is not built"
pass "approve: plan:approved and the hash of the approved wording"

board "$plan changed" '["ux:agreed","planned","plan:review"]' '{}' open ""
set +e; run approve cb-x --shown "$shown" >/dev/null 2>&1; status=$?; set -e
[[ $status == 4 ]] || fail "approving an older wording exited $status, not 4"
[[ "$(labels)" == '["ux:agreed","planned","plan:review"]' ]] || fail "approving an older wording wrote $(labels)"

board "$plan" '["ux:agreed","planned"]' '{}' open ""
set +e; run approve cb-x --shown "$shown" >/dev/null 2>&1; status=$?; set -e
[[ $status == 1 && "$(labels)" == '["ux:agreed","planned"]' ]] || fail "approving a plan nobody parked exited $status, wrote $(labels)"

board "$plan" '["ux:agreed","planned","plan:review"]' '{}' open ""
touch "$stub/fail-update"
set +e; run approve cb-x --shown "$shown" >/dev/null 2>&1; status=$?; set -e
[[ $status == 1 ]] || fail "a failed approval write exited $status"
pass "approve: 4 and nothing written on a changed plan; 1 when not waiting or the write fails"

# --- amend: the new wording replaces the old and is what is approved ---------------------------------

amended=$'## Context\nWhy, better.\n'
printf '%s' "$amended" > "$work_dir/amended"
board "$plan" '["ux:agreed","planned","plan:review"]' '{}' open ""
rm -f "$stub/updates"
run approve cb-x --shown "$shown" --design-file "$work_dir/amended" >/dev/null || fail "amend refused"
[[ "$(wc -l < "$stub/updates")" -eq 1 ]] || fail "an amendment and its approval are not one board write"
jq -e --rawfile want "$work_dir/amended" '.[0].design == $want' "$stub/board.json" >/dev/null || fail "amend did not write the new wording"
[[ "$(jq -r '.[0].metadata.plan_approved' "$stub/board.json")" == "$(hash_of "$amended")" ]] || fail "amend approved the wrong wording"
[[ "$(labels)" == '["ux:agreed","planned","plan:approved"]' ]] || fail "amend left labels $(labels)"

board "$plan changed" '["ux:agreed","planned","plan:review"]' '{}' open ""
set +e; run approve cb-x --shown "$shown" --design-file "$work_dir/amended" >/dev/null 2>&1; status=$?; set -e
[[ $status == 4 && "$(jq -r '.[0].design' "$stub/board.json")" == "$plan changed" ]] || fail "amending an older wording exited $status or wrote it"

printf '  \n\n' > "$work_dir/blank"
board "$plan" '["ux:agreed","planned","plan:review"]' '{}' open ""
set +e; run approve cb-x --shown "$shown" --design-file "$work_dir/blank" >/dev/null 2>&1; status=$?; set -e
[[ $status == 2 ]] && jq -e --rawfile want "$shown" '.[0].design == $want' "$stub/board.json" >/dev/null || fail "a blank amendment exited $status or was written"
pass "amend: the new wording is written and approved; refused on a changed or blank plan"

# --- an epic's overview plan (cb-zeih.8) ------------------------------------------------------------

epic_plan=$'## Children and order\n1. cb-e.2 — the store first\n2. `cb-e.1`: then the page\n\n## Approach\nOne page.\n\n## Shared risks\nNone.\n\n## Guides changing\n- `docs/agent-workflow.md`\n'
epic_board() {
  # epic_board <design> <epic labels> [child-1 labels] [child-2 labels] [epic metadata]
  jq -n --arg design "$1" --argjson labels "$2" --argjson l1 "${3:-[]}" --argjson l2 "${4:-[]}" \
    --argjson metadata "${5:-{\}}" '
    [{id: "cb-e", title: "The epic", issue_type: "epic", status: "open", assignee: "", design: $design,
      labels: $labels, metadata: ($metadata + {paused_at: "2026-11-30T10:00:00Z"})},
     {id: "cb-e.1", title: "The page", issue_type: "task", status: "open", parent: "cb-e", labels: $l1},
     {id: "cb-e.2", title: "The store", issue_type: "task", status: "open", parent: "cb-e", labels: $l2},
     {id: "cb-x", title: "A task", issue_type: "task", status: "open", labels: ["plan:review"], design: "x"}]' \
    > "$stub/board.json"
  rm -f "$stub/calls" "$stub"/fail-*
}
child_labels() { jq -c --arg id "$1" '.[] | select(.id == $id) | .labels' "$stub/board.json"; }
epic_hash="$(hash_of "$epic_plan")"
declare_review epics

epic_board "$epic_plan" '["plan:review"]'
out="$(run epics)" || fail "epics failed"
[[ "$(jq -c . <<<"$out")" == '[{"id":"cb-e","title":"The epic","children":2,"since":"2026-11-30T10:00:00Z"}]' ]] \
  || fail "epics lists the epics waiting with their plan's child count, got $out"
epic_board "$epic_plan" '[]'
[[ "$(run epics)" == '[]' ]] || fail "an epic not waiting is not listed"
touch "$stub/fail-list"
if out="$(run epics 2>/dev/null)"; then fail "a failed list read answered [$out]"; fi
pass "epics: the epic plans waiting, never an empty answer for a failed read"

epic_board "$epic_plan" '["plan:review"]' '["review:navigator"]'
out="$(run epic cb-e)" || fail "epic failed"
jq -e --arg hash "$epic_hash" '
  .id == "cb-e" and .title == "The epic" and .hash == $hash and .waiting == true
  and .children == [{id: "cb-e.2", title: "The store", note: "the store first", critical: false},
                    {id: "cb-e.1", title: "The page", note: "then the page", critical: true}]
  and .approach == "One page." and .risks == "" and .guides == "- `docs/agent-workflow.md`"' <<<"$out" >/dev/null \
  || fail "epic parses the plan in order with its children's titles and marks, got $out"
epic_board $'## Children and order\nNone yet.\n\n## Approach\nA.\n' '["plan:review"]'
out="$(run epic cb-e)"
jq -e '.children == [] and .risks == "" and .guides == ""' <<<"$out" >/dev/null || fail "an empty plan reads as empty sections, got $out"
epic_board $'## Children and order\n1. cb-e.1\n\n## Approach\nNone of the children share state.\n\n## Shared risks\nNone: each is alone.\n' '["plan:review"]'
out="$(run epic cb-e)"
jq -e '.approach == "None of the children share state." and .risks == ""' <<<"$out" >/dev/null \
  || fail "prose that begins with None is kept, a None. line is empty, got $out"
set +e; run epic cb-x >/dev/null 2>&1; status=$?; set -e
[[ $status == 1 ]] || fail "epic of a task exited $status"
pass "epic: the plan's sections, its children in order with title, note and critical mark"

epic_board "$epic_plan" '["plan:review"]' '["review:navigator"]' '[]'
run critical cb-e --hash "$epic_hash" cb-e.2 >/dev/null || fail "critical refused"
[[ "$(child_labels cb-e.2)" == '["review:navigator"]' && "$(child_labels cb-e.1)" == '[]' ]] \
  || fail "critical marked [$(child_labels cb-e.2)] and unmarked [$(child_labels cb-e.1)]"
grep -q 'dolt push$' "$stub/calls" || fail "critical did not push"
set +e; run critical cb-e --hash nope cb-e.1 >/dev/null 2>&1; status=$?; set -e
[[ $status == 4 && "$(child_labels cb-e.1)" == '[]' ]] || fail "critical on a changed plan exited $status"
set +e; run critical cb-e --hash "$epic_hash" cb-x >/dev/null 2>&1; status=$?; set -e
[[ $status == 1 && "$(child_labels cb-e.2)" == '["review:navigator"]' ]] || fail "critical of a bead the plan does not list exited $status"
epic_board "$epic_plan" '[]'
set +e; run critical cb-e --hash "$epic_hash" cb-e.1 >/dev/null 2>&1; status=$?; set -e
[[ $status == 1 && "$(child_labels cb-e.1)" == '[]' ]] || fail "critical on an epic not waiting exited $status"
pass "critical: review:navigator on the chosen children and off the rest; 4 changed, 1 not listed or not waiting"

epic_board "$epic_plan" '["plan:review"]' '["review:navigator"]'
run approve cb-e --hash "$epic_hash" >/dev/null || fail "approve --hash refused"
jq -e --arg hash "$epic_hash" '.[0] | .metadata.plan_approved == $hash and .metadata.plan_critical == "cb-e.1"
  and (.labels == ["plan:approved"])' "$stub/board.json" >/dev/null || fail "approve did not record the plan and its critical children: $(jq -c '.[0]' "$stub/board.json")"
epic_board "$epic_plan" '["plan:review"]'
set +e; run approve cb-e --hash nope >/dev/null 2>&1; status=$?; set -e
[[ $status == 4 ]] || fail "approve --hash of a changed plan exited $status"
epic_board $'## Children and order\nNone yet.\n' '["plan:review"]'
set +e; run approve cb-e --hash "$(hash_of $'## Children and order\nNone yet.\n')" >/dev/null 2>&1; status=$?; set -e
[[ $status == 1 && "$(jq -c '.[0].labels' "$stub/board.json")" == '["plan:review"]' ]] || fail "approving an epic plan with no children exited $status"
pass "approve an epic: the hash shown and the critical children recorded; no children, no approval"

note="$work_dir/note"
printf 'Split the store in two.\n' > "$note"
epic_board "$epic_plan" '["planned","plan:review"]'
run send-back cb-e --hash "$epic_hash" --note-file "$note" >/dev/null || fail "send-back refused"
jq -e '.[0] | .labels == ["planned"] and (.notes | test("## Plan changes requested\n\nSplit the store in two."))' "$stub/board.json" >/dev/null \
  || fail "send-back left $(jq -c '.[0] | {labels, notes}' "$stub/board.json")"
grep -q 'dolt push$' "$stub/calls" || fail "send-back did not push"
epic_board "$epic_plan" '["plan:review"]'
printf ' \n' > "$note"
set +e; run send-back cb-e --hash "$epic_hash" --note-file "$note" >/dev/null 2>&1; status=$?; set -e
[[ $status == 2 && "$(jq -c '.[0].labels' "$stub/board.json")" == '["plan:review"]' ]] || fail "a blank send-back exited $status"
printf 'x\n' > "$note"
set +e; run send-back cb-e --hash nope --note-file "$note" >/dev/null 2>&1; status=$?; set -e
[[ $status == 4 ]] || fail "a send-back of a changed plan exited $status"
pass "send-back: plan:review off with the note; 2 blank, 4 changed"

epic_board "$epic_plan" '["planned"]'
jq 'map(if .id == "cb-e" then .status = "in_progress" | .assignee = "Storm" else . end)' "$stub/board.json" > "$stub/b" && mv "$stub/b" "$stub/board.json"
run park Storm cb-e >/dev/null || fail "park refused a well-formed epic plan"
for broken in $'## Children and order\n1. cb-e.1\n\n## Approach\nA.\n\n## Shared risks\nNone.\n' \
              $'## Children and order\n1. cb-zz\n\n## Approach\nA.\n\n## Shared risks\nNone.\n\n## Guides changing\nNone.\n'; do
  epic_board "$broken" '["planned"]'
  jq 'map(if .id == "cb-e" then .status = "in_progress" | .assignee = "Storm" else . end)' "$stub/board.json" > "$stub/b" && mv "$stub/b" "$stub/board.json"
  set +e; run park Storm cb-e >/dev/null 2>&1; status=$?; set -e
  [[ $status == 1 && "$(jq -c '.[0].labels' "$stub/board.json")" == '["planned"]' ]] || fail "park of a malformed epic plan exited $status"
done
pass "park an epic: refused without the four sections or with a child the epic does not have"

set +e; run approve cb-x >/dev/null 2>&1; status=$?; set -e
[[ $status == 2 ]] || fail "approve with no --shown exited $status"
set +e; run frobnicate cb-x >/dev/null 2>&1; status=$?; set -e
[[ $status == 2 ]] || fail "an unknown command exited $status"
pass "usage errors exit 2"

suite_passed
