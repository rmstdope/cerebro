#!/usr/bin/env bash
#
# Prints, as JSON, every epic eligible for closure - every child closed - so the fleet view can
# offer to close it, with the navigator confirming each one.
#
#     .cerebro/cerebro/scripts/sweep-epics.sh --json
#
# Read-only, like every sweep: no `bd close` here. `bd epic status --eligible-only` has already
# done the counting - every child of the epics this prints is closed - so there is no delivery
# judgement to make the way there is for a claim; the only question left is whether the close is
# stale enough to be safe (see "Epics left open under closed children" in `docs/cerebro-sweeps.md`):
# an implementer closes its parent within seconds of its last child, so a fresh close means an agent
# is still mid-cleanup, not that the epic was missed.
#
# An epic labelled `epic:review` is left out: its children closed and it waits, open, on the
# navigator's review of its rolled-up evidence (cb-zeih.9), which closes it. That is no missed close.
#
#   id                                the epic's id
#   title                             the epic's title, for the confirmation prompt
#   minutes_since_last_child_closed   minutes since the most recently closed child's `closed_at`,
#                                     or null if that could not be determined

set -uo pipefail

if [[ "${1:-}" != "--json" ]]; then
  echo "usage: .cerebro/cerebro/scripts/sweep-epics.sh --json" >&2
  exit 2
fi

# The shared checkout every worktree of the repository has in common — see
# scripts/consumer-root's header for the two roots and why a sweep needs the shared one, never the
# enclosing tree a bead worktree's own submodule copy would otherwise answer.
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

repo_root="$("$script_dir/consumer-root" --shared 2>/dev/null)" || {
  echo '{"error": "not in a git repository"}'
  exit 1
}

# ISO-8601 UTC ("2026-08-14T09:00:17Z") to a Unix timestamp. GNU date takes `-d`; BSD/macOS date
# has no such flag and wants `-j -f` with an explicit format instead - so try GNU first and fall
# back rather than branching on `uname`, which would miss a GNU coreutils install on macOS.
iso_to_epoch() {
  date -u -d "$1" +%s 2>/dev/null || date -u -j -f "%Y-%m-%dT%H:%M:%SZ" "$1" +%s 2>/dev/null
}

if ! epics_output="$(bd -C "$repo_root" epic status --eligible-only --json 2>/dev/null)" || [[ -z "$epics_output" ]]; then
  epics_output="[]"
fi

source "$script_dir/candidate-label-policy.sh"
if ! under_review="$(bd -C "$repo_root" list --status open --label "$epic_review_label" --json 2>/dev/null)" \
   || ! under_review="$(jq -c '[.[].id]' 2>/dev/null <<<"$under_review")"; then
  echo '{"error": "cannot read the epics waiting on their review"}'
  exit 1
fi

now_epoch="$(date -u +%s)"

entries=()
while IFS= read -r epic; do
  [[ -z "$epic" ]] && continue
  id="$(jq -r '.epic.id' <<<"$epic")"
  title="$(jq -r '.epic.title // ""' <<<"$epic")"
  if jq -e --arg id "$id" 'index($id) != null' >/dev/null <<<"$under_review"; then
    continue
  fi

  children_json="$(bd -C "$repo_root" children "$id" --json 2>/dev/null || echo "[]")"
  # The newest `closed_at` among closed children - eligibility already means every child is closed,
  # so this is "when did the last one land", not "are they all closed". `bd children` also returns
  # the `event` beads `bd set-state` files under the epic; they are not children, and one closed
  # after the last real child would make the close look fresh and hold the offer back. The rule
  # every implementation answers is tests/lib/epic-family.json (cb-cng9, cb-z330, cb-u64g, cb-7iv1).
  last_closed="$(jq -r '[.[] | select(.issue_type != "event" and .status == "closed") | .closed_at // empty] | sort | last // empty' <<<"$children_json")"

  minutes=null
  if [[ -n "$last_closed" ]]; then
    closed_epoch="$(iso_to_epoch "$last_closed" || true)"
    if [[ -n "$closed_epoch" ]]; then
      minutes=$(( (now_epoch - closed_epoch) / 60 ))
    fi
  fi

  entry="$(jq -n --arg id "$id" --arg title "$title" --argjson minutes "$minutes" \
    '{id: $id, title: $title, minutes_since_last_child_closed: $minutes}')"
  entries+=("$entry")
done < <(jq -c '.[]' <<<"$epics_output")

if [[ ${#entries[@]} -eq 0 ]]; then
  echo "[]"
else
  printf '%s\n' "${entries[@]}" | jq -s '.'
fi
