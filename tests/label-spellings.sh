#!/usr/bin/env bash
#
# Proves `scripts/label-spellings' refuses a route label spelled outside the label policy and its
# Rust twin (cb-q7za), and that the live tree spells none.
#
#     bash tests/label-spellings.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

script="$repo_root/scripts/label-spellings"
[[ -x "$script" ]] || fail "scripts/label-spellings is missing or not executable"

tree="$work_dir/tree"
mkdir -p "$tree/scripts" "$tree/fleet-view/src"
cp "$script" "$tree/scripts/"
cp "$repo_root/scripts/candidate-label-policy.sh" "$tree/scripts/"

run() {
  status=0
  out="$("$tree/scripts/label-spellings" 2>&1)" || status=$?
}

cat > "$tree/scripts/allowed" <<'EOS'
# index("bugfix") in a comment is prose
echo "it was reopened by a failed verification; the bugfix and the human"
jq --arg bugfix "$bugfix_label" 'index($bugfix)'
log '{"human": 1}' # not-a-label: a log field
EOS
cat > "$tree/fleet-view/src/labels.rs" <<'EOS'
pub const BUGFIX_LABEL: &str = "bugfix";
EOS
cat > "$tree/fleet-view/src/ok.rs" <<'EOS'
// l == "bugfix"
#[cfg(test)]
mod some_tests {
    const A: &str = "bugfix";
}
EOS
run
[[ $status -eq 0 && -z "$out" ]] || fail "allowed spellings were refused ($status): $out"
pass "comments, messages, the twin and test modules may name a label"

while IFS= read -r line; do
  printf '%s\n' "$line" > "$tree/scripts/offender"
  run
  [[ $status -eq 1 && "$out" == "scripts/offender:1:"* ]] || fail "not refused ($status): $line -> $out"
done <<'EOS'
jq 'index("bugfix")'
  *,verification:failed,*)
bd set-state "$bead" verification=failed --reason x
bd list --label bugfix
bd update x --add-label=human
label='ux:agreed'
bd list --label-any "verification:failed,$x" --json
bd list --label-any "$x,human"
EOS
rm "$tree/scripts/offender"
pass "every spelling form in a script is refused"

cat > "$tree/fleet-view/src/bad.rs" <<'EOS'
#[cfg(test)]
mod early_tests {
}
fn f(l: &str) -> bool { l == "verification:failed" }
EOS
run
[[ $status -eq 1 && "$out" == "fleet-view/src/bad.rs:4:"* ]] || fail "rust spelling not refused ($status): $out"
rm "$tree/fleet-view/src/bad.rs"
pass "a spelling in the fleet view is refused, after a test module too"

echo "other_label='x'" >> "$tree/scripts/candidate-label-policy.sh"
run
[[ $status -eq 2 ]] || fail "a label the check cannot read answered $status: $out"
pass "a label declared in another shape is a refusal"

echo 'return 1' > "$tree/scripts/candidate-label-policy.sh"
run
[[ $status -eq 2 ]] || fail "an unreadable policy answered $status: $out"
pass "an unreadable policy is a refusal, never a clean answer"

status=0
out="$("$script" 2>&1)" || status=$?
[[ $status -eq 0 ]] || fail "this tree spells a route label outside the policy ($status):
$out"
pass "the live tree spells no route label outside the policy"

suite_passed
