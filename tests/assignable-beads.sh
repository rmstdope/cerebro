#!/usr/bin/env bash
#
# Proves `scripts/assignable-beads`: the one place "which UX-agreed beads may a producer be given" is
# answered (cb-10d.1). The fleet view's work reader and `scripts/assign-bead` both call it, so they
# cannot disagree about what a builder may take.
#
#     bash tests/assignable-beads.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

consumer="$(consumer_new repo --link assignable-beads consumer-root candidate-label-policy.jq project-conf)"
stub="$work_dir/stub"
mkdir -p "$stub"
cat > "$stub/bd" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$STUB_DIR/bd.log"
case " $* " in
  *" list "*) [ -z "${BD_LIST_EXIT:-}" ] || exit "$BD_LIST_EXIT"
              [ -f "$STUB_DIR/list.json" ] && cat "$STUB_DIR/list.json" ;;
  *) [ -f "$STUB_DIR/ready.json" ] && cat "$STUB_DIR/ready.json" ;;
esac
exit "${BD_EXIT:-0}"
STUB
chmod +x "$stub/bd"

run() {
  rm -f "$stub/bd.log"
  STUB_DIR="$stub" PATH="$stub:$PATH" bash "$consumer/.cerebro/cerebro/scripts/assignable-beads" "$@"
}

# --- prints the ready UX-agreed beads sorted by priority then id -------------------------------

cat > "$stub/ready.json" <<'JSON'
[{"id":"cb-c","priority":1,"title":"c","labels":["ux:agreed"]},
 {"id":"cb-b","priority":0,"updated_at":"2026-01-02T03:04:05Z","title":"b","labels":["ux:agreed"]},
 {"id":"cb-a","priority":1,"title":"a","labels":["ux:agreed"]}]
JSON
out="$(run)"
[[ "$(jq -c . <<<"$out")" == '[{"id":"cb-b","priority":0,"updated_at":"2026-01-02T03:04:05Z"},{"id":"cb-a","priority":1,"updated_at":null},{"id":"cb-c","priority":1,"updated_at":null}]' ]] \
  || fail "the ready beads come back sorted by priority then id, got $out"
log="$(cat "$stub/bd.log")"
for want in --readonly " ready " "--exclude-label human" \
            "--exclude-label verdict:stale" "--exclude-label bugfix" \
            "--exclude-type epic" "-n 0" "--unassigned"; do
  [[ "$log" == *"$want"* ]] || fail "bd is asked with $want, got: $log"
done
[[ "$log" != *"--exclude-label planned"* ]] \
  || fail "planned is not excluded at bd, since a reopened rework bead carries it: $log"
pass "prints the ready UX-agreed beads sorted by priority then id"
pass "an assigned UX-agreed bead is never assignable (bd ready --unassigned)"

# --- an unclaimed planned bead is a producer's own returned plan ---------------------------------
#
# `planned` is added by the producer under its claim, so an unclaimed one is a plan a producer left
# behind: `reopen-failed --fault build` (rework, cb-gc45) or a session that died and was unclaimed
# (cb-lcfq). Both are producer work; the planner whose plans this once guarded against is retired.

cat > "$stub/ready.json" <<'JSON'
[{"id":"cb-rework","priority":0,"labels":["ux:agreed","planned","verification:failed"]},
 {"id":"cb-orphan","priority":0,"labels":["ux:agreed","planned"]},
 {"id":"cb-fresh","priority":1,"labels":["ux:agreed"]}]
JSON
out="$(run)"
[[ "$(jq -c '[.[].id]' <<<"$out")" == '["cb-orphan","cb-rework","cb-fresh"]' ]] \
  || fail "every unclaimed planned bead with a stage label is assignable, got $out"
pass "a planned bead a producer left behind is assignable, rework or orphan"

# --- ux:none is the other way past the UX stage ---------------------------------------------------
#
# The navigator said at filing that nothing a person sees changes (cb-uump), so there is no
# experience to agree; a producer takes it as it would an agreed bead. A bead with neither label is
# still waiting for a designer, however ready `bd ready` says it is.

cat > "$stub/ready.json" <<'JSON'
[{"id":"cb-none","priority":1,"labels":["ux:none"]},
 {"id":"cb-agreed","priority":1,"labels":["ux:agreed"]},
 {"id":"cb-unagreed","priority":0,"labels":[]},
 {"id":"cb-nolabels","priority":0}]
JSON
out="$(run)"
[[ "$(jq -c '[.[].id]' <<<"$out")" == '["cb-agreed","cb-none"]' ]] \
  || fail "ux:none and ux:agreed are assignable, a bead with neither is not, got $out"
log="$(cat "$stub/bd.log")"
[[ "$log" != *"--label ux:agreed"* ]] \
  || fail "the stage label is not asked of bd, since either of two labels admits a bead: $log"
pass "a bead filed as touching nothing a person sees is assignable without a UX pass"

# --- an unranked bead reaches no producer ------------------------------------------------------
#
# P4 means the navigator has not ranked it (beads-workflow, *Writing a good bead*), and only Cerebro
# touches a P4 bead. The fleet view hands a producer this list's first entry, so the filter has to be
# here: on 2026-09-24 this repository's own fleet built two P4 beads, one straight onto main.

cat > "$stub/ready.json" <<'JSON'
[{"id":"cb-unranked","priority":4,"labels":["ux:none"]},
 {"id":"cb-nopriority","labels":["ux:agreed"]},
 {"id":"cb-ranked","priority":3,"labels":["ux:agreed"]}]
JSON
out="$(run)"
[[ "$(jq -c '[.[].id]' <<<"$out")" == '["cb-ranked"]' ]] \
  || fail "a P4 or unprioritised bead is never assignable, got $out"
pass "an unranked bead reaches no producer"

# --- a bead handed back to the verifier is hers until she looks (cb-wf24) -----------------------
cat > "$stub/ready.json" <<'JSON'
[{"id":"cb-handed","priority":0,"labels":["ux:agreed","verification:failed","second-look"]},
 {"id":"cb-fresh","priority":1,"labels":["ux:agreed"]}]
JSON
out="$(run)"
[[ "$(jq -c '[.[].id]' <<<"$out")" == '["cb-fresh"]' ]] \
  || fail "a second-look bead is never assignable, got $out"
log="$(cat "$stub/bd.log")"
[[ "$log" == *"--exclude-label second-look"* ]] || fail "bd is asked to exclude second-look: $log"
pass "a bead handed back to the verifier is not assignable"

# --- an epic's plan comes before its children (cb-zeih.8) ------------------------------------------
#
# Under `plan_review epics` or `all`, an epic none of whose children has started, and whose plan the
# navigator has not approved, is a producer's plan-only pass; its children wait until it is approved.

declare_plan() { printf 'plan_review %s\n' "$1" > "$consumer/.cerebro/project.conf"; }
cat > "$stub/ready.json" <<'JSON'
[{"id":"cb-e.1","priority":1,"labels":["ux:agreed"]},
 {"id":"cb-f.1","priority":1,"labels":["ux:agreed"]},
 {"id":"cb-loose","priority":2,"labels":["ux:none"]}]
JSON
cat > "$stub/list.json" <<'JSON'
[{"id":"cb-e","issue_type":"epic","status":"open","priority":1,"updated_at":"t-e","labels":null},
 {"id":"cb-e.1","issue_type":"task","status":"open","parent":"cb-e","priority":1},
 {"id":"cb-e.2","issue_type":"task","status":"open","parent":"cb-e","priority":1},
 {"id":"cb-f","issue_type":"epic","status":"open","priority":2,"metadata":{"plan_approved":"abc"}},
 {"id":"cb-f.1","issue_type":"task","status":"open","parent":"cb-f","priority":1},
 {"id":"cb-g","issue_type":"epic","status":"open","priority":2},
 {"id":"cb-g.1","issue_type":"task","status":"closed","parent":"cb-g"},
 {"id":"cb-g.2","issue_type":"task","status":"open","parent":"cb-g"},
 {"id":"cb-h","issue_type":"epic","status":"open","priority":2},
 {"id":"cb-i","issue_type":"epic","status":"open","priority":2,"labels":["plan:review"]},
 {"id":"cb-i.1","issue_type":"task","status":"open","parent":"cb-i"},
 {"id":"cb-j","issue_type":"epic","status":"open","priority":2,"labels":["human"]},
 {"id":"cb-j.1","issue_type":"task","status":"open","parent":"cb-j"},
 {"id":"cb-k","issue_type":"epic","status":"open","priority":4},
 {"id":"cb-k.1","issue_type":"task","status":"open","parent":"cb-k"},
 {"id":"cb-l","issue_type":"epic","status":"open","priority":2,"assignee":"Storm"},
 {"id":"cb-l.1","issue_type":"task","status":"open","parent":"cb-l"},
 {"id":"cb-m","issue_type":"epic","status":"in_progress","priority":2},
 {"id":"cb-m.1","issue_type":"task","status":"open","parent":"cb-m"}]
JSON
for mode in epics all; do
  declare_plan "$mode"
  out="$(run)"
  [[ "$(jq -c '[.[] | [.id, .priority, .updated_at]]' <<<"$out")" == '[["cb-e",1,"t-e"],["cb-f.1",1,null],["cb-loose",2,null]]' ]] \
    || fail "under plan_review $mode an unplanned epic is offered and its children held, got $out"
  [[ "$(cat "$stub/bd.log")" == *"list --all --json -n 0"* ]] || fail "the whole board is read under $mode: $(cat "$stub/bd.log")"
done
pass "an epic whose plan is unapproved is a producer's, and its children wait for the plan"
pass "an approved, started, childless, parked, held, unranked or taken epic is not offered"

for mode in none ""; do
  declare_plan "$mode"
  [[ -n "$mode" ]] || rm -f "$consumer/.cerebro/project.conf"
  out="$(run)"
  [[ "$(jq -c '[.[].id]' <<<"$out")" == '["cb-e.1","cb-f.1","cb-loose"]' ]] \
    || fail "without an epic plan review (${mode:-unset}) the queue is unchanged, got $out"
  [[ "$(cat "$stub/bd.log")" != *" list "* ]] || fail "no board read without an epic plan review"
done
pass "without an epic plan review the queue is today's"

declare_plan epics
status=0
out="$(BD_LIST_EXIT=1 run 2>/dev/null)" || status=$?
[[ $status -eq 1 && -z "$out" ]] || fail "a failed board read is exit 1 with nothing on stdout, got $status: $out"
pass "a failed board read under an epic plan review is exit 1"

# A real board carries every bead's design and notes: megabytes, past any argument limit, so the
# board may never reach jq as an argument.
jq -c '.[0].design = ("x" * 2097152)' "$stub/list.json" > "$stub/list.big" && mv "$stub/list.big" "$stub/list.json"
out="$(run)" || fail "a board over 2 MB is read, got exit $?"
[[ "$(jq -c '[.[].id]' <<<"$out")" == '["cb-e","cb-f.1","cb-loose"]' ]] \
  || fail "a board over 2 MB gives the same queue, got $out"
pass "a board of any size is read"
rm -f "$consumer/.cerebro/project.conf" "$stub/list.json"

# --- retired and unknown roles are usage errors --------------------------------------------------

status=0
out="$(run implementer 2>/dev/null)" || status=$?
[[ $status -eq 2 && -z "$out" ]] || fail "the retired implementer role is exit 2 with nothing on stdout, got $status: $out"
pass "the retired implementer role is refused"

status=0
out="$(run --all 2>/dev/null)" || status=$?
[[ $status -eq 2 && -z "$out" ]] || fail "an unknown argument is exit 2 with nothing on stdout, got $status: $out"
pass "an unknown argument is a usage error"

# --- a bd failure is exit 1 with nothing on stdout ----------------------------------------------

status=0
out="$(BD_EXIT=1 run 2>/dev/null)" || status=$?
[[ $status -eq 1 && -z "$out" ]] || fail "a bd failure is exit 1 with nothing on stdout, got $status: $out"
pass "a bd failure is exit 1 with nothing on stdout"

suite_passed
