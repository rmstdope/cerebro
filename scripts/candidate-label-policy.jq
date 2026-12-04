def without_verifier_only_label($label):
  select((.labels // []) | index($label) | not);
# True when the bead carries any of the past-UX labels (`candidate-label-policy.sh`). `index` gives
# a position, and position 0 is truthy in jq, so `any` reads it correctly.
def past_ux($past):
  (.labels // []) as $labels | any($past[]; . as $label | $labels | index($label));
# The epic gate (`project-conf epic_ux on`, cb-lsbk.1), answered by `stage-candidates` and
# `assignable-beads` over a list from `work-beads --keep-split-epics`, and by the fleet view's
# `model::partition_beads_gated`; `tests/lib/epic-gate.json` holds all three to one table.
#
# A bead's ancestors are every dot-prefix of its id: `cb-a.1.2` is under `cb-a.1` and `cb-a`, the
# parentage rule `work-beads`' prefilter and `model.rs` use.
def ancestor_ids:
  (.id | split(".")) as $parts | [ range(1; $parts | length) as $n | $parts[0:$n] | join(".") ];
# The ids of the open epics that hold what is under them: not past UX, and not a bug.
def gate_holders($past; $bugfix):
  [ .[] | select(.issue_type == "epic" and (.status // "open") == "open")
        | select(past_ux($past) | not)
        | select((.labels // []) | index($bugfix) | not)
        | .id ];
# True when any epic above the bead is a holder.
def gate_held($holders):
  any(ancestor_ids[]; . as $a | $holders | index($a));
# The family lock (cb-lsbk.6), answered by `stage-candidates ux` alone and only under the epic gate:
# a family is the beads sharing one direct parent by id prefix (`cb-a.1` and `cb-a.2`; `cb-a.1.1`
# is another), so two UX agents never design pieces of one epic, and its drawings, at once. The lock
# is per family, not per drawing, on purpose. A top-level bead has no family.
def family_id:
  (.id | split(".")) as $parts | if ($parts | length) > 1 then $parts[0:-1] | join(".") else null end;
# The families held by an open bead not past UX with an assignee: a UX agent designing it, or
# `ship` merging its drawing (`mockup:shipping`, reassigned to `ship`). A parked bead (`human`)
# holds nothing, and nor does an unassigned drawing waiting for the UX queue again, so two of them
# never lock each other out.
def family_holders($past; $human):
  [ .[] | select((.labels // []) | index($human) | not)
        | select(past_ux($past) | not)
        | select((.assignee // "") != "")
        | select(family_id != null)
        | {family: family_id, id} ];
# True when a sibling holds the bead's family; the holder itself is not locked out by its own hold.
def family_locked($holders):
  family_id as $f | .id as $id
  | $f != null and any($holders[]; .family == $f and .id != $id);
