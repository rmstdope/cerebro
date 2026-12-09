#!/usr/bin/env bash
#
# Proves `scripts/dependabot-sweep` (cb-hpwc): Cerebro runs it on every turn, and it merges every
# open Dependabot pull request whose CI passed, files exactly one P4 bug bead on the builders' bug route
# for every one whose CI failed (never re-running CI, never merging it), and moves an existing bead
# onto the pull request Dependabot replaced its pull request with instead of filing a second.
#
# `gh` and `bd` are stubs: `gh` answers from per-case fixtures and logs every call, `bd` keeps the
# board in one JSON file and applies `create` and `update` to it, so a second sweep reads what the
# first one wrote.
#
#     bash tests/dependabot-sweep.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

consumer="$(consumer_new repo --copy)"
sweep="$consumer/.cerebro/cerebro/scripts/dependabot-sweep"
stub="$work_dir/stub"
mkdir -p "$stub"

cat > "$stub/gh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "$STUB_DIR/gh.log"
case "$1 $2" in
  "pr list")
    [[ -e "$STUB_DIR/list-fails" ]] && { echo "gh: could not resolve to a repository" >&2; exit 1; }
    cat "$STUB_DIR/prs.json" ;;
  "pr view")
    [[ -e "$STUB_DIR/view-fails-$3" ]] && { echo "gh: HTTP 502" >&2; exit 1; }
    # `--jq .state` is the question after a merge: MERGED once the stub merged it, else what the
    # case's fixture says, else OPEN.
    if [[ "$*" == *"--jq .state"* ]]; then
      if grep -qx "merged $3" "$STUB_DIR/merged" 2>/dev/null; then echo MERGED
      elif [[ -e "$STUB_DIR/pr-$3.json" ]]; then jq -r .state "$STUB_DIR/pr-$3.json"
      else echo OPEN; fi
      exit 0
    fi
    [[ -e "$STUB_DIR/pr-$3.json" ]] || { echo "gh: no pull requests found" >&2; exit 1; }
    cat "$STUB_DIR/pr-$3.json" ;;
  "pr checks")
    [[ -e "$STUB_DIR/checks-fail-$3" ]] && { echo "gh: HTTP 502" >&2; exit 1; }
    # A passing failure: this call fails, the next one answers.
    [[ -e "$STUB_DIR/checks-fail-once-$3" ]] && { rm "$STUB_DIR/checks-fail-once-$3"; echo "gh: HTTP 502" >&2; exit 1; }
    checks="$(cat "$STUB_DIR/checks-$3.json")"
    [[ "$checks" != "[]" ]] || { echo "no checks reported on the 'x' branch" >&2; exit 1; }
    echo "$checks"
    jq -e 'all(.[]; .bucket == "pass" or .bucket == "skipping")' >/dev/null <<<"$checks" || exit 1 ;;
  "pr merge")
    [[ -e "$STUB_DIR/merge-fails-$3" ]] && { echo "X Pull request is not mergeable: the base branch policy prohibits the merge." >&2; exit 1; }
    [[ -e "$STUB_DIR/merge-queued-$3" ]] && exit 0          # accepted, and not merged
    echo "merged $3" >> "$STUB_DIR/merged" ;;
  "api --paginate")
    [[ -e "$STUB_DIR/alerts-disabled" ]] && { echo '{"message":"Dependabot alerts are disabled for this repository."}'; echo "gh: Dependabot alerts are disabled for this repository. (HTTP 403)" >&2; exit 1; }
    [[ -e "$STUB_DIR/alerts-fail" ]] && { echo "gh: HTTP 502" >&2; exit 1; }
    [[ -e "$STUB_DIR/alerts.json" ]] && jq -c '.[]' "$STUB_DIR/alerts.json" || true ;;
  *) echo "dependabot-sweep stub: unexpected gh $*" >&2; exit 1 ;;
esac
STUB
chmod +x "$stub/gh"

cat > "$stub/bd" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
board="$STUB_DIR/board.json"
printf '%s\n' "$*" >> "$STUB_DIR/bd.log"
while [[ $# -gt 0 ]]; do
  case "$1" in
    -C|--actor) shift 2 ;;
    --readonly) shift ;;
    *) break ;;
  esac
done
sub="$1"; shift
edit() { local tmp="$board.tmp"; jq "$@" "$board" > "$tmp" && mv "$tmp" "$board"; }
case "$sub" in
  list)
    [[ -e "$STUB_DIR/bd-fails" ]] && { echo "bd: database unreachable" >&2; exit 1; }
    # As bd does: closed beads only with --all, and 50 rows unless -n says otherwise.
    key=""; all=false; limit=50
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --has-metadata-key) key="$2"; shift 2 ;;
        --all) all=true; shift ;;
        -n|--limit) limit="$2"; shift 2 ;;
        *) shift ;;
      esac
    done
    jq --arg key "$key" --argjson all "$all" --argjson limit "$limit" '
      [ .[] | select(.metadata[$key] != null) | select($all or .status != "closed") ]
      | if $limit > 0 then .[:$limit] else . end' "$board" ;;
  create)
    [[ -e "$STUB_DIR/create-fails" ]] && { echo "bd: create refused" >&2; exit 1; }
    title="$1"; shift
    type=task; labels=""; priority=2; metadata='{}'; body=""; acceptance=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --type|-t) type="$2"; shift 2 ;;
        --labels|-l) labels="$2"; shift 2 ;;
        -p|--priority) priority="$2"; shift 2 ;;
        --metadata) metadata="$2"; shift 2 ;;
        --body-file) body="$(cat "$2")"; shift 2 ;;
        --description|-d) body="$2"; shift 2 ;;
        --acceptance) acceptance="$2"; shift 2 ;;
        *) shift ;;
      esac
    done
    id="cb-d$(jq length "$board")"
    edit --arg id "$id" --arg title "$title" --arg type "$type" --arg labels "$labels" \
         --argjson priority "$priority" --argjson metadata "$metadata" --arg body "$body" \
         --arg acceptance "$acceptance" \
      '. + [{id: $id, title: $title, issue_type: $type, status: "open", priority: $priority,
             labels: ($labels | split(",") | map(select(. != ""))), metadata: $metadata,
             description: $body, acceptance_criteria: $acceptance, notes: ""}]'
    echo "$id" ;;
  update)
    [[ -e "$STUB_DIR/update-fails" ]] && { echo "bd: update refused" >&2; exit 1; }
    id="$1"; shift
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --title) edit --arg id "$id" --arg v "$2" 'map(if .id == $id then .title = $v else . end)'; shift 2 ;;
        --description|-d) edit --arg id "$id" --arg v "$2" 'map(if .id == $id then .description = $v else . end)'; shift 2 ;;
        --body-file) edit --arg id "$id" --arg v "$(cat "$2")" 'map(if .id == $id then .description = $v else . end)'; shift 2 ;;
        --append-notes) edit --arg id "$id" --arg v "$2" 'map(if .id == $id then .notes = (.notes + $v) else . end)'; shift 2 ;;
        --set-metadata)
          edit --arg id "$id" --arg k "${2%%=*}" --arg v "${2#*=}" 'map(if .id == $id then .metadata[$k] = $v else . end)'
          shift 2 ;;
        *) shift ;;
      esac
    done ;;
  dolt) echo push >> "$STUB_DIR/pushed" ;;
  *) echo "dependabot-sweep stub: unexpected bd $sub" >&2; exit 1 ;;
esac
STUB
chmod +x "$stub/bd"

# --- fixtures -------------------------------------------------------------------------------------

# A fresh case: an empty board, no logs, no failure switches, the given open pull requests, and no
# dependabot_merge declared (merge_mode sets one).
reset_case() {
  rm -f "$consumer/.cerebro/project.conf"
  rm -f "$stub"/*.json "$stub"/*.log "$stub/merged" "$stub/pushed" "$stub"/*-fail* "$stub"/merge-queued-*
  echo '[]' > "$stub/board.json"
  # Each pull request's checks go where `gh pr checks` reads them; `gh pr list` never carries them.
  local n checks
  while IFS=$'\t' read -r n checks; do
    [[ -z "$n" ]] || printf '%s' "$checks" > "$stub/checks-$n.json"
  done < <(jq -r '.[] | "\(.number)\t\(.checks | tojson)"' <<<"${1:-[]}")
  jq -c 'map(del(.checks))' <<<"${1:-[]}" > "$stub/prs.json"
}

# pr <number> <checks JSON> [branch] - one open Dependabot pull request as `gh pr list` prints it,
# with the checks reset_case hands to `gh pr checks`.
pr() {
  jq -cn --argjson n "$1" --argjson checks "$2" --arg branch "${3:-dependabot/npm_and_yarn/dep-$1}" \
    '{number: $n, title: "Bump dep-\($n) from 1.0.0 to 2.0.0", url: "https://github.com/o/r/pull/\($n)",
      headRefName: $branch, headRefOid: "head-\($n)", checks: $checks}'
}
prs() { jq -cs . <<<"$(printf '%s\n' "$@")"; }

run() { STUB_DIR="$stub" PATH="$stub:$PATH" bash "$sweep" "$@"; }

check() { jq -cn --arg name "$1" --arg bucket "$2" '{name: $name, bucket: $bucket, link: "", completedAt: ""}'; }
success="$(check Tests pass)"
skipped="$(check Docs skipping)"
failure="$(check Tests fail)"
cancelled="$(check Tests cancel)"
running="$(check E2E pending)"
unknown="$(check Lint something-new)"

board() { cat "$stub/board.json"; }
merge_mode() { mkdir -p "$consumer/.cerebro"; printf 'dependabot_merge %s\n' "$1" > "$consumer/.cerebro/project.conf"; }
merged() { cat "$stub/merged" 2>/dev/null || true; }

# --- a green pull request is merged, majors included, with no review --------------------------------

reset_case "$(prs "$(pr 1 "[$success,$skipped]")")"
out="$(run)" || fail "a sweep over one green pull request exited non-zero"
[[ "$(merged)" == "merged 1" ]] || fail "the green pull request was not merged: [$(merged)]"
grep -qx 'pr merge 1 --squash --delete-branch --match-head-commit head-1' "$stub/gh.log" || fail "the merge was not a squash: $(cat "$stub/gh.log")"
grep -q 'merged #1' <<<"$out" || fail "the sweep did not report the merge: $out"
[[ "$(board)" == "[]" ]] || fail "a green pull request filed a bead"
[[ ! -e "$stub/pushed" ]] || fail "a sweep that wrote nothing pushed the board"
pass "a green pull request is squash-merged, held to the head that was listed, and nothing is filed"

# --- a pull request whose CI has not finished waits -------------------------------------------------

for rollup in "[]" "[$success,$running]" "[$unknown]"; do
  reset_case "$(prs "$(pr 3 "$rollup")")"
  out="$(run)" || fail "a sweep over a pending pull request ($rollup) exited non-zero"
  [[ -z "$(merged)" ]] || fail "a pull request with CI unfinished ($rollup) was merged"
  [[ "$(board)" == "[]" ]] || fail "a pull request with CI unfinished ($rollup) filed a bead"
  grep -q 'waiting #3' <<<"$out" || fail "the sweep did not say #3 waits ($rollup): $out"
done
pass "no checks, a running check, or an unknown bucket: the pull request waits"

# --- a red pull request gets exactly one P4 bug bead, and stays open ----------------------------------

for rollup in "[$failure]" "[$cancelled]" "[$failure,$running]"; do
  reset_case "$(prs "$(pr 2 "$rollup")")"
  out="$(run)" || fail "a sweep over a red pull request ($rollup) exited non-zero"
  [[ -z "$(merged)" ]] || fail "a red pull request ($rollup) was merged"
  [[ "$(jq length <<<"$(board)")" == 1 ]] || fail "a red pull request ($rollup) did not file exactly one bead: $(board)"
  bead="$(jq -c '.[0]' <<<"$(board)")"
  [[ "$(jq -r .issue_type <<<"$bead")" == bug ]] || fail "the bead is not a bug: $bead"
  jq -e '.labels | index("bugfix")' <<<"$bead" >/dev/null || fail "the bead is not on the builders' bug route: $bead"
  [[ "$(jq -r .priority <<<"$bead")" == 4 ]] || fail "the bead was not filed unranked at P4: $bead"
  [[ "$(jq -r '.metadata.dependabot_pr | tostring' <<<"$bead")" == 2 ]] || fail "the bead does not record its pull request: $bead"
  grep -q '#2' <<<"$(jq -r .title <<<"$bead")" || fail "the bead's title does not name #2: $bead"
  grep -qF 'https://github.com/o/r/pull/2' <<<"$(jq -r .description <<<"$bead")" || fail "the bead's description does not link the pull request: $bead"
  grep -qF 'dependabot/npm_and_yarn/dep-2' <<<"$(jq -r .description <<<"$bead")" || fail "the bead's description does not name the branch: $bead"
  ! grep -q 'rerun\|merge' "$stub/gh.log" || fail "the sweep re-ran or merged a red pull request: $(cat "$stub/gh.log")"
  grep -q "filed cb-d0 for #2" <<<"$out" || fail "the sweep did not report the bead it filed: $out"
  [[ "$(wc -l < "$stub/pushed")" -eq 1 ]] || fail "the board was not pushed exactly once after filing"
done
grep -qF 'Tests' <<<"$(jq -r '.[0].description' <<<"$(board)")" || fail "the bead does not name the failing check"
pass "a failed or cancelled check files one P4 bugfix bug naming the pull request, with no re-run"

# --- a later sweep files no second bead ---------------------------------------------------------------

reset_case "$(prs "$(pr 2 "[$failure]")")"
run >/dev/null || fail "the first sweep exited non-zero"
out="$(run)" || fail "the second sweep exited non-zero"
[[ "$(jq length <<<"$(board)")" == 1 ]] || fail "a second sweep filed a second bead: $(board)"
grep -q 'held by cb-d0' <<<"$out" || fail "the second sweep did not say the bead holds #2: $out"

# Nor once that bead is closed while its pull request is still open.
jq 'map(.status = "closed")' "$stub/board.json" > "$stub/b.tmp" && mv "$stub/b.tmp" "$stub/board.json"
run >/dev/null || fail "a sweep over a closed bead's open pull request exited non-zero"
[[ "$(jq length <<<"$(board)")" == 1 ]] || fail "a closed bead's open pull request was filed again"
out="$(run)" || fail "a sweep over a closed bead's red pull request exited non-zero"
! grep -q 'held by' <<<"$out" || fail "a closed bead was shown holding its red pull request: $out"
grep -qx 'red #2 Bump dep-2 from 1.0.0 to 2.0.0: cb-d0 is closed and #2 is still red - the navigator decides' <<<"$out" \
  || fail "a closed bead's red pull request was not put plainly to the navigator: $out"
pass "a pull request that already has a bead is never filed twice; once that bead is closed, its red is the navigator's"

# --- a closed bead holds nothing once its pull request is green (cb-b0zc) ----------------------------

reset_case "$(prs "$(pr 2 "[$success]")")"
echo '[{"id":"cb-c","status":"closed","issue_type":"bug","title":"t","metadata":{"dependabot_pr":"2"},"notes":""}]' > "$stub/board.json"
out="$(run)" || fail "a sweep over a closed bead's green pull request exited non-zero"
! grep -q 'held by' <<<"$out" || fail "a closed bead was shown holding its green pull request: $out"
[[ "$(merged)" == "merged 2" ]] || fail "a closed bead's green pull request was not merged: [$(merged)] $out"
[[ "$(jq length <<<"$(board)")" == 1 ]] || fail "a closed bead's green pull request filed a bead: $(board)"

merge_mode review
rm -f "$stub/merged"
out="$(run)" || fail "a review-mode sweep over a closed bead's green pull request exited non-zero"
grep -qx 'awaiting review #2 Bump dep-2 from 1.0.0 to 2.0.0' <<<"$out" || fail "a closed bead's green pull request did not await review: $out"
out="$(run --merge 2 head-2)" || fail "--merge of a closed bead's green pull request exited non-zero"
[[ "$(merged)" == "merged 2" ]] || fail "--merge of a closed bead's green pull request did not merge: [$(merged)]"
printf '1. a finding\n' > "$stub/review.md"
out="$(run --hand-back 2 "$stub/review.md")" || fail "--hand-back of a closed bead's green pull request exited non-zero"
[[ "$(jq '[.[] | select(.status != "closed")] | length' <<<"$(board)")" == 1 ]] || fail "--hand-back did not file one open bead: $(board)"
out="$(run)" || fail "a sweep after handing back a closed bead's pull request exited non-zero"
grep -q 'held by cb-d1 #2' <<<"$out" || fail "the open hand-back bead, not the closed one, does not hold #2: $out"
pass "a closed bead's green pull request is merged, or reviewed under dependabot_merge review, and never shown held"

# --- a pull request a bead holds is the bead's, even once green ----------------------------------------

reset_case "$(prs "$(pr 2 "[$success]")")"
echo '[{"id":"cb-h","status":"in_progress","title":"t","metadata":{"dependabot_pr":"2"},"notes":""}]' > "$stub/board.json"
out="$(run)" || fail "a sweep over a held green pull request exited non-zero"
[[ -z "$(merged)" ]] || fail "the sweep merged a pull request a bead holds"
grep -q 'held by cb-h' <<<"$out" || fail "the sweep did not say cb-h holds #2: $out"
pass "a green pull request a bead holds is left to whoever takes the bead"

# --- a replaced pull request: the bead follows it ------------------------------------------------------

follow_case() {
  # $1: the replacement's branch; $2: the old pull request's view
  reset_case "$(prs "$(pr 5 "[$failure]" "$1")")"
  echo '[{"id":"cb-f","status":"open","issue_type":"bug","title":"Dependabot update fails CI: #2","description":"old","metadata":{"dependabot_pr":"2"},"notes":""}]' \
    > "$stub/board.json"
  printf '%s' "$2" > "$stub/pr-2.json"
}

superseded='{"state":"CLOSED","headRefName":"dependabot/npm_and_yarn/dep-2","comments":[
  {"author":{"login":"dependabot"},"body":"Looks like this is being regrouped."},
  {"author":{"login":"dependabot"},"body":"Superseded by #5."}]}'
same_branch='{"state":"CLOSED","headRefName":"dependabot/npm_and_yarn/group-x","comments":[]}'

for shape in superseded same_branch; do
  if [[ "$shape" == superseded ]]; then
    follow_case dependabot/npm_and_yarn/group-y "$superseded"
  else
    follow_case dependabot/npm_and_yarn/group-x "$same_branch"
  fi
  out="$(run)" || fail "a sweep following a replaced pull request ($shape) exited non-zero"
  [[ "$(jq length <<<"$(board)")" == 1 ]] || fail "the replacement ($shape) got a second bead: $(board)"
  bead="$(jq -c '.[0]' <<<"$(board)")"
  [[ "$(jq -r '.metadata.dependabot_pr | tostring' <<<"$bead")" == 5 ]] || fail "the bead ($shape) does not name the replacement: $bead"
  grep -q '#5' <<<"$(jq -r .title <<<"$bead")" || fail "the bead's title ($shape) does not name #5: $bead"
  grep -qF 'https://github.com/o/r/pull/5' <<<"$(jq -r .description <<<"$bead")" || fail "the bead's description ($shape) does not link #5: $bead"
  grep -q '#2' <<<"$(jq -r .notes <<<"$bead")" && grep -q '#5' <<<"$(jq -r .notes <<<"$bead")" \
    || fail "the bead's notes ($shape) do not record the replacement: $bead"
  grep -q 'followed cb-f from #2 to #5' <<<"$out" || fail "the sweep did not report the follow ($shape): $out"
  [[ -e "$stub/pushed" ]] || fail "the follow ($shape) was not pushed"
done
pass "a bead follows the pull request Dependabot replaced its own with, by comment or by branch"

# --- an old pull request merged, or closed with no replacement ------------------------------------------

follow_case dependabot/npm_and_yarn/other '{"state":"MERGED","headRefName":"dependabot/npm_and_yarn/dep-2","comments":[]}'
out="$(run)" || fail "a sweep over a bead whose pull request merged exited non-zero"
[[ "$(jq -r '.[0].metadata.dependabot_pr' <<<"$(board)")" == 2 ]] || fail "a merged pull request's bead was moved"

follow_case dependabot/npm_and_yarn/other '{"state":"CLOSED","headRefName":"dependabot/npm_and_yarn/dep-2","comments":[]}'
out="$(run)" || fail "a sweep over an orphaned bead exited non-zero"
[[ "$(jq -r '.[0].metadata.dependabot_pr' <<<"$(board)")" == 2 ]] || fail "an orphaned bead was moved"
grep -q 'orphaned cb-f' <<<"$out" || fail "the sweep did not report the orphaned bead: $out"
[[ "$(jq length <<<"$(board)")" == 2 ]] || fail "the unrelated red #5 was not filed on its own: $(board)"
follow_case dependabot/npm_and_yarn/dep-2 '{"state":"CLOSED","headRefName":"dependabot/npm_and_yarn/dep-2","comments":[]}'
jq '. + [{"id":"cb-g","status":"open","title":"t","metadata":{"dependabot_pr":"5"},"notes":""}]' "$stub/board.json" > "$stub/b.tmp"
mv "$stub/b.tmp" "$stub/board.json"
out="$(run)" || fail "a sweep over a bead whose replacement has its own bead exited non-zero"
[[ "$(jq -r '.[0].metadata.dependabot_pr' <<<"$(board)")" == 2 ]] || fail "a bead was moved onto a pull request another bead names"
grep -q 'orphaned cb-f: #2 was replaced by #5, which cb-g already names' <<<"$out" \
  || fail "the sweep did not say the replacement has its own bead: $out"
pass "a bead whose pull request merged stays; one closed with no replacement, or replaced by one another bead names, is reported, not moved"

# --- failed reads act on nothing -----------------------------------------------------------------------

reset_case "$(prs "$(pr 1 "[$success]")" "$(pr 2 "[$failure]")")"
touch "$stub/list-fails"
set +e; out="$(run 2>&1)"; status=$?; set -e
[[ "$status" -eq 1 ]] || fail "a failed gh pr list exited $status, not 1"
[[ -z "$(merged)" && "$(board)" == "[]" ]] || fail "a failed gh pr list still acted"
grep -q 'dependabot-sweep' <<<"$out" || fail "a failed gh pr list said nothing on stderr: $out"

reset_case "$(prs "$(pr 1 "[$success]")" "$(pr 2 "[$failure]")")"
touch "$stub/bd-fails"
set +e; run >/dev/null 2>&1; status=$?; set -e
[[ "$status" -eq 1 ]] || fail "a failed bd list exited $status, not 1"
[[ -z "$(merged)" && "$(board)" == "[]" ]] || fail "a failed bd list still acted"

follow_case dependabot/npm_and_yarn/other '{}'
rm -f "$stub/pr-2.json"
set +e; out="$(run 2>/dev/null)"; status=$?; set -e
[[ "$status" -eq 1 ]] || fail "an unreadable old pull request exited $status, not 1"
[[ "$(jq length <<<"$(board)")" == 2 ]] || fail "an unreadable old pull request stopped the rest of the sweep"
pass "an unreadable list exits 1 having acted on nothing; an unreadable old pull request exits 1 after the rest"

# --- a refused merge is reported and the sweep goes on -----------------------------------------------------

reset_case "$(prs "$(pr 1 "[$success]")" "$(pr 4 "[$success]")")"
touch "$stub/merge-fails-1"
out="$(run 2>/dev/null)" || fail "a refused merge made the sweep exit non-zero"
grep -q 'merge refused #1' <<<"$out" || fail "the refused merge was not reported: $out"
grep -qF 'base branch policy' <<<"$out" || fail "the refusal does not say why: $out"
[[ "$(merged)" == "merged 4" ]] || fail "a refused merge stopped the next one: [$(merged)]"
pass "a refused merge is reported with gh's reason, and the next pull request is still merged"

# --- a failed write is a line and a status, and the sweep goes on ------------------------------------------

reset_case "$(prs "$(pr 2 "[$failure]")" "$(pr 1 "[$success]")")"
touch "$stub/create-fails"
set +e; out="$(run 2>"$stub/err")"; status=$?; set -e
[[ "$status" -eq 1 ]] || fail "a refused bd create exited $status, not 1"
[[ "$(merged)" == "merged 1" ]] || fail "a refused bd create stopped the green merge: [$(merged)]"
grep -q 'bd create' "$stub/err" || fail "a refused bd create said nothing on stderr: $(cat "$stub/err")"

follow_case dependabot/npm_and_yarn/other "$superseded"
printf '[%s]' "$success" > "$stub/checks-1.json"
jq '. + [{"number": 1, "title": "Bump dep-1", "url": "u", "headRefName": "b1", "headRefOid": "head-1"}]' \
  "$stub/prs.json" > "$stub/p.tmp" && mv "$stub/p.tmp" "$stub/prs.json"
touch "$stub/update-fails"
set +e; out="$(run 2>/dev/null)"; status=$?; set -e
[[ "$status" -eq 1 ]] || fail "a refused bd update exited $status, not 1"
[[ "$(merged)" == "merged 1" ]] || fail "a refused bd update stopped the green merge: [$(merged)]"
[[ -e "$stub/pushed" ]] || fail "the bead filed after a refused update was not pushed"
pass "a refused bd write exits 1 after the rest of the sweep, and what was written is pushed"

# --- a merge that fails after merging is a merge -------------------------------------------------------------

reset_case "$(prs "$(pr 1 "[$success]")")"
touch "$stub/merge-fails-1"
echo '{"state":"MERGED"}' > "$stub/pr-1.json"
out="$(run 2>/dev/null)" || fail "a merge that failed after merging made the sweep exit non-zero"
grep -q 'merged #1' <<<"$out" || fail "a pull request merged before gh failed was not reported merged: $out"
pass "a pull request gh merged before failing (the branch delete) is reported merged"

# --- merged only when GitHub says MERGED -------------------------------------------------------------

reset_case "$(prs "$(pr 1 "[$success]")" "$(pr 4 "[$success]")")"
touch "$stub/merge-queued-1"
out="$(run 2>/dev/null)" || fail "a merge gh accepted but did not make made the sweep exit non-zero"
! grep -q '^merged #1' <<<"$out" || fail "gh's exit 0 was believed with the pull request still open: $out"
grep -q 'merge refused #1 .*MERGED' <<<"$out" || fail "the unmade merge was not reported: $out"
grep -qx 'merged #4 Bump dep-4 from 1.0.0 to 2.0.0' <<<"$out" || fail "the next pull request was not merged: $out"
pass "gh pr merge exiting 0 is not a merge until GitHub says MERGED"

reset_case "$(prs "$(pr 1 "[$success]")")"
touch "$stub/view-fails-1"
out="$(run 2>/dev/null)" || fail "an unconfirmed merge made the sweep exit non-zero"
grep -q '^merge unconfirmed #1' <<<"$out" || fail "a merge GitHub could not be asked about was not said so: $out"
set +e; out="$(run --merge 1 head-1 2>/dev/null)"; status=$?; set -e
[[ "$status" -eq 1 ]] || fail "--merge unconfirmed exited $status, not 1"
grep -q '^merge unconfirmed #1' <<<"$out" || fail "--merge did not say the merge is unconfirmed: $out"
pass "a merge GitHub cannot be asked about is reported unconfirmed, not merged or refused"

# --- unreadable checks are never a verdict ---------------------------------------------------------

reset_case "$(prs "$(pr 1 "[$success]")" "$(pr 4 "[$success]")")"
touch "$stub/checks-fail-1"
set +e; out="$(run 2>"$stub/err")"; status=$?; set -e
[[ "$status" -eq 1 ]] || fail "unreadable checks exited $status, not 1"
[[ "$(merged)" == "merged 4" ]] || fail "unreadable checks merged it or stopped the rest: [$(merged)]"
grep -q '#1.*HTTP 502' "$stub/err" || fail "unreadable checks were not said on stderr: $(cat "$stub/err")"
[[ "$(board)" == "[]" ]] || fail "unreadable checks filed a bead"
pass "a pull request whose checks cannot be read is left, said on stderr, and the rest is swept"

follow_case dependabot/npm_and_yarn/group-y "$superseded"
touch "$stub/checks-fail-once-5"
set +e; out="$(run 2>/dev/null)"; status=$?; set -e
[[ "$status" -eq 1 ]] || fail "a follow with unreadable checks exited $status, not 1"
[[ "$(jq -r '.[0].metadata.dependabot_pr' <<<"$(board)")" == 2 ]] || fail "a bead was moved without its new checks: $(board)"
[[ "$(jq length <<<"$(board)")" == 1 ]] || fail "the replacement of an unmoved bead was filed again: $(board)"
! grep -q 'no open Dependabot' <<<"$out" || fail "the sweep said nothing is open with #5 open: $out"
pass "a bead is not moved onto a replacement whose checks cannot be read, nor is the replacement filed"

# --- dependabot_merge review: a green pull request is never merged by the sweep (cb-au3o) -----------

reset_case "$(prs "$(pr 1 "[$success]")" "$(pr 2 "[$failure]")")"
merge_mode review
out="$(run)" || fail "a review-mode sweep exited non-zero"
[[ -z "$(merged)" ]] || fail "a review-mode sweep merged: [$(merged)]"
! grep -q '^pr merge' "$stub/gh.log" || fail "a review-mode sweep called gh pr merge: $(cat "$stub/gh.log")"
grep -qx 'awaiting review #1 Bump dep-1 from 1.0.0 to 2.0.0' <<<"$out" || fail "the green pull request was not reported awaiting review: $out"
[[ "$(jq length <<<"$(board)")" == 1 ]] || fail "review mode filed other than the one red bead: $(board)"
jq -e '.[0].labels | index("bugfix")' <<<"$(board)" >/dev/null || fail "the red pull request's bead is not a bugfix bead: $(board)"
grep -q 'filed cb-d0 for #2' <<<"$out" || fail "review mode did not file the red pull request: $out"
pass "under dependabot_merge review a green pull request awaits review and a red one is still filed"

reset_case "$(prs "$(pr 1 "[$success]")")"
merge_mode revew
out="$(run 2>"$stub/err")" || fail "a sweep with an unknown dependabot_merge exited non-zero"
[[ -z "$(merged)" ]] || fail "an unknown dependabot_merge value merged unreviewed"
grep -q 'awaiting review #1' <<<"$out" || fail "an unknown value did not fall back to review: $out"
grep -q 'revew' "$stub/err" || fail "an unknown value was not announced on stderr: $(cat "$stub/err")"
pass "an unknown dependabot_merge value is announced and treated as review"

reset_case "$(prs "$(pr 1 "[$success]")")"
merge_mode auto
out="$(run)" || fail "an auto-mode sweep exited non-zero"
[[ "$(merged)" == "merged 1" ]] || fail "dependabot_merge auto did not merge: [$(merged)]"
pass "dependabot_merge auto merges as an absent key does"

# --- --merge: the one merge after a review, at the reviewed head ---------------------------------------

reset_case "$(prs "$(pr 1 "[$success]")")"
merge_mode review
out="$(run --merge 1 head-1)" || fail "--merge at the reviewed head exited non-zero"
[[ "$(merged)" == "merged 1" ]] || fail "--merge at the reviewed head did not merge: [$(merged)]"
grep -qx 'pr merge 1 --squash --delete-branch --match-head-commit head-1' "$stub/gh.log" \
  || fail "--merge did not squash with GitHub holding it to the reviewed head: $(cat "$stub/gh.log")"
grep -q 'merged #1' <<<"$out" || fail "--merge did not report the merge: $out"
pass "--merge merges a green pull request at the head that was reviewed, held there by GitHub"

reset_case "$(prs "$(pr 1 "[$success]")")"
merge_mode review
touch "$stub/merge-fails-1"
set +e; out="$(run --merge 1 head-1 2>/dev/null)"; status=$?; set -e
[[ "$status" -eq 1 ]] || fail "--merge that GitHub refused exited $status, not 1"
grep -q 'merge refused #1' <<<"$out" || fail "--merge did not report GitHub's refusal: $out"
grep -qF 'base branch policy' <<<"$out" || fail "--merge's refusal does not say why: $out"
pass "--merge that GitHub refuses says why and exits 1"

# A pull request gh lists with no head still reads its title right, and is never merged.
reset_case "$(prs "$(pr 1 "[$success]" | jq -c 'del(.headRefOid)')")"
merge_mode review
out="$(run)" || fail "a sweep over a pull request with no head exited non-zero"
grep -qx 'awaiting review #1 Bump dep-1 from 1.0.0 to 2.0.0' <<<"$out" || fail "a missing head shifted the title: $out"
pass "a pull request listed with no head keeps its title"

refuse_merge() {  # <why> <args...>
  local why="$1"; shift
  set +e; out="$(run "$@" 2>"$stub/err")"; status=$?; set -e
  [[ "$status" -eq 1 ]] || fail "--merge $why exited $status, not 1"
  [[ -z "$(merged)" ]] || fail "--merge $why merged"
  [[ -s "$stub/err" ]] || fail "--merge $why said nothing on stderr"
}
reset_case "$(prs "$(pr 1 "[]")")"; merge_mode review
refuse_merge "with no checks" --merge 1 head-1
reset_case "$(prs "$(pr 1 "[$success]")")"; merge_mode review; touch "$stub/checks-fail-1"
refuse_merge "with unreadable checks" --merge 1 head-1
reset_case "$(prs "$(pr 1 "[$success]")")"; merge_mode review
refuse_merge "with a head that moved since the review" --merge 1 head-old
reset_case "$(prs "$(pr 1 "[$running]")")"; merge_mode review
refuse_merge "with CI unfinished" --merge 1 head-1
reset_case "$(prs "$(pr 1 "[$failure]")")"; merge_mode review
refuse_merge "with CI red" --merge 1 head-1
reset_case "$(prs "$(pr 1 "[$success]")")"; merge_mode review
refuse_merge "of a pull request that is not an open Dependabot one" --merge 7 head-7
reset_case "$(prs "$(pr 1 "[$success]")")"; merge_mode review
echo '[{"id":"cb-h","status":"open","title":"t","metadata":{"dependabot_pr":"1"},"notes":""}]' > "$stub/board.json"
refuse_merge "of a pull request a bead holds" --merge 1 head-1
pass "--merge refuses a moved head, missing, unreadable, unfinished or red CI, a stranger, and a held pull request"

# --- --hand-back: a review with findings goes to the navigator as a bead -------------------------------

reset_case "$(prs "$(pr 1 "[$success]")")"
merge_mode review
printf '%s\n' '**Review (cold read)**' '' '1. The lockfile pulls in a second copy of dep-1.' > "$stub/review.md"
out="$(run --hand-back 1 "$stub/review.md")" || fail "--hand-back exited non-zero"
[[ -z "$(merged)" ]] || fail "--hand-back merged"
[[ "$(jq length <<<"$(board)")" == 1 ]] || fail "--hand-back did not file exactly one bead: $(board)"
bead="$(jq -c '.[0]' <<<"$(board)")"
jq -e '.labels | index("human")' <<<"$bead" >/dev/null || fail "the hand-back bead is not in the navigator's queue: $bead"
! jq -e '.labels | index("bugfix")' <<<"$bead" >/dev/null || fail "the hand-back bead went to the bug route: $bead"
[[ "$(jq -r .priority <<<"$bead")" == 4 ]] || fail "the hand-back bead was not filed at P4: $bead"
[[ "$(jq -r '.metadata.dependabot_pr | tostring' <<<"$bead")" == 1 ]] || fail "the hand-back bead does not record its pull request: $bead"
grep -qF 'https://github.com/o/r/pull/1' <<<"$(jq -r .description <<<"$bead")" || fail "the hand-back bead does not link the pull request: $bead"
grep -qF 'second copy of dep-1' <<<"$(jq -r .description <<<"$bead")" || fail "the hand-back bead does not carry the review: $bead"
! grep -qF 'head-1' <<<"$(jq -r .description <<<"$bead")" || fail "the hand-back bead names a head the sweep never saw reviewed: $bead"
grep -q 'handed back cb-d0 for #1' <<<"$out" || fail "--hand-back did not report the bead: $out"
[[ "$(wc -l < "$stub/pushed")" -eq 1 ]] || fail "the hand-back was not pushed exactly once"
out="$(run)" || fail "a sweep after a hand-back exited non-zero"
grep -q 'held by cb-d0 #1' <<<"$out" || fail "a later sweep did not leave the handed-back pull request held: $out"
! grep -q 'awaiting review' <<<"$out" || fail "a handed-back pull request was offered for review again: $out"
set +e; run --hand-back 1 "$stub/review.md" >/dev/null 2>&1; status=$?; set -e
[[ "$status" -eq 1 ]] || fail "a second --hand-back of a held pull request exited $status, not 1"
[[ "$(jq length <<<"$(board)")" == 1 ]] || fail "a second --hand-back filed a second bead"
set +e; run --hand-back 9 "$stub/review.md" >/dev/null 2>&1; status=$?; set -e
[[ "$status" -eq 1 ]] || fail "--hand-back of a stranger exited $status, not 1"
pass "--hand-back files one P4 human bead naming the pull request and its review, which then holds it"

# A replaced pull request moves a hand-back bead without rewriting its review into a CI failure.
follow_case dependabot/npm_and_yarn/group-y "$superseded"
jq 'map(.issue_type = "task" | .title = "Dependabot update has review findings: #2" | .description = "the review")' \
  "$stub/board.json" > "$stub/b.tmp" && mv "$stub/b.tmp" "$stub/board.json"
out="$(run)" || fail "a sweep following a hand-back bead exited non-zero"
bead="$(jq -c '.[0]' <<<"$(board)")"
[[ "$(jq -r '.metadata.dependabot_pr | tostring' <<<"$bead")" == 5 ]] || fail "the hand-back bead was not moved: $bead"
[[ "$(jq -r .description <<<"$bead")" == "the review" ]] || fail "following rewrote a hand-back bead's description: $bead"
grep -q 'review findings' <<<"$(jq -r .title <<<"$bead")" || fail "following rewrote a hand-back bead's title: $bead"
pass "a replaced pull request moves a hand-back bead and keeps its review"

# --- security alerts (cb-elns) ---------------------------------------------------------------------

# alert <number> <package> <days old> [severity] [fixed in]
alert() {
  jq -cn --argjson n "$1" --arg pkg "$2" --argjson days "$3" --arg sev "${4:-high}" --arg fix "${5:-1.2.3}" \
    '{number: $n, state: "open", created_at: ((now - $days * 86400) | todate),
      html_url: "https://github.com/o/r/security/dependabot/\($n)",
      security_advisory: {severity: $sev},
      security_vulnerability: {package: {name: $pkg}, first_patched_version: {identifier: $fix}}}'
}
set_alerts() { jq -cs . <<<"$(printf '%s\n' "$@")" > "$stub/alerts.json"; }

reset_case
set_alerts "$(alert 7 glob 10 high 10.5.0)" "$(alert 8 glob 9 low 10.5.1)" "$(alert 9 minimatch 8 medium 3.1.2)"
out="$(run)" || fail "a sweep with old alerts exited non-zero: $out"
[[ "$(jq length <<<"$(board)")" == 2 ]] || fail "two packages did not file two beads: $(board)"
bead="$(jq -c 'map(select(.metadata.dependabot_alert_pkg == "glob")) | .[0]' <<<"$(board)")"
[[ "$(jq -r .priority <<<"$bead")" == 4 ]] || fail "the alert bead is not P4: $bead"
jq -e '.labels | index("bugfix")' <<<"$bead" >/dev/null || fail "the alert bead is not bugfix: $bead"
desc="$(jq -r .description <<<"$bead")"
for want in '#7' 'high' '10.5.0' '#8' 'low' '10.5.1'; do
  grep -qF -- "$want" <<<"$desc" || fail "the alert bead does not list $want: $desc"
done
grep -q 'filed cb-d[0-9] for security alerts glob' <<<"$out" || fail "the sweep did not report filing: $out"
out="$(run)" || fail "a second sweep exited non-zero"
[[ "$(jq length <<<"$(board)")" == 2 ]] || fail "a second sweep filed a second bead: $(board)"
pass "an old alert files one bead per package listing its alerts, and a second sweep files nothing"

reset_case
set_alerts "$(alert 7 glob 3)"
out="$(run)" || fail "a sweep with a young alert exited non-zero"
[[ "$(board)" == "[]" ]] || fail "a young alert filed a bead: $(board)"
printf 'dependabot_alert_grace_days 2\n' > "$consumer/.cerebro/project.conf"
run >/dev/null || fail "a sweep with a short grace exited non-zero"
[[ "$(jq length <<<"$(board)")" == 1 ]] || fail "the declared grace period was not honoured: $(board)"
pass "an alert younger than the grace period files nothing; the project.conf key sets the period"

reset_case "$(prs "$(pr 4 "[$success]" dependabot/npm_and_yarn/glob-10.5.0)")"
merge_mode review
set_alerts "$(alert 7 glob 30)" "$(alert 8 global-dirs 30)"
out="$(run)" || fail "a sweep with a covered alert exited non-zero"
jq -e 'map(.metadata.dependabot_alert_pkg) == ["global-dirs"]' <<<"$(board)" >/dev/null || fail "an alert with a pull request filed, or a lookalike package was taken as covered: $(board)"
pass "an alert whose package has an open Dependabot pull request is left to it"

reset_case
set_alerts "$(alert 7 glob 10)"
run >/dev/null
set_alerts "$(alert 7 glob 10)" "$(alert 12 glob 0 critical 11.0.0)"
out="$(run)" || fail "a sweep with a new alert exited non-zero"
[[ "$(jq length <<<"$(board)")" == 1 ]] || fail "a new alert filed a second bead: $(board)"
grep -q 'joined cb-d0: security alert #12 glob' <<<"$out" || fail "the sweep did not report the join: $out"
grep -qF '#12' <<<"$(jq -r '.[0].notes' <<<"$(board)")" || fail "the joining alert is not in the bead's notes"
out="$(run)"
! grep -q joined <<<"$out" || fail "an alert joined twice: $out"
pass "a new alert on a package with an open bead joins it"

reset_case "$(prs "$(pr 1 "[$success]")")"
touch "$stub/alerts-fail"
set +e; out="$(run 2>"$stub/err")"; status=$?; set -e
[[ "$status" -eq 1 ]] || fail "unreadable alerts exited $status, not 1"
grep -q 'alerts' "$stub/err" || fail "unreadable alerts were not said on stderr"
[[ "$(merged)" == "merged 1" ]] || fail "unreadable alerts stopped the pull request work"
pass "unreadable alerts are said and exit 1, with the pull requests still handled"

reset_case "$(prs "$(pr 4 "[$success]" dependabot/npm_and_yarn/glob-parent-6.0.2)")"
set_alerts "$(alert 7 glob 30)"
run >/dev/null
jq -e 'map(.metadata.dependabot_alert_pkg) == ["glob"]' <<<"$(board)" >/dev/null || fail "a pull request for glob-parent hid the glob alert: $(board)"
pass "a pull request for a hyphenated sibling package does not cover the alert"

reset_case
set_alerts "$(alert 7 glob 10)"
run >/dev/null
jq 'map(.status = "closed")' "$stub/board.json" > "$stub/b.tmp" && mv "$stub/b.tmp" "$stub/board.json"
out="$(run)" || fail "a sweep with a closed alert bead exited non-zero"
[[ "$(jq length <<<"$(board)")" == 1 ]] || fail "a closed bead's alert was filed again: $(board)"
set_alerts "$(alert 7 glob 10)" "$(alert 13 glob 10)"
run >/dev/null
[[ "$(jq length <<<"$(board)")" == 2 ]] || fail "an alert no bead lists was not filed: $(board)"
pass "an alert a closed bead listed is never filed again; a new one is"

reset_case "$(prs "$(pr 1 "[$success]")")"
touch "$stub/alerts-disabled"
out="$(run 2>"$stub/err")" || fail "a repository with alerts disabled made the sweep exit non-zero: $(cat "$stub/err")"
[[ ! -s "$stub/err" ]] || fail "disabled alerts were said on stderr: $(cat "$stub/err")"
pass "a repository with Dependabot alerts disabled has nothing to sweep and is no failure"

reset_case
set_alerts "$(alert 7 glob 10)"
touch "$stub/bd-fails"
set +e; run >/dev/null 2>&1; status=$?; set -e
[[ "$status" -eq 1 ]] || fail "an unreadable board exited $status, not 1"
pass "an unreadable board exits 1 before any alert is filed"

# --- bad arguments ---------------------------------------------------------------------------------------

for args in "extra" "--merge 1" "--merge" "--hand-back 1" "--merge one head-1"; do
  set +e; run $args >/dev/null 2>&1; status=$?; set -e
  [[ "$status" -eq 2 ]] || fail "dependabot-sweep $args exited $status, not 2"
done
pass "bad arguments exit 2"

# --- nothing open -----------------------------------------------------------------------------------------

reset_case
out="$(run)" || fail "a sweep with nothing open exited non-zero"
[[ "$out" == "no open Dependabot pull requests" ]] || fail "a sweep with nothing open said: $out"
[[ ! -e "$stub/pushed" ]] || fail "a sweep with nothing open pushed"
pass "nothing open says so in one line"

suite_passed
