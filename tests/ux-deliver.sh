#!/usr/bin/env bash
#
# Proves `scripts/ux-deliver` (cb-7b1h): the UX stage's whole delivery tail as one call. It commits
# the chosen drawing to `docs/ui/` from the `<id>-mockup` worktree, opens the pull request, waits on
# its checks, merges it, and only once GitHub says MERGED records the acceptance and hands the bead to
# a producer; then it removes the worktree. It refuses, non-zero and naming the step, at the first
# failure, and a re-run continues where the last one stopped.
#
# git is real: a consumer cloned from a bare origin under `$work_dir`, so the commit, the push and
# the worktree are the real thing. `gh` and `bd` are stubs that log every call: `gh` keeps one pull
# request in a file and answers `pr checks` from a queue of answers, one per poll; `bd` keeps one
# bead in a file and applies the `update` flags this script passes, guards included.
#
#     bash tests/ux-deliver.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

stub="$work_dir/stub"
mkdir -p "$stub"

cat > "$stub/gh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "$STUB_DIR/gh.log"
prs="$STUB_DIR/prs.json"
[[ -e "$prs" ]] || echo '[]' > "$prs"
edit() { jq "$@" "$prs" > "$prs.tmp" && mv "$prs.tmp" "$prs"; }
case "$1 $2" in
  "pr list")
    # As gh does: newest first, and only the state asked for.
    state="$(sed -n 's/.*--state \([a-z]*\).*/\1/p' <<<"$*")"
    jq -c --arg s "$state" 'reverse | map(select($s == "all" or (.state | ascii_downcase) == $s))' "$prs" ;;
  "pr view")
    if [[ "$*" == *"--jq .state"* ]]; then
      jq -r --argjson n "$3" '.[] | select(.number == $n) | .state' "$prs"
    else
      # An open pull request's head is whatever its branch holds on origin, except for as many
      # reads as `lag` counts, as GitHub is a moment behind a push.
      sha="$(git ls-remote origin refs/heads/cb-x-mockup | cut -f1)"
      lag="$(cat "$STUB_DIR/lag" 2>/dev/null || echo 0)"
      if [[ "$lag" -gt 0 ]]; then echo $((lag - 1)) > "$STUB_DIR/lag"; sha=0000000000000000000000000000000000000009; fi
      jq -c --argjson n "$3" --arg sha "$sha" \
        '.[] | select(.number == $n) | .headRefOid = $sha' "$prs"
    fi ;;
  "pr create")
    [[ -e "$STUB_DIR/create-fails" ]] && { echo "gh: pull request create failed" >&2; exit 1; }
    n=$(( 7 + $(jq length "$prs") ))
    edit --argjson n "$n" --arg at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
      --arg sha "$(git rev-parse origin/cb-x-mockup)" \
      '. + [{number: $n, state: "OPEN", createdAt: $at, url: "https://github.com/o/r/pull/\($n)",
             headRefName: "cb-x-mockup", headRefOid: $sha}]'
    echo "https://github.com/o/r/pull/$n" ;;
  "pr checks")
    # One answer per poll, the last one repeated: a JSON array, or NONE for "no checks reported".
    queue="$STUB_DIR/checks"
    answer="$(head -1 "$queue")"
    if [[ "$(wc -l < "$queue")" -gt 1 ]]; then tail -n +2 "$queue" > "$queue.tmp"; mv "$queue.tmp" "$queue"; fi
    if [[ "$answer" == NONE ]]; then echo "no checks reported on the '$3' branch" >&2; exit 1; fi
    echo "$answer"
    # gh's own statuses: 8 while anything is pending, 1 when anything failed.
    if jq -e 'any(.[]; .bucket == "pending")' <<<"$answer" >/dev/null; then exit 8; fi
    if jq -e 'any(.[]; .bucket == "fail")' <<<"$answer" >/dev/null; then exit 1; fi ;;
  "pr merge")
    if [[ -e "$STUB_DIR/flip-at-merge" ]]; then
      jq '.assignee = "Rogue"' "$STUB_DIR/bead.json" > "$STUB_DIR/bead.tmp" && mv "$STUB_DIR/bead.tmp" "$STUB_DIR/bead.json"
    fi
    # What the merge would land: the branch as pushed, read from the remote-tracking ref.
    git ls-tree -r --name-only origin/cb-x-mockup > "$STUB_DIR/merged-files"
    git log -1 --format=%s origin/cb-x-mockup > "$STUB_DIR/merged-subject"
    merged() { edit --argjson n "$3" 'map(if .number == $n then .state = "MERGED" else . end)'; }
    case "${MERGE_MODE:-ok}" in
      ok) merged "$@" ;;
      merged-but-fails) merged "$@"; echo "failed to delete local branch" >&2; exit 1 ;;
      refused) echo "X Pull request is not mergeable" >&2; exit 1 ;;
    esac ;;
  *) echo "ux-deliver stub: unexpected gh $*" >&2; exit 1 ;;
esac
STUB
chmod +x "$stub/gh"

cat > "$stub/bd" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "$STUB_DIR/bd.log"
bead="$STUB_DIR/bead.json"
while [[ $# -gt 0 ]]; do
  case "$1" in
    -C|--actor) shift 2 ;;
    *) break ;;
  esac
done
sub="$1"; shift
case "$sub" in
  show)
    jq -c '[.]' "$bead" ;;
  update)
    [[ -e "$STUB_DIR/update-fails" ]] && { echo "bd: update refused" >&2; exit 1; }
    shift
    filter='.'; if_assignee=""; guarded=false
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --acceptance) printf '%s' "$2" > "$STUB_DIR/acceptance"; filter="$filter | .acceptance_criteria = \$acc"; shift 2 ;;
        --add-label) filter="$filter | .labels = (((.labels // []) - [\"$2\"]) + [\"$2\"])"; shift 2 ;;
        --remove-label) filter="$filter | .labels = ((.labels // []) - [\"$2\"])"; shift 2 ;;
        --assignee) filter="$filter | .assignee = \"$2\""; shift 2 ;;
        --set-metadata) filter="$filter | .metadata[\"${2%%=*}\"] = \"${2#*=}\""; shift 2 ;;
        --if-assignee) if_assignee="$2"; guarded=true; shift 2 ;;
        *) shift ;;
      esac
    done
    if $guarded && [[ "$(jq -r '.assignee // ""' "$bead")" != "$if_assignee" ]]; then exit 13; fi
    acc="$(cat "$STUB_DIR/acceptance" 2>/dev/null || true)"
    jq --arg acc "$acc" "$filter" "$bead" > "$bead.tmp" && mv "$bead.tmp" "$bead" ;;
  dolt)
    [[ -e "$STUB_DIR/push-fails" ]] && { echo "bd: dolt push: remote unreachable" >&2; exit 1; }
    echo push >> "$STUB_DIR/pushed" ;;
  *) echo "ux-deliver stub: unexpected bd $sub" >&2; exit 1 ;;
esac
STUB
chmod +x "$stub/bd"

# A fresh case: its own consumer cloned from its own origin, the bead assigned to Xavier, no logs.
case_n=0
fresh() {
  case_n=$((case_n + 1))
  rm -f "$stub"/*.log "$stub/prs.json" "$stub/push-fails" "$stub/pushed" "$stub/acceptance" "$stub/create-fails" \
        "$stub/update-fails" "$stub/checks" "$stub/flip-at-merge" "$stub/lag" "$stub/merged-files" "$stub/merged-subject"
  consumer="$(consumer_new "c$case_n" --origin --copy)"
  printf '%s' '{"id":"cb-x","status":"open","assignee":"Xavier","labels":["needs-ui-decision"]}' > "$stub/bead.json"
  printf '## The agreed experience\n\nA list beside the fleet.\n\n## The mockup\n\ndocs/ui/cb-x-list.html\n' \
    > "$work_dir/acceptance-$case_n.md"
  printf '<!doctype html><title>Option A</title>\n' > "$work_dir/cb-x-list-a.html"
  printf '<!doctype html><title>Sketches</title>\n' > "$work_dir/cb-x-sketches-2.html"
  checks '[{"name":"What changed","bucket":"pass"},{"name":"Bash suites","bucket":"skipping"}]'
}

# checks <answer>...: the answers `gh pr checks` gives, one per poll.
checks() {
  printf '%s\n' "$@" > "$stub/checks"
}

# The script commits as whoever runs it; a CI runner has no git identity of its own, so the suite
# lends it the test identity `git_q` uses.
deliver() {
  (cd "$consumer" && STUB_DIR="$stub" PATH="$stub:$PATH" UX_DELIVER_POLL=0 \
    GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.com \
    GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.com \
    bash .cerebro/cerebro/scripts/ux-deliver "$@")
}

# run_deliver <args>...: sets `status`, `out` and `err`.
run_deliver() {
  status=0
  out="$(deliver "$@" 2>"$work_dir/err")" || status=$?
  err="$(cat "$work_dir/err")"
}

with_mockups() {
  run_deliver Xavier --bead cb-x --acceptance "$work_dir/acceptance-$case_n.md" \
    --mockup "$work_dir/cb-x-list-a.html=cb-x-list.html" --mockup "$work_dir/cb-x-sketches-2.html=cb-x-sketches.html" "$@"
}

labels() { jq -c '.labels' "$stub/bead.json"; }
recorded() { [[ "$(jq -r '.acceptance_criteria // ""' "$stub/bead.json")" == *"A list beside the fleet."* ]]; }
tree="" ; tree_of() { tree="$consumer/.cerebro/worktrees/cb-x-mockup"; }

# --- usage ----------------------------------------------------------------------------------------

fresh
for args in "" "Xavier" "Xavier --bead cb-x" "Xavier --acceptance x.md" "Xavier --bead cb-x --acceptance a.md --bogus"; do
  # shellcheck disable=SC2086 # word-split on purpose
  run_deliver $args
  [[ $status -eq 2 ]] || fail "usage [$args] exits 2, got $status: $err"
done
[[ ! -e "$stub/bd.log" && ! -e "$stub/gh.log" ]] || fail "a usage error reads nothing"
pass "refuses a malformed call with status 2 before touching anything"

# --- invisible work: no drawing, so no pull request, only the record ---------------------------------

fresh
run_deliver Xavier --bead cb-x --acceptance "$work_dir/acceptance-$case_n.md"
[[ $status -eq 0 ]] || fail "invisible work delivers, got $status: $err"
[[ ! -e "$stub/gh.log" ]] || fail "invisible work opens no pull request: $(cat "$stub/gh.log")"
recorded || fail "the acceptance is recorded: $(cat "$stub/bead.json")"
[[ "$(labels)" == '["ux:agreed"]' ]] || fail "the bead carries ux:agreed alone, got $(labels)"
[[ "$(jq -r .assignee "$stub/bead.json")" == "" ]] || fail "the bead is unassigned"
grep -q -- "--if-assignee Xavier" "$stub/bd.log" || fail "the record is guarded on the assignee: $(cat "$stub/bd.log")"
[[ -e "$stub/pushed" ]] || fail "the board is pushed"
pass "records invisible work with no pull request, guarded, and pushes the board"

# --- a child reusing its epic's drawing: no --mockup, no pull request (cb-lsbk.3) ----------------------

fresh
mkdir -p "$consumer/docs/ui"
echo journey > "$consumer/docs/ui/cb-e-journey.html"
git_q -C "$consumer" add docs/ui
git_q -C "$consumer" commit -q -m "docs(cb-e): mockup"
git_q -C "$consumer" push -q origin HEAD
printf '## The agreed experience\n\nA list beside the fleet.\n\n## The mockup\n\ndocs/ui/cb-e-journey.html, the epic'"'"'s, settles it.\n' \
  > "$work_dir/acceptance-$case_n.md"
run_deliver Xavier --bead cb-x --acceptance "$work_dir/acceptance-$case_n.md"
[[ $status -eq 0 ]] || fail "a record naming the epic's drawing delivers, got $status: $err"
[[ ! -e "$stub/gh.log" ]] || fail "reusing the epic's drawing opens no pull request: $(cat "$stub/gh.log")"
recorded || fail "the record naming the epic's drawing is recorded: $(cat "$stub/bead.json")"
[[ "$(labels)" == '["ux:agreed"]' ]] || fail "the bead is agreed, got $(labels)"
pass "a record naming an epic's drawing already on main, with no --mockup, is recorded with no pull request"

# --- not yours: refused at check, nothing written ----------------------------------------------------

fresh
printf '%s' '{"id":"cb-x","status":"open","assignee":"Rogue","labels":[]}' > "$stub/bead.json"
with_mockups
[[ $status -eq 1 ]] || fail "another agent's bead is refused with 1, got $status"
[[ "$err" == *"ux-deliver: check:"* ]] || fail "the refusal names the check step: $err"
! grep -q update "$stub/bd.log" || fail "nothing is written to another agent's bead"
[[ ! -e "$stub/gh.log" && ! -d "$consumer/.cerebro/worktrees/cb-x-mockup" ]] || fail "no worktree or pull request for another agent's bead"
pass "refuses a bead assigned to somebody else before any write"

fresh
run_deliver Xavier --bead cb-x --acceptance "$work_dir/acceptance-$case_n.md" --mockup "$work_dir/missing.html"
[[ $status -eq 1 && "$err" == *"ux-deliver: check:"* ]] || fail "a missing drawing is refused at check, got $status: $err"
: > "$work_dir/empty.md"
run_deliver Xavier --bead cb-x --acceptance "$work_dir/empty.md"
[[ $status -eq 1 && "$err" == *"ux-deliver: check:"* ]] || fail "an empty record is refused at check, got $status: $err"
run_deliver Xavier --bead cb-x --acceptance "$work_dir/acceptance-$case_n.md" --mockup "$work_dir/cb-x-list-a.html=ui/x.html"
[[ $status -eq 1 && "$err" == *"ux-deliver: check:"* ]] || fail "a drawing name with a slash is refused at check, got $status: $err"
! grep -q update "$stub/bd.log" 2>/dev/null || fail "nothing is recorded on a refused check"
pass "refuses a missing drawing, an empty record and a pathed name at check"

# --- the whole tail, green -------------------------------------------------------------------------

fresh
with_mockups
[[ $status -eq 0 ]] || fail "a green delivery exits 0, got $status: $err"
origin_files="$(cat "$stub/merged-files")"
grep -qx "docs/ui/cb-x-list.html" <<<"$origin_files" || fail "the drawing reached origin under its name: $origin_files"
grep -qx "docs/ui/cb-x-sketches.html" <<<"$origin_files" || fail "the sheet reached origin under its name: $origin_files"
[[ "$(cat "$stub/merged-subject")" == "docs(cb-x): mockup" ]] \
  || fail "the commit subject is docs(cb-x): mockup"
[[ -z "$(git -C "$work_dir/c$case_n-origin.git" branch --list cb-x-mockup)" ]] \
  || fail "a remote branch the merge left behind is deleted"
grep -q "^pr create" "$stub/gh.log" || fail "a pull request is opened"
grep -q "^pr merge 7 --squash --delete-branch" "$stub/gh.log" || fail "it merges by squash and deletes the branch: $(cat "$stub/gh.log")"
recorded || fail "the acceptance is recorded after the merge"
[[ "$(labels)" == '["ux:agreed"]' ]] || fail "the label change is the agree_experience hand-off, got $(labels)"
tree_of
[[ ! -e "$tree" ]] || fail "the worktree is removed"
! git -C "$consumer" rev-parse --verify -q refs/heads/cb-x-mockup >/dev/null || fail "the local branch is deleted"
pass "commits the drawings, merges the green pull request, records, and removes the worktree"

# --- red: never merged, never recorded --------------------------------------------------------------

fresh
checks '[{"name":"What changed","bucket":"pass"},{"name":"Bash suites","bucket":"fail"}]'
with_mockups
[[ $status -eq 1 ]] || fail "red checks refuse with 1, got $status"
[[ "$err" == *"ux-deliver: ci:"* && "$err" == *"Bash suites"* ]] || fail "the refusal names the ci step and the failing check: $err"
! grep -q "^pr merge" "$stub/gh.log" || fail "a red pull request is never merged"
! recorded || fail "a red pull request records nothing"
[[ "$(labels)" == '["needs-ui-decision"]' ]] || fail "a red pull request changes no label, got $(labels)"
pass "refuses red checks at ci: no merge, no record"

fresh
checks '[{"name":"What changed","bucket":"cancel"}]'
with_mockups
[[ $status -eq 1 && "$err" == *"ux-deliver: ci:"* ]] || fail "cancelled checks refuse at ci, got $status: $err"
! grep -q "^pr merge" "$stub/gh.log" || fail "a cancelled run is never merged"
pass "refuses cancelled checks at ci"

# --- pending past the wait: exit 3, and the re-run picks up the same pull request -------------------

fresh
checks '[{"name":"Bash suites","bucket":"pending"}]'
with_mockups --wait 0
[[ $status -eq 3 ]] || fail "checks still pending when the wait runs out exit 3, got $status: $err"
! grep -q "^pr merge" "$stub/gh.log" || fail "a pending pull request is not merged"
! recorded || fail "a pending pull request records nothing"
tree_of
[[ -d "$tree" ]] || fail "the worktree stays for the re-run"
checks '[{"name":"Bash suites","bucket":"pending"}]' '[{"name":"Bash suites","bucket":"pass"}]'
with_mockups
[[ $status -eq 0 ]] || fail "the re-run delivers once checks pass, got $status: $err"
[[ "$(grep -c "^pr create" "$stub/gh.log")" -eq 1 ]] || fail "the re-run reuses the pull request: $(cat "$stub/gh.log")"
recorded || fail "the re-run records"
pass "exits 3 while checks are pending, and a re-run reuses the pull request and delivers"

# --- no checks reported: pending at first, green once the grace has passed ----------------------------

fresh
checks NONE
with_mockups --wait 0
[[ $status -eq 3 ]] || fail "no checks on a new pull request is still pending, got $status: $err"
jq 'map(.createdAt = "2020-01-01T00:00:00Z")' "$stub/prs.json" > "$stub/prs.tmp" && mv "$stub/prs.tmp" "$stub/prs.json"
with_mockups --wait 0
[[ $status -eq 0 ]] || fail "no checks long after the pull request opened is not red, got $status: $err"
pass "treats no checks as pending until the grace has passed, then as green"

# --- a second round through UX: the earlier round's pull requests are not this one ------------------
#
# A bead that came back to UX has the same `<id>-mockup` branch name as its first round, whose pull
# request is long merged (cb-hezw-mockup has two). Reusing it would skip the new drawing and record a
# path that is not on main; a closed one would refuse at merge for ever.

fresh
printf '%s' '[{"number":3,"state":"MERGED","createdAt":"2020-01-01T00:00:00Z","url":"u","headRefName":"cb-x-mockup","headRefOid":"0000000000000000000000000000000000000001"},
             {"number":4,"state":"CLOSED","createdAt":"2020-01-02T00:00:00Z","url":"u","headRefName":"cb-x-mockup","headRefOid":"0000000000000000000000000000000000000002"}]' \
  > "$stub/prs.json"
# A closed pull request's head branch survives on GitHub: round one's commit is still there.
up="$work_dir/c$case_n-up"
git_q -C "$up" checkout -q -b cb-x-mockup
mkdir -p "$up/docs/ui" && echo old > "$up/docs/ui/cb-x-old.html"
git_q -C "$up" add docs && git_q -C "$up" commit -q -m "docs(cb-x): mockup" && git_q -C "$up" push -q origin cb-x-mockup
with_mockups
[[ $status -eq 0 ]] || fail "a second round delivers, got $status: $err"
! grep -qx "docs/ui/cb-x-old.html" "$stub/merged-files" || fail "round one's leftover commit is not carried into round two"
grep -q "^pr create" "$stub/gh.log" || fail "a second round opens its own pull request: $(cat "$stub/gh.log")"
grep -q "^pr merge 9 " "$stub/gh.log" || fail "it merges its own pull request, not an earlier round's: $(cat "$stub/gh.log")"
grep -qx "docs/ui/cb-x-list.html" "$stub/merged-files" || fail "the new drawing is what merges"
recorded || fail "the second round is recorded"
pass "a second round through UX opens and merges its own pull request, ignoring earlier merged or closed ones"

# --- the drawings already on main: a re-run after the merge goes straight to the record -------------

fresh
up="$work_dir/c$case_n-up"
mkdir -p "$up/docs/ui"
cp "$work_dir/cb-x-list-a.html" "$up/docs/ui/cb-x-list.html"
cp "$work_dir/cb-x-sketches-2.html" "$up/docs/ui/cb-x-sketches.html"
git_q -C "$up" add docs && git_q -C "$up" commit -q -m "docs(cb-x): mockup" && git_q -C "$up" push -q origin main
with_mockups
[[ $status -eq 0 ]] || fail "drawings already on main deliver, got $status: $err"
! grep -qE "^pr (create|merge)" "$stub/gh.log" 2>/dev/null || fail "drawings already on main open and merge nothing: $(cat "$stub/gh.log")"
recorded || fail "drawings already on main are recorded"
pass "goes straight to the record when the drawings are already on the default branch"

# --- the board push failed: the same command again finishes the job ---------------------------------
#
# The guarded write has unassigned the bead by the time the push runs, so a re-run must recognise
# its own record rather than refuse the bead as somebody else's.

fresh
touch "$stub/push-fails"
with_mockups
[[ $status -eq 1 && "$err" == *"ux-deliver: record:"* ]] || fail "a failed board push refuses at record, got $status: $err"
rm "$stub/push-fails"
with_mockups
[[ $status -eq 0 ]] || fail "the re-run after a failed push delivers, got $status: $err"
[[ -e "$stub/pushed" ]] || fail "the re-run pushes the board"
tree_of
[[ ! -e "$tree" ]] || fail "the re-run removes the worktree"
[[ "$(grep -c "^pr merge" "$stub/gh.log")" -eq 1 ]] || fail "the re-run merges nothing again"
pass "a re-run after a failed board push pushes it and cleans up, recognising its own record"

fresh
printf '%s' '{"id":"cb-x","status":"open","assignee":"","labels":["ux:agreed"],"acceptance_criteria":"an older record"}' > "$stub/bead.json"
with_mockups
[[ $status -eq 1 && "$err" == *"ux-deliver: check:"* ]] || fail "an unassigned bead with a different record is refused at check, got $status: $err"
pass "a bead somebody else recorded is still refused at check"

# --- the merge: GitHub's word decides -----------------------------------------------------------------

fresh
MERGE_MODE=merged-but-fails with_mockups
[[ $status -eq 0 ]] || fail "a merge that reports an error after merging still delivers, got $status: $err"
recorded || fail "a merged pull request is recorded"
pass "delivers when the merge call fails after GitHub merged"

fresh
MERGE_MODE=refused with_mockups
[[ $status -eq 1 && "$err" == *"ux-deliver: merge:"* ]] || fail "a refused merge is refused at merge, got $status: $err"
! recorded || fail "an unmerged pull request records nothing"
[[ "$(labels)" == '["needs-ui-decision"]' ]] || fail "an unmerged pull request changes no label"
pass "refuses at merge when GitHub did not merge, recording nothing"

# --- a lost assignment between the merge and the record ---------------------------------------------
#
# The stub hands the bead to Rogue as it merges, so the record's own read finds it gone.

fresh
touch "$stub/flip-at-merge"
with_mockups
[[ $status -eq 1 && "$err" == *"ux-deliver: record:"* ]] || fail "a bead lost before the record is refused at record, got $status: $err"
[[ "$(jq -r .assignee "$stub/bead.json")" == Rogue ]] || fail "the other agent's assignment stands"
! recorded || fail "nothing is recorded on a bead somebody else holds"
pass "refuses at record when the bead changed hands, writing nothing"

# --- only docs/ may ride on a drawing's pull request ---------------------------------------------------

fresh
git_q -C "$consumer" worktree add -q -b cb-x-mockup "$consumer/.cerebro/worktrees/cb-x-mockup" origin/main
echo hack > "$consumer/.cerebro/worktrees/cb-x-mockup/script.sh"
git_q -C "$consumer/.cerebro/worktrees/cb-x-mockup" add script.sh
git_q -C "$consumer/.cerebro/worktrees/cb-x-mockup" commit -q -m stray
with_mockups
[[ $status -eq 1 && "$err" == *"ux-deliver: commit:"* && "$err" == *"script.sh"* ]] \
  || fail "a change outside docs/ is refused at commit, naming it, got $status: $err"
! grep -q "^pr create" "$stub/gh.log" 2>/dev/null || fail "no pull request carries a change outside docs/"
[[ -z "$(git -C "$work_dir/c$case_n-origin.git" branch --list cb-x-mockup)" ]] || fail "nothing is pushed"
pass "refuses at commit when the branch carries anything outside docs/"

fresh
git_q -C "$consumer" worktree add -q -b other "$consumer/.cerebro/worktrees/cb-x-mockup" origin/main
with_mockups
[[ $status -eq 1 && "$err" == *"ux-deliver: worktree:"* ]] || fail "a mockup tree on another branch is refused at worktree, got $status: $err"
pass "refuses a mockup worktree that is on another branch"

# --- a fleet view is shipping: the pull request is handed over and nothing is waited on (cb-8pdv) ----

swept_now() { mkdir -p "$consumer/.cerebro/state"; date +%s > "$consumer/.cerebro/state/ship-swept"; }
meta() { jq -r --arg k "$1" '.metadata[$k] // ""' "$stub/bead.json"; }
branch_head() { git -C "$work_dir/c$case_n-origin.git" rev-parse refs/heads/cb-x-mockup; }

fresh; swept_now
checks '[{"name":"Bash suites","bucket":"pending"}]'
with_mockups
[[ $status -eq 0 ]] || fail "a hand-over exits 0, got $status: $err"
! grep -qE "^pr (checks|merge)" "$stub/gh.log" || fail "a handed-over drawing is neither waited on nor merged: $(cat "$stub/gh.log")"
[[ "$(jq -r .assignee "$stub/bead.json")" == ship && "$(labels)" == '["mockup:shipping"]' ]] \
  || fail "the bead is ship's, carrying mockup:shipping and no ux:agreed: $(cat "$stub/bead.json")"
recorded || fail "the acceptance is written at the hand-over"
[[ "$(meta ship_pr)" == 7 && "$(meta ship_head)" == "$(branch_head)" ]] || fail "the pull request and its head are recorded: $(cat "$stub/bead.json")"
[[ -e "$stub/pushed" ]] || fail "the board is pushed"
tree_of
[[ ! -e "$tree" ]] || fail "the worktree is removed"
! git -C "$consumer" rev-parse --verify -q refs/heads/cb-x-mockup >/dev/null || fail "the local branch is deleted"
pass "with a fleet view shipping, the pull request is handed over without waiting, unagreed until it merges"

rm "$stub/pushed" "$stub/gh.log"
with_mockups
[[ $status -eq 0 && -e "$stub/pushed" ]] || fail "a re-run after the hand-over pushes and exits 0, got $status: $err"
[[ ! -e "$stub/gh.log" ]] || fail "a re-run after the hand-over asks GitHub nothing: $(cat "$stub/gh.log")"
pass "a re-run on a handed-over bead only pushes the board"

# Parked, unparked and taken by a UX agent again: the pull request is open and the tree is gone.
jq '.assignee = "Xavier"' "$stub/bead.json" > "$stub/bead.tmp" && mv "$stub/bead.tmp" "$stub/bead.json"
first_head="$(branch_head)"
printf '<!doctype html><title>Option A, again</title>\n' > "$work_dir/cb-x-list-a.html"
# The new round keeps one drawing, and GitHub is slow to show the pull request's new head.
echo 2 > "$stub/lag"
run_deliver Xavier --bead cb-x --acceptance "$work_dir/acceptance-$case_n.md" --mockup "$work_dir/cb-x-list-a.html=cb-x-list.html"
[[ $status -eq 0 ]] || fail "a second delivery on an open pull request exits 0, got $status: $err"
[[ "$(git -C "$work_dir/c$case_n-origin.git" ls-tree -r --name-only cb-x-mockup -- docs/ui)" == docs/ui/cb-x-list.html ]] \
  || fail "a drawing this delivery no longer names stays on the branch"
[[ "$(grep -c "^pr create" "$stub/gh.log" || true)" -eq 0 ]] || fail "the open pull request is reused"
git -C "$work_dir/c$case_n-origin.git" merge-base --is-ancestor "$first_head" "$(branch_head)" \
  || fail "the new drawing builds on the branch already pushed"
[[ "$(meta ship_head)" == "$(branch_head)" && "$(branch_head)" != "$first_head" ]] || fail "the new head is handed over"
pass "an open pull request with no tree is continued from its branch and handed over again"

fresh; swept_now; touch "$stub/push-fails"
with_mockups
[[ $status -eq 1 && "$err" == *"ux-deliver: handover:"* ]] || fail "a failed push at the hand-over refuses at handover, got $status: $err"
rm "$stub/push-fails"
with_mockups
[[ $status -eq 0 && -e "$stub/pushed" ]] || fail "the re-run pushes the hand-over, got $status: $err"
pass "a failed board push at the hand-over is finished by the same command"

# GitHub sometimes refuses a push with a bare `(failed)`, and the same push again goes through
# (cb-r59p). The origin's hook refuses the first <n> pushes it is offered, like that.
refuse_pushes() {
  local hooks="$work_dir/c$case_n-origin.git/hooks"
  echo "$1" > "$work_dir/refusals-$case_n"
  printf '#!/usr/bin/env bash\nn="$(cat "%s")"\n[[ "$n" -gt 0 ]] || exit 0\necho $((n - 1)) > "%s"\nexit 1\n' \
    "$work_dir/refusals-$case_n" "$work_dir/refusals-$case_n" > "$hooks/pre-receive"
  chmod +x "$hooks/pre-receive"
}

fresh; swept_now; refuse_pushes 1
with_mockups
[[ $status -eq 0 ]] || fail "a push refused once and then accepted is handed over, got $status: $err"
[[ "$(meta ship_pr)" == 7 && "$(meta ship_head)" == "$(branch_head)" ]] || fail "the pushed head is handed over: $(cat "$stub/bead.json")"
grep -q "^pr create" "$stub/gh.log" || fail "the pull request is opened after the retried push"
pass "a drawing push the remote refuses once is tried again and handed over"

fresh; swept_now; refuse_pushes 100
with_mockups
[[ $status -eq 1 && "$err" == *"ux-deliver: push: git push did not reach origin/cb-x-mockup"* ]] \
  || fail "a push that keeps failing refuses at push as before, got $status: $err"
! grep -q "^pr create" "$stub/gh.log" 2>/dev/null || fail "no pull request is opened for a branch that never reached origin"
pass "a drawing push the remote keeps refusing still refuses at push"

fresh; swept_now; touch "$stub/update-fails"
with_mockups
[[ $status -eq 1 && "$err" == *"ux-deliver: handover:"* ]] || fail "a refused hand-over refuses at handover, got $status: $err"
! grep -qE "^pr merge" "$stub/gh.log" || fail "a refused hand-over merges nothing"
tree_of
[[ -d "$tree" ]] || fail "the worktree stays after a refused hand-over"
pass "a refused hand-over is refused at handover, merging nothing"

suite_passed
