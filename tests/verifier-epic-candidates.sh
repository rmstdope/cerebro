#!/usr/bin/env bash
#
# Proves `scripts/verifier-epic-candidates`: epic families ready for one verification sweep, and
# `scripts/epic-family-members`: the ids in one of them.
#
# A family is listed when all children are closed and the epic or any child is still unverified.
# This includes OPEN eligible epics and CLOSED epics alike.
#
#     bash tests/verifier-epic-candidates.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

stub_dir="$work_dir/stub"
consumer="$work_dir/consumer"
mkdir -p "$stub_dir" "$consumer"

git init -q "$consumer"
mkdir -p "$consumer/.cerebro/cerebro"
for d in scripts agents skills hooks; do
  [ -d "$repo_root/$d" ] && cp -R "$repo_root/$d" "$consumer/.cerebro/cerebro/"
done

cat > "$stub_dir/bd" <<'STUB'
#!/usr/bin/env bash
stub_dir="STUB_DIR"
sub=""
skip=0
for a in "$@"; do
  if [ "$skip" = 1 ]; then skip=0; continue; fi
  case "$a" in
    -C) skip=1 ;;
    -*) ;;
    *) sub="$a"; break ;;
  esac
done
[ -n "$sub" ] || sub="unknown"
argv="$stub_dir/argv.$sub"
for a in "$@"; do printf 'ARG:%s\n' "$a" >> "$argv"; done
cat "$stub_dir/stdout.$sub"
STUB
sed -i.bak "s|STUB_DIR|$stub_dir|" "$stub_dir/bd" && rm -f "$stub_dir/bd.bak"
chmod +x "$stub_dir/bd"

set_stdout() { printf '%s' "$2" > "$stub_dir/stdout.$1"; }

run() {
  rm -f "$stub_dir"/argv.*
  PATH="$stub_dir:$PATH" bash "$consumer/.cerebro/cerebro/scripts/verifier-epic-candidates"
}

children_for() {
  # $1 epic id, as recorded by the last `bd children` call's argv.
  awk -v id="ARG:$1" '
    $0 == "ARG:children" {
      if ((getline first) > 0 && first == id) found = 1
      if ((getline second) > 0 && second == id) found = 1
    }
    END { exit !found }
  ' "$stub_dir/argv.children"
}

# --- includes an OPEN eligible epic and a CLOSED one when family is unverified ------------------
set_stdout list '[
  {"id":"ep-open","issue_type":"epic","status":"open","labels":[]},
  {"id":"ep-closed","issue_type":"epic","status":"closed","labels":["verification:passed"]},
  {"id":"ep-settled","issue_type":"epic","status":"closed","labels":["verification:not-needed"]},
  {"id":"ep-open-child","issue_type":"epic","status":"open","labels":[]}
]'
set_stdout children '[]'
# Dispatch per id by reading argv in order from the script itself.
cat > "$stub_dir/bd" <<'STUB'
#!/usr/bin/env bash
stub_dir="STUB_DIR"
sub=""
skip=0
for a in "$@"; do
  if [ "$skip" = 1 ]; then skip=0; continue; fi
  case "$a" in
    -C) skip=1 ;;
    -*) ;;
    *) sub="$a"; break ;;
  esac
done
[ -n "$sub" ] || sub="unknown"
argv="$stub_dir/argv.$sub"
for a in "$@"; do printf 'ARG:%s\n' "$a" >> "$argv"; done
if [ "$sub" = "children" ]; then
  id=""
  got_children=0
  for a in "$@"; do
    if [ "$got_children" = 1 ]; then id="$a"; break; fi
    [ "$a" = "children" ] && got_children=1
  done
  cat "$stub_dir/stdout.children.$id"
else
  cat "$stub_dir/stdout.$sub"
fi
STUB
sed -i.bak "s|STUB_DIR|$stub_dir|" "$stub_dir/bd" && rm -f "$stub_dir/bd.bak"
chmod +x "$stub_dir/bd"
set_stdout "children.ep-open" '[{"id":"ep-open.1","status":"closed","labels":[]}]'
set_stdout "children.ep-closed" '[{"id":"ep-closed.1","status":"closed","labels":["verification:pending"]}]'
set_stdout "children.ep-settled" '[{"id":"ep-settled.1","status":"closed","labels":["verification:passed"]}]'
set_stdout "children.ep-open-child" '[{"id":"ep-open-child.1","status":"open","labels":[]}]'

ids="$(run)"
grep -qxF "ep-open" <<<"$ids" || fail "open eligible epic with unverified family was not listed"
grep -qxF "ep-closed" <<<"$ids" || fail "closed eligible epic with unverified family was not listed"
if grep -qxF "ep-settled" <<<"$ids"; then fail "fully settled epic family was listed"; fi
if grep -qxF "ep-open-child" <<<"$ids"; then fail "epic with open child was listed"; fi
pass "lists due families across open and closed eligible epics"

# --- a childless epic is never an epic-family candidate -----------------------------------------
set_stdout list '[{"id":"ep-lone","issue_type":"epic","status":"closed","labels":[]}]'
set_stdout "children.ep-lone" '[]'
ids="$(run)"
[ -z "$ids" ] || fail "childless epic was listed: '$ids'"
pass "does not list a childless epic"

# --- it asks bd list for open+closed ------------------------------------------------------------
run >/dev/null
grep -qxF "ARG:open,closed" "$stub_dir/argv.list" || fail "bd list was not asked for open,closed"
pass "asks bd list for open and closed beads"

# --- event beads under a family are not members of it (cb-z330) --------------------------------
# `bd set-state` writes an event bead as a child of the bead it changed; it never carries a verdict.
set_stdout list '[
  {"id":"ep-events","issue_type":"epic","status":"closed","labels":["verification:passed"]},
  {"id":"ep-events-real","issue_type":"epic","status":"closed","labels":["verification:passed"]},
  {"id":"ep-only-events","issue_type":"epic","status":"closed","labels":[]}
]'
set_stdout "children.ep-events" '[
  {"id":"ep-events.1","issue_type":"task","status":"closed","labels":["verification:passed"]},
  {"id":"ep-events.2","issue_type":"task","status":"closed","labels":["verification:not-needed"]},
  {"id":"ep-events.3","issue_type":"event","status":"closed","labels":[]},
  {"id":"ep-events.4","issue_type":"event","status":"closed","labels":[]}
]'
set_stdout "children.ep-events-real" '[
  {"id":"ep-events-real.1","issue_type":"task","status":"closed","labels":["verification:passed"]},
  {"id":"ep-events-real.2","issue_type":"task","status":"closed","labels":[]},
  {"id":"ep-events-real.3","issue_type":"event","status":"open","labels":[]}
]'
set_stdout "children.ep-only-events" '[
  {"id":"ep-only-events.1","issue_type":"event","status":"closed","labels":[]}
]'
ids="$(run)"
bad=""
if grep -qxF "ep-events" <<<"$ids"; then bad+=" settled family listed for its event children;"; fi
grep -qxF "ep-events-real" <<<"$ids" || bad+=" family with a real unverified child (and an open event child) not listed;"
if grep -qxF "ep-only-events" <<<"$ids"; then bad+=" epic whose only children are events listed;"; fi
[ -z "$bad" ] || fail "event children counted as members:$bad"
pass "ignores event beads when judging a family"

# --- the shared table: which beads under an epic are its family (cb-7iv1) ----------------------
#
# tests/lib/epic-family.json is the rule every implementation answers. Its fixtures carry no
# verification labels, so every family is unverified and an epic is due exactly when it has a
# family and every member is closed: `family_closed`.
table="$repo_root/tests/lib/epic-family.json"
rows="$(jq -c '.[] | select(has("_") | not)' "$table")" || fail "could not read $table"
[ -n "$rows" ] || fail "$table has no rows"
bad=""
while IFS= read -r row; do
  name="$(jq -r '.name' <<<"$row")"
  epic_id="$(jq -r '.epic.id' <<<"$row")"
  want="$(jq -r '.family_closed' <<<"$row")"
  # `--exclude-type event` on the real `bd list` keeps events out of it, so the list is the epic.
  set_stdout list "$(jq -c '[.epic + {issue_type: "epic", labels: []}]' <<<"$row")"
  set_stdout "children.$epic_id" "$(jq -c '[.under[] + {labels: []}]' <<<"$row")"
  if ! ids="$(run)"; then
    bad="$bad
  $name: verifier-epic-candidates failed"
    continue
  fi
  got=false
  if grep -qxF "$epic_id" <<<"$ids"; then got=true; fi
  if [ "$got" != "$want" ]; then
    bad="$bad
  $name: listed is $got, family_closed is $want"
  fi
done <<<"$rows"
[ -z "$bad" ] || fail "verifier-epic-candidates disagrees with tests/lib/epic-family.json:$bad"
pass "answers every row of the epic-family table"

# --- the members of a family, by the same table (cb-eaaw) --------------------------------------
#
# `epic-family-members` is what Psylocke lists a due family with, so it answers `family` itself.
members() {
  PATH="$stub_dir:$PATH" bash "$consumer/.cerebro/cerebro/scripts/epic-family-members" "$@"
}
bad=""
while IFS= read -r row; do
  name="$(jq -r '.name' <<<"$row")"
  epic_id="$(jq -r '.epic.id' <<<"$row")"
  want="$(jq -r '.family[]' <<<"$row")"
  set_stdout "children.$epic_id" "$(jq -c '.under' <<<"$row")"
  if ! ids="$(members "$epic_id")"; then
    bad="$bad
  $name: epic-family-members failed"
    continue
  fi
  if [ "$ids" != "$want" ]; then
    bad="$bad
  $name: printed '$ids', family is '$want'"
  fi
done <<<"$rows"
[ -z "$bad" ] || fail "epic-family-members disagrees with tests/lib/epic-family.json:$bad"
pass "epic-family-members prints the family of every table row"

set_stdout "children.ep-garbled" 'not json'
for id in ep-garbled ep-unreadable; do
  status=0
  out="$(members "$id" 2>/dev/null)" || status=$?
  [ "$status" = 1 ] && [ -z "$out" ] || fail "$id: exit $status, output '$out'; wanted exit 1 and nothing"
done
pass "epic-family-members exits 1 on a failed or unreadable read"

for args in "" "--help" "ep-a ep-b"; do
  status=0
  # shellcheck disable=SC2086  # the words are the arguments under test
  members $args >/dev/null 2>&1 || status=$?
  [ "$status" = 2 ] || fail "arguments '$args': exit $status, wanted 2"
done
pass "epic-family-members refuses bad usage"

suite_passed
