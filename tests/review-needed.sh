#!/usr/bin/env bash
set -euo pipefail
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

c="$(consumer_new review --origin --copy)"
stub="$work_dir/stub"
mkdir -p "$stub"
cat > "$stub/bd" <<'STUB'
#!/usr/bin/env bash
if [[ "$*" == *" missing "* ]]; then exit 1; fi
printf '[{"id":"%s","issue_type":"%s","labels":%s}]\n' "$BEAD" "$TYPE" "$LABELS"
STUB
chmod +x "$stub/bd"
export PATH="$stub:$PATH" BEAD=cb-x TYPE=task LABELS='[]'
script="$c/.cerebro/cerebro/scripts/review-needed"
printf 'plan_review = epics\nimpl_review = critical\n' > "$c/.cerebro/project.conf"
printf 'one\ntwo\nthree\n' > "$c/file.txt"
git_q -C "$c" add file.txt
git_q -C "$c" commit -q -m change
head="$(git -C "$c" rev-parse HEAD)"
answer() { (cd "$c" && bash "$script" "$@"); }
[[ "$(answer plan cb-x)" == no ]] || fail "a non-epic plan is not reviewed"
TYPE=epic
[[ "$(answer plan cb-x)" == yes && "$(answer impl cb-x "$head")" == yes ]] || fail "epic review"
TYPE=task
[[ "$(answer impl cb-x "$head")" == no ]] || fail "unset critical criteria do not trigger"
LABELS='["review:navigator"]'
[[ "$(answer impl cb-x "$head")" == yes ]] || fail "explicit mark triggers critical review"
LABELS='[]'
echo 'critical_paths ^file\.txt$' >> "$c/.cerebro/project.conf"
[[ "$(answer impl cb-x "$head")" == yes ]] || fail "critical path triggers"
printf 'plan_review all\nimpl_review critical\ncritical_lines 1\n' > "$c/.cerebro/project.conf"
[[ "$(answer plan cb-x)" == yes && "$(answer impl cb-x "$head")" == yes ]] || fail "all plans and line threshold"
printf 'plan_review none\nimpl_review critical\ncritical_lines 2\n' > "$c/.cerebro/project.conf"
[[ "$(answer plan cb-x)" == no && "$(answer impl cb-x "$head")" == no ]] || fail "threshold is strict"
printf 'a\nb\n' > "$c/two.txt"
printf '\0\1\2' > "$c/blob.bin"
git_q -C "$c" add two.txt blob.bin
git_q -C "$c" commit -q -m more
both="$(git -C "$c" rev-parse HEAD)"
printf 'plan_review none\nimpl_review critical\ncritical_lines=3\n' > "$c/.cerebro/project.conf"
[[ "$(answer impl cb-x "$both")" == yes ]] || fail "lines are summed across every changed file"
printf 'plan_review none\nimpl_review critical\ncritical_lines 4\n' > "$c/.cerebro/project.conf"
[[ "$(answer impl cb-x "$both")" == no ]] || fail "a binary file adds no lines"
printf 'plan_review none\nimpl_review critical\ncritical_paths \\.bin$\n' > "$c/.cerebro/project.conf"
[[ "$(answer impl cb-x "$both")" == yes ]] || fail "a binary file still matches a critical path"
printf 'plan_review none\nimpl_review all\n' > "$c/.cerebro/project.conf"
[[ "$(answer impl cb-x "$head")" == yes ]] || fail "all implementation reviews"
if answer impl missing "$head" >/dev/null 2>&1; then fail "failed board read must not return a decision"; fi
if answer impl cb-x bad-revision >/dev/null 2>&1; then fail "bad revision must not return a decision"; fi
pass "review decisions honor policies, criteria and failed reads"

# An epic's rolled-up review (cb-zeih.9): yes for an epic whenever impl_review reaches epics.
for policy in epics critical all; do
  printf 'plan_review none\nimpl_review %s\n' "$policy" > "$c/.cerebro/project.conf"
  TYPE=epic
  [[ "$(answer epic cb-x)" == yes ]] || fail "impl_review $policy reviews an epic's evidence"
  TYPE=task
  [[ "$(answer epic cb-x)" == no ]] || fail "impl_review $policy gives no epic review to a task"
done
printf 'plan_review none\nimpl_review none\n' > "$c/.cerebro/project.conf"
TYPE=epic
[[ "$(answer epic cb-x)" == no ]] || fail "impl_review none reviews no epic"
: > "$c/.cerebro/project.conf"
[[ "$(answer epic cb-x)" == no ]] || fail "a project declaring no review preferences keeps closing its epics"
printf 'impl_review sometimes\n' > "$c/.cerebro/project.conf"
if answer epic cb-x >/dev/null 2>&1; then fail "an invalid impl_review must not answer an epic review"; fi
printf 'impl_review all\n' > "$c/.cerebro/project.conf"
if answer epic missing >/dev/null 2>&1; then fail "a failed board read must not answer an epic review"; fi
if answer epic cb-x extra >/dev/null 2>&1; then fail "epic takes the bead alone"; fi
pass "review-needed epic: yes for an epic under epics, critical or all"
suite_passed
