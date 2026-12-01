#!/usr/bin/env bash
#
# Proves scripts/launch-preflight brings a consumer's checkout current before a session reads its
# instructions from it, and refuses rather than writes when it cannot (ah-puoj). A session started
# on a stale checkout reads CLAUDE.md and skills describing a repository that no longer exists, and
# has no way to discover that.
#
# Every assertion runs against a fabricated consumer under `mktemp -d`, with its own `origin` - never
# the checkout this is run from, which this feature would otherwise fast-forward as a side effect of
# testing it (ah-dy4x is the same lesson from tests/launchers.sh).
#
# No framework: plain bash, set -euo pipefail, exit non-zero on the first failed assertion. Run from
# the submodule root:
#
#     bash tests/launch-preflight.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# fail, pass, git_q, $work_dir and its cleanup trap - see tests/lib/consumer.sh.
source "$repo_root/tests/lib/consumer.sh"

stub_dir="$(mktemp -d)"
cleanup_add "$stub_dir"

# launch-preflight refuses before anything else when `claude` is not on PATH, and these cases are
# about the checkout rather than the install. The stub is never executed - the preflight only looks
# it up - but it must exist for any case to get past the first guard.
cat > "$stub_dir/claude" <<'STUB'
#!/usr/bin/env bash
exit 0
STUB
chmod +x "$stub_dir/claude"

# --- a throwaway consumer with an origin it can be behind -----------------------------------------
#
# Each case builds its own: reusing one leaks an earlier case's fast-forward into a later one, and
# the failure then reads as a logic bug in the script rather than in the fixture.
#
# make_consumer <name> [branch]  ->  echoes the consumer path; "$work_dir/<name>-up" is a clone of
# the same origin, which a case pushes to when it wants the consumer to be behind.
#
# The branch is a PARAMETER, and that is the point of ah-qled.3: while every fixture said `main` and
# every script said `main`, the two agreed and no test here could catch a consumer whose branch is
# called anything else. Cases that do not care pass nothing and get `main`, so what they assert is
# unchanged; the `trunk` case below is what the parameter exists for.
make_consumer() {
  consumer_new "$1" --branch "${2:-main}" --origin --copy
}

# Runs the preflight the way a launcher does: from the consumer's own copy, so consumer-root resolves
# to the fixture and nothing outside $work_dir is ever looked at.
run_preflight() {
  local consumer="$1"
  local role="${2:-ux}"
  local name="${3:-Xavier}"
  local tool="${4:-claude}"
  PATH="$stub_dir:$PATH" bash "$consumer/.cerebro/cerebro/scripts/launch-preflight" "$role" "$name" "$tool"
}

head_of() { git -C "$1" rev-parse HEAD; }
# The remote's real tip, read from the remote itself: the consumer's own origin/main ref is
# exactly what a stale checkout has not fetched, so asserting against it would assert nothing.
origin_head_of() { git -C "$1" ls-remote origin "$(git -C "$1" rev-parse --abbrev-ref HEAD)" | cut -f1; }

# --- a current checkout launches ------------------------------------------------------------------
c="$(make_consumer current)"
before="$(head_of "$c")"
run_preflight "$c" || fail "current: expected exit 0"
[[ "$(head_of "$c")" == "$before" ]] || fail "current: HEAD moved"
pass "a current checkout launches"

# --- a behind but clean checkout is fast-forwarded ------------------------------------------------
c="$(make_consumer behind)"
advance_origin behind 2
run_preflight "$c" || fail "behind: expected exit 0"
[[ "$(head_of "$c")" == "$(origin_head_of "$c")" ]] \
  || fail "behind: expected HEAD to be fast-forwarded to origin/main"
pass "a behind but clean checkout is fast-forwarded"

# --- an untracked file does not stop it -----------------------------------------------------------
#
# The consumer carries untracked files routinely (an unstaged agent definition, a scratch note);
# refusing on them would refuse every launch, which is a worse failure than the one being fixed.
c="$(make_consumer untracked)"
advance_origin untracked 1
echo scratch > "$c/scratch.txt"
run_preflight "$c" || fail "untracked: expected exit 0"
[[ "$(head_of "$c")" == "$(origin_head_of "$c")" ]] || fail "untracked: expected a fast-forward"
[[ -f "$c/scratch.txt" ]] || fail "untracked: the untracked file was removed"
pass "an untracked file does not stop it"

# --- dirt the fast-forward cannot touch does not stop it ------------------------------------------
#
# `git merge --ff-only` keeps a local modification to a file the incoming commits do not change.
# Refusing on it is what closed the loop in cb-4qq: every merged bead left the shared checkout one
# commit behind, and one edited file then refused every launch of every name.
c="$(make_consumer nonoverlap)"
up="$work_dir/nonoverlap-up"
echo other > "$up/other.txt"
git_q -C "$up" add other.txt
git_q -C "$up" commit -q -m other
git_q -C "$up" push -q origin HEAD
git_q -C "$c" fetch -q origin main
git_q -C "$c" merge -q --ff-only origin/main
advance_origin nonoverlap 1          # touches file.txt, and only file.txt
echo "my edit" >> "$c/other.txt"
run_preflight "$c" || fail "nonoverlap: expected exit 0"
[[ "$(head_of "$c")" == "$(origin_head_of "$c")" ]] \
  || fail "nonoverlap: expected HEAD to be fast-forwarded to origin/main"
grep -q "my edit" "$c/other.txt" || fail "nonoverlap: the edit was lost"
[[ ! -f "$c/.cerebro/state/errors.jsonl" ]] \
  || fail "nonoverlap: the healed path wrote to errors.jsonl: $(cat "$c/.cerebro/state/errors.jsonl")"
pass "dirt the fast-forward cannot touch does not stop it"

# --- a glob in a filename does not over-match ------------------------------------------------------
#
# A path is a pathspec, and a pathspec is a glob: `we[i]rd.txt` passed bare matches `weird.txt`, so
# every pathspec is written `:(literal)<path>`. The upstream commit here changes `weird.txt` while
# the local edit is to `we[i]rd.txt` - one file the glob matches and the literal does not - so
# without the flag this launch is refused for an overlap that does not exist.
c="$(make_consumer globby)"
up="$work_dir/globby-up"
echo weird > "$up/we[i]rd.txt"
git_q -C "$up" add "we[i]rd.txt"
git_q -C "$up" commit -q -m weird
git_q -C "$up" push -q origin HEAD
git_q -C "$c" fetch -q origin main
git_q -C "$c" merge -q --ff-only origin/main
echo weird > "$up/weird.txt"          # what the bare glob `we[i]rd.txt` would match
git_q -C "$up" add weird.txt
git_q -C "$up" commit -q -m "upstream touches the glob match, not the literal"
git_q -C "$up" push -q origin HEAD
echo "my edit" >> "$c/we[i]rd.txt"
run_preflight "$c" || fail "globby: expected exit 0"
[[ "$(head_of "$c")" == "$(origin_head_of "$c")" ]] || fail "globby: expected a fast-forward"
grep -q "my edit" "$c/we[i]rd.txt" || fail "globby: the edit was lost"
pass "a glob in a filename does not over-match"

# --- a path git would quote is still seen -----------------------------------------------------------
#
# `core.quotePath` is on by default, so without `-z` a modified non-ASCII path prints as
# "\303\244xel.txt", the pathspec matches nothing, the guard reads empty and the launch walks into
# an ff-merge that then fails - the imprecise refusal instead of the one that names the file.
c="$(make_consumer quoted)"
up="$work_dir/quoted-up"
printf 'x\n' > "$up/axel-ä.txt"
git_q -C "$up" add "axel-ä.txt"
git_q -C "$up" commit -q -m accented
git_q -C "$up" push -q origin HEAD
git_q -C "$c" fetch -q origin main
git_q -C "$c" merge -q --ff-only origin/main
printf 'upstream\n' >> "$up/axel-ä.txt"
git_q -C "$up" commit -q -am "upstream edits it"
git_q -C "$up" push -q origin HEAD
printf 'my edit\n' >> "$c/axel-ä.txt"
before="$(head_of "$c")"
set +e
out="$(run_preflight "$c" 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "quoted: expected exit 2, got $status"
grep -q "uncommitted changes to files" <<<"$out" \
  || fail "quoted: expected the precise overlap refusal, got: $out"
grep -q "axel-ä.txt" <<<"$out" || fail "quoted: expected the message to name the file, got: $out"
[[ "$(head_of "$c")" == "$before" ]] || fail "quoted: HEAD moved"
pass "a path git would quote is still seen"

# --- a locally renamed file upstream also changes is an overlap ------------------------------------
#
# `--no-renames` is load-bearing on the LOCAL diff. With rename detection on, `diff --name-only HEAD`
# prints a staged rename's NEW path only, so the old path - which upstream changes, and which the
# ff-merge therefore refuses to overwrite - never reaches the pathspec list and the intersection
# reads empty. (On the incoming diff the flag buys nothing: a pathspec-limited diff prints the old
# path either way. It is passed there for symmetry and determinism, not for this.)
c="$(make_consumer renamed)"
up="$work_dir/renamed-up"
echo movable > "$up/movable.txt"
git_q -C "$up" add movable.txt
git_q -C "$up" commit -q -m movable
git_q -C "$up" push -q origin HEAD
git_q -C "$c" fetch -q origin main
git_q -C "$c" merge -q --ff-only origin/main
printf 'upstream\n' >> "$up/movable.txt"
git_q -C "$up" commit -q -am "upstream edits it"
git_q -C "$up" push -q origin HEAD
git_q -C "$c" mv movable.txt moved.txt          # staged locally, so `diff HEAD` sees a rename
before="$(head_of "$c")"
set +e
out="$(run_preflight "$c" 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "renamed: expected exit 2, got $status"
grep -q "uncommitted changes to files" <<<"$out" \
  || fail "renamed: expected the precise overlap refusal, got: $out"
grep -q "movable.txt" <<<"$out" || fail "renamed: expected the message to name the file, got: $out"
[[ "$(head_of "$c")" == "$before" ]] || fail "renamed: HEAD moved"
[[ -f "$c/moved.txt" ]] || fail "renamed: the local rename was lost"
pass "a locally renamed file upstream also changes is an overlap"

# --- a dirty checkout is refused, and left exactly as it was ---------------------------------------
c="$(make_consumer dirty)"
advance_origin dirty 1
echo "my edit" >> "$c/file.txt"
before="$(head_of "$c")"
set +e
out="$(run_preflight "$c" 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "dirty: expected exit 2, got $status"
grep -q "uncommitted changes" <<<"$out" || fail "dirty: expected a message naming the changes, got: $out"
grep -q "file.txt" <<<"$out" || fail "dirty: expected the message to name the file, got: $out"
[[ "$(head_of "$c")" == "$before" ]] || fail "dirty: HEAD moved"
grep -q "my edit" "$c/file.txt" || fail "dirty: the edit was lost"
pass "a dirty checkout is refused, and the edit survives"

# --- ...and the refusal reaches errors.jsonl, which is the file the navigator is sent to (cb-ccl) --
#
# The incident this comes from: this exact refusal, 274 times in a day, with stderr the only place it
# was ever said and vterm never drawing it before the session died.
log="$c/.cerebro/state/errors.jsonl"
[[ -f "$log" ]] || fail "dirty: expected the refusal at $log"
[[ "$(tail -n1 "$log" | jq -r .context)" == "launch Xavier" ]] \
  || fail "dirty: expected context='launch Xavier', got: $(tail -n1 "$log")"
grep -q "uncommitted changes" <<<"$(tail -n1 "$log" | jq -r .message)" \
  || fail "dirty: expected the logged message to name the changes, got: $(tail -n1 "$log")"
grep -q "file.txt" <<<"$(tail -n1 "$log" | jq -r .message)" \
  || fail "dirty: expected the logged message to name the file, got: $(tail -n1 "$log")"
pass "a refused launch is recorded in errors.jsonl"

# --- a diverged checkout is refused ----------------------------------------------------------------
c="$(make_consumer diverged)"
advance_origin diverged 1
echo mine > "$c/mine.txt"
git_q -C "$c" add mine.txt
git_q -C "$c" commit -q -m mine
before="$(head_of "$c")"
set +e
out="$(run_preflight "$c" 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "diverged: expected exit 2, got $status"
grep -q "origin/main does not" <<<"$out" || fail "diverged: expected a message naming the commits, got: $out"
[[ "$(head_of "$c")" == "$before" ]] || fail "diverged: HEAD moved"
pass "a diverged checkout is refused, and the commit survives"

# --- a checkout on another branch is refused --------------------------------------------------------
c="$(make_consumer branch)"
advance_origin branch 1
git -C "$c" switch -q -c wip
before="$(head_of "$c")"
set +e
out="$(run_preflight "$c" 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "branch: expected exit 2, got $status"
grep -q "wip" <<<"$out" || fail "branch: expected a message naming the branch, got: $out"
[[ "$(head_of "$c")" == "$before" ]] || fail "branch: HEAD moved"
pass "a checkout on another branch is refused"

# --- a dirty submodule is refused, and its work survives ---------------------------------------------
#
# Somebody editing cerebro in place is exactly how this feature was built, and updating the submodule
# under them would throw that work away.
c="$(make_consumer submodule)"
advance_origin submodule 1
git init -q -b main "$c/.cerebro/cerebro"
git_q -C "$c/.cerebro/cerebro" add -A
git_q -C "$c/.cerebro/cerebro" commit -q -m "cerebro"
echo "# work in progress" >> "$c/.cerebro/cerebro/scripts/launch-preflight"
before="$(head_of "$c")"
set +e
out="$(run_preflight "$c" 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "submodule: expected exit 2, got $status"
grep -q "uncommitted changes" <<<"$out" || fail "submodule: expected a message naming the changes, got: $out"
[[ "$(head_of "$c")" == "$before" ]] || fail "submodule: HEAD moved"
grep -q "work in progress" "$c/.cerebro/cerebro/scripts/launch-preflight" \
  || fail "submodule: the in-progress edit was lost"
pass "a dirty submodule is refused, and its work survives"

# --- a merge that cannot be done is refused, and says so -------------------------------------------
#
# `status --porcelain --untracked-files=no` cannot see an untracked file that the incoming commits
# ADD, so the guards pass and the ff-merge itself fails. Under `set -euo pipefail` that was exit 1
# with git's raw stderr and nothing in errors.jsonl - which the fleet view reads as a crash rather
# than as a refusal.
c="$(make_consumer collision)"
up="$work_dir/collision-up"
echo upstream > "$up/added.txt"
git_q -C "$up" add added.txt
git_q -C "$up" commit -q -m added
git_q -C "$up" push -q origin HEAD
echo "local" > "$c/added.txt"        # untracked, standing where the incoming file lands
before="$(head_of "$c")"
set +e
out="$(run_preflight "$c" 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "collision: expected exit 2, got $status"
grep -q "added.txt" <<<"$out" || fail "collision: expected the message to name the file, got: $out"
[[ "$(head_of "$c")" == "$before" ]] || fail "collision: HEAD moved"
grep -q "^local$" "$c/added.txt" || fail "collision: the local file was overwritten"
log="$c/.cerebro/state/errors.jsonl"
[[ -f "$log" ]] || fail "collision: expected the refusal at $log"
[[ "$(tail -n1 "$log" | jq -r .context)" == "launch Xavier" ]] \
  || fail "collision: expected context='launch Xavier', got: $(tail -n1 "$log")"
pass "a merge that cannot be done is refused, and says so"

# --- no remote is not a failure ----------------------------------------------------------------------
#
# Offline, or a fresh clone with no origin, is not a staleness this can fix.
c="$(make_consumer noremote)"
git -C "$c" remote remove origin
before="$(head_of "$c")"
run_preflight "$c" || fail "no remote: expected exit 0"
[[ "$(head_of "$c")" == "$before" ]] || fail "no remote: HEAD moved"
pass "a checkout with no remote launches"

# --- a consumer whose branch is not main is still guarded (ah-qled.3) ----------------------------
#
# The bead itself. On a `trunk` consumer the old `fetch origin main` failed, `|| true` swallowed it,
# $target stayed empty and the WHOLE staleness block was skipped - so the launch succeeded and
# ah-puoj's guarantee had quietly stopped holding, with nothing on stderr to say so.
c="$(make_consumer trunkclean trunk)"
advance_origin trunkclean 2
run_preflight "$c" || fail "trunk: expected exit 0"
[[ "$(head_of "$c")" == "$(origin_head_of "$c")" ]] \
  || fail "trunk: expected HEAD to be fast-forwarded to origin/trunk"
pass "a behind checkout on a trunk consumer is fast-forwarded"

# --- the wrong-branch refusal names the resolved branch, not main ---------------------------------
#
# The messages are prose a human acts on: a `trunk` consumer told to "switch back to main" is being
# sent to a branch that does not exist.
c="$(make_consumer trunkbranch trunk)"
advance_origin trunkbranch 1
git -C "$c" switch -q -c wip
set +e
out="$(run_preflight "$c" 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "trunk branch: expected exit 2, got $status"
grep -q "trunk" <<<"$out" || fail "trunk branch: expected the message to name trunk, got: $out"
grep -q "not main" <<<"$out" && fail "trunk branch: the message still says main, got: $out"
pass "the wrong-branch refusal names the resolved branch"

# --- fetch succeeded, but there is no such branch: SAY SO ------------------------------------------
#
# The half a rename alone would leave undone. A consumer declaring a `default_branch` its origin does
# not have looks exactly like a current checkout today - which is the silent-guard failure again, one
# layer further in.
c="$(make_consumer missingbranch main)"
echo "default_branch nosuchbranch" > "$c/.cerebro/project.conf"
set +e
out="$(run_preflight "$c" 2>&1)"
status=$?
set -e
[[ $status -eq 0 ]] || fail "missing branch: expected the launch to proceed, got $status"
grep -q "nosuchbranch" <<<"$out" \
  || fail "missing branch: expected a line on stderr naming the branch, got: $out"
pass "a branch that does not exist on origin is reported rather than skipped in silence"

# --- an unreachable origin stays quiet -------------------------------------------------------------
#
# The other half of that pair, and asserting one without the other proves nothing: OFFLINE IS NOT
# STALENESS, so this must stay as silent as it has always been.
c="$(make_consumer unreachable main)"
git -C "$c" remote set-url origin "$work_dir/no-such-origin.git"
before="$(head_of "$c")"
set +e
out="$(run_preflight "$c" 2>&1)"
status=$?
set -e
[[ $status -eq 0 ]] || fail "unreachable: expected exit 0, got $status"
[[ -z "$out" ]] || fail "unreachable: expected no output - offline is not staleness - got: $out"
[[ "$(head_of "$c")" == "$before" ]] || fail "unreachable: HEAD moved"
pass "an unreachable origin stays quiet"

# --- a standalone clone is untouched -------------------------------------------------------------------
standalone="$work_dir/x/cerebro"
mkdir -p "$work_dir/x"
copy_cerebro_into "$standalone"
PATH="$stub_dir:$PATH" bash "$standalone/scripts/launch-preflight" ux Xavier claude \
  || fail "standalone: expected exit 0"
pass "a standalone clone is untouched"

# --- a producer with no fast gate is refused (ah-qled.7.1) -------------------------------------
#
# The bead: produce-bead names no tool any more, so a producer with no declared and no
# detectable gate has nothing to run before it opens a PR - and an agent with nothing to run
# improvises. A loud refusal at launch beats a green report nobody earned.
c="$(make_consumer nogate)"
set +e
out="$(run_preflight "$c" producer Cyclops 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "no gate: expected exit 2, got $status"
grep -q "gate_fast" <<<"$out" || fail "no gate: expected the message to name gate_fast, got: $out"
grep -q "submodule is behind" <<<"$out" && fail "no gate: the message blames the submodule, got: $out"
pass "a producer with no fast gate is refused, and the message names the gate"

# --- a bugfixer with no fast gate is refused too (cb-cjp7) -------------------------------------
#
# fix-bug runs the same fast gate produce-bead does before opening a PR, so a bugfixer without one
# would improvise a gate exactly as a producer would.
c="$(make_consumer nogatebugfixer)"
status=0
out="$(run_preflight "$c" bugfixer Bishop 2>&1)" || status=$?
[[ $status -eq 2 ]] || fail "bugfixer no gate: expected exit 2, got $status: $out"
grep -q "gate_fast" <<<"$out" || fail "bugfixer no gate: expected the message to name gate_fast, got: $out"
pass "a bugfixer with no fast gate is refused, and the message names the gate"

# --- review preferences are checked before a builder starts ---------------------------------------
c="$(make_consumer gatesok)"
printf 'gate_fast make check\nplan_review = epics\nimpl_review = critical\n' > "$c/.cerebro/project.conf"
run_preflight "$c" producer Cyclops || fail "valid preferences: expected exit 0"
pass "a producer launches under valid review preferences"

c="$(make_consumer gatesabsent)"
echo "gate_fast make check" > "$c/.cerebro/project.conf"
status=0
out="$(run_preflight "$c" producer Cyclops 2>&1)" || status=$?
[[ $status -eq 2 && "$out" == *"Can’t start — choose your review settings first."* && "$out" == *"Set plan_review and impl_review, then start again."* ]] \
  || fail "missing preferences: expected refusal, got $status: $out"
printf 'gate_fast make check\nplan_review none\n' > "$c/.cerebro/project.conf"
status=0
out="$(run_preflight "$c" producer Cyclops 2>&1)" || status=$?
[[ $status -eq 2 ]] || fail "one missing preference: expected refusal: $out"
pass "missing review preferences refuse a builder"

c="$(make_consumer gatesbad)"
printf 'gate_fast make check\nnavigator_gates\nplan_review none\nimpl_review none\n' > "$c/.cerebro/project.conf"
before="$(cat "$c/.cerebro/project.conf")"
status=0
out="$(run_preflight "$c" producer Cyclops 2>&1)" || status=$?
[[ $status -eq 2 && "$out" == *"navigator_gates is no longer supported."* && "$out" == *"plan_review = none | epics | all"* && "$out" == *"critical_lines = …"* ]] \
  || fail "old setting: expected migration refusal: $out"
[[ "$(cat "$c/.cerebro/project.conf")" == "$before" ]] || fail "old setting: refusal changed settings"
pass "even an empty old setting is refused without editing it"

printf 'gate_fast make check\nnavigator_gates=plan\nplan_review none\nimpl_review none\n' > "$c/.cerebro/project.conf"
status=0
out="$(run_preflight "$c" producer Cyclops 2>&1)" || status=$?
[[ $status -eq 2 && "$out" == *"navigator_gates is no longer supported."* ]] \
  || fail "old setting written key=value: expected migration refusal: $out"
pass "an old setting written key=value is refused too"

# The navigator's fix, committed upstream while the shared checkout still carries the old
# setting, is what a builder launch reads: the refresh comes first.
c="$(make_consumer gatesfixed)"
printf 'gate_fast make check\nnavigator_gates merge\n' > "$c/.cerebro/project.conf"
git_q -C "$c" add .cerebro/project.conf && git_q -C "$c" commit -m old && git_q -C "$c" push origin HEAD
up="$work_dir/gatesfixed-up"
git_q -C "$up" pull --ff-only
printf 'gate_fast make check\nplan_review=none\nimpl_review = all\n' > "$up/.cerebro/project.conf"
git_q -C "$up" commit -am fixed && git_q -C "$up" push origin HEAD
run_preflight "$c" producer Cyclops || fail "fixed upstream: expected the refreshed settings to launch"
[[ "$(head_of "$c")" == "$(origin_head_of "$c")" ]] || fail "fixed upstream: checkout not refreshed"
pass "a migration committed upstream is read after the refresh, in either key=value spelling"

printf 'gate_fast make check\nplan_review typo\nimpl_review none\n' > "$c/.cerebro/project.conf"
status=0
out="$(run_preflight "$c" bugfixer Bishop 2>&1)" || status=$?
[[ $status -eq 2 && "$out" == *"plan_review"* ]] || fail "invalid preference: expected refusal: $out"
pass "a bugfixer is refused under an invalid review preference"

printf 'gate_fast make check\nplan_review none\nimpl_review critical\ncritical_lines many\n' > "$c/.cerebro/project.conf"
status=0
out="$(run_preflight "$c" producer Cyclops 2>&1)" || status=$?
[[ $status -eq 2 && "$out" == *"critical_lines"* ]] || fail "invalid line limit: expected refusal: $status $out"
printf 'gate_fast make check\nplan_review none\nimpl_review critical\ncritical_paths ^src/(\n' > "$c/.cerebro/project.conf"
status=0
out="$(run_preflight "$c" producer Cyclops 2>&1)" || status=$?
[[ $status -eq 2 && "$out" == *"critical_paths"* ]] || fail "invalid critical path: expected refusal: $status $out"
printf 'gate_fast make check\nplan_review none\nimpl_review critical\ncritical_paths ^src/\ncritical_lines 400\n' > "$c/.cerebro/project.conf"
run_preflight "$c" producer Cyclops || fail "valid critical settings: expected exit 0"
pass "invalid critical settings refuse a builder at launch, valid ones launch"

run_preflight "$c" ux Xavier || fail "invalid preferences, ux: expected exit 0"
pass "a UX agent is never checked against builder review preferences"

# --- a UX agent with no fast gate still launches ----------------------------------------------------
#
# A UX agent, a verifier or the orchestrator has no gate to run; refusing them would take the whole
# fleet down over a key that does not concern them.
c="$(make_consumer nogateplanner)"
run_preflight "$c" ux Xavier || fail "no gate, ux: expected exit 0"
pass "a UX agent with no fast gate still launches"

# --- a producer with a declared gate launches ---------------------------------------------------
c="$(make_consumer withgate)"
printf 'gate_fast make check\nplan_review none\nimpl_review none\n' > "$c/.cerebro/project.conf"
run_preflight "$c" producer Cyclops || fail "declared gate: expected exit 0"
pass "a producer whose project declares a gate launches"

# --- a declaration left at the retired .claude/ path is refused, before anything else (cb-epr) ----
#
# The declarations moved to `.cerebro/`. This is the earliest and friendliest place to catch a
# consumer that bumped the submodule past that move: it is also the ONLY place that can catch a
# stray `cerebro-traps.md`, which no script reads at all - a UX agent and a producer read it as
# prose, so a file left behind would simply go unread, in silence, for ever.
#
# It refuses even when the new file exists too: two copies of a declaration is exactly the ambiguity
# worth one `rm` before anything starts.
for pair in "cerebro-project.conf:project.conf" "cerebro-roster:roster.conf" "cerebro-traps.md:traps.md"; do
  old_name="${pair%%:*}"
  new_name="${pair#*:}"
  c="$(make_consumer "old-${new_name%%.*}")"
  echo "gate_fast make check" > "$c/.cerebro/project.conf"
  mkdir -p "$c/.claude"
  : > "$c/.claude/$old_name"
  set +e
  out="$(run_preflight "$c" producer Cyclops 2>&1)"
  status=$?
  set -e
  [[ $status -eq 2 ]] || fail "old path $old_name: expected exit 2, got $status"
  grep -q "mv .claude/$old_name .cerebro/$new_name" <<<"$out" \
    || fail "old path $old_name: expected the mv line naming both paths, got: $out"
  pass "a $old_name left at the retired .claude/ path is refused at launch"
done

# --- a submodule still at the retired .claude/cerebro mount is refused, with the move to make -------
c="$(consumer_with_submodule old-mount .claude/cerebro)"
set +e
out="$(PATH="$stub_dir:$PATH" bash "$c/.claude/cerebro/scripts/launch-preflight" ux Xavier claude 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "old mount: expected exit 2, got $status (output: $out)"
grep -qF "git mv .claude/cerebro .cerebro/cerebro" <<<"$out" \
  || fail "old mount: expected the git mv line, got: $out"
pass "a submodule at the retired .claude/cerebro mount is refused at launch"

# --- cerebro's own checkout, mounted in itself, launches (cb-i3l.1) -------------------------------
#
# The self-consumer is not a variant of make_consumer: there is no submodule under .claude, because
# the harness IS the checkout. What .cerebro/cerebro holds is a committed symlink back up to the
# repository root, and the whole point of this case is that a launcher run through that symlink
# reaches the end of the preflight - consumer-root answers, the role's agent file is found through
# the mount, and the sync writes links that resolve.
self_origin="$work_dir/self-origin.git"
self_consumer="$work_dir/self"
git init -q --bare -b main "$self_origin"
git init -q -b main "$work_dir/self-seed"
copy_cerebro_into "$work_dir/self-seed"
mkdir -p "$work_dir/self-seed/.claude"
mkdir -p "$work_dir/self-seed/.cerebro"
ln -s ".." "$work_dir/self-seed/.cerebro/cerebro"
git_q -C "$work_dir/self-seed" add -A
git_q -C "$work_dir/self-seed" commit -q -m "cerebro, mounted in itself"
git_q -C "$work_dir/self-seed" push -q "$self_origin" main
git clone -q "$self_origin" "$self_consumer"

run_preflight "$self_consumer" ux Xavier || fail "self-consumer: expected exit 0"
[[ -L "$self_consumer/.claude/agents/ux.md" ]] \
  || fail "self-consumer: expected .claude/agents/ux.md to be a link"
[[ -f "$self_consumer/.claude/agents/ux.md" ]] \
  || fail "self-consumer: the agent link does not resolve"
[[ -f "$self_consumer/.claude/skills/agree-experience/SKILL.md" ]] \
  || fail "self-consumer: the skill link does not resolve to a SKILL.md"
pass "cerebro mounted in its own checkout passes the preflight and gets working links"

# --- the tool is an argument, and the declaration decides nothing (cb-94y.2) ---------------------
#
# `.cerebro/agents.conf' decides which tool an agent starts on, per agent, and `scripts/launch'
# passes that word down. So the third argument is required, and a consumer declaring `agent_cli
# claude' still gets a copilot refusal when copilot is what this launch was told.
c="$(make_consumer told-tool)"
set +e
out="$(PATH="$stub_dir:$PATH" bash "$c/.cerebro/cerebro/scripts/launch-preflight" architect Forge 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "no tool: expected exit 2, got $status"
grep -q '^usage: launch-preflight <role> <name> <tool>$' <<<"$out" \
  || fail "no tool: expected the usage line naming <tool>, got: $out"
pass "launch-preflight refuses without a tool, naming it in its usage line"

# A PATH of its own, carrying `claude' and the ordinary tools but never `copilot' - the navigator's
# own machine may well have copilot installed, and a case that depended on that would pass here and
# fail on a runner, or the other way about.
nocopilot_dir="$(mktemp -d)"
cleanup_add "$nocopilot_dir"
ln -s "$stub_dir/claude" "$nocopilot_dir/claude"
for t in dirname bash grep tail mkdir date git jq sed awk cut; do
  [[ -x "$nocopilot_dir/$t" ]] || ln -s "$(command -v "$t")" "$nocopilot_dir/$t"
done
set +e
out="$(PATH="$nocopilot_dir" bash "$c/.cerebro/cerebro/scripts/launch-preflight" architect Forge copilot 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "told copilot: expected exit 2, got $status: $out"
grep -q 'copilot is not on PATH' <<<"$out" \
  || fail "told copilot: expected the copilot arm's refusal, got: $out"
pass "launch-preflight checks the tool it is told, not the one the project declares"

suite_passed
