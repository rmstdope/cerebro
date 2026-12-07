#!/usr/bin/env bash
#
# Proves the fleet's roster and launcher: `scripts/roster` is the one declaration of who is on the
# fleet and `scripts/launch` is the one place - and, since ah-qled.5.3, the only way - a session is
# started. Also proves every launched session stamps its session with a distinct bd actor identity, so
# a second implementer claiming an already-held bead fails instead of silently aliasing into the
# first (see ah-rnz).
#
# Every assertion runs against a fabricated consumer under `mktemp -d`, never the checkout this is
# run from: the suite used to read that machine's uncommitted `.cerebro/models.conf` and write
# symlinks into its `.claude/` (ah-dy4x). Nothing here should ever touch the enclosing tree.
#
# No framework: plain bash, set -euo pipefail, exit non-zero on the first failed assertion. Run from
# the submodule root:
#
#     bash tests/launchers.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# fail, pass, git_q, $work_dir and its cleanup trap - see tests/lib/consumer.sh.
source "$repo_root/tests/lib/consumer.sh"

# `arg_follows', `line_of', `line_of_fixed' and `arg_value' come from the library, along with the
# rule they exist for: a suite reads its text through a here-string, never by piping a variable
# into a reader that can exit before it has consumed all of it.

# The fake sessions the duplicate-refusal cases start, killed by the EXIT trap the library
# installs - it calls `suite_cleanup' first, before removing anything, so a failed assertion
# leaves none of them running (`fail' exits, so per-case cleanup would not run). Never a second
# `trap ... EXIT': bash keeps one per signal, and a later one would silently replace the library's.
strays=()

# The last launcher `run_launcher_at' started, named on stderr only when this suite DIES - a launcher
# that dies where no assertion wraps it takes the suite down with no `FAIL:' naming anything, and
# cb-azi's whole record of that was terminal scrollback.
#
# A FILE rather than a variable, because almost every launcher here is run inside `out="$(...)"' and
# a variable set in that subshell never reaches the shell whose EXIT trap has to read it. It lives
# under the library's own work directory, so it goes with everything else.
_last_launcher_file="$work_dir/last-launcher"

suite_cleanup() {
  if suite_died && [ -s "$_last_launcher_file" ]; then
    echo "launchers: the last launcher run before this suite died was: $(cat "$_last_launcher_file")" >&2
  fi
  local p
  for p in ${strays+"${strays[@]}"}; do kill "$p" 2>/dev/null || true; done
}

# A stub `claude` on PATH ahead of the real one, so a launcher's `exec claude ...` runs this instead
# of starting a real session. It prints the environment and args it was handed, which is exactly what
# these assertions need and nothing a real session would do.
stub_dir="$(mktemp -d)"
cleanup_add "$stub_dir"

cat > "$stub_dir/claude" <<'STUB'
#!/usr/bin/env bash
printf 'BEADS_ACTOR=%s\n' "${BEADS_ACTOR:-<unset>}"
printf 'CEREBRO_CONSUMER_ROOT=%s\n' "${CEREBRO_CONSUMER_ROOT:-<unset>}"
printf 'CEREBRO_CONSUMER_SHARED_ROOT=%s\n' "${CEREBRO_CONSUMER_SHARED_ROOT:-<unset>}"
printf 'CEREBRO_CONSUMER_MOUNT=%s\n' "${CEREBRO_CONSUMER_MOUNT:-<unset>}"
printf 'TS_RS_EXPORT_DIR=%s\n' "${TS_RS_EXPORT_DIR:-<unset>}"
printf 'CARGO_MANIFEST_DIR=%s\n' "${CARGO_MANIFEST_DIR:-<unset>}"
printf 'CARGO_HOME=%s\n' "${CARGO_HOME:-<unset>}"
printf 'RUSTUP_TOOLCHAIN=%s\n' "${RUSTUP_TOOLCHAIN:-<unset>}"
printf 'RUSTUP_TOOLCHAIN_SOURCE=%s\n' "${RUSTUP_TOOLCHAIN_SOURCE:-<unset>}"
printf 'CEREBRO_AGENT_NAME=%s\n' "${CEREBRO_AGENT_NAME:-<unset>}"
printf 'CEREBRO_SCRIPTS=%s\n' "${CEREBRO_SCRIPTS:-<unset>}"
printf 'CEREBRO_HOOK_SETTINGS=%s\n' "${CEREBRO_HOOK_SETTINGS:-<unset>}"
for a in "$@"; do
  printf 'ARG:%s\n' "$a"
done
STUB
chmod +x "$stub_dir/claude"

# --- the one consumer any assertion ever sees ---------------------------------------------------
#
# Every launcher case used to run `$repo_root/scripts/...` - the real submodule inside the real
# enclosing checkout - so the suite asserted against that machine's uncommitted
# `.cerebro/models.conf`, was red on the navigator's machine and green in CI, and *wrote symlinks
# into their `.claude/`* as a side effect of running (ah-dy4x). A throwaway consumer removes all
# three at once: no models.conf unless a case writes one, no dependence on where the suite is run
# from, and every write lands in a temp directory.
#
# `git init` matters: launch-preflight compares `git rev-parse --show-toplevel` against the consumer
# and skips its checks entirely when they differ, so a fixture that is not a working tree would make
# these cases silently assert nothing.
fixture_dir="$(consumer_new fixture --copy)"
fixture_scripts="$fixture_dir/.cerebro/cerebro/scripts"
# A consumer that runs implementers must declare a fast gate, or launch-preflight refuses them
# (ah-qled.7.1). The fixture declares one for the same reason a real consumer does: nothing here
# ever runs it - the stub `claude` is what these cases assert against - but without it every
# implementer case below would be refused before reaching the stub.
printf 'gate_fast make check\ngate_full make check-all\n' \
  > "$fixture_dir/.cerebro/project.conf"

run_launcher_at() {
  # Runs a launcher living at an arbitrary scripts directory, with the stub claude first on PATH and
  # never letting a real `claude` be found even if the stub exec somehow failed to intercept it.
  # `consumer-root` resolves from the launcher's own location, so the scripts directory is what
  # decides which consumer is written to - which is why this is the only way a launcher is run here.
  local scripts_dir="$1"
  local name="$2"
  shift 2
  # For `suite_cleanup' above.
  printf '%s\n' "$name $* (at $scripts_dir)" > "$_last_launcher_file"
  PATH="$stub_dir:$PATH" bash "$scripts_dir/$name" "$@"
}

run_launcher() {
  # Against the fabricated consumer, never the enclosing one. `run_launcher_at` already existed for
  # exactly this (ah-cuc); this makes it the only way in.
  run_launcher_at "$fixture_scripts" "$@"
}

# One launch, both streams: sets `status', `out' (stdout) and `err' (stderr). A case that asserts
# on the argv and on the sentence reads them from the same launch.
launch_split() {  # launch_split <scripts dir> <launch args...>
  local scripts_dir="$1"
  shift
  status=0
  out="$(run_launcher_at "$scripts_dir" launch "$@" 2>"$work_dir/launch-err")" || status=$?
  err="$(cat "$work_dir/launch-err")"
}

# --- roster ---

# The BUILT-IN table, read from a copy that sits inside no consumer. `$repo_root/scripts/roster`
# stopped being that copy when this checkout mounted itself (cb-i3l.1) and declared a fleet of its
# own (cb-i3l.3): it now answers with cerebro's OWN fleet, which is a fact about this repository
# rather than about the harness it ships. The cases below compare a consumer against the shipped
# table, so they have to hold the shipped table.
builtin_dir="$(mktemp -d)"
cleanup_add "$builtin_dir"
mkdir "$builtin_dir/scripts"
cp "$repo_root/role-policies.tsv" "$builtin_dir/"
cp "$repo_root/scripts/roster" "$repo_root/scripts/root-hints.sh" "$builtin_dir/scripts/"
roster_out="$("$builtin_dir/scripts/roster")"
row_count="$(printf '%s\n' "$roster_out" | grep -c .)"
[[ $row_count -ge 2 ]] || fail "roster: expected at least 2 rows, got $row_count"
pass "roster prints at least 2 rows"

while IFS=$'\t' read -r name role kind; do
  [[ -n "$name" && -n "$role" && -n "$kind" ]] || fail "roster: row missing a field: $name/$role/$kind"
  if [[ "$role" == "producer" ]]; then
    [[ "$kind" == "implementer" ]] || fail "roster: $name has role producer but kind $kind"
  else
    [[ "$kind" == "interactive" ]] || fail "roster: $name has role $role but kind $kind"
  fi
  agent="$(source "$repo_root/scripts/agent-definition.sh" && agent_definition_for "$role")"
  [[ -f "$repo_root/agents/$agent.md" ]] || fail "roster: agents/$agent.md missing for role $role"
done <<<"$roster_out"
pass "roster: every row is NAME/ROLE/KIND, KIND derived correctly, and agents/ROLE.md exists"

names_only="$(printf '%s\n' "$roster_out" | awk -F'\t' '{print $1}')"
[[ "$(printf '%s\n' "$names_only" | sort -u | wc -l | tr -d ' ')" == "$(printf '%s\n' "$names_only" | wc -l | tr -d ' ')" ]] \
  || fail "roster: names are not unique"
pass "roster: names are unique"

first_kind="$(awk -F'\t' 'NR==1 { print $3; exit }' <<<"$roster_out")"
last_kind="$(printf '%s\n' "$roster_out" | tail -1 | awk -F'\t' '{print $3}')"
[[ "$first_kind" == "interactive" ]] || fail "roster: first row is not interactive"
[[ "$last_kind" == "implementer" ]] || fail "roster: last row is not a producer"
pass "roster: interactive agents first, producers last"

implementers_out="$("$builtin_dir/scripts/roster" --implementers)"
expected_implementers="$(printf '%s\n' "$roster_out" | awk -F'\t' '$3 == "implementer" {print $1}')"
[[ "$implementers_out" == "$expected_implementers" ]] \
  || fail "roster --implementers: does not match the implementer-kind rows"
while IFS=$'\t' read -r name _ kind; do
  if [[ "$kind" != "implementer" ]]; then
    grep -qx "$name" <<<"$implementers_out" \
      && fail "roster --implementers: contains $name, whose kind is $kind"
  fi
done <<<"$roster_out"
pass "roster --implementers matches the implementer rows and excludes interactive names"

# --role exists for the one question a role with more than one agent raises: which of them is it?
role_out="$("$builtin_dir/scripts/roster" --role ux)"
expected_ux="$(printf '%s\n' "$roster_out" | awk -F'\t' '$2 == "ux" {print $1}')"
[[ "$role_out" == "$expected_ux" ]] \
  || fail "roster --role ux: got '$role_out', expected '$expected_ux'"
[[ -n "$role_out" ]] || fail "roster --role ux: no ux agent on the roster"
pass "roster --role ux lists the role holders in file order"

[[ -z "$("$builtin_dir/scripts/roster" --role nobody)" ]] \
  || fail "roster --role nobody: expected no output"
pass "roster --role of an unheld role prints nothing"

set +e
"$builtin_dir/scripts/roster" --role >/dev/null 2>&1
status=$?
set -e
[[ $status -eq 2 ]] || fail "roster --role with no role: expected exit 2, got $status"
pass "roster --role with no role exits 2"

first_name="$(awk -F'\t' 'NR==1 { print $1; exit }' <<<"$roster_out")"
entry_out="$("$builtin_dir/scripts/roster" --entry "$first_name")"
[[ "$entry_out" == "${roster_out%%$'\n'*}" ]] \
  || fail "roster --entry $first_name: does not match its row"
pass "roster --entry returns the matching row"

set +e
policy_out="$("$builtin_dir/scripts/roster" --policy producer)"
[[ "$policy_out" == "producer" ]] \
  || fail "roster --policy producer: got '$policy_out', expected producer"
pass "roster --policy returns the declared routing policy"

out="$("$builtin_dir/scripts/roster" --policy consumer-only-role 2>&1)"
status=$?
[[ $status -eq 2 ]] || fail "roster --policy consumer-only-role: expected exit 2, got $status"
grep -q "no routing policy" <<<"$out" \
  || fail "roster --policy consumer-only-role: expected a policy refusal, got: $out"
pass "roster refuses an undeclared routing policy"

out="$("$builtin_dir/scripts/roster" --entry Nobody 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "roster --entry Nobody: expected exit 2, got $status"
grep -q "not on the roster" <<<"$out" || fail "roster --entry Nobody: wrong message: $out"
pass "roster --entry Nobody exits 2 naming it not on the roster"

set +e
"$builtin_dir/scripts/roster" --bogus >/dev/null 2>&1
status=$?
set -e
[[ $status -eq 2 ]] || fail "roster --bogus: expected exit 2, got $status"
pass "roster --bogus exits 2"

# A failure roster did NOT plan for. Every refusal it anticipates prints a line and exits 2; anything
# else used to exit silently, and a caller could not tell "the fleet is short a name" from "I could
# not read the roster". `tests/launchers.sh` went red twice under the parallel gate on exactly that
# shape (docs/retrospectives/cb-u70.md, cb-azi.md), and both times the whole record of it was a
# parenthesis. This asserts the status carries a diagnosis with it.
if [ "$(id -u)" = 0 ]; then
  pass "roster on an unreadable declaration: skipped, running as root reads a chmod 000 file"
else
  unreadable_dir="$(consumer_new unreadable-roster --copy)"
  printf 'Ada\tplanner\n' > "$unreadable_dir/.cerebro/roster.conf"
  chmod 000 "$unreadable_dir/.cerebro/roster.conf"
  set +e
  out="$("$unreadable_dir/.cerebro/cerebro/scripts/roster" 2>&1)"
  status=$?
  set -e
  chmod 644 "$unreadable_dir/.cerebro/roster.conf"
  [[ $status -ne 0 ]] \
    || fail "roster on an unreadable declaration: expected a non-zero status, got 0: $out"
  [[ $status -ne 2 ]] \
    || fail "roster on an unreadable declaration: 2 is a refusal roster planned for, and this is not one: $out"
  grep -q "failed with status" <<<"$out" \
    || fail "roster on an unreadable declaration: no diagnosis, got: $out"
  grep -q "reading" <<<"$out" \
    || fail "roster on an unreadable declaration: the stage word says nothing, got: $out"
  grep -qF "$unreadable_dir/.cerebro/roster.conf" <<<"$out" \
    || fail "roster on an unreadable declaration: the stage should name the file, got: $out"
  pass "roster names its status and its stage when it fails for a reason it did not plan for"
fi

# The invariant `scripts/launch` is built on: when roster succeeds it says NOTHING on stderr, so
# `launch` can read its stderr into its own refusal without ever printing a row as if it were a
# diagnosis. It is true today by accident - every `echo ... >&2` is followed by an exit - and this is
# what stops it becoming untrue.
for mode_args in "" "--entry Xavier" "--implementers" "--role ux"; do
  set +e
  err="$("$builtin_dir/scripts/roster" $mode_args 2>&1 >/dev/null)"
  status=$?
  set -e
  [[ $status -eq 0 ]] \
    || fail "roster $mode_args: expected exit 0, got $status"
  [[ -z "$err" ]] \
    || fail "roster $mode_args: expected nothing on stderr, got: $err"
done
pass "roster prints nothing on stderr when it exits 0"

# --- a consumer declares its own fleet (ah-qled.5.1) --------------------------------------------
#
# `scripts/roster` is the one declaration of the fleet, but the X-Men in its `TABLE=` heredoc are
# cerebro's branding rather than any consumer's. A consumer that wants other names, more
# implementers, or a role cerebro does not ship writes them to a *tracked* file of its own -
# `<consumer>/.cerebro/roster.conf` - and roster reads that instead of the built-in table.
#
# Tracked, by a `.gitignore` negation inside the otherwise-ignored `.cerebro/` (cb-epr), beside
# `.cerebro/project.conf`: which agents exist is a fact every clone needs, and an ignored file would
# vanish on a fresh clone with the fleet silently reverting to the X-Men.
roster_consumer="$(consumer_new roster-consumer --copy)"
roster_at="$roster_consumer/.cerebro/cerebro/scripts/roster"
consumer_roster_file="$roster_consumer/.cerebro/roster.conf"

# With no file of its own, a consumer gets cerebro's own fleet, byte for byte.
[[ "$("$roster_at")" == "$roster_out" ]] \
  || fail "consumer roster: absent file should leave the built-in table alone"
pass "consumer roster: a missing consumer file falls back to the built-in table"

cat > "$consumer_roster_file" <<'ROSTER'
# a consumer's own fleet: comments and blank lines are ignored

Ada           ux
Grace         ux
Hopper        orchestrator

Turing        producer
Lovelace      producer
ROSTER

expected_rows="$(printf 'Ada\tux\tinteractive\nGrace\tux\tinteractive\nHopper\torchestrator\tinteractive\nTuring\tproducer\timplementer\nLovelace\tproducer\timplementer')"
[[ "$("$roster_at")" == "$expected_rows" ]] \
  || fail "consumer roster: expected the consumer's rows in file order, got: $("$roster_at")"
pass "consumer roster: replaces the built-in table, in file order, past comments and blanks"

# `--declares' asks whether the consumer's own file names a role; the built-in table never answers.
"$roster_at" --declares producer || fail "roster --declares: a role in the consumer file should exit 0"
st=0; "$roster_at" --declares qa || st=$?
[[ $st -eq 1 ]] || fail "roster --declares: a role the consumer file lacks should exit 1, got $st"
pass "roster --declares answers from the consumer's roster.conf"

# It replaces rather than merges: a name from the built-in table must not survive alongside it, or
# file order - which decides which implementer name Cerebro takes next - would be nobody's
# decision.
grep -q "Xavier" <<<"$("$roster_at")" && fail "consumer roster: the built-in table was merged in, not replaced"
pass "consumer roster: the built-in table is replaced, not merged"

# `--built-in' is the shipped table whatever the consumer declares: install derives a fresh fleet
# from it, and names what an existing roster.conf lacks against it (cb-6z49).
[[ "$("$roster_at" --built-in)" == "$roster_out" ]] \
  || fail "roster --built-in: expected the built-in table over a consumer file, got: $("$roster_at" --built-in)"
pass "roster --built-in prints the built-in table over a consumer roster.conf"

cp "$consumer_roster_file" "$work_dir/roster-consumer.keep"
printf 'Ada  ux  sometimes\n' > "$consumer_roster_file"
builtin_status=0
builtin_out="$("$roster_at" --built-in 2>"$work_dir/builtin-err")" || builtin_status=$?
[[ $builtin_status -eq 0 && "$builtin_out" == "$roster_out" && ! -s "$work_dir/builtin-err" ]] \
  || fail "roster --built-in: a malformed consumer file refused it (status $builtin_status): $(cat "$work_dir/builtin-err")"
cp "$work_dir/roster-consumer.keep" "$consumer_roster_file"
pass "roster --built-in is not refused by a malformed consumer roster.conf"

# Nor by the retired path: a consumer with only `.cerebro/cerebro-roster' is refused for every other
# mode, but install still needs the built-in table to write a fresh roster.conf over it.
oldpath_consumer="$(consumer_new roster-oldpath --copy)"
printf 'Ada  ux\n' > "$oldpath_consumer/.cerebro/cerebro-roster"
builtin_status=0
builtin_out="$("$oldpath_consumer/.cerebro/cerebro/scripts/roster" --built-in 2>"$work_dir/builtin-err")" || builtin_status=$?
[[ $builtin_status -eq 0 && "$builtin_out" == "$roster_out" ]] \
  || fail "roster --built-in: the retired cerebro-roster path refused it (status $builtin_status): $(cat "$work_dir/builtin-err")"
pass "roster --built-in is not refused by a retired cerebro-roster file"

[[ "$("$roster_at" --implementers)" == "$(printf 'Turing\nLovelace')" ]] \
  || fail "consumer roster --implementers: got $("$roster_at" --implementers)"
# The same rule the built-in table is held to, asserted against a fleet that shares no name with
# it: --implementers is exactly the implementer-kind rows and nothing else. This is the assertion
# ah-qled.5.3 exists for - it used to be a grep for the literal name Forge, which says nothing
# about any consumer's fleet.
while IFS=$'\t' read -r c_name _ c_kind; do
  if [[ "$c_kind" != "implementer" ]]; then
    grep -qx "$c_name" <<<"$("$roster_at" --implementers)" \
      && fail "consumer roster --implementers: contains $c_name, whose kind is $c_kind"
  fi
done <<<"$("$roster_at")"
[[ "$("$roster_at" --role ux)" == "$(printf 'Ada\nGrace')" ]] \
  || fail "consumer roster --role ux: got $("$roster_at" --role ux)"
[[ "$("$roster_at" --role ux | sed -n 1p)" == "Ada" ]] \
  || fail "consumer roster --role ux: file order not preserved"
[[ "$("$roster_at" --entry Grace)" == "$(printf 'Grace\tux\tinteractive')" ]] \
  || fail "consumer roster --entry Grace: got $("$roster_at" --entry Grace)"
set +e
"$roster_at" --entry Xavier >/dev/null 2>&1
status=$?
set -e
[[ $status -eq 2 ]] || fail "consumer roster --entry Xavier: expected exit 2, got $status"
pass "consumer roster: all four modes read it, and KIND is still derived"

# --- the optional third column: `autostart` (cb-0r6) --------------------------------------------
#
# A roster row may carry a third word, `autostart`, saying the fleet view starts that agent as it
# comes up. Omitted means no, so every roster written before this and the built-in table below are
# unaffected. Any OTHER third word - a typo of this one, most likely - refuses with exit 2 naming
# the file, the line and the word: a typo that read as "no" would be a fleet that quietly does not
# start, which is the failure the navigator chose against.
#
# The word is exposed through `--autostart` alone. The default output stays NAME<TAB>ROLE<TAB>KIND
# because `launch`, `agent-state` and `cerebro--parse-fleet` all assume exactly three fields.
cat > "$consumer_roster_file" <<'ROSTER'
Ada           ux        autostart
Grace         ux        standby
Hopper        reviewer       standby
Turing        producer    autostart
ROSTER
expected_rows="$(printf 'Ada\tux\tinteractive\nGrace\tux\tinteractive\nHopper\treviewer\tinteractive\nTuring\tproducer\timplementer')"
[[ "$("$roster_at")" == "$expected_rows" ]] \
  || fail "roster autostart: default output should still be three columns, got: $("$roster_at")"
pass "roster: the autostart column leaves the default three-column output alone"

[[ "$("$roster_at" --autostart)" == "$(printf 'Ada\nTuring')" ]] \
  || fail "roster --autostart: expected Ada and Turing in file order, got: $("$roster_at" --autostart)"
pass "roster --autostart lists the declared names, in file order"

# `standby` is the second third-column word (cb-98u): arm this agent, do not start it. It reads
# through its own mode for the same reason `autostart` does - the default output stays three
# columns - and the two words are mutually exclusive by the fourth-word refusal alone.
[[ "$("$roster_at" --standby)" == "$(printf 'Grace\nHopper')" ]] \
  || fail "roster --standby: expected Grace and Hopper in file order, got: $("$roster_at" --standby)"
pass "roster --standby lists the declared names, in file order"

[[ "$("$roster_at" --implementers)" == "Turing" ]] \
  || fail "roster --implementers with the column: got $("$roster_at" --implementers)"
[[ "$("$roster_at" --entry Ada)" == "$(printf 'Ada\tux\tinteractive')" ]] \
  || fail "roster --entry with the column: got $("$roster_at" --entry Ada)"
[[ "$("$roster_at" --role ux)" == "$(printf 'Ada\nGrace')" ]] \
  || fail "roster --role with the column: got $("$roster_at" --role ux)"
pass "roster: the other modes read a row that carries the word"

# The built-in table declares no autostart: a consumer that has not adopted the column sees nothing.
set +e
out="$("$builtin_dir/scripts/roster" --autostart)"
status=$?
set -e
[[ $status -eq 0 ]] || fail "built-in roster --autostart: expected exit 0, got $status"
[[ -z "$out" ]] || fail "built-in roster --autostart: expected nothing, got: $out"
pass "roster --autostart is silent, and exits 0, when no row declares it"

set +e
out="$("$builtin_dir/scripts/roster" --standby)"
status=$?
set -e
[[ $status -eq 0 ]] || fail "built-in roster --standby: expected exit 0, got $status"
[[ -z "$out" ]] || fail "built-in roster --standby: expected nothing, got: $out"
pass "roster --standby is silent, and exits 0, when no row declares it"

# The QA architect (cb-0n1n) is in the built-in fleet: one name, an interactive role.
[[ "$("$builtin_dir/scripts/roster" --role qa)" == "Sage" ]] \
  || fail "built-in roster --role qa: expected Sage, got: $("$builtin_dir/scripts/roster" --role qa 2>&1)"
[[ "$("$builtin_dir/scripts/roster" --entry Sage)" == "$(printf 'Sage\tqa\tinteractive')" ]] \
  || fail "built-in roster --entry Sage: got: $("$builtin_dir/scripts/roster" --entry Sage 2>&1)"
pass "the built-in fleet carries Sage, the qa role, as an interactive row"

# A third word that is not `autostart` refuses - and the refusal is the parser's, so every mode
# refuses, not only the one that reads the column. `exit` inside a `$( )` ends the subshell alone,
# which is what this asserts is propagated.
printf 'Ada  ux  autostrat\n' > "$consumer_roster_file"
for mode in "" "--autostart" "--standby" "--entry Ada" "--implementers"; do
  set +e
  # shellcheck disable=SC2086
  out="$("$roster_at" $mode 2>/dev/null)"
  status=$?
  # shellcheck disable=SC2086
  err="$("$roster_at" $mode 2>&1 >/dev/null)"
  set -e
  [[ $status -eq 2 ]] || fail "roster ${mode:-(bare)} with a bad third word: expected exit 2, got $status"
  [[ -z "$out" ]] || fail "roster ${mode:-(bare)} with a bad third word: expected nothing on stdout, got: $out"
  grep -q "autostrat" <<<"$err" \
    || fail "roster ${mode:-(bare)}: the refusal should name the word, got: $err"
  grep -q "line 1" <<<"$err" \
    || fail "roster ${mode:-(bare)}: the refusal should name the line, got: $err"
  grep -q "roster.conf" <<<"$err" \
    || fail "roster ${mode:-(bare)}: the refusal should name the file, got: $err"
  grep -q "standby" <<<"$err" \
    || fail "roster ${mode:-(bare)}: the refusal should name every accepted word, got: $err"
done
pass "roster: a third word that is neither autostart nor standby refuses, naming the file, line and word"

printf 'Ada  ux  autostart  extra\n' > "$consumer_roster_file"
set +e
out="$("$roster_at" 2>/dev/null)"
status=$?
err="$("$roster_at" 2>&1 >/dev/null)"
set -e
[[ $status -eq 2 ]] || fail "roster with a fourth word: expected exit 2, got $status"
[[ -z "$out" ]] || fail "roster with a fourth word: expected nothing on stdout, got: $out"
grep -q "one word too many" <<<"$err" \
  || fail "roster with a fourth word: expected the 'one word too many' line, got: $err"
pass "roster: a fourth word refuses"

# The two words are mutually exclusive, and need no rule of their own: `autostart standby` on one
# row is a fourth word, which already refuses.
printf 'Ada  ux  autostart  standby\n' > "$consumer_roster_file"
set +e
out="$("$roster_at" 2>/dev/null)"
status=$?
err="$("$roster_at" 2>&1 >/dev/null)"
set -e
[[ $status -eq 2 ]] || fail "roster with both words: expected exit 2, got $status"
[[ -z "$out" ]] || fail "roster with both words: expected nothing on stdout, got: $out"
grep -q "one word too many" <<<"$err" \
  || fail "roster with both words: expected the 'one word too many' line, got: $err"
pass "roster: autostart and standby on one row refuse as a fourth word"

# Retired workflow roles must fail while the roster is parsed, before the fleet view can schedule
# them through its generic builder paths.
for retired_role in build-design implementer bugfixer; do
  printf 'Ada  %s\n' "$retired_role" > "$consumer_roster_file"
  set +e
  err="$("$roster_at" 2>&1 >/dev/null)"
  status=$?
  set -e
  [[ $status -eq 2 ]] || fail "roster with retired $retired_role role: expected exit 2, got $status"
  grep -q "'$retired_role' is retired - replace it with producer" <<<"$err" \
    || fail "roster with retired $retired_role role: expected migration guidance, got: $err"
  grep -q "line 1" <<<"$err" \
    || fail "roster with retired $retired_role role: expected the refused line named, got: $err"
done
printf 'Ada  planner\n' > "$consumer_roster_file"
set +e
err="$("$roster_at" 2>&1 >/dev/null)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "roster with retired planner role: expected exit 2, got $status"
grep -q "'planner' is retired - replace it with ux" <<<"$err" \
  || fail "roster with retired planner role: expected migration guidance naming ux, got: $err"
rm -f "$consumer_roster_file"
pass "roster: retired build-design, implementer and bugfixer roles refuse with producer migration guidance (cb-ua6d.4)"
pass "roster: retired planner role refuses with ux migration guidance (cb-hu46)"

# `standby` on an implementer row arms it like any other (cb-1or.2): since cb-1or.1 the implementer
# trigger is a real condition - a planned, unclaimed bead - so the refusal that stood here guarded
# nothing. The word is accepted in every mode, and the default output stays three columns.
printf 'Ada  ux\nTuring  producer  standby\n' > "$consumer_roster_file"
[[ "$("$roster_at" --standby)" == "Turing" ]] \
  || fail "roster --standby: expected Turing, got: $("$roster_at" --standby)"
"$roster_at" >/dev/null 2>&1 || fail "roster: a standby implementer row should be accepted"
turing_row="$("$roster_at" | grep '^Turing')"
[[ "$turing_row" == "$(printf 'Turing\tproducer\timplementer')" ]] \
  || fail "roster: the standby word must not reach the KIND column, got: $turing_row"
[[ "$("$roster_at" --implementers)" == "Turing" ]] \
  || fail "roster --implementers: expected Turing, got: $("$roster_at" --implementers)"
pass "roster: standby on an implementer row arms it like any other"
rm -f "$consumer_roster_file"

# --- the name filters: the exit status is the contract, not a property of the last row ------------
#
# The loop body was `[[ "$kind" == "implementer" ]] && printf ...', whose status is the whole
# `while' loop's and so this script's - so a roster ending in an INTERACTIVE row printed exactly the
# right names and exited 1. Every caller got away with it only because the built-in table ends in
# implementers; `ux-buffer' reads it as a `for' word list, where a non-zero status is invisible,
# and the assignment form two hundred lines above would have aborted this suite.
#
# `--role', `--autostart' and `--standby' ask the same question of a different field and can grow
# the same defect independently - two of them did, separately, and were fixed separately. So all
# four are held to the one rule here, against one roster whose LAST row matches none of them while
# every mode still has something to print: a regression to "prints nothing, exits 0" fails too.
printf 'Turing  producer  autostart\nAda  ux  standby\nHopper  orchestrator\n' \
  > "$consumer_roster_file"

set +e
implementers_tail="$("$roster_at" --implementers)"
status=$?
set -e
[[ $status -eq 0 ]] \
  || fail "roster --implementers with a non-implementer row last: expected exit 0, got $status"
[[ "$implementers_tail" == "Turing" ]] \
  || fail "roster --implementers with a non-implementer row last: expected Turing, got: $implementers_tail"

set +e
role_tail="$("$roster_at" --role ux)"
status=$?
set -e
[[ $status -eq 0 ]] \
  || fail "roster --role with a non-ux row last: expected exit 0, got $status"
[[ "$role_tail" == "Ada" ]] \
  || fail "roster --role with a non-ux row last: expected Ada, got: $role_tail"

set +e
autostart_tail="$("$roster_at" --autostart)"
status=$?
set -e
[[ $status -eq 0 ]] \
  || fail "roster --autostart with a row carrying no third word last: expected exit 0, got $status"
[[ "$autostart_tail" == "Turing" ]] \
  || fail "roster --autostart with a row carrying no third word last: expected Turing, got: $autostart_tail"

set +e
standby_tail="$("$roster_at" --standby)"
status=$?
set -e
[[ $status -eq 0 ]] \
  || fail "roster --standby with a row carrying no third word last: expected exit 0, got $status"
[[ "$standby_tail" == "Ada" ]] \
  || fail "roster --standby with a row carrying no third word last: expected Ada, got: $standby_tail"

pass "roster: every name filter exits 0 when the last roster row does not match"
rm -f "$consumer_roster_file"

# An empty file says nothing, so the built-in table answers - and so does a file of nothing but
# comments, which has as much to say about the fleet as an absent one. Taking that at its word would
# leave the fleet empty everywhere, with the file looking like a fleet to whoever wrote it.
: > "$consumer_roster_file"
[[ "$("$roster_at")" == "$roster_out" ]] \
  || fail "consumer roster: an empty file should fall back to the built-in table"
printf '# a fleet I have not written yet\n\n' > "$consumer_roster_file"
[[ "$("$roster_at")" == "$roster_out" ]] \
  || fail "consumer roster: a comments-only file should fall back, got: $("$roster_at")"
rm -f "$consumer_roster_file"
pass "consumer roster: an empty or comments-only consumer file falls back to the built-in table"

# The dependency guarantee: `roster` must find the consumer by path arithmetic, never by calling
# `consumer-root`, which shells out to git. tests/launchers.sh already runs a launcher with a PATH
# of `dirname` and `bash` alone; roster has to survive the same.
bare_path_dir="$(mktemp -d)"
cleanup_add "$bare_path_dir"
ln -s "$(command -v dirname)" "$bare_path_dir/dirname"
ln -s "$(command -v bash)" "$bare_path_dir/bash"
out="$(PATH="$bare_path_dir" "$(command -v bash)" "$roster_at")"
[[ "$out" == "$roster_out" ]] || fail "roster under a narrowed PATH: got: $out"
printf 'Ada  ux\n' > "$consumer_roster_file"
out="$(PATH="$bare_path_dir" "$(command -v bash)" "$roster_at")"
[[ "$out" == "$(printf 'Ada\tux\tinteractive')" ]] \
  || fail "roster under a narrowed PATH with a consumer file: got: $out"
rm -f "$consumer_roster_file"
pass "roster reads the consumer file with PATH narrowed to dirname and bash - no git crept in"

# `--autostart` is the same parser and the same builtins, so it survives the narrowed PATH too.
printf 'Ada  ux  autostart\n' > "$consumer_roster_file"
out="$(PATH="$bare_path_dir" "$(command -v bash)" "$roster_at" --autostart)"
[[ "$out" == "Ada" ]] || fail "roster --autostart under a narrowed PATH: got: $out"
rm -f "$consumer_roster_file"
pass "roster --autostart needs nothing but bash"

printf 'Ada  ux  standby\n' > "$consumer_roster_file"
out="$(PATH="$bare_path_dir" "$(command -v bash)" "$roster_at" --standby)"
[[ "$out" == "Ada" ]] || fail "roster --standby under a narrowed PATH: got: $out"
rm -f "$consumer_roster_file"
pass "roster --standby needs nothing but bash"

# --- a roster left at the retired .claude/ path refuses, loudly (cb-epr) ------------------------
#
# The declarations moved to `.cerebro/'. A consumer that bumps the submodule past that move and
# still has its fleet at `.cerebro/cerebro-roster' must NOT silently fall back to the built-in table:
# absence is the documented "run the X-Men" signal, and a stale path would borrow it - nineteen
# names, most of which the project does not run, with nothing said anywhere.
printf 'Ada  ux\n' > "$roster_consumer/.cerebro/cerebro-roster"
set +e
out="$("$roster_at" 2>/dev/null)"
status=$?
err="$("$roster_at" 2>&1 >/dev/null)"
set -e
[[ $status -eq 2 ]] || fail "roster at the old path: expected exit 2, got $status"
[[ -z "$out" ]] || fail "roster at the old path: expected nothing on stdout, got: $out"
grep -q "mv .cerebro/cerebro-roster .cerebro/roster.conf" <<<"$err" \
  || fail "roster at the old path: expected the mv line on stderr, got: $err"
pass "a roster left at the retired .claude/ path refuses instead of falling back"

# And it refuses under the narrowed PATH too - the refusal is `[[ -f ]]' and nothing else, so the
# dirname-and-bash guarantee above survives it.
set +e
PATH="$bare_path_dir" "$(command -v bash)" "$roster_at" >/dev/null 2>&1
status=$?
set -e
[[ $status -eq 2 ]] || fail "roster at the old path under a narrowed PATH: expected exit 2, got $status"
pass "the old-path refusal needs no external command"

# The new path wins outright when both exist: only the absence of the new one is a migration error.
printf 'Turing  producer\n' > "$consumer_roster_file"
[[ "$("$roster_at")" == "$(printf 'Turing\tproducer\timplementer')" ]] \
  || fail "roster with both paths: expected the new one to win, got: $("$roster_at")"
rm -f "$roster_consumer/.cerebro/cerebro-roster" "$consumer_roster_file"
pass "roster: the new path wins when both exist"

# --- a consumer roster at a mount other than .cerebro/cerebro (ah-ohc2) ---------------------------
#
# `roster' finds a consumer's file by path arithmetic (`../../../.cerebro/roster.conf'), which answers only
# for the standard mount. A consumer that vendors cerebro as a submodule elsewhere gets its own
# roster too, from a SECOND candidate: `<superproject>/.cerebro/roster.conf', tried only when git
# is on PATH and skipped silently when it is not - which is what keeps the narrowed-PATH guarantee
# above true. Candidate order matters: the arithmetic first, so the standard mount never needs git.
alt_consumer="$(consumer_with_submodule alt vendor/cerebro)"
alt_roster_at="$alt_consumer/vendor/cerebro/scripts/roster"

[[ "$("$alt_roster_at")" == "$roster_out" ]] \
  || fail "alternative mount with no consumer file: expected the built-in table"
mkdir -p "$alt_consumer/.cerebro"
printf 'Ada  ux\nTuring  producer\n' > "$alt_consumer/.cerebro/roster.conf"
[[ "$("$alt_roster_at")" == "$(printf 'Ada\tux\tinteractive\nTuring\tproducer\timplementer')" ]] \
  || fail "alternative mount: expected the consumer's roster, got: $("$alt_roster_at")"
pass "roster finds a consumer file from a submodule mounted at vendor/cerebro"

# --- a consumer-only role launches, and a role with no file anywhere is refused by its right name -
mkdir -p "$roster_consumer/.claude/agents"
cat > "$roster_consumer/.claude/agents/archivist.md" <<'AGENT'
---
model: sonnet
---
The consumer's own role, shipped by nobody but this repository.
AGENT
cat > "$consumer_roster_file" <<'ROSTER'
Ada           archivist      autostart
Turing        producer
ROSTER
out="$(run_launcher_at "$roster_consumer/.cerebro/cerebro/scripts" launch Ada)"
arg_follows "$out" '^ARG:--agent$' '^ARG:archivist$' \
  || fail "launch Ada (consumer-only role): expected --agent archivist, got: $out"
# The consumer's own agent file carries `model: sonnet' and it is NOT read: since cb-94y.2
# `.cerebro/agents.conf' is the only place a model comes from, and this consumer writes none.
grep -q '^ARG:--model$' <<<"$out" \
  && fail "launch Ada (consumer-only role): the agent file's frontmatter must not be read, got: $out"
pass "a consumer-only role resolves its agent file from the consumer and launches"

cat > "$consumer_roster_file" <<'ROSTER'
Ada           archivist
Grace         librarian
ROSTER
set +e
out="$(run_launcher_at "$roster_consumer/.cerebro/cerebro/scripts" launch Grace 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "launch Grace (no agent file anywhere): expected exit 2, got $status"
grep -q "librarian" <<<"$out" \
  || fail "launch Grace: the message should name the role, got: $out"
grep -q "roster.conf" <<<"$out" \
  || fail "launch Grace: the message should name the consumer roster as the cause, got: $out"
grep -q "the submodule is behind" <<<"$out" \
  && fail "launch Grace: a consumer-declared role is not a stale submodule, got: $out"
pass "a consumer-declared role with no agent file anywhere is refused by its right cause"
rm -rf "$bare_path_dir"

# --- launch, generically over one roster row per role ---
#
# `launch' branches on role and kind, never on a name, so a role's first row stands for the rest.
# BEADS_ACTOR is what makes a second claim on a held bead fail instead of aliasing into the first
# (ah-rnz).

role_rows="$(awk -F'\t' '!seen[$2]++' <<<"$roster_out")"
while IFS=$'\t' read -r name role kind; do
  # Without the hook variables, so the assertions below see what `launch' exported and not what a
  # fleet session running this suite inherited.
  out="$(unset CEREBRO_AGENT_NAME CEREBRO_SCRIPTS CEREBRO_HOOK_SETTINGS; run_launcher launch "$name")"
  grep -q "^BEADS_ACTOR=${name}\$" <<<"$out" || fail "launch $name: expected BEADS_ACTOR=$name, got: $out"
  arg_follows "$out" '^ARG:--agent$' "^ARG:${role}\$" || fail "launch $name: expected --agent $role, got: $out"
  arg_follows "$out" '^ARG:--name$' "^ARG:${name}\$" || fail "launch $name: expected --name $name, got: $out"
  arg_follows "$out" '^ARG:--remote-control$' "^ARG:${name}\$" || fail "launch $name: expected --remote-control $name, got: $out"

  # No --model and no --effort: the fixture consumer declares no agents.conf, and since cb-94y.2
  # that file is the only place either comes from.
  grep -q '^ARG:--model$' <<<"$out" \
    && fail "launch $name: no agents.conf, so no --model should be passed: $out"
  grep -q '^ARG:--effort$' <<<"$out" \
    && fail "launch $name: no agents.conf, so no --effort should be passed: $out"

  grep -q '^ARG:--permission-mode$' <<<"$out" || fail "launch $name: missing --permission-mode"
  arg_follows "$out" '^ARG:--permission-mode$' '^ARG:auto$' || fail "launch $name: expected auto"

  # The marker sentence, which since cb-d59.3 opens the PROMPT rather than riding on a flag:
  # scripts/agent-alive and cerebro--session-args-p cut both their needles from it, so no
  # provider's flag spelling is evidence any more - and the prompt is the one argv slot every
  # agent CLI accepts.
  marker_line="This session is $name of the cerebro fleet rooted at "
  prompt="$(sed -n "/^ARG:${marker_line}/,\$p" <<<"$out")"
  [[ -n "$prompt" ]] \
    || fail "launch $name: the prompt does not carry the marker, so the fleet view cannot prove the session"
  grep -qF "${fixture_dir%/}/" <<<"$prompt" \
    || fail "launch $name: the marker names no path under the consumer, got: $out"
  grep -q '^ARG:--append-system-prompt$' <<<"$out" \
    && fail "launch $name: --append-system-prompt is still passed"

  # The prompt is the last ARG: the marker, a blank line, then the instruction. It is read from
  # the marker line onwards rather than by counting lines from the end.
  grep -q "$name" <<<"$prompt" || fail "launch $name: prompt does not name $name"
  grep -q "$role" <<<"$prompt" || fail "launch $name: prompt does not name $role"
  grep -q "fill the buffer" <<<"$prompt" && fail "launch $name: prompt still has the old per-role drift"

  # The state hooks (cb-3vkn): `launch' sources agent-hooks-env and passes its settings file, or the
  # hooks silently do nothing and no row ever reads `asking' during a question. The settings file's
  # commands run "$CEREBRO_SCRIPTS/agent-asking" and "$CEREBRO_SCRIPTS/agent-turn" for the state
  # file named by CEREBRO_AGENT_NAME, so all three halves are held here: the flag, the file it
  # names, and the two variables the hook subprocess inherits. Paths compare physically: a macOS
  # temp directory resolves through /private.
  arg_follows "$out" '^ARG:--settings$' '^ARG:/' \
    || fail "launch $name: expected --settings <absolute path>, got: $out"
  settings_arg="$(awk '/^ARG:--settings$/ { getline; sub(/^ARG:/, ""); print; exit }' <<<"$out")"
  [[ -f "$settings_arg" ]] || fail "launch $name: --settings names no file: $settings_arg"
  [[ "$(cd -P "$(dirname "$settings_arg")" && pwd)/$(basename "$settings_arg")" \
      == "$(cd -P "$fixture_dir/.cerebro/cerebro/hooks" && pwd)/session-state.settings.json" ]] \
    || fail "launch $name: --settings should name the consumer's hooks/session-state.settings.json, got: $settings_arg"
  grep -qxF "CEREBRO_HOOK_SETTINGS=$settings_arg" <<<"$out" \
    || fail "launch $name: CEREBRO_HOOK_SETTINGS should be exported as the --settings file, got: $out"
  grep -qx "CEREBRO_AGENT_NAME=${name}" <<<"$out" \
    || fail "launch $name: the hooks need CEREBRO_AGENT_NAME=$name, got: $out"
  hook_scripts="$(sed -n 's/^CEREBRO_SCRIPTS=//p' <<<"$out")"
  [[ -d "$hook_scripts" && "$(cd -P "$hook_scripts" && pwd)" == "$(cd -P "$fixture_scripts" && pwd)" ]] \
    || fail "launch $name: the hooks need CEREBRO_SCRIPTS=<the consumer's scripts>, got: $hook_scripts"
  [[ -x "$hook_scripts/agent-asking" && -x "$hook_scripts/agent-turn" ]] \
    || fail "launch $name: CEREBRO_SCRIPTS holds no runnable agent-asking/agent-turn: $hook_scripts"
done <<<"$role_rows"
pass "launch: every role reaches the stub with the right actor, agent, name, remote-control name, model, effort, and the state hooks wired"

# --- launch overrides ---

# The override model is deliberately not the declared one: the assertion is that the caller's
# --model lands *after* the launcher's and so wins, which says nothing if both are the same word.
#
# The declared one comes from `.cerebro/agents.conf', which since cb-94y.2 is the ONLY place a model
# is declared - the agent files stopped carrying `model:'/`effort:' frontmatter when the fleet moved
# to GitHub Copilot, where those words mean nothing. The file is written for this case and removed
# again, because every other case against this fixture asserts what a consumer with none does.
printf 'ux tool=claude model=opus\n' > "$fixture_dir/.cerebro/agents.conf"
out="$(run_launcher launch Xavier --model sonnet --remote-control Elsewhere)"
rm -f "$fixture_dir/.cerebro/agents.conf"
before_sonnet="$(line_of "$out" '^ARG:sonnet$' || true)"
before_declared="$(line_of "$out" '^ARG:opus$' || true)"
[[ -n "$before_declared" && -n "$before_sonnet" && $before_declared -lt $before_sonnet ]] \
  || fail "launch Xavier --model sonnet: expected opus before sonnet in ARG list, got: $out"
total_lines="$(echo "$out" | wc -l | tr -d ' ')"
[[ $before_sonnet -lt $total_lines ]] \
  || fail "launch Xavier --model sonnet: sonnet should come before the prompt"
pass "launch Xavier --model sonnet: opus (declared) before sonnet (override) before the prompt"

# --- launch overrides: a caller's own --remote-control comes after the launcher's ---
first="$(line_of "$out" '^ARG:--remote-control$')"
second="$(echo "$out" | grep -n '^ARG:--remote-control$' | tail -1 | cut -d: -f1)"
[[ -n "$first" && -n "$second" && $first -lt $second ]] \
  || fail "launch Xavier --remote-control Elsewhere: expected the launcher's flag before the caller's, got: $out"
[[ "$(sed -n "$((second+1))p" <<<"$out")" == "ARG:Elsewhere" ]] \
  || fail "launch Xavier --remote-control Elsewhere: caller's name should follow its flag, got: $out"
pass "launch Xavier --remote-control Elsewhere: launcher's Xavier before the caller's Elsewhere"

# --- launch spelling ---

set +e
out="$(run_launcher launch storm 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "launch storm: expected exit 2, got $status: $out"
grep -q "Storm" <<<"$out" || fail "launch storm: expected the message to name Storm, got: $out"
grep -q '^BEADS_ACTOR=' <<<"$out" && fail "launch storm: should never have reached the stub"
pass "launch storm exits 2, names Storm, never reaches the stub"

set +e
out="$(run_launcher launch Nobody 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "launch Nobody: expected exit 2, got $status: $out"
grep -q "not on the roster" <<<"$out" || fail "launch Nobody: wrong message, got: $out"
# ...and the roster's own names, so the reader learns what they may type without opening a file.
# This is also the whole answer for a name the fleet has *retired*: a renamed agent gets no courtesy
# redirect, because the roster is the one answer to who exists (ah-qled.5.3).
while IFS=$'\t' read -r roster_name _ _; do
  grep -qx "$roster_name" <<<"$out" \
    || fail "launch Nobody: the refusal should list the roster name $roster_name, got: $out"
done <<<"$roster_out"
grep -q '^BEADS_ACTOR=' <<<"$out" && fail "launch Nobody: should never have reached the stub"
# The listing-failed line further down appears ONLY when the listing failed.
grep -q "the roster listing failed" <<<"$out" \
  && fail "launch Nobody on a healthy roster: should say nothing about the listing, got: $out"
pass "launch Nobody exits 2, names it not on the roster, lists every roster name, never reaches the stub"

# --- a refusal's exit status survives a failing roster ---------------------------------------------
#
# `roster' writes its rows and THEN fails, which is the shape that was seen once under the parallel
# gate. The refusal looks perfect - right message, complete listing - and only the status is wrong,
# so it read as flakiness and cost a full gate run before anyone looked at it. Under
# `set -euo pipefail' the advisory `names >&2' ended `launch' at that line and its `exit 2' never
# ran.
broken_dir="$(consumer_new broken-roster --copy)"
broken_scripts="$broken_dir/.cerebro/cerebro/scripts"
cat > "$broken_scripts/roster" <<'BROKEN'
#!/usr/bin/env bash
printf 'Xavier\tux\tinteractive\n'
printf 'Cyclops\timplementer\timplementer\n'
echo "roster: failed with status 1 while pretending to be broken" >&2
exit 1
BROKEN
chmod +x "$broken_scripts/roster"

set +e
out="$(run_launcher_at "$broken_scripts" launch Nobody 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] \
  || fail "launch Nobody with a roster that cannot answer: expected exit 2, got $status: $out"
grep -q "could not read the roster" <<<"$out" \
  || fail "launch Nobody with a roster that cannot answer: it should refuse, got: $out"
grep -q "pretending to be broken" <<<"$out" \
  || fail "launch Nobody with a roster that cannot answer: roster's own reason should be reproduced, got: $out"
grep -q "is not on the roster" <<<"$out" \
  && fail "launch Nobody with a roster that cannot answer: guessing the name is absent is the defect being removed, got: $out"
grep -q '^BEADS_ACTOR=' <<<"$out" \
  && fail "launch Nobody with a roster that cannot answer: the session should never have started, got: $out"
pass "launch refuses, and reproduces what roster said, when the roster cannot answer"

set +e
out="$(run_launcher_at "$broken_scripts" launch 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] \
  || fail "launch (no argument) with a failing roster: expected exit 2, got $status: $out"
grep -q "the roster listing failed with status 1" <<<"$out" \
  || fail "launch (no argument) with a failing roster: the listing failure should be said, got: $out"
pass "launch with no argument keeps exit 2 when the roster listing fails, and says the status"

set +e
out="$(run_launcher launch 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "launch (no argument): expected exit 2, got $status: $out"
pass "launch with no argument exits 2"

# --- no launcher shim survives -------------------------------------------------------------------
#
# `launch <Name>` is the only way a session is started. The seven `run-*` shims existed "because the
# docs and the navigator's fingers know them" - and the docs had drifted off them a rename ago
# (CLAUDE.md still named a shim for the architect's retired name, gone since that rename). The fleet
# view has called `launch` directly since ah-qled.5.1, so nothing but a hand-typed command was left.
shim_found="$(find "$repo_root/scripts" -maxdepth 1 -name 'run-*' -print)"
[[ -z "$shim_found" ]] || fail "scripts/: a run-* shim survives: $shim_found"
pass "no run-* launcher shim survives; launch <Name> is the only entry point"

# --- a launcher syncs the consumer repo's links before starting a session (ah-cuc) ---
#
# A consumer of its own, deliberately: this case asserts a link that did *not* exist beforehand, and
# the cases below it write `.cerebro/models.conf`, which the fixture above must never have. Two temp
# directories is the test being honest, not duplication - what had to go is the *enclosing* checkout.
consumer_dir="$(consumer_new own-consumer --copy)"
# A gate, for the same reason the fixture above declares one: the implementer cases below would
# otherwise be refused at launch (ah-qled.7.1).
printf 'gate_fast make check\n' > "$consumer_dir/.cerebro/project.conf"

out="$(run_launcher_at "$consumer_dir/.cerebro/cerebro/scripts" launch Forge)"
grep -q '^ARG:--agent$' <<<"$out" || fail "launch Forge (consumer): stub was not reached: $out"
[[ -L "$consumer_dir/.claude/agents/architect.md" ]] \
  || fail "launch Forge (consumer): expected .claude/agents/architect.md to be linked"
[[ "$(readlink "$consumer_dir/.claude/agents/architect.md")" == "../../.cerebro/cerebro/agents/architect.md" ]] \
  || fail "launch Forge (consumer): expected a relative link to ../../.cerebro/cerebro/agents/architect.md"
pass "launch Forge links the consumer's agents before starting the session"

# --- .cerebro/agents.conf: which tool, which model, how hard it thinks (cb-94y.2) ---
#
# The declaration lives in the consumer, not here, so a fabricated consumer is the only place these
# can run. `scripts/agents-conf' parses the file and decides which line wins, which tests/agents-conf.sh
# proves; these cases are what `launch' DOES with its answer - the flags passed on, and the sentence
# said out loud.
agents_conf() {
  mkdir -p "$consumer_dir/.cerebro"
  printf '%s\n' "$@" > "$consumer_dir/.cerebro/agents.conf"
}
no_agents_conf() { rm -f "$consumer_dir/.cerebro/agents.conf"; }
# flags_case <name> <model> <effort> <sentence>: one launch against the file as it stands. An empty
# model or effort means the flag must be absent altogether.
flags_case() {
  local flag want
  launch_split "$consumer_dir/.cerebro/cerebro/scripts" "$1"
  [[ $status -eq 0 ]] || fail "agents.conf ($1): expected exit 0, got $status: $err"
  for flag in model effort; do
    if [[ "$flag" == model ]]; then want="$2"; else want="$3"; fi
    if [[ -z "$want" ]]; then
      grep -q "^ARG:--${flag}\$" <<<"$out" && fail "agents.conf ($1): expected no --$flag, got: $out"
    else
      [[ "$(arg_value "$out" "--$flag")" == "$want" ]] \
        || fail "agents.conf ($1): expected --$flag $want, got: $out"
    fi
  done
  grep -qF "$4" <<<"$err" || fail "agents.conf ($1): expected '$4', got: $err"
}

agents_conf "Beast tool=claude model=fable effort=high"
flags_case Beast fable high 'launch: agents.conf ("Beast") -> claude, fable at high effort'
pass "agents.conf: a line starts its agent on the tool, model and effort it names"

# A role line: `launch' hands agents-conf the role as well as the name.
agents_conf "ux tool=claude model=opus"
flags_case Xavier opus "" 'launch: agents.conf ("ux") -> claude, opus'
pass "agents.conf: a line with a model and no effort passes --model alone, naming the line used"

# A line that leaves model= out: the tool picks, and the sentence says so. The apostrophe in
# "claude's own model and effort" is the bash-3.2 trap scripts/launch records - it may not be built
# inside a ${x:-word} expansion.
agents_conf "Psylocke tool=claude"
flags_case Psylocke "" "" \
  "launch: agents.conf (\"Psylocke\") -> claude, claude's own model and effort"
pass "agents.conf: a line with no model= passes no --model and says the tool picks"

# A line naming an effort but no model: the sentence and the argv must agree. It is also where a
# collapsing `read' shows up: `hit<TAB>key<TAB>tool<TAB><TAB>high' has an EMPTY model field, and tab
# is IFS whitespace, so a plain `IFS=$'\t' read -r' folds the two tabs into one and puts the effort
# in the model's variable.
agents_conf "Psylocke tool=claude effort=high"
flags_case Psylocke "" high \
  "launch: agents.conf (\"Psylocke\") -> claude, claude's own model at high effort"
pass "agents.conf: a line with an effort and no model says so, and passes the effort it named"

# --- the two ways nothing matches ---
no_agents_conf
flags_case Xavier "" "" 'launch: no agents.conf - claude picks its own model and effort'
pass "with no agents.conf a launch passes no --model and no --effort, and says so"

agents_conf "Wolverine tool=claude model=fable"
flags_case Xavier "" "" \
  'launch: agents.conf names no line for Xavier - claude picks its own model and effort'
pass "a file that names the agent nowhere passes no flags, and names the agent it found nothing for"

# --- a refused line stops the launch ---
#
# Nothing ever runs on a setting nobody wrote: the stub must never be reached. The sentence is
# `scripts/agents-conf's and is passed through unchanged; `launch-refused' says it with its own
# `cerebro: ' prefix and records it, which is how it reaches the fleet row (cb-ccl).
agents_conf "Beast tool=copilo model=fable"
launch_split "$consumer_dir/.cerebro/cerebro/scripts" Beast
[[ $status -eq 2 ]] || fail "agents.conf refusal: expected exit 2, got $status: $err"
grep -qF 'agents.conf ("Beast"): tool=copilo is not a tool I know. Try: claude, copilot.' <<<"$err" \
  || fail "agents.conf refusal: expected agents-conf's sentence, got: $err"
grep -q '^ARG:--agent$' <<<"$out" && fail "agents.conf refusal: the stub must never be reached: $out"
errors="$consumer_dir/.cerebro/state/errors.jsonl"
[[ -f "$errors" ]] || fail "agents.conf refusal: expected a line in $errors"
grep -qF 'is not a tool I know' "$errors" \
  || fail "agents.conf refusal: expected the sentence in errors.jsonl, got: $(cat "$errors")"
pass "a refused line refuses the launch, records it, and never reaches the stub"

# --- an unusable answer refuses, and never starts a session on settings nobody wrote ---
#
# Any answer that is not a well-formed hit, miss or refusal - a fork failure, a crash, a future
# usage error - must stop the launch. Read as a miss it would start the session on the default tool
# with no model while claiming the file names no line for this agent, which is a sentence about a
# file nobody managed to read.
broken_conf_consumer="$(consumer_new broken-agents-conf --copy)"
printf 'gate_fast make check\n' > "$broken_conf_consumer/.cerebro/project.conf"
printf 'default tool=copilot\n' > "$broken_conf_consumer/.cerebro/agents.conf"
cat > "$broken_conf_consumer/.cerebro/cerebro/scripts/agents-conf" <<'BROKEN'
#!/usr/bin/env bash
echo "agents-conf: something went wrong" >&2
exit 1
BROKEN
chmod +x "$broken_conf_consumer/.cerebro/cerebro/scripts/agents-conf"
launch_split "$broken_conf_consumer/.cerebro/cerebro/scripts" Xavier
[[ $status -eq 2 ]] || fail "unusable agents-conf: expected exit 2, got $status: $err"
grep -q '^ARG:--agent$' <<<"$out" \
  && fail "unusable agents-conf: the stub must never be reached: $out"
grep -q 'agents.conf could not be read' <<<"$err" \
  || fail "unusable agents-conf: expected a refusal naming the file, got: $err"
grep -q 'names no line for' <<<"$err" \
  && fail "unusable agents-conf: must not claim the file names no line, got: $err"
[[ -f "$broken_conf_consumer/.cerebro/state/errors.jsonl" ]] \
  || fail "unusable agents-conf: expected the refusal in the fixture's errors.jsonl"
pass "an unusable agents-conf answer refuses the launch rather than starting on a default"

# --- the old file is inert ---
#
# `.cerebro/models.conf' and `project.conf's `agent_cli' decide nothing on this path any more, and
# nothing is said about either.
agents_conf "ux tool=claude model=opus"
printf 'ux fable\n' > "$consumer_dir/.cerebro/models.conf"
flags_case Xavier opus "" 'launch: agents.conf ("ux") -> claude, opus'
grep -q 'models.conf' <<<"$err" \
  && fail "models.conf inert: nothing should be said about it, got: $err"
pass "a leftover models.conf is not read, and nothing is said about it"
rm -f "$consumer_dir/.cerebro/models.conf"

no_agents_conf
# --- a sync failure aborts the launch: the stub is never reached ---
# The first run above already symlinked .claude/skills/produce-bead; remove that link before
# replacing it with a real directory, or `mkdir -p` on an existing symlink-to-directory is a
# silent no-op and never creates the blocking condition this assertion needs.
rm -f "$consumer_dir/.claude/skills/produce-bead"
mkdir -p "$consumer_dir/.claude/skills/produce-bead"   # a real directory, not a symlink — the sync refuses
set +e
out="$(run_launcher_at "$consumer_dir/.cerebro/cerebro/scripts" launch Forge 2>&1)"
status=$?
set -e
[[ $status -ne 0 ]] || fail "launch Forge (consumer, blocked sync): expected a non-zero exit"
grep -q "Refusing to link over the directory" <<<"$out" \
  || fail "launch Forge (consumer, blocked sync): expected the sync's own refusal message, got: $out"
grep -q '^ARG:--agent$' <<<"$out" \
  && fail "launch Forge (consumer, blocked sync): should never have reached the stub"
pass "a blocked sync aborts the launch before the stub is reached"

# --- the launch path needs no external command but dirname (ah-bri) ---
# A PATH of only `dirname` and `bash`: everything `launch` runs before launch-preflight's own
# `claude` check has to manage with builtins, and the refusal there is the proof it got that far.
# Several scripts' headers name this case as what holds them to it. It also means this cannot pass
# on a machine that happens to have `claude` installed under /usr/bin or /bin.
no_claude_dir="$(mktemp -d)"
cleanup_add "$no_claude_dir"
ln -s "$(command -v dirname)" "$no_claude_dir/dirname"
# launch-preflight is exec'd directly (its own `#!/usr/bin/env bash' shebang), so `env'
# needs to find `bash' under this PATH too, not only the shell invoking launch below.
ln -s "$(command -v bash)" "$no_claude_dir/bash"
set +e
out="$(PATH="$no_claude_dir" "$(command -v bash)" "$fixture_scripts/launch" Forge 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "launch Forge (claude missing): expected exit 2, got $status"
grep -q "claude is not on PATH" <<<"$out" \
  || fail "launch Forge (claude missing): expected the message to name claude is not on PATH, got: $out"
pass "the launch path reaches preflight's claude refusal on a PATH of dirname and bash alone"

# --- submodule behind: the role's agent file never arrived, refused before any sync (ah-bri) ---
#
# Its own consumer again: this one has an agent file removed from its copy of the submodule, so it
# cannot share a consumer with anything that expects a complete one.
consumer_dir2="$(consumer_new behind-consumer --copy)"
rm -f "$consumer_dir2/.cerebro/cerebro/agents/architect.md"
set +e
out="$(run_launcher_at "$consumer_dir2/.cerebro/cerebro/scripts" launch Forge 2>&1)"
status=$?
set -e
[[ $status -eq 2 ]] || fail "launch Forge (submodule behind): expected exit 2, got $status"
grep -q "the submodule is behind" <<<"$out" \
  || fail "launch Forge (submodule behind): expected the message to name the submodule as behind, got: $out"
[[ ! -L "$consumer_dir2/.claude/agents/architect.md" ]] \
  || fail "launch Forge (submodule behind): the sync should not have run before this check"
grep -q '^ARG:--agent$' <<<"$out" \
  && fail "launch Forge (submodule behind): should never have reached the stub"
pass "launch Forge refuses when the submodule never brought its agent file in"

# --- the reviewer role: on the roster, with phases agent-state accepts ---
reviewer_name="$("$builtin_dir/scripts/roster" --role reviewer | sed -n 1p)"
[[ -n "$reviewer_name" ]] || fail "roster --role reviewer: the roster names no reviewer"
entry_out="$("$builtin_dir/scripts/roster" --entry "$reviewer_name")"
IFS=$'\t' read -r entry_name entry_role entry_kind <<<"$entry_out"
[[ "$entry_name" == "$reviewer_name" ]] \
  || fail "roster --entry $reviewer_name: first field is $entry_name"
[[ "$entry_role" == "reviewer" ]] \
  || fail "roster --entry $reviewer_name: second field is $entry_role, expected reviewer"
[[ "$entry_kind" == "interactive" ]] \
  || fail "roster --entry $reviewer_name: third field is $entry_kind, expected interactive"
[[ -f "$repo_root/agents/reviewer.md" ]] || fail "agents/reviewer.md does not exist"
pass "the roster's reviewer resolves to a reviewer/interactive row, with an agent file"

# --- agents/architect.md exists -------------------------------------------------------------------
#
# What it no longer has to carry is a `model:' - the frontmatter models went when the fleet moved to
# GitHub Copilot, where they mean nothing, and `.cerebro/models.conf' is the one place a model is
# declared now. A file's mere existence is still worth asserting: `launch-preflight' refuses a role
# whose agent file the submodule never brought in.
[[ -f "$repo_root/agents/architect.md" ]] || fail "agents/architect.md does not exist"
pass "agents/architect.md exists"

# --- a consumer roster in cerebro's own checkout, mounted in itself (cb-i3l.3) ---------------------
#
# The path arithmetic (`../../../.cerebro/roster.conf') answers for a consumer with a submodule under
# `.claude'. It cannot answer for cerebro serving ITSELF: `.cerebro/cerebro' is a symlink back to the
# checkout, so the kernel resolves `.cerebro/cerebro/scripts/../..' to the directory ABOVE the
# repository, and roster looked for a file beside somebody's clone of it. The consumer file was
# then ignored in silence and the built-in table used instead - which looks exactly like a working
# fleet until a name that is not on it fails to launch.
#
# A third candidate, tried after the arithmetic and before git, checks the same round trip through
# the mount that `consumer-root' does. No external command, so the narrowed-PATH guarantee holds.
self_cerebro_parent="$(mktemp -d)"
cleanup_add "$self_cerebro_parent"
self_cerebro="$self_cerebro_parent/cerebro"
mkdir -p "$self_cerebro/.claude" "$self_cerebro/.cerebro"
copy_cerebro_into "$self_cerebro"
mkdir -p "$self_cerebro/.cerebro"
ln -s ".." "$self_cerebro/.cerebro/cerebro"
self_roster_at="$self_cerebro/.cerebro/cerebro/scripts/roster"

[[ "$("$self_roster_at")" == "$roster_out" ]] \
  || fail "self-consumer with no roster file: expected the built-in table"
pass "self-consumer roster: a missing file falls back to the built-in table"

cat > "$self_cerebro/.cerebro/roster.conf" <<'ROSTER'
# the fleet this checkout runs
Ada           ux
Hopper        orchestrator

Turing        producer
ROSTER

self_rows="$("$self_roster_at")"
[[ "$self_rows" == "$(printf 'Ada\tux\tinteractive\nHopper\torchestrator\tinteractive\nTuring\tproducer\timplementer')" ]] \
  || fail "self-consumer roster: expected the declared fleet, got: $self_rows"
pass "self-consumer roster: the checkout's own file replaces the built-in table"

[[ "$("$self_roster_at" --implementers)" == "Turing" ]] \
  || fail "self-consumer roster: --implementers should read the consumer file too"
pass "self-consumer roster: every mode reads the same declaration"

# The self-consumer candidate refuses the old path for the same reason (cb-epr): this repository is
# a consumer of itself, so it is the one that would notice the move last.
rm -f "$self_cerebro/.cerebro/roster.conf"
printf 'Ada  ux\n' > "$self_cerebro/.cerebro/cerebro-roster"
set +e
"$self_roster_at" >/dev/null 2>&1
status=$?
err="$("$self_roster_at" 2>&1 >/dev/null)"
set -e
[[ $status -eq 2 ]] || fail "self-consumer roster at the old path: expected exit 2, got $status"
grep -q "mv .cerebro/cerebro-roster .cerebro/roster.conf" <<<"$err" \
  || fail "self-consumer roster at the old path: expected the mv line, got: $err"
pass "self-consumer roster: the retired .claude/ path refuses too"

# --- launch refuses a name whose session is already up in this fleet (cb-63m) ---
#
# Two sessions of one name is the one thing the fleet view cannot see: the newer one overwrites the
# state file with its own pid and the older disappears from every reading. Only the view's `s'
# refused a second session, and only for a name it could already see - the terminal was the way
# round it. The refusal belongs where the name is known, which is here.
#
# The fake session is the recipe tests/agent-alive.sh uses: a script file (never `bash -c', whose
# implicit exec would drop its arguments) carrying cerebro's marker sentence, which since cb-d59.3
# is the whole proof of which name and which consumer's fleet the session belongs to.
# `sed -n 1p' rather than `head -n 1': head closes the pipe on its first line, and under
# `set -o pipefail' roster's EPIPE would kill this suite rather than name an implementer.
dup_name="$("$fixture_scripts/roster" --implementers | sed -n 1p)"
[[ -n "$dup_name" ]] || fail "duplicate-launch: the fixture roster names no implementer"

printf '#!/usr/bin/env bash\nsleep 30\n' > "$fixture_dir/fake-session"
chmod +x "$fixture_dir/fake-session"
bash "$fixture_dir/fake-session" --name "$dup_name" \
  "This session is $dup_name of the cerebro fleet rooted at ${fixture_dir%/}/. This sentence is how the fleet view proves the session belongs to this checkout; do not remove it." &
dup_pid=$!
# The `sleep' is a child of that bash rather than the bash itself; both are registered, or the
# child outlives a kill of the wrapper for the rest of its thirty seconds.
strays+=("$dup_pid")
for child in $(pgrep -P "$dup_pid" 2>/dev/null || true); do strays+=("$child"); done

mkdir -p "$fixture_dir/.cerebro/state"
printf '{"state":"working","pid":%s}\n' "$dup_pid" \
  > "$fixture_dir/.cerebro/state/$dup_name.state.json"

set +e
dup_out="$(run_launcher launch "$dup_name" 2>&1)"
dup_status=$?
set -e
[[ $dup_status -eq 2 ]] || fail "duplicate-launch: expected exit 2, got $dup_status: $dup_out"
grep -q "is already running in this fleet (pid $dup_pid); end it first" <<<"$dup_out" \
  || fail "duplicate-launch: expected the refusal naming the pid, got: $dup_out"
grep -q '^ARG:' <<<"$dup_out" \
  && fail "duplicate-launch: the stub claude ran anyway: $dup_out"
pass "launch refuses a name whose session is already up in this fleet"

rm -f "$fixture_dir/.cerebro/state/$dup_name.state.json"

# --- the seam: launch execs what agent-cli names, and spells no provider flag itself (cb-d59.2) ---
#
# Its own consumer, built with --copy so its `scripts/` are copies rather than symlinks: this case
# OVERWRITES `agent-cli` inside the fixture, and overwriting a symlink would rewrite this
# checkout's own script.
#
# The assertion is that `launch` carries no provider knowledge, not that one particular table row
# is right - so the fixture's agent-cli answers with a provider that does not exist, and the case
# passes only if every token the stub sees came from it.
fake_consumer="$(consumer_new fake-provider --copy)"
printf 'gate_fast make check\n' > "$fake_consumer/.cerebro/project.conf"
cat > "$fake_consumer/.cerebro/cerebro/scripts/agent-cli" <<'FAKE'
#!/usr/bin/env bash
set -euo pipefail
# The told-tool interface (cb-94y.2): the four launch-path verbs take `--tool <t>' and this fixture
# answers whatever it is told, which is what makes the case about `launch' spelling nothing itself.
case "${1:-}" in
  --default-tool) echo fake-tool ;;
  --binary)       echo fake-cli ;;
  --check)        exit 0 ;;
  --argv)
    shift
    name=""
    while [ $# -gt 0 ]; do
      [ "$1" = "--name" ] && name="$2"
      shift
    done
    printf '%s\0' --dialect fake --who "$name"
    ;;
  --prompt-argv) shift; [ "${1:-}" = "--tool" ] && shift 2; printf '%s\0' "$1" ;;
  *) echo fake ;;
esac
FAKE
chmod +x "$fake_consumer/.cerebro/cerebro/scripts/agent-cli"

fake_dir="$(mktemp -d)"
cleanup_add "$fake_dir"
cp "$stub_dir/claude" "$fake_dir/fake-cli"
cp "$stub_dir/claude" "$fake_dir/claude"

out="$(PATH="$fake_dir:$PATH" bash "$fake_consumer/.cerebro/cerebro/scripts/launch" Xavier --model sonnet 2>/dev/null)"
grep -q '^ARG:--dialect$' <<<"$out" \
  || fail "fake provider: launch did not exec the binary agent-cli named, got: $out"
pass "launch execs the binary agent-cli names, not claude"

expected="ARG:--dialect
ARG:fake
ARG:--who
ARG:Xavier
ARG:--model
ARG:sonnet"
[[ "$(awk '/^ARG:/ { print; if (++n == 6) exit }' <<<"$out")" == "$expected" ]] \
  || fail "fake provider: expected the fake arm's tokens then the caller's own, got: $out"
for flag in --agent --remote-control --permission-mode --append-system-prompt --settings; do
  grep -q "^ARG:${flag}\$" <<<"$out" \
    && fail "fake provider: launch spelt $flag itself, which is the claude arm's to spell"
done
grep -q "Xavier" <<<"$(tail -2 <<<"$out")" \
  || fail "fake provider: the prompt should still be the last argument, got: $out"
pass "launch passes exactly the argv agent-cli emits, and adds none of its own"

# --- a whole launch on GitHub Copilot (cb-d59.6) ---
#
# Its own consumer, whose `.cerebro/agents.conf' says `tool=copilot' (cb-94y.2 - `project.conf's
# `agent_cli' decides nothing on this path any more), with a stub `copilot' first on PATH - which
# is also what satisfies `agent-cli --check''s `command -v copilot'. Nothing writes
# .github/agents/ux.agent.md by hand: launch-preflight runs the sync before every launch and
# it writes both layouts in every consumer (cb-d59.4).
#
# One launch per declaration, its argv and its sentence read together.
copilot_consumer="$(consumer_new copilot-consumer --copy)"
printf 'gate_fast make check\n' > "$copilot_consumer/.cerebro/project.conf"
printf 'default tool=copilot\n' > "$copilot_consumer/.cerebro/agents.conf"
copilot_dir="$(mktemp -d)"
cleanup_add "$copilot_dir"
cp "$stub_dir/claude" "$copilot_dir/copilot"

copilot_launch() {
  PATH="$copilot_dir:$PATH" launch_split "$copilot_consumer/.cerebro/cerebro/scripts" "$@"
  [[ $status -eq 0 ]] || fail "copilot launch: expected exit 0, got $status: $err"
}

copilot_launch Xavier
# Which tokens the copilot arm spells is tests/agent-cli.sh's to assert (cb-mrdg); this case only
# proves launch hands that argv to the copilot binary unchanged, then the prompt behind -i.
# The arguments are launch's own for this declaration minus `--settings', whose hook-settings path
# this case does not have; the copilot arm ignores it today. If that arm ever reads it, pass the
# same path here rather than spelling the arm's tokens again.
expected="$("$copilot_consumer/.cerebro/cerebro/scripts/agent-cli" --argv --tool copilot --role ux --name Xavier |
  tr '\0' '\n' | sed 's/^/ARG:/')
ARG:-i"
[[ "$expected" == ARG:* ]] || fail "copilot launch: agent-cli --argv emitted nothing to compare with"
n_expected="$(wc -l <<<"$expected" | tr -d ' ')"
[[ "$(awk -v n="$n_expected" '/^ARG:/ { print; if (++k == n) exit }' <<<"$out")" == "$expected" ]] \
  || fail "copilot launch: expected exactly agent-cli's argv then -i, got: $out (agent-cli: $expected)"
pass "launch on copilot passes exactly the argv agent-cli emits, then -i"

marker_line="$(line_of "$out" '^ARG:-i$')"
[[ -n "$marker_line" ]] || fail "copilot launch: no -i in the argv, got: $out"
after_i="$(sed -n "$((marker_line + 1))p" <<<"$out")"
case "$after_i" in
  "ARG:This session is Xavier of the cerebro fleet rooted at $copilot_consumer/."*) ;;
  *) fail "copilot launch: expected the marker sentence after -i, got: $after_i" ;;
esac
pass "the marker sentence reaches copilot inside the -i argument"

grep -q '^ARG:--model$' <<<"$out" \
  && fail "copilot launch, no model=: --model reached copilot, got: $out"
grep -q '^ARG:--effort$' <<<"$out" \
  && fail "copilot launch, no model=: --effort reached copilot, got: $out"
grep -qF "launch: agents.conf (\"default\") -> copilot, copilot's own model and effort" <<<"$err" \
  || fail "copilot launch, no model=: expected the tool's-own-model sentence, got: $err"
pass "a copilot launch whose line names no model passes no --model and no --effort, and says so"

printf 'ux tool=copilot model=gpt-5.5 effort=high\n' > "$copilot_consumer/.cerebro/agents.conf"
copilot_launch Xavier
arg_follows "$out" '^ARG:--model$' '^ARG:gpt-5.5$' \
  || fail "copilot launch with a model: expected --model gpt-5.5, got: $out"
arg_follows "$out" '^ARG:--effort$' '^ARG:high$' \
  || fail "copilot launch with a model: expected --effort high, got: $out"
grep -qF 'launch: agents.conf ("ux") -> copilot, gpt-5.5 at high effort' <<<"$err" \
  || fail "copilot launch with a model: expected the decision line, got: $err"
pass "a copilot launch takes its tool, model and effort from one agents.conf line"

# --- reusable OpenAI external models for Copilot (cb-2fs) ----------------------------------------
#
# This stub reports only whether the complete provider environment is present. It deliberately
# never prints the API key: the launcher must pass it to Copilot without exposing it in session
# output or diagnostics.
cat > "$copilot_dir/copilot" <<'BYOK_STUB'
#!/usr/bin/env bash
if [[ "${COPILOT_PROVIDER_TYPE:-}" == openai \
      && "${COPILOT_PROVIDER_BASE_URL:-}" == https://api.openai.com/v1 \
      && "${COPILOT_PROVIDER_API_KEY:-}" == sentinel-openai-key \
      && "${COPILOT_PROVIDER_WIRE_API:-}" == responses ]]; then
  echo 'BYOK=present'
elif [[ -z "${COPILOT_PROVIDER_TYPE:-}" \
        && -z "${COPILOT_PROVIDER_BASE_URL:-}" \
        && -z "${COPILOT_PROVIDER_API_KEY:-}" \
        && -z "${COPILOT_PROVIDER_WIRE_API:-}" ]]; then
  echo 'BYOK=absent'
else
  echo 'BYOK=invalid'
fi
for a in "$@"; do
  printf 'ARG:%s\n' "$a"
done
BYOK_STUB
chmod +x "$copilot_dir/copilot"

printf 'external research openai https://api.openai.com/v1 ${OPENAI_API_KEY} gpt-5.4\nux tool=copilot model=research\n' \
  > "$copilot_consumer/.cerebro/agents.conf"
OPENAI_API_KEY=sentinel-openai-key copilot_launch Xavier
grep -qx 'BYOK=present' <<<"$out" \
  || fail "copilot external model: expected the complete BYOK environment, got: $out"
arg_follows "$out" '^ARG:--model$' '^ARG:gpt-5.4$' \
  || fail "copilot external model: expected the underlying model, got: $out"
grep -q '^ARG:research$' <<<"$out" \
  && fail "copilot external model: passed the reusable name instead of its underlying model: $out"
grep -qF 'launch: agents.conf ("ux") -> copilot, external model "research" (OpenAI gpt-5.4)' <<<"$err" \
  || fail "copilot external model: expected the exact success sentence, got: $err"
grep -qF sentinel-openai-key <<<"$out$err" \
  && fail "copilot external model: leaked the API key into captured output"
pass "a usable external model supplies Copilot's BYOK environment and underlying model without leaking its key"

printf 'external research openai https://api.openai.com/v1 ${OPENAI_API_KEY} gpt-5.4\nux tool=copilot model=research\n' \
  > "$copilot_consumer/.cerebro/agents.conf"
COPILOT_PROVIDER_TYPE=stale COPILOT_PROVIDER_BASE_URL=https://stale.example \
  COPILOT_PROVIDER_API_KEY=sentinel-openai-key COPILOT_PROVIDER_WIRE_API=chat \
  copilot_launch Xavier
grep -qx 'BYOK=absent' <<<"$out" \
  || fail "copilot unavailable external model: expected no provider environment, got: $out"
grep -q '^ARG:--model$' <<<"$out" \
  && fail "copilot unavailable external model: passed a model flag, got: $out"
grep -qF 'launch: external model "research" is unavailable; Xavier will use Copilot'\''s default model.' <<<"$err" \
  || fail "copilot unavailable external model: expected the exact fallback sentence, got: $err"
grep -qF sentinel-openai-key <<<"$out$err" \
  && fail "copilot unavailable external model: leaked an inherited credential"
pass "an empty credential reference falls back to Copilot defaults and clears inherited provider state"

printf 'ux tool=copilot model=gpt-5.6\n' > "$copilot_consumer/.cerebro/agents.conf"
COPILOT_PROVIDER_TYPE=stale COPILOT_PROVIDER_BASE_URL=https://stale.example \
  COPILOT_PROVIDER_API_KEY=sentinel-openai-key COPILOT_PROVIDER_WIRE_API=chat \
  copilot_launch Xavier
grep -qx 'BYOK=absent' <<<"$out" \
  || fail "ordinary copilot model: inherited provider state leaked, got: $out"
arg_follows "$out" '^ARG:--model$' '^ARG:gpt-5.6$' \
  || fail "ordinary copilot model: expected its ordinary model, got: $out"
grep -qF 'launch: agents.conf ("ux") -> copilot, gpt-5.6' <<<"$err" \
  || fail "ordinary copilot model: expected its existing message, got: $err"
pass "an ordinary Copilot model keeps its argv and message while inherited provider state is cleared"

# --- one launch resolves the consumer root once, and hands the answer down (cb-ue0) --------------
#
# The bead this case exists for: `launch' used to fork `consumer-root' eight times before it ever
# reached `exec', because preflight, `default-branch', `project-conf', `agent-cli' and
# `sync-symlinks.sh' each resolved the same root again from scratch. That is a third of a second on
# every session start and most of this suite's own runtime, since it runs 46 launchers.
#
# It is counted rather than inspected: a wrapper on the fixture's own `consumer-root' records every
# call and then execs the real one beside it, so the assertion is about the number of resolutions a
# launch actually performs and not about which script asked for them.
hint_consumer="$(consumer_new hint-consumer --copy)"
printf 'gate_fast make check\n' > "$hint_consumer/.cerebro/project.conf"
hint_scripts="$hint_consumer/.cerebro/cerebro/scripts"
mv "$hint_scripts/consumer-root" "$hint_scripts/consumer-root.real"
cat > "$hint_scripts/consumer-root" <<'WRAP'
#!/usr/bin/env bash
printf '%s\n' "${*:-<plain>}" >> "$CEREBRO_ROOT_CALLS"
exec "$(dirname "${BASH_SOURCE[0]}")/consumer-root.real" "$@"
WRAP
chmod +x "$hint_scripts/consumer-root"

root_calls="$work_dir/root-calls"
: > "$root_calls"
out="$(CEREBRO_ROOT_CALLS="$root_calls" run_launcher_at "$hint_scripts" launch Forge)"
grep -q '^ARG:--agent$' <<<"$out" || fail "hint launch: stub was not reached: $out"
calls="$(wc -l < "$root_calls" | tr -d ' ')"
[[ "$calls" -eq 1 ]] \
  || fail "hint launch: expected exactly 1 consumer-root resolution, got $calls: $(sort "$root_calls" | uniq -c | tr '\n' ' ')"
grep -qx -- '--hints' "$root_calls" \
  || fail "hint launch: expected the one resolution to be --hints, got: $(cat "$root_calls")"
pass "one launch resolves the consumer root exactly once, through --hints"

# The hints reach the session itself, which is what makes every script it runs cheap too.
grep -qF "CEREBRO_CONSUMER_ROOT=$(cd "$hint_consumer" && pwd -P)" <<<"$out" \
  || fail "hint launch: the root hint did not reach the session: $out"
grep -qF "CEREBRO_CONSUMER_MOUNT=.cerebro/cerebro" <<<"$out" \
  || fail "hint launch: the mount hint did not reach the session: $out"
pass "the root hints are exported down the launched session's process tree"

# The mechanism the block above is written in, asserted on a throwaway suite: this one cannot be made
# to die on purpose without failing the run it is part of.
set +e
death_out="$(bash -c '
  set -euo pipefail
  repo_root="'"$repo_root"'"
  suite_cleanup() {
    if suite_died && [ -s "$_last_launcher_file" ]; then
      echo "launchers: the last launcher run before this suite died was: $(cat "$_last_launcher_file")" >&2
    fi
  }
  source "$repo_root/tests/lib/consumer.sh"
  _last_launcher_file="$work_dir/last-launcher"
  # Written inside a command substitution, exactly as every captured launcher run above writes it:
  # a variable would not survive the subshell, which is the whole reason this is a file.
  ignored="$(printf "%s\n" "launch Nobody (at /nowhere)" > "$_last_launcher_file")"
  false' 2>&1)"
set -e
grep -q "died before reaching suite_passed" <<<"$death_out" \
  || fail "a dying suite should still be reported dead, got: $death_out"
grep -q "the last launcher run before this suite died was: launch Nobody (at /nowhere)" <<<"$death_out" \
  || fail "a dying suite should name its last launcher, got: $death_out"
pass "a suite that dies names the last launcher it ran"

# --- launch hands a session the environment it was given (ah-4n2r) -----------------------------
#
# The fleet view used to run under `cargo run', and `launch' subtracted what cargo and rustup's
# proxy had injected through a hand-kept denylist (cb-6fu, ah-3kge). `scripts/cerebro-tui' now execs
# the built binary itself, so the view runs in the navigator's own environment and there is nothing
# to subtract. A variable that looks cargo-ish is the navigator's to have, and passes through.

out="$(CARGO_MANIFEST_DIR=/x TS_RS_EXPORT_DIR=/y RUSTUP_TOOLCHAIN=stable RUSTUP_TOOLCHAIN_SOURCE=toolchain-file \
       run_launcher launch Forge 2>&1)"
for _want in CARGO_MANIFEST_DIR=/x TS_RS_EXPORT_DIR=/y RUSTUP_TOOLCHAIN=stable RUSTUP_TOOLCHAIN_SOURCE=toolchain-file; do
  grep -qx "$_want" <<<"$out" \
    || fail "launch Forge: expected $_want to reach the session unchanged, got: $out"
done
unset _want
grep -q 'cleared' <<<"$out" \
  && fail "launch Forge: launch strips nothing any more, so it should report nothing, got: $out"
pass "launch hands the session the environment it was given, with no denylist"

# --- launch --bead (cb-10d.1) -------------------------------------------------------------------
#
# A stub `assign-bead' records its argv and exits $ASSIGN_EXIT. The fixture holds a COPY, so the real
# file is set aside and put back once these cases are done - no other case sees the stub.
bead_name="$("$fixture_scripts/roster" --implementers | sed -n 1p)"
assign_log="$stub_dir/assign.log"
mv "$fixture_scripts/assign-bead" "$stub_dir/assign-bead.real"
cat > "$fixture_scripts/assign-bead" <<STUB
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "$assign_log"
exit "\${ASSIGN_EXIT:-0}"
STUB
chmod +x "$fixture_scripts/assign-bead"
# cb-9tnf: a stub `ux-brief' the same way - logs its argv, prints $BRIEF_OUT, exits $BRIEF_EXIT.
brief_log="$stub_dir/brief.log"
mv "$fixture_scripts/ux-brief" "$stub_dir/ux-brief.real"
cat > "$fixture_scripts/ux-brief" <<STUB
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "$brief_log"
printf '%s\n' "\${BRIEF_OUT:-## Startup brief (stub)}"
exit "\${BRIEF_EXIT:-0}"
STUB
chmod +x "$fixture_scripts/ux-brief"
# cb-pe3y: and a stub `producer-brief', for a builder's.
builder_log="$stub_dir/builder-brief.log"
mv "$fixture_scripts/producer-brief" "$stub_dir/producer-brief.real"
cat > "$fixture_scripts/producer-brief" <<STUB
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "$builder_log"
printf '%s\n' "\${BUILDER_OUT:-## Startup brief (builder stub)}"
exit "\${BUILDER_EXIT:-0}"
STUB
chmod +x "$fixture_scripts/producer-brief"
# cb-ua6d.1: and a stub `bd' for the launcher's own `bd show' of a builder's bead - prints a bead
# whose labels are $BD_LABELS (a JSON array), or fails with $BD_EXIT. Removed with the others.
cat > "$stub_dir/bd" <<'STUB'
#!/usr/bin/env bash
[[ "${BD_EXIT:-0}" -eq 0 ]] || exit "$BD_EXIT"
printf '[{"id":"cb-x","status":"in_progress","issue_type":"%s","labels":%s}]\n' "${BD_TYPE:-task}" "${BD_LABELS:-[]}"
STUB
chmod +x "$stub_dir/bd"

# cb-10d.2.1: a planning role's bead is assigned, not claimed, and its prompt says so.
planning_name="$("$fixture_scripts/roster" --role ux | sed -n 1p)"
[[ -n "$planning_name" ]] || fail "launch --bead: the fixture roster has no ux role"
rm -f "$assign_log" "$brief_log" "$builder_log"
out="$(run_launcher launch "$planning_name" --bead cb-x 2>/dev/null)" \
  || fail "launch --bead: an assigned planning bead starts the session"
grep -qF "Your bead is cb-x; it is already assigned to you." <<<"$out" \
  || fail "launch --bead: a planning role is told its bead is assigned, got: $out"
grep -qF "claimed for you" <<<"$out" && fail "launch --bead: a planning role is not told its bead is claimed"
pass "a planning role launched with --bead is told the bead is assigned"

# cb-9tnf: a UX agent's bead arrives with its startup brief already in the prompt, after the bead
# sentence; the brief is made with the launcher's own pid, which the agent CLI keeps across exec.
read -r b_name b_bead b_flag b_pid < "$brief_log" || fail "launch --bead: a ux launch calls ux-brief"
[[ "$b_name $b_bead $b_flag" == "$planning_name cb-x --pid" && "$b_pid" =~ ^[0-9]+$ ]] \
  || fail "launch --bead: ux-brief is called with the name, the bead and a pid, got: $(cat "$brief_log")"
sentence_line="$(grep -m1 -n "Your bead is cb-x" <<<"$out" | cut -d: -f1)"
brief_line="$(grep -m1 -n "## Startup brief (stub)" <<<"$out" | cut -d: -f1)"
[[ -n "$sentence_line" && -n "$brief_line" && $sentence_line -lt $brief_line ]] \
  || fail "launch --bead: the brief follows the bead sentence in the prompt, got: $out"
[[ ! -e "$builder_log" ]] || fail "launch --bead: a ux launch calls no producer-brief"
pass "a ux launch with --bead carries ux-brief's output in the prompt after the bead sentence"

out="$(BRIEF_EXIT=3 BRIEF_OUT="Your bead cb-x is no longer yours" run_launcher launch "$planning_name" --bead cb-x 2>/dev/null)" \
  || fail "launch --bead: a brief that says the bead is not yours still starts the session"
grep -qF "Your bead cb-x is no longer yours" <<<"$out" \
  || fail "launch --bead: a not-yours brief is carried in the prompt, got: $out"
out="$(BRIEF_EXIT=1 BRIEF_OUT="" run_launcher launch "$planning_name" --bead cb-x 2>/dev/null)" \
  || fail "launch --bead: a brief that could not be made still starts the session"
grep -qF "The startup brief could not be made; confirm your bead as agree-experience says." <<<"$out" \
  || fail "launch --bead: a failed brief puts the fallback line in the prompt, got: $out"
out="$(BRIEF_OUT="$(head -c 100001 /dev/zero | tr '\0' x)" run_launcher launch "$planning_name" --bead cb-x 2>/dev/null)" \
  || fail "launch --bead: an oversized brief still starts the session"
grep -qF "The startup brief could not be made; confirm your bead as agree-experience says." <<<"$out" \
  || fail "launch --bead: an oversized brief is replaced by the fallback line"
grep -q "xxxxxxxxxx" <<<"$out" && fail "launch --bead: an oversized brief is not put in the prompt"
pass "a ux brief that fails or says not-yours never refuses the launch"

# cb-pe3y: a producer's bead arrives with `producer-brief's output the same way.
builder="$bead_name"
rm -f "$assign_log" "$builder_log" "$brief_log"
out="$(run_launcher launch "$builder" --bead cb-x 2>/dev/null)" \
  || fail "launch --bead: $builder starts with a brief"
[[ "$(cat "$assign_log")" == "$builder cb-x" ]] \
  || fail "launch --bead: assign-bead saw $(cat "$assign_log" 2>/dev/null)"
grep -qF "Your bead is cb-x; it is already claimed for you." <<<"$out" \
  || fail "launch --bead: $builder is told its bead is claimed, got: $out"
grep -q '^ARG:--bead$' <<<"$out" && fail "launch --bead: --bead is not passed to the agent CLI"
[[ "$(cat "$builder_log")" == "$builder cb-x" ]] \
  || fail "launch --bead: producer-brief is called with the name and the bead, got: $(cat "$builder_log" 2>/dev/null)"
[[ ! -e "$brief_log" ]] || fail "launch --bead: a builder's launch calls no ux-brief"
sentence_line="$(grep -m1 -n "Your bead is cb-x" <<<"$out" | cut -d: -f1)"
brief_line="$(grep -m1 -n "## Startup brief (builder stub)" <<<"$out" | cut -d: -f1)"
[[ -n "$sentence_line" && -n "$brief_line" && $sentence_line -lt $brief_line ]] \
  || fail "launch --bead: $builder's brief follows the bead sentence in the prompt, got: $out"
pass "a builder launched with --bead claims first and carries producer-brief's output in the prompt"

# Not-yours and oversized are the ux cases' above, one path for both; the fallback sentence is the
# policy's own.
out="$(BUILDER_EXIT=1 BUILDER_OUT="half a brief" run_launcher launch "$bead_name" --bead cb-x 2>/dev/null)" \
  || fail "launch --bead: a builder brief that could not be made still starts the session"
grep -qF "The startup brief could not be made; do your startup reads as produce-bead says." <<<"$out" \
  || fail "launch --bead: a failed builder brief puts the fallback line in the prompt, got: $out"
grep -qF "half a brief" <<<"$out" && fail "launch --bead: a failed brief's partial output is not carried"
pass "a builder brief that fails never refuses the launch"

# cb-ua6d.1: every builder runs from one agent file, and the launcher names the skill
# from the bead's `bugfix' label - never the role word, never the agent reading its own bead.
builder="$bead_name"
out="$(BD_LABELS='["bugfix","ux:none"]' run_launcher launch "$builder" --bead cb-x 2>/dev/null)" \
  || fail "launch --bead: $builder starts on a bugfix bead"
arg_follows "$out" '^ARG:--agent$' '^ARG:producer$' || fail "launch --bead: $builder runs from producer, got: $out"
grep -qF "Your skill is fix-bug, because your bead carries the bugfix label: load it and follow it exactly." <<<"$out" \
  || fail "launch --bead: $builder on a bugfix bead is told fix-bug, got: $out"
grep -q "produce-bead" <<<"$out" && fail "launch --bead: $builder on a bugfix bead is never told produce-bead"
sentence_line="$(grep -m1 -n "Your skill is fix-bug" <<<"$out" | cut -d: -f1)"
brief_line="$(grep -m1 -n "## Startup brief (builder stub)" <<<"$out" | cut -d: -f1)"
[[ -n "$sentence_line" && -n "$brief_line" && $sentence_line -lt $brief_line ]] \
  || fail "launch --bead: the skill sentence comes before $builder's brief, got: $out"

out="$(BD_LABELS='["ux:agreed"]' run_launcher launch "$builder" --bead cb-x 2>/dev/null)" \
  || fail "launch --bead: $builder starts on another bead"
grep -qF "Your skill is produce-bead, because your bead carries no bugfix label: load it and follow it exactly." <<<"$out" \
  || fail "launch --bead: $builder on a non-bugfix bead is told produce-bead, got: $out"
grep -q "fix-bug" <<<"$out" && fail "launch --bead: $builder on a non-bugfix bead is never told fix-bug"

out="$(BD_LABELS='["bugfix"]' BUILDER_EXIT=1 run_launcher launch "$builder" --bead cb-x 2>/dev/null)" \
  || fail "launch --bead: $builder starts when its brief cannot be made"
grep -qF "Your skill is fix-bug, because" <<<"$out" \
  || fail "launch --bead: $builder is told its skill when the brief cannot be made, got: $out"
grep -qF "The startup brief could not be made; do your startup reads as fix-bug says." <<<"$out" \
  || fail "launch --bead: $builder's fallback names the chosen skill, got: $out"
pass "a bugfix bead loads fix-bug and any other produce-bead, from producer"

out="$(BD_EXIT=1 run_launcher launch "$bead_name" --bead cb-x 2>/dev/null)" \
  || fail "launch --bead: an unreadable bead still starts a producer"
grep -qF "Your skill is produce-bead: your bead's labels could not be read, so it is your role's own. Load it and follow it exactly." <<<"$out" \
  || fail "launch --bead: an unreadable bead falls back to the producer's own skill, got: $out"
pass "a bead whose labels cannot be read falls back to the role's own skill"

out="$(run_launcher launch "$bead_name" 2>/dev/null)" || fail "launch: a producer without --bead still starts"
grep -qF "Your skill is produce-bead: load it and follow it exactly." <<<"$out" \
  || fail "launch: a producer without a bead is told its own skill, got: $out"
out="$(run_launcher launch "$planning_name" 2>/dev/null)" || fail "launch: a ux agent without --bead still starts"
grep -q "Your skill is" <<<"$out" && fail "launch: a role that builds nothing is named no skill"
pass "a builder without a bead is named its role's skill, and no other role is named one"

# cb-lsbk.7: a UX agent's skill is named from its bead too - `agree-epic' for an epic under the epic
# gate (`epic_ux on'), `agree-experience' for anything else, and for a bead that cannot be read.
conf_saved="$(cat "$fixture_dir/.cerebro/project.conf")"
printf '%s\nepic_ux on\n' "$conf_saved" > "$fixture_dir/.cerebro/project.conf"
out="$(BD_TYPE=epic run_launcher launch "$planning_name" --bead cb-x 2>/dev/null)" \
  || fail "launch --bead: a ux agent starts on an epic"
grep -qF "Your skill is agree-epic, because your bead is an epic: load it and follow it exactly." <<<"$out" \
  || fail "launch --bead: a ux agent on an epic is told agree-epic, got: $out"
sentence_line="$(grep -m1 -n "Your skill is agree-epic" <<<"$out" | cut -d: -f1)"
brief_line="$(grep -m1 -n "## Startup brief (stub)" <<<"$out" | cut -d: -f1)"
[[ -n "$sentence_line" && -n "$brief_line" && $sentence_line -lt $brief_line ]] \
  || fail "launch --bead: the ux skill sentence comes before the brief, got: $out"
out="$(BD_TYPE=epic BRIEF_EXIT=1 BRIEF_OUT="" run_launcher launch "$planning_name" --bead cb-x 2>/dev/null)" \
  || fail "launch --bead: a ux agent on an epic starts when its brief cannot be made"
grep -qF "The startup brief could not be made; confirm your bead as agree-epic says." <<<"$out" \
  || fail "launch --bead: an epic's fallback names agree-epic, got: $out"
out="$(BD_TYPE=task run_launcher launch "$planning_name" --bead cb-x 2>/dev/null)" \
  || fail "launch --bead: a ux agent starts on a task"
grep -qF "Your skill is agree-experience: load it and follow it exactly." <<<"$out" \
  || fail "launch --bead: a ux agent on a task is told agree-experience, got: $out"
grep -q "agree-epic" <<<"$out" && fail "launch --bead: a ux agent on a task is never told agree-epic"
out="$(BD_EXIT=1 run_launcher launch "$planning_name" --bead cb-x 2>/dev/null)" \
  || fail "launch --bead: a ux agent starts when its bead cannot be read"
grep -qF "Your skill is agree-experience: your bead could not be read, so it is your role's own. Load it and follow it exactly." <<<"$out" \
  || fail "launch --bead: an unreadable bead falls back to agree-experience, got: $out"
printf '%s\n' "$conf_saved" > "$fixture_dir/.cerebro/project.conf"
out="$(BD_TYPE=epic run_launcher launch "$planning_name" --bead cb-x 2>/dev/null)" \
  || fail "launch --bead: a ux agent starts on an epic with the gate off"
grep -qF "Your skill is agree-experience: load it and follow it exactly." <<<"$out" \
  || fail "launch --bead: an epic with epic_ux off is told agree-experience, got: $out"
pass "a ux bead names agree-epic for an epic under epic_ux on, and agree-experience otherwise"

rm -f "$assign_log" "$brief_log" "$builder_log"
run_launcher launch "$planning_name" >/dev/null 2>&1 || fail "launch: a ux agent without --bead still starts"
run_launcher launch "$bead_name" >/dev/null 2>&1 || fail "launch: a producer without --bead still starts"
[[ ! -e "$brief_log" && ! -e "$builder_log" ]] || fail "launch: a launch without --bead makes no brief"
[[ ! -e "$assign_log" ]] || fail "launch without --bead calls no assign-bead"
pass "launch without --bead claims nothing and makes no brief"

rm -f "$assign_log"
status=0
out="$(ASSIGN_EXIT=3 run_launcher launch "$bead_name" --bead cb-x 2>/dev/null)" || status=$?
[[ $status -eq 3 ]] || fail "launch --bead: an unavailable bead is exit 3, got $status"
grep -q '^ARG:' <<<"$out" && fail "launch --bead: an unavailable bead starts no session, got: $out"
pass "a bead that is not available exits 3 without starting the session"

status=0
err="$(ASSIGN_EXIT=1 run_launcher launch "$bead_name" --bead cb-x 2>&1 >/dev/null)" || status=$?
[[ $status -eq 2 ]] || fail "launch --bead: a failed claim is exit 2, got $status"
grep -qF "could not claim cb-x for $bead_name" <<<"$err" || fail "launch --bead: the refusal names the claim, got: $err"
pass "a claim that fails is a refusal with exit 2"

# cb-ua6d.2: a builder starts on the agents.conf line named for its bead's kind, when there is one.
# A stub `bead-kind' answers $KIND_OUT and exits $KIND_EXIT, logging its argv.
kind_log="$stub_dir/kind.log"
mv "$fixture_scripts/bead-kind" "$stub_dir/bead-kind.real"
cat > "$fixture_scripts/bead-kind" <<STUB
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "$kind_log"
[[ -n "\${KIND_OUT:-}" ]] && printf '%s\n' "\$KIND_OUT"
exit "\${KIND_EXIT:-0}"
STUB
chmod +x "$fixture_scripts/bead-kind"
kind_err="$stub_dir/kind.err"
kind_case() {  # kind_case <kind> <exit> <expected model> <expected sentence>
  rm -f "$kind_log"
  out="$(KIND_OUT="$1" KIND_EXIT="$2" run_launcher launch "$bead_name" --bead cb-x 2>"$kind_err")" \
    || fail "launch --bead ($1): the builder starts, got: $(cat "$kind_err")"
  [[ "$(cat "$kind_log")" == "cb-x" ]] || fail "launch --bead ($1): bead-kind is asked about cb-x"
  [[ "$(arg_value "$out" --model)" == "$3" ]] || fail "launch --bead ($1): expected --model $3, got: $out"
  grep -qF "$4" "$kind_err" || fail "launch --bead ($1): expected '$4', got: $(cat "$kind_err")"
}
printf '%s\n' "producer tool=claude model=sonnet" \
  "bead:bug tool=claude model=haiku" "bead:feature tool=claude model=opus" \
  > "$fixture_dir/.cerebro/agents.conf"
kind_case bug 0 haiku 'launch: agents.conf ("bead:bug") -> claude, haiku'
kind_case feature 0 opus 'launch: agents.conf ("bead:feature") -> claude, opus'
pass "a bug session and a feature session start on the lines named for their kind"

printf '%s\n' "producer tool=claude model=sonnet" > "$fixture_dir/.cerebro/agents.conf"
kind_case bug 0 sonnet 'launch: agents.conf ("producer") -> claude, sonnet'
kind_case feature 0 sonnet 'launch: agents.conf ("producer") -> claude, sonnet'
pass "with only a producer line, both kinds start on it and the start names it"

printf '%s\n' "producer tool=claude model=sonnet" "bead:bug tool=claude model=haiku" \
  > "$fixture_dir/.cerebro/agents.conf"
kind_case "" 1 sonnet "launch: could not read cb-x's kind - agents.conf's bead lines are skipped"
grep -qF 'agents.conf ("producer")' "$kind_err" || fail "launch --bead: an unread kind falls to the role line"
pass "a kind that cannot be read starts the builder on its role line and says so"

rm -f "$kind_log"
run_launcher launch "$planning_name" --bead cb-x >/dev/null 2>&1 || fail "launch --bead: ux still starts"
[[ ! -e "$kind_log" ]] || fail "launch --bead: a ux agent's bead has no kind to read"
run_launcher launch "$bead_name" >/dev/null 2>&1 || fail "launch: a producer without --bead still starts"
[[ ! -e "$kind_log" ]] || fail "launch: without --bead no kind is read"
pass "only a builder handed a bead reads its kind"
rm -f "$fixture_dir/.cerebro/agents.conf"
mv -f "$stub_dir/bead-kind.real" "$fixture_scripts/bead-kind"

mv -f "$stub_dir/assign-bead.real" "$fixture_scripts/assign-bead"
mv -f "$stub_dir/ux-brief.real" "$fixture_scripts/ux-brief"
mv -f "$stub_dir/producer-brief.real" "$fixture_scripts/producer-brief"
rm -f "$stub_dir/bd"

suite_passed
