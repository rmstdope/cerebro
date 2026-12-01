# Sourced, never run: the children of a bead that are members of its epic family, and the close of
# the parents a delivered bead finishes.
#
#     source "$script_dir/epic-family.sh"
#     children="$(epic_family_children "$root" "$id")" || exit 1
#     epic_family_close_parents "$root" "$id" ", delivered in PR #7" ship
#
# `epic_family_children` prints the JSON array `bd children <id> --json` returns, with the `event` beads dropped:
# `bd set-state` files its audit record as an event under the bead it changed, with a dotted
# child id, and an event is never a member of a family. That rule is tests/lib/epic-family.json,
# which every implementation answers. A failed or non-JSON read returns 1 with the reason on
# stderr, never an empty family.
#
# `epic_family_close_parents <root> <id> <delivery> [<actor>]`, called once <id> is closed, closes
# its parent when every member of that family is closed, and then the same one level up. <delivery>
# ends each close reason and may be empty. It prints `closed <parent>` for each, and
# `open <parent>: <ids>` for the one the walk stops at; a bead with no parent prints nothing. A
# failed read or close returns 1 with the reason on stderr, leaving that parent and those above it.
# A parent `review-needed epic` says waits on the navigator's review of its rolled-up evidence
# (cb-zeih.9) is not closed: it is labelled `epic:review` (the `await_epic_review` hand-off), the
# walk prints `review <parent>` and stops; `epic-review approve` closes it and walks on.
# Callers run it under `||`, where errexit is off, so every command in it checks itself.

epic_family_children() {
  local root="$1" id="$2" caller="${0##*/}" children
  if ! children="$(bd -C "$root" children "$id" --json)"; then
    echo "$caller: bd children failed for $id" >&2
    return 1
  fi
  if ! jq -e 'type == "array"' >/dev/null 2>&1 <<<"$children"; then
    echo "$caller: bd children printed something that is not JSON for $id" >&2
    return 1
  fi
  jq -c '[.[] | select(.issue_type != "event")]' <<<"$children"
}

epic_family_close_parents() {
  local root="$1" current="$2" delivery="$3" actor="${4:-}" caller="${0##*/}"
  local here review shown parent children open flags=()
  here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)" || return 1
  [[ -z "$actor" ]] || flags=(--actor "$actor")
  while :; do
    if ! shown="$(bd -C "$root" show "$current" --json)" \
       || ! parent="$(jq -r '(if type == "array" then .[0] else . end) | .parent // empty' <<<"$shown")"; then
      echo "$caller: bd show failed for $current" >&2
      return 1
    fi
    [[ -n "$parent" ]] || return 0
    children="$(epic_family_children "$root" "$parent")" || return 1
    open="$(jq -r 'map(select(.status != "closed") | .id) | join(" ")' <<<"$children")" || return 1
    if [[ -n "$open" ]]; then
      echo "open $parent: $open"
      return 0
    fi
    if ! review="$("$here/review-needed" epic "$parent")" || [[ "$review" != yes && "$review" != no ]]; then
      echo "$caller: cannot tell whether $parent waits on the navigator's epic review" >&2
      return 1
    fi
    if [[ "$review" == yes ]]; then
      if ! ( source "$here/candidate-label-policy.sh" && route_flags_for await_epic_review &&
             bd ${flags[@]+"${flags[@]}"} -C "$root" update "$parent" "${route_flags[@]}" >/dev/null ); then
        echo "$caller: bd update failed for $parent" >&2
        return 1
      fi
      echo "review $parent"
      return 0
    fi
    if ! bd ${flags[@]+"${flags[@]}"} -C "$root" close "$parent" \
         --reason "All children closed; last was $current$delivery" >/dev/null; then
      echo "$caller: bd close failed for $parent" >&2
      return 1
    fi
    echo "closed $parent"
    current="$parent"
  done
}
