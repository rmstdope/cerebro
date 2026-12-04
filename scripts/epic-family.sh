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
# `epic_family_members` filters such an array, read by its caller, the same way: for a caller that
# had to make the `bd children` call itself (`ux-brief`, to bound it with no subshell left behind).
#
# `epic_family_close_parents <root> <id> <delivery> [<actor>]`, called once <id> is closed, closes
# its parent when every member of that family is closed, and then the same one level up. <delivery>
# ends each close reason and may be empty. It prints `closed <parent>` for each, and
# `open <parent>: <ids>` for the one the walk stops at; a bead with no parent prints nothing. A
# failed read or close returns 1 with the reason on stderr, leaving that parent and those above it.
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
  epic_family_members "$children"
}

epic_family_members() {
  jq -c '[.[] | select(.issue_type != "event")]' <<<"$1"
}

epic_family_close_parents() {
  local root="$1" current="$2" delivery="$3" actor="${4:-}" caller="${0##*/}"
  local shown parent children open flags=()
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
    if ! bd ${flags[@]+"${flags[@]}"} -C "$root" close "$parent" \
         --reason "All children closed; last was $current$delivery" >/dev/null; then
      echo "$caller: bd close failed for $parent" >&2
      return 1
    fi
    echo "closed $parent"
    current="$parent"
  done
}
