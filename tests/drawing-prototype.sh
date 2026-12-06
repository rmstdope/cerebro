#!/usr/bin/env bash
#
# DRW-2, as a designer meets it: a prototype agreed with them is kept beside the drawings on
# delivery. A SYSTEM suite (.cerebro/test-architecture.md): the real `ux-deliver' delivers a drawing
# and a prototype from a throwaway consumer, with no fleet view shipping, and the suite then reads
# the origin's default branch. git is real; `gh' keeps one pull request and its merge really moves
# that branch; `bd' keeps one bead's assignee. The delivery's refusals and re-runs are
# tests/ux-deliver.sh's.
#
#     bash tests/drawing-prototype.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

stub="$work_dir/stub"
mkdir -p "$stub"

cat > "$stub/gh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
state="$(cat "$STUB_DIR/pr-state" 2>/dev/null || true)"
case "$1 $2" in
  "pr list")
    if [[ "$state" == OPEN ]]; then
      echo '[{"number":7,"state":"OPEN","createdAt":"2026-01-01T00:00:00Z","url":"u"}]'
    else
      echo '[]'
    fi ;;
  "pr create") echo OPEN > "$STUB_DIR/pr-state" ;;
  "pr checks") echo '[{"name":"Bash suites","bucket":"pass"}]' ;;
  "pr merge")
    # The pushed branch is a fast-forward of the default branch here.
    git push -q origin refs/remotes/origin/cb-x-mockup:refs/heads/main
    echo MERGED > "$STUB_DIR/pr-state" ;;
  "pr view") echo "$state" ;;
  *) echo "drawing-prototype stub: unexpected gh $*" >&2; exit 1 ;;
esac
STUB

cat > "$stub/bd" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
if [[ "$1" == -C ]]; then shift 2; fi
case "$1" in
  show) echo '[{"id":"cb-x","status":"open","assignee":"Xavier","labels":[]}]' ;;
  update | dolt) ;;
  *) echo "drawing-prototype stub: unexpected bd $*" >&2; exit 1 ;;
esac
STUB
chmod +x "$stub/gh" "$stub/bd"

consumer="$(consumer_new designer --origin --copy)"
printf '<!doctype html><title>Which layout?</title>\n' > "$work_dir/list.html"
printf '<!doctype html><title>Prototype</title><button>Open</button>\n' > "$work_dir/prototype-r2.html"
printf '## The mockup\n\ndocs/ui/cb-x-list.html, docs/ui/cb-x-prototype.html\n' > "$work_dir/record.md"

(cd "$consumer" && STUB_DIR="$stub" PATH="$stub:$PATH" UX_DELIVER_POLL=0 \
  GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.com \
  GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.com \
  bash .cerebro/cerebro/scripts/ux-deliver Xavier --bead cb-x --acceptance "$work_dir/record.md" \
    --mockup "$work_dir/list.html=cb-x-list.html" \
    --mockup "$work_dir/prototype-r2.html=cb-x-prototype.html") > "$work_dir/out" 2>&1 \
  || fail "the delivery succeeds: $(cat "$work_dir/out")"

git_q -C "$consumer" fetch -q origin main
for kept in list.html=cb-x-list.html prototype-r2.html=cb-x-prototype.html; do
  git -C "$consumer" show "origin/main:docs/ui/${kept#*=}" > "$work_dir/kept" 2>/dev/null \
    || fail "docs/ui/${kept#*=} is on the default branch: $(cat "$work_dir/out")"
  cmp -s "$work_dir/kept" "$work_dir/${kept%%=*}" || fail "docs/ui/${kept#*=} is kept exactly as agreed"
done
pass "DRW-2: an agreed prototype is kept beside the drawings on delivery"

suite_passed
