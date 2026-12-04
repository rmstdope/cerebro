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
