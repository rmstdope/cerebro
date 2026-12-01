#!/usr/bin/env bash
#
# Proves `scripts/rules-gate` (cb-zeih.1): whether a pull request may merge as far as the project's
# rule documents go. A change to `.cerebro/architecture.md`, `.cerebro/security.md` or
# `.cerebro/test-architecture.md` is recorded once for Team decisions; a rules change waits for the
# navigator's approval of that exact change, a map-only update does not, and a request for a change
# is answered with its reason. Every failure is a refusal.
#
# git is real: a consumer cloned from a bare origin, each pull request a branch whose head origin
# also holds as refs/pull/<n>/head, as GitHub does.
#
#     bash tests/rules-gate.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.com
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.com

consumer="$(consumer_new c --origin --copy)"
origin="$(git -C "$consumer" remote get-url origin)"
printf '.cerebro/cerebro/\n.cerebro/state/\n' >> "$consumer/.git/info/exclude"
state="$consumer/.cerebro/state"

arch_base='# Architecture

Keep the map accurate, and update it with the change.

## Map

| Part | Responsibility |
|------|----------------|
| scripts | the fleet'"'"'s bash |

## Notes

Nothing else.'

# main carries an architecture document to change.
printf '%s\n' "$arch_base" > "$consumer/.cerebro/architecture.md"
git_q -C "$consumer" add .cerebro/architecture.md
git_q -C "$consumer" commit -q -m "docs: architecture"
git_q -C "$consumer" push -q origin main

# pr <n> <file>=<content>... : a branch off main writing each file (`-` deletes it), pushed as
# pull request <n>. Sets `head`.
pr() {
  local n="$1" spec path content
  shift
  git_q -C "$consumer" checkout -q -B "pr-$n" origin/main
  for spec in "$@"; do
    path="${spec%%=*}" content="${spec#*=}"
    if [[ "$content" == - ]]; then
      git_q -C "$consumer" rm -q "$path"
    else
      mkdir -p "$(dirname "$consumer/$path")"
      printf '%s\n' "$content" > "$consumer/$path"
      git_q -C "$consumer" add "$path"
    fi
  done
  git_q -C "$consumer" commit -q -m "pr $n"
  head="$(git -C "$consumer" rev-parse HEAD)"
  git_q -C "$consumer" push -q -f origin "pr-$n"
  git --git-dir="$origin" update-ref "refs/pull/$n/head" "$head"
  git_q -C "$consumer" checkout -q main
}

# gate <args>... : sets `status`, `out` and `err`.
gate() {
  status=0
  out="$(cd "$consumer" && bash .cerebro/cerebro/scripts/rules-gate "$@" 2>"$work_dir/err")" || status=$?
  err="$(cat "$work_dir/err")"
}
decide() {
  mkdir -p "$state"
  printf '{"at":"2026-12-01T10:00:00Z","fingerprint":"%s","decision":"%s","reason":"%s"}\n' "$1" "$2" "${3:-}" \
    >> "$state/rule-decisions.jsonl"
}
record() { cat "$state/rule-changes/$1.json"; }

# --- usage ---------------------------------------------------------------------------------------

for args in "" "7" "seven 0123456789012345678901234567890123456789" "7 abc" "7 0123456789012345678901234567890123456789 --bead"; do
  # shellcheck disable=SC2086 # word-split on purpose
  gate $args
  [[ $status -eq 2 ]] || fail "rules-gate $args exited $status, not 2"
done
pass "a malformed call exits 2"

# --- nothing to decide ---------------------------------------------------------------------------

pr 1 "work.txt=work"
gate 1 "$head" --bead cb-x
[[ $status -eq 0 && "$out" == clear ]] || fail "a pull request touching no rule document: $status $out $err"
[[ ! -e "$state/rule-changes" ]] || fail "a change was recorded for a pull request with none"
pass "a pull request changing no rule document is clear and records nothing"

# --- a rules change waits for the team -----------------------------------------------------------

pr 2 ".cerebro/security.md=# Security
- Never hardcode secrets." "work.txt=more"
gate 2 "$head" --bead cb-x
[[ $status -eq 3 && "$out" =~ ^waiting\ ([0-9a-f]{40})$ ]] || fail "a new security document: $status $out $err"
fp="${BASH_REMATCH[1]}"
got="$(record "$fp")" || fail "no record for $fp"
jq -e --arg head "$head" '.kind == "rules" and .pr == 2 and .head == $head and .bead == "cb-x"
    and .files == [".cerebro/security.md"] and (.diff | contains("+- Never hardcode secrets."))
    and (.diff | contains("work.txt") | not) and .lines == 2 and (.at | length > 0)' <<<"$got" >/dev/null \
  || fail "the record is not the change: $got"
gate 2 "$head" --bead cb-x
[[ $status -eq 3 && "$out" == "waiting $fp" && "$(record "$fp")" == "$got" ]] || fail "a second look moved the change: $status $out"
pass "a rules change waits under one fingerprint, recorded once with its whole diff of the rule documents"

decide "$fp" seen
gate 2 "$head"
[[ $status -eq 3 ]] || fail "a rules change marked only seen did not wait: $status $out"
echo 'not json' >> "$state/rule-decisions.jsonl"
decide "$fp" approved
gate 2 "$head"
[[ $status -eq 0 && "$out" == "approved $fp" ]] || fail "an approved rules change: $status $out $err"
pass "a rules change is clear only once approved; seen is not approval, and a malformed log line is skipped"

pr 2 ".cerebro/security.md=# Security
- Never hardcode secrets.
- And one more."
gate 2 "$head"
[[ $status -eq 3 && "$out" =~ ^waiting\ ([0-9a-f]{40})$ && "${BASH_REMATCH[1]}" != "$fp" ]] \
  || fail "a later edit was let through under the old approval: $status $out"
fp2="${BASH_REMATCH[1]}"
decide "$fp2" requested "Name the secret store"
gate 2 "$head"
[[ $status -eq 4 && "$out" == "requested $fp2"$'\t'"Name the secret store" ]] || fail "a requested change: $status $out"
decide "$fp2" approved
gate 2 "$head"
[[ $status -eq 0 ]] || fail "the newest decision does not stand: $status $out"
pass "a later edit is a new decision; a request answers 4 with its reason; the newest decision stands"

# A pull request that goes back to an earlier text is that earlier change again, and the newest for
# its pull request, or the view would hide the change ship is waiting on (review of #642).
age() { jq --arg at "$2" '.at = $at' "$state/rule-changes/$1.json" > "$work_dir/aged" && mv "$work_dir/aged" "$state/rule-changes/$1.json"; }
pr 9 ".cerebro/security.md=text A"
gate 9 "$head"
[[ $status -eq 3 && "$out" =~ ^waiting\ ([0-9a-f]{40})$ ]] || fail "text A: $status $out $err"
fp_a="${BASH_REMATCH[1]}"
age "$fp_a" 2026-01-01T10:00:00Z
pr 9 ".cerebro/security.md=text B"
gate 9 "$head"
[[ $status -eq 3 && "$out" =~ ^waiting\ ([0-9a-f]{40})$ ]] || fail "text B: $status $out $err"
fp_b="${BASH_REMATCH[1]}"
age "$fp_b" 2026-01-01T11:00:00Z
[[ "$(record "$fp_b" | jq -r '.seen // "none"')" == none ]] || fail "a first sighting was stamped seen"
pr 9 ".cerebro/security.md=text A"
gate 9 "$head"
[[ $status -eq 3 && "$out" == "waiting $fp_a" ]] || fail "back to text A: $status $out $err"
seen="$(record "$fp_a" | jq -r '.seen // ""')"
[[ "$seen" > 2026-01-01T11:00:00Z ]] || fail "text A sighted again was not stamped past text B: '$seen'"
got="$(record "$fp_a")"
gate 9 "$head"
[[ "$(record "$fp_a")" == "$got" ]] || fail "a change already the newest was stamped again"
pass "a pull request back at an earlier text makes that change its newest again, stamped once"

for doc in .cerebro/test-architecture.md .cerebro/architecture.md; do
  if [[ $doc == .cerebro/architecture.md ]]; then pr 3 "$doc=-"; else pr 3 "$doc=# Levels"; fi
  gate 3 "$head"
  [[ $status -eq 3 ]] || fail "changing $doc did not wait: $status $out"
done
pass "a test-architecture change and a deleted architecture document are rules changes"

echo "critical_paths web-console/" >> "$consumer/.cerebro/project.conf"
pr 4 ".cerebro/security.md=# Changed"
gate 4 "$head"
[[ $status -eq 3 ]] || fail "a project declaration let a rule document through: $status $out"
rm "$consumer/.cerebro/project.conf"
pass "the rule documents count whatever the project declares"

# --- a map-only update ---------------------------------------------------------------------------

pr 5 ".cerebro/architecture.md=${arch_base/scripts/scripts and hooks}"
gate 5 "$head" --bead cb-y
[[ $status -eq 0 && "$out" =~ ^map\ ([0-9a-f]{40})$ ]] || fail "a map-only update: $status $out $err"
jq -e '.kind == "map" and .bead == "cb-y"' <<<"$(record "${BASH_REMATCH[1]}")" >/dev/null || fail "the map update was not recorded as one"
pass "an update inside the map section alone is recorded as a map update and does not wait"

pr 6 ".cerebro/architecture.md=${arch_base/Nothing else./Something else.}"
gate 6 "$head"
[[ $status -eq 3 ]] || fail "a change outside the map section did not wait: $status $out"
pr 7 ".cerebro/architecture.md=${arch_base/scripts/x}" ".cerebro/security.md=# New"
gate 7 "$head"
[[ $status -eq 3 ]] || fail "a map update beside a security change did not wait: $status $out"
pass "anything outside the map section, or beside another rule document, is a rules change"

# --- failures refuse -----------------------------------------------------------------------------

gate 8 0123456789012345678901234567890123456789
[[ $status -eq 1 && -n "$err" ]] || fail "an unknown pull request: $status $out $err"
gate --no-fetch 2 0123456789012345678901234567890123456789
[[ $status -eq 1 ]] || fail "a head git does not hold: $status $out"
pr 9 ".cerebro/security.md=# Nine"
chmod 0555 "$state/rule-changes"
gate 9 "$head"
chmod 0755 "$state/rule-changes"
[[ $status -eq 1 ]] || fail "a change that could not be recorded was not refused: $status $out"
pass "a fetch, a head or a record that fails refuses (1)"

pr 10 ".cerebro/security.md=# Ten
++ a line that looks like a header"
printf '{not json' > "$state/rule-changes/broken.json"
git_q -C "$consumer" config diff.noprefix true
gate 10 "$head"
git_q -C "$consumer" config --unset diff.noprefix
[[ $status -eq 1 && "$err" == *"rule-changes/broken.json"* ]] || fail "an unreadable record was not named: $status $err"
rm "$state/rule-changes/broken.json"
gate 10 "$head"
[[ $status -eq 3 && "$out" =~ ^waiting\ ([0-9a-f]{40})$ ]] || fail "pull request 10: $status $out $err"
jq -e '.lines == 2' "$state/rule-changes/${BASH_REMATCH[1]}.json" >/dev/null \
  || fail "the count is not the changed lines: $(jq .lines "$state/rule-changes/${BASH_REMATCH[1]}.json")"
pass "an unreadable record is named, and the count is the changed lines whatever the diff prefixes"

suite_passed
