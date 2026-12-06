#!/usr/bin/env bash
#
# FLV-14, as a navigator meets it: quitting the fleet view while beads are with ship asks first and
# names them. A SYSTEM suite (.cerebro/test-architecture.md): it builds the real `cerebro-tui', runs
# it on a pseudo-terminal over a throwaway consumer whose board holds two beads handed to `ship',
# presses `q', reads the question, presses `y' and sees the view gone. The branches under the key
# (a read-only view, an empty ship, any other key) are unit-tested in fleet-view/src.
#
# Real: the view, its board read through `scripts/work-beads', its supervision and its ship sweep.
# Stubbed: `bd' (the two beads, filtered by `--status') and `gh', which refuses, so the sweep can
# take neither bead anywhere.
#
#     bash tests/fleet-quit-ship.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# fail, pass, $work_dir, cleanup_add, suite_passed - see tests/lib/consumer.sh.
source "$repo_root/tests/lib/consumer.sh"

for tool in cargo python3 jq; do
  command -v "$tool" >/dev/null 2>&1 || fail "fleet-quit-ship needs $tool on PATH"
done

# Built here and run by this suite itself, never as cargo's child (.cerebro/traps.md).
build_log="$work_dir/cargo-build.log"
if ! artifacts="$(cargo build --locked --manifest-path "$repo_root/Cargo.toml" --bin cerebro-tui \
                    --message-format=json-render-diagnostics 2>"$build_log")"; then
  fail "cargo build of cerebro-tui failed: $(tail -20 "$build_log")"
fi
binary="$(jq -r 'select(.reason == "compiler-artifact" and .target.name == "cerebro-tui")
                 | .executable // empty' <<<"$artifacts" | tail -1)"
[ -x "$binary" ] || fail "cargo build named no cerebro-tui executable"

# --- the consumer -----------------------------------------------------------------------------------

consumer="$(consumer_new quitship --copy)"
state="$consumer/.cerebro/state"
# One row that nothing starts: a hosted session would refuse the quit before it could ask.
printf 'Forge  architect\n' > "$consumer/.cerebro/roster.conf"

stubs="$work_dir/stubs"
mkdir -p "$stubs"
jq -n --argjson now "$(date +%s)" '
  [ {id: "cb-first",  title: "Handed over first",  at: ($now - 20), pr: 1},
    {id: "cb-second", title: "Handed over second", at: ($now - 10), pr: 2} ]
  | map({id, title, status: "in_progress", assignee: "ship", priority: 2, issue_type: "task",
         labels: [], metadata: {ship_at: .at, ship_pr: .pr, ship_head: "0000000"},
         updated_at: "2026-01-01T00:00:00Z"})' > "$work_dir/board.json"
cat > "$stubs/bd" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
while [[ $# -gt 0 ]]; do
  case "$1" in
    --readonly|--quiet|-q) shift ;;
    -C|--actor) shift 2 ;;
    *) break ;;
  esac
done
if [[ "${1:-}" != list ]]; then echo '[]'; exit 0; fi
statuses=""
while [[ $# -gt 0 ]]; do
  if [[ "$1" == --status ]]; then statuses="$2"; fi
  shift
done
jq --arg s "$statuses" '($s | split(",")) as $want
  | [ .[] | select($s == "" or (.status as $x | $want | index($x))) ]' "$BOARD"
STUB
printf '#!/bin/sh\necho "stub gh: GitHub is not part of this suite" >&2\nexit 1\n' > "$stubs/gh"
chmod +x "$stubs/bd" "$stubs/gh"

# --- the view, on a pty -------------------------------------------------------------------------------

keys="$work_dir/keys.fifo"
screen="$work_dir/screen.txt"
view_err="$work_dir/view.err"
mkfifo "$keys"

hints="$("$consumer/.cerebro/cerebro/scripts/consumer-root" --hints)"
{ IFS= read -r root; IFS= read -r shared; IFS= read -r mount; } <<<"$hints"
[ -n "$shared" ] || fail "consumer-root --hints gave no shared root for the fixture"

(
  cd "$consumer"
  export CEREBRO_CONSUMER_ROOT="$root" CEREBRO_CONSUMER_SHARED_ROOT="$shared" \
         CEREBRO_CONSUMER_MOUNT="$mount" CEREBRO_SCRIPTS="$consumer/.cerebro/cerebro/scripts" \
         BOARD="$work_dir/board.json" PATH="$stubs:$PATH" TERM=xterm-256color
  exec python3 -I "$repo_root/tests/lib/pty-drive" "$keys" "$screen" 50 200 -- "$binary"
) </dev/null >/dev/null 2>"$view_err" &
view_pid=$!

suite_cleanup() {
  kill "$view_pid" 2>/dev/null || true
  pkill -f "$work_dir" 2>/dev/null || true
  wait "$view_pid" 2>/dev/null || true
}

# Held open read-write, so the open never blocks: a key is one printf into it.
exec 7<>"$keys"
press() { printf '%s' "$1" >&7; }

evidence() {
  printf '\n--- screen ---\n'
  cat "$screen" 2>/dev/null || echo "(no screen yet)"
  printf -- '--- view stderr ---\n'
  cat "$view_err" 2>/dev/null || true
}

# wait_until <what> <command...>: poll for up to 20 s.
wait_until() {
  local what="$1" i
  shift
  for ((i = 0; i < 100; i++)); do
    if "$@"; then return 0; fi
    kill -0 "$view_pid" 2>/dev/null || fail "the view exited while waiting for: $what$(evidence)"
    sleep 0.2
  done
  fail "timed out waiting for: $what$(evidence)"
}

on_screen() { grep -Eq "$1" "$screen" 2>/dev/null; }

# Supervising (the armed set is published only then) and the board read: both before `q', or the
# view has nothing to ask about.
wait_until "the view to supervise" test -s "$state/standby.json"
wait_until "the Work pane to hold both beads" on_screen 'cb-first'
wait_until "the Work pane to hold both beads" on_screen 'cb-second'

press q
# Each polled: a frame this size can arrive in more than one pty read.
wait_until "the quit question" on_screen '2 beads waiting to merge'
wait_until "the question's sentence" \
  on_screen 'Quitting stops these merging until a view supervises again:'
wait_until "cb-first named in the question" on_screen 'cb-first +Handed over first'
wait_until "cb-second named in the question" on_screen 'cb-second +Handed over second'
kill -0 "$view_pid" 2>/dev/null || fail "q: the view quit instead of asking$(evidence)"
pass "q with two beads with ship asks first and names them"

press y
for ((i = 0; i < 100; i++)); do
  kill -0 "$view_pid" 2>/dev/null || break
  sleep 0.2
done
kill -0 "$view_pid" 2>/dev/null && fail "y: the view did not quit$(evidence)"
set +e
wait "$view_pid"
view_status=$?
set -e
[ "$view_status" -eq 0 ] || fail "y: the view exited $view_status$(evidence)"
pass "y quits anyway, status 0"

suite_passed
