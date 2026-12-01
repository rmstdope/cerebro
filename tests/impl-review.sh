#!/usr/bin/env bash
#
# Proves `scripts/impl-review`: the navigator's decision on an implementation `ship` is waiting on
# (cb-zeih.6). An approval records exactly the head the navigator decided on, so `ship` merges that
# commit and no other; a send-back returns the bead to its builder with the comment as a note. A
# bead that moved while the navigator decided is answered 4 with nothing written, and evidence that
# is not ready 5, because the fleet view tells the navigator each apart by its status.
#
#     bash tests/impl-review.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

consumer="$(consumer_new repo --link impl-review consumer-root candidate-label-policy.sh)"
script="$consumer/.cerebro/cerebro/scripts/impl-review"
stub="$work_dir/stub"
mkdir -p "$stub"

# `show` answers show.json; a refused `update` (BD_UPDATE_EXIT) first moves the board to
# after.json, when there is one, as a write racing the navigator's would.
cat > "$stub/bd" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$STUB_DIR/bd.log"
sub=""
skip=0
for arg in "$@"; do
  if [[ $skip -eq 1 ]]; then
    skip=0
    continue
  fi
  case "$arg" in
    -C|--actor) skip=1 ;;
    -*) ;;
    *) sub="$arg"; break ;;
  esac
done
case "$sub" in
  show) cat "$STUB_DIR/show.json" ;;
  update)
    status="${BD_UPDATE_EXIT:-0}"
    if [[ "$status" != 0 && -f "$STUB_DIR/after.json" ]]; then
      cp "$STUB_DIR/after.json" "$STUB_DIR/show.json"
    fi
    exit "$status" ;;
  unclaim) exit "${BD_UNCLAIM_EXIT:-0}" ;;
  dolt) exit "${BD_PUSH_EXIT:-0}" ;;
esac
STUB
chmod +x "$stub/bd"

run() {
  STUB_DIR="$stub" PATH="$stub:$PATH" "$script" "$@"
}

head_sha="1111111111111111111111111111111111111111"
new_sha="2222222222222222222222222222222222222222"

waiting() {
  local evidence="${1:-yes}" head="${2:-$head_sha}" assignee="${3:-ship}" labels="${4:-\"shipping\",\"impl:review\"}"
  printf '[{"id":"cb-x","status":"in_progress","assignee":"%s","labels":["ux:agreed","planned",%s],"metadata":{"ship_pr":"41","ship_head":"%s","ship_at":"100","impl_evidence":"%s"}}]' \
    "$assignee" "$labels" "$head" "$evidence"
}

reset() {
  rm -f "$stub/bd.log" "$stub/after.json"
  printf '%s' "$1" > "$stub/show.json"
}

status_of() {
  local status=0
  run "$@" >"$work_dir/out" 2>"$work_dir/err" || status=$?
  echo "$status"
}

# --- approve: the head decided on is recorded, impl:review comes off, the board is pushed ----------

reset "$(waiting)"
[[ "$(status_of approve cb-x "$head_sha")" == 0 ]] || fail "an approval of the waiting head is saved: $(cat "$work_dir/err")"
log="$(cat "$stub/bd.log")"
grep -q -- "update cb-x --remove-label impl:review --set-metadata impl_approved=$head_sha" <<<"$log" \
  || fail "the approval records the head it covers and takes impl:review off: $log"
grep -Eq -- "--set-metadata ship_at=[0-9]+" <<<"$log" \
  || fail "the approval restarts ship's clock, so a slow decision is not parked as stuck: $log"
grep -q -- "--if-assignee ship --if-status in_progress" <<<"$log" \
  || fail "the approval is compare-and-swapped on ship's claim: $log"
! grep -q -- "unclaim" <<<"$log" || fail "an approved bead stays ship's: $log"
[[ "$(tail -1 "$stub/bd.log")" == *"dolt push"* ]] || fail "the approval is pushed: $log"
[[ "$(cat "$work_dir/out")" == pushed ]] || fail "a pushed approval says pushed: $(cat "$work_dir/out")"
pass "approve records exactly the decided head, restarts ship's clock and pushes"

# --- a decision on a head that is no longer the one waiting is 4, and writes nothing ---------------

for case in "approve|$(waiting yes "$new_sha")|a newer head" \
            "approve|$(waiting yes "$head_sha" Storm)|a bead ship no longer holds" \
            "approve|$(waiting yes "$head_sha" ship '"shipping"')|a bead no longer waiting" \
            "send-back|$(waiting yes "$new_sha")|a newer head"; do
  IFS='|' read -r verb board what <<<"$case"
  reset "$board"
  printf 'please rename it\n' > "$work_dir/comment"
  args=("$verb" cb-x "$head_sha")
  [[ "$verb" == send-back ]] && args+=("$work_dir/comment")
  [[ "$(status_of "${args[@]}")" == 4 ]] || fail "$verb on $what is answered 4: $(cat "$work_dir/err")"
  ! grep -q -- "update\|unclaim" "$stub/bd.log" || fail "$verb on $what wrote: $(cat "$stub/bd.log")"
done
pass "a decision on a head no longer waiting is answered 4 and writes nothing"

# --- a write refused because the bead moved meanwhile is also 4; any other refusal is 1 ------------

reset "$(waiting)"
waiting yes "$new_sha" > "$stub/after.json"
[[ "$(BD_UPDATE_EXIT=1 status_of approve cb-x "$head_sha")" == 4 ]] \
  || fail "a write refused because the head moved is answered 4: $(cat "$work_dir/err")"
reset "$(waiting)"
[[ "$(BD_UPDATE_EXIT=1 status_of approve cb-x "$head_sha")" == 1 ]] \
  || fail "a write refused with the bead unchanged is a failure, 1"
! grep -q -- "dolt push" "$stub/bd.log" || fail "a failed write pushed: $(cat "$stub/bd.log")"
pass "a refused write is 4 when the bead moved, 1 otherwise"

# --- evidence not ready: no approval -----------------------------------------------------------

reset "$(waiting no)"
[[ "$(status_of approve cb-x "$head_sha")" == 5 ]] || fail "an approval without ready evidence is answered 5"
! grep -q -- "update" "$stub/bd.log" || fail "an approval without evidence wrote: $(cat "$stub/bd.log")"
pass "approve refuses with 5 when the evidence is not ready"

# --- a push that fails leaves the decision saved, and says so ------------------------------------

reset "$(waiting)"
[[ "$(BD_PUSH_EXIT=1 status_of approve cb-x "$head_sha")" == 0 ]] || fail "an unpushed approval is still saved"
[[ "$(cat "$work_dir/out")" == unpushed ]] || fail "an unpushed approval says unpushed: $(cat "$work_dir/out")"
pass "a failed push is reported as unpushed, the decision kept"

# --- send-back: the comment reaches the builder as a note, the bead goes back to its queue ---------

reset "$(waiting)"
printf 'Line one\nline two\n' > "$work_dir/comment"
[[ "$(status_of send-back cb-x "$head_sha" "$work_dir/comment")" == 0 ]] \
  || fail "a send-back is saved: $(cat "$work_dir/err")"
log="$(cat "$stub/bd.log")"
grep -q -- "update cb-x --remove-label shipping --remove-label impl:review" <<<"$log" \
  || fail "the send-back takes the bead off shipping and review: $log"
grep -q -- "## Sent back by the navigator" <<<"$log" || fail "the note carries the heading the builder reads: $log"
grep -q -- "pull request #41 at $head_sha" <<<"$log" || fail "the note names the pull request and head: $log"
grep -q -- "Line one" <<<"$log" && grep -q -- "line two" <<<"$log" || fail "the note carries every line of the comment: $log"
grep -q -- "unclaim cb-x --if-assignee ship" <<<"$log" || fail "the send-back releases ship's claim: $log"
! grep -q -- "impl_approved" <<<"$log" || fail "a send-back records no approval: $log"
[[ "$(tail -1 "$stub/bd.log")" == *"dolt push"* ]] || fail "the send-back is pushed: $log"
pass "send-back returns the bead to its builder with the comment as a note"

# --- a send-back needs a comment, and not the evidence: missing evidence is a reason to send it -------------------------------

reset "$(waiting)"
printf ' \n\t\n' > "$work_dir/comment"
[[ "$(status_of send-back cb-x "$head_sha" "$work_dir/comment")" == 2 ]] || fail "a blank comment is refused with 2"
! grep -qs -- "update" "$stub/bd.log" || fail "a blank send-back wrote"
reset "$(waiting no)"
printf 'The evidence is missing\n' > "$work_dir/comment"
[[ "$(status_of send-back cb-x "$head_sha" "$work_dir/comment")" == 0 ]] \
  || fail "a bead whose evidence is not ready can still be sent back, for its evidence"
pass "send-back refuses a blank comment (2), and needs no evidence"


# --- usage --------------------------------------------------------------------------------------

reset "$(waiting)"
[[ "$(status_of approve cb-x)" == 2 ]] || fail "approve without a head is a usage error"
[[ "$(status_of merge cb-x "$head_sha")" == 2 ]] || fail "an unknown decision is a usage error"
[[ "$(status_of send-back cb-x "$head_sha")" == 2 ]] || fail "send-back without a comment file is a usage error"
pass "usage errors are 2"

suite_passed
