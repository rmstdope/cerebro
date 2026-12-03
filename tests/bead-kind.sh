#!/usr/bin/env bash
#
# Proves `scripts/bead-kind`: the kind of bead a builder is handed, `bug' or `feature', which
# `launch' passes to `agents-conf --kind' (cb-ua6d.2).
#
#     bash tests/bead-kind.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

consumer="$(consumer_new repo --link bead-kind consumer-root)"
stub="$work_dir/stub"
mkdir -p "$stub"
cat > "$stub/bd" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$STUB_DIR/bd.log"
[ -f "$STUB_DIR/show.json" ] && cat "$STUB_DIR/show.json"
exit "${BD_EXIT:-0}"
STUB
chmod +x "$stub/bd"

status=0
run() {
  rm -f "$stub/bd.log"
  status=0
  out="$(STUB_DIR="$stub" PATH="$stub:$PATH" bash "$consumer/.cerebro/cerebro/scripts/bead-kind" "$@" 2>"$work_dir/err")" \
    || status=$?
}

echo '[{"id":"cb-b","labels":["bugfix","planned"]}]' > "$stub/show.json"
run cb-b
[[ $status -eq 0 && "$out" == bug ]] || fail "a bugfix bead is a bug, got $status '$out'"
log="$(cat "$stub/bd.log")"
[[ "$log" == *--readonly* && "$log" == *"-C $consumer "* && "$log" == *"show cb-b"* ]] \
  || fail "bd is asked read-only, at the consumer's root, for the bead, got: $log"
pass "a bead labelled bugfix is a bug"

for json in '[{"id":"cb-f","labels":["planned"]}]' '[{"id":"cb-f"}]'; do
  printf '%s\n' "$json" > "$stub/show.json"
  run cb-f
  [[ $status -eq 0 && "$out" == feature ]] || fail "$json is a feature, got $status '$out'"
done
pass "any other bead is a feature"

for broken in "BD_EXIT=1" "EMPTY"; do
  if [[ "$broken" == EMPTY ]]; then rm -f "$stub/show.json"; export BD_EXIT=0; else export BD_EXIT=1; fi
  run cb-x
  [[ $status -eq 1 && -z "$out" ]] || fail "$broken: a failed read is exit 1 with nothing on stdout, got $status '$out'"
  grep -q "cb-x" "$work_dir/err" || fail "$broken: the failure names the bead, got: $(cat "$work_dir/err")"
done
unset BD_EXIT
pass "a bead that cannot be read is exit 1, never a kind"

run
[[ $status -eq 2 ]] || fail "no bead is usage, got $status"
run a b
[[ $status -eq 2 ]] || fail "two beads is usage, got $status"
pass "usage is exit 2"

suite_passed
