#!/usr/bin/env bash
#
# Proves `scripts/gate-record` (cb-h14b): what the gate ran is recorded at the sha of the tree it
# ran in, and `check` answers one run, suite by suite, or none, never a pass the runs did not make.
#
#     bash tests/gate-record.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

consumer="$(consumer_new repo --link gate-record consumer-root)"
# A real consumer ignores its state directory and tracks the rest; the fixture's links are committed.
printf '.cerebro/state\n' >"$consumer/.gitignore"
git_q -C "$consumer" add -A
git_q -C "$consumer" commit -q -m links
head="$(git -C "$consumer" rev-parse HEAD)"
rec() { (cd "$consumer" && .cerebro/cerebro/scripts/gate-record "$@"); }
results() { local f="$work_dir/results.$RANDOM"; printf '%b' "$1" >"$f"; echo "$f"; }

out="$(rec check "$head")"
[[ "$out" == none$'\t'* ]] || fail "a head with no record answered: $out"
pass "a head nothing was recorded for has no result"

rec add full "$(results 'a.sh\t0\nb.sh\t1\ncargo\t0\n')"
[[ -f "$consumer/.cerebro/state/gate-runs/$head.jsonl" ]] || fail "add wrote no record at the head's sha"
out="$(rec check "$head")"
[[ "$out" == none$'\t'*b.sh* ]] || fail "a red full run answered: $out"
rec add part "$(results 'b.sh\t0\n')"
out="$(rec check "$head")"
[[ "$out" == $'piecewise\tb.sh' ]] || fail "a red run then a green rerun answered: $out"
pass "a red full run is none, and green reruns of its reds are piecewise naming them"

rec add part "$(results 'b.sh\t2\n')"
out="$(rec check "$head")"
[[ "$out" == none$'\t'*b.sh* ]] || fail "a later red rerun was outvoted by an earlier green: $out"
rec add part "$(results 'b.sh\t0\n')"
rec add full "$(results 'a.sh\t0\nb.sh\t0\ncargo\t0\n')"
out="$(rec check "$head")"
[[ "$out" == one-run$'\t'* ]] || fail "a green full run answered: $out"
pass "the latest result of a unit decides, and a green full run is one run"

printf 'a.sh\t0\n' >"$work_dir/only-part"
other="$work_dir/repo/untracked"
echo x >"$other"
rec add full "$work_dir/only-part" 2>"$work_dir/err" || fail "add on a dirty tree exited non-zero"
grep -q "uncommitted" "$work_dir/err" || fail "a dirty tree said nothing: $(cat "$work_dir/err")"
[[ "$(wc -l <"$consumer/.cerebro/state/gate-runs/$head.jsonl" | tr -d ' ')" -eq 5 ]] || fail "a dirty tree was recorded"
rm -f "$other"
pass "a tree with uncommitted changes records nothing"

out="$(rec check 0000000000000000000000000000000000000000)"
[[ "$out" == none$'\t'* ]] || fail "another sha answered: $out"
echo 'not json' >"$consumer/.cerebro/state/gate-runs/1111111111111111111111111111111111111111.jsonl"
set +e; rec check 1111111111111111111111111111111111111111 >/dev/null 2>&1; rc=$?; set -e
[[ $rc -eq 1 ]] || fail "an unparseable record exited $rc, not 1"
set +e; rec check abc >/dev/null 2>&1; rc=$?; set -e
[[ $rc -eq 2 ]] || fail "a short sha exited $rc, not 2"
pass "another sha has no result, an unreadable record is exit 1 and a short sha exit 2"

suite_passed
