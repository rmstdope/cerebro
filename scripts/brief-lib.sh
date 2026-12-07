# Sourced, never run: what the startup briefs share - `scripts/ux-brief' (cb-9tnf) and
# `scripts/producer-brief' (cb-pe3y). `scripts/launch' runs one of them before the agent CLI is
# exec'd and puts what it prints in the opening prompt.
#
#     source "$script_dir/brief-lib.sh"

# brief_bounded <seconds> <command> [args...]: run it with its output discarded, killed at the bound
# (status 124). A brief runs inside `launch', before the session's pane shows anything, so a hung
# remote has to read as a failed command rather than a blank row. Each brief names its own bound:
# CEREBRO_UX_BRIEF_PULL_SECONDS (`ux-brief') and CEREBRO_BRIEF_PULL_SECONDS (`producer-brief').
# The bound may be fractional (a test asks for 0.3). A watchdog kills the child at the bound and
# `wait' returns the moment the child ends on its own, so a read that answers at once costs nothing
# and the bound is wall-clock, however loaded the machine is.
brief_bounded() {
  local secs="$1" child dog status=0
  shift
  "$@" >/dev/null 2>&1 &
  child=$!
  # `&&', so a watchdog whose sleep was killed below never signals a pid the child has released.
  { sleep "$secs" && kill "$child" 2>/dev/null; } >/dev/null 2>&1 &
  dog=$!
  wait "$child" 2>/dev/null || status=$?
  pkill -P "$dog" 2>/dev/null || true
  kill "$dog" 2>/dev/null || true
  wait "$dog" 2>/dev/null || true
  # Killed by the watchdog (TERM) reads as the bound running out.
  if [[ $status -eq 143 || $status -eq 137 ]]; then return 124; fi
  return "$status"
}

# brief_bead <root> <id>: the bead's JSON object. 1 when `bd show' fails (its own stderr passed
# through) or prints nothing readable, with nothing on stdout - never an empty bead.
brief_bead() {
  local root="$1" id="$2" caller="${0##*/}" shown
  shown="$(bd -C "$root" show "$id" --json)" || return 1
  if ! printf '%s' "$shown" | jq -e '(if type=="array" then .[0] else . end) | objects' 2>/dev/null; then
    echo "$caller: bd show $id did not print JSON this script can read" >&2
    return 1
  fi
}

# brief_field <bead json> <key>: the value as text, a list joined with ", ", empty when absent.
brief_field() {
  jq -r --arg k "$2" '.[$k] // "" | if type=="array" then join(", ") else tostring end' <<<"$1"
}

# Free text, quoted: every line behind `> ', so a heading in a bead's notes cannot pass for one of
# the brief's own, and the whole reads as data rather than as part of the instruction.
brief_quoted() {
  if [[ -n "$1" ]]; then printf '%s\n' "$1" | sed 's/^/> /'; else printf '(none)\n'; fi
}

# brief_epics <root> <bead json> <drawings dir> (cb-lsbk.3): every epic above the bead, nearest
# first - its record (the acceptance its UX stage agreed) and its drawings, `docs/ui/<epic>-*' under
# the drawings dir, so `cb-e' never takes `cb-e.1-...''s or `cb-ex-...''s. An ancestor that is no
# epic is walked through and not printed. The reads are local `bd show's after the brief's pull, so
# they add nothing to its bounds. Advisory, and status 0 on every path: a failed read is said and
# ends the walk, never printed as "no epic above it".
brief_epics() {
  local root="$1" dir="$3" parent shown depth=0 found="" path drawings
  parent="$(brief_field "$2" parent)"
  while [[ -n "$parent" && $depth -lt 8 ]]; do
    depth=$((depth + 1))
    if ! shown="$(bd -C "$root" show "$parent" --json 2>/dev/null \
          | jq -ce '(if type=="array" then .[0] else . end) | objects' 2>/dev/null)"; then
      printf 'Above it, %s: could not read it, nor anything above it.\n' "$parent"
      return 0
    fi
    if [[ "$(brief_field "$shown" issue_type)" == epic ]]; then
      found=yes
      drawings=""
      for path in "$dir/docs/ui/$parent"-*; do
        if [[ -e "$path" ]]; then drawings+="- docs/ui/${path##*/}"$'\n'; fi
      done
      [[ -n "$drawings" ]] || drawings="None under docs/ui/$parent-*."$'\n'
      printf '#### %s [%s]: %s\n\nLabels: %s\n\nIts record:\n\n%s\n\nIts drawings:\n\n%s\n' \
        "$parent" "$(brief_field "$shown" status)" "$(brief_field "$shown" title)" \
        "$(l="$(brief_field "$shown" labels)"; printf '%s' "${l:-(none)}")" \
        "$(brief_quoted "$(brief_field "$shown" acceptance_criteria)")" "$drawings"
    fi
    parent="$(brief_field "$shown" parent)"
  done
  [[ -n "$found" ]] || echo "No epic above it."
  return 0
}
