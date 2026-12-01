#!/usr/bin/env bash
# evidence-version and evidence-collect (cb-zeih.4): the facts a machine can check, collected at the
# reviewed code head, and the version they are anchored to.
set -euo pipefail
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

scripts=(evidence-version evidence-collect consumer-root project-conf default-branch)

# A consumer on a feature branch off origin/main, with evidence for cb-x not yet committed.
fixture() {
  local c
  c="$(consumer_new "$1" --origin --link "${scripts[@]}")"
  mkdir -p "$c/src" "$c/tests/lib" "$c/.cerebro/evidence"
  printf 'echo old\n' > "$c/src/app.sh"
  cat > "$c/Cargo.toml" <<'EOF'
[package]
name = "x"

[dependencies]
serde = "1"
EOF
  cat > "$c/.cerebro/requirements.md" <<'EOF'
# Requirements

APP-1  The app says new.
       Proven by: tests/new.sh, tests/other.sh
APP-2  Nothing proves this.
       Proven by: nothing yet
APP-3  Old.
       Proven by: tests/old.sh
EOF
  cat > "$c/.cerebro/project.conf" <<'EOF'
default_branch main
gate_fast bash tests/gate.sh
test_file_command bash tests/run.sh {}
test_code_paths ^tests/
production_code_paths ^src/
EOF
  printf 'exit 0\n' > "$c/tests/gate.sh"
  printf 'case "$1" in tests/lib/*) exit 125 ;; esac\nbash "$1"\n' > "$c/tests/run.sh"
  printf 'echo old test\n' > "$c/tests/old.sh"
  printf '.cerebro/cerebro\n' > "$c/.gitignore"
  git_q -C "$c" add -A
  git_q -C "$c" commit -q -m base
  git_q -C "$c" push -q origin main
  git_q -C "$c" checkout -q -b cb-x-feature
  printf 'echo new\n\n' > "$c/src/app.sh"
  printf '[ "$(bash src/app.sh)" = new ]\n\n# a comment\n' > "$c/tests/new.sh"
  printf 'helper=1\n' > "$c/tests/lib/helper.sh"
  printf 'echo old test\necho still passes\n' > "$c/tests/old.sh"
  cat >> "$c/Cargo.toml" <<'EOF'
anyhow = "1"

[target.'cfg(unix)'.dev-dependencies]
libc = "0.2"
EOF
  git_q -C "$c" add -A
  git_q -C "$c" commit -q -m change
  printf '{"version":1,"title":"x","decisions":[],"unverified":[],"sections":{}}\n' > "$c/.cerebro/evidence/cb-x.json"
  echo "$c"
}

version() { "$1/.cerebro/cerebro/scripts/evidence-version" cb-x; }

# --- evidence-version -------------------------------------------------------------------------------

c="$(fixture version)"
head="$(git -C "$c" rev-parse HEAD)"
read -r commit patch < <(version "$c")
[ "$commit" = "$head" ] || fail "an uncommitted evidence file anchors on HEAD, got $commit"
[[ "$patch" =~ ^[0-9a-f]{40}$ ]] || fail "the patch is a patch-id, got '$patch'"

git_q -C "$c" add -A && git_q -C "$c" commit -q -m evidence
mkdir -p "$c/docs/retrospectives" && echo r > "$c/docs/retrospectives/cb-x.md"
git_q -C "$c" add -A && git_q -C "$c" commit -q -m retro
read -r commit2 patch2 < <(version "$c")
[ "$commit2" = "$head" ] || fail "evidence-only and retrospective commits do not move the reviewed version"
[ "$patch2" = "$patch" ] || fail "evidence-only commits keep the patch"
pass "evidence-only and retrospective commits keep the reviewed version"

# Caught up with main: a merge commit is the new code head, with the same net change.
up="$work_dir/version-up"
git_q -C "$up" pull -q origin main
echo upstream > "$up/other.txt"
git_q -C "$up" add other.txt && git_q -C "$up" commit -q -m upstream && git_q -C "$up" push -q origin main
git_q -C "$c" fetch -q origin
git_q -C "$c" merge -q --no-edit origin/main
read -r commit3 patch3 < <(version "$c")
[ "$commit3" = "$(git -C "$c" rev-parse HEAD)" ] || fail "a catch-up merge is the new code head"
[ "$patch3" = "$patch" ] || fail "a catch-up merge keeps the patch"
pass "a catch-up merge keeps the patch"

# Squashed onto main: the squash commit carries code and evidence together.
git_q -C "$c" checkout -q main
git_q -C "$c" merge -q --ff-only origin/main
git_q -C "$c" merge -q --squash cb-x-feature >/dev/null
git_q -C "$c" commit -q -m "feat(cb-x): squash"
git_q -C "$c" push -q origin main
echo later > "$c/later.txt" && git_q -C "$c" add later.txt && git_q -C "$c" commit -q -m later
git_q -C "$c" push -q origin main
squash="$(git -C "$c" rev-parse HEAD~1)"
read -r commit4 patch4 < <(version "$c")
[ "$commit4" = "$squash" ] || fail "on main the reviewed version is the bead's squash commit, got $commit4"
[ "$patch4" = "$patch" ] || fail "the squash commit has the reviewed patch"
pass "the squash commit on main carries the reviewed patch"

git_q -C "$c" checkout -q cb-x-feature
echo 'echo newer' > "$c/src/app.sh" && git_q -C "$c" commit -q -am "more code"
read -r _ patch5 < <(version "$c")
[ "$patch5" != "$patch" ] || fail "a code commit changes the patch"
pass "a code commit changes the patch"

echo 'echo ne wer' > "$c/src/app.sh" && git_q -C "$c" commit -q -am "two words"
read -r _ patch6 < <(version "$c")
echo 'echo newer' > "$c/src/app.sh" && git_q -C "$c" commit -q -am "one word, by whitespace alone"
read -r _ patch7 < <(version "$c")
[ "$patch7" != "$patch6" ] || fail "a whitespace-only code commit changes the patch"
pass "a whitespace-only code commit changes the patch"

# --- evidence-collect -------------------------------------------------------------------------------

collect() { "$1/.cerebro/cerebro/scripts/evidence-collect" cb-x; }
fact() { jq -c "$2" "$1/.cerebro/evidence/cb-x.json"; }

c="$(fixture collect)"
collect "$c" > "$work_dir/collect.out" 2>&1 || { cat "$work_dir/collect.out" >&2; fail "the collector ran on a clean tree"; }
read -r commit patch < <(version "$c")
[ "$(fact "$c" .checked.commit)" = "\"$commit\"" ] || fail "checked.commit is the reviewed code head"
[ "$(fact "$c" .checked.patch)" = "\"$patch\"" ] || fail "checked.patch is evidence-version's patch"
[ "$(fact "$c" .checked.base)" = "\"$(git -C "$c" merge-base HEAD origin/main)\"" ] || fail "checked.base is the merge base"
[ "$(fact "$c" .title)" = '"x"' ] || fail "the producer's evidence is kept"
[ "$(fact "$c" .checked.facts.gate.passed)" = true ] || fail "a passing gate is recorded"
[ "$(fact "$c" '.checked.facts.tests.items')" = '[{"file":"tests/new.sh","base":"failed","head":"passed"},{"file":"tests/old.sh","base":"passed","head":"passed"}]' ] ||
  fail "each changed test file is run on base and head, helpers left out: $(fact "$c" .checked.facts.tests.items)"
[ "$(fact "$c" '.checked.facts.components.items')" = '[".","src","tests","tests/lib"]' ] || fail "components: $(fact "$c" .checked.facts.components.items)"
[ "$(fact "$c" '[.checked.facts.ratio.test,.checked.facts.ratio.production]')" = '[4,1]' ] || fail "ratio counts added non-blank lines: $(fact "$c" .checked.facts.ratio)"
[ "$(fact "$c" '.checked.facts.dependencies.items')" = '["anyhow","libc"]' ] || fail "dependencies: $(fact "$c" .checked.facts.dependencies.items)"
[ "$(fact "$c" '.checked.facts.requirements.items')" = '[{"id":"APP-1","tests":["tests/new.sh","tests/other.sh"]},{"id":"APP-3","tests":["tests/old.sh"]}]' ] ||
  fail "requirements: $(fact "$c" .checked.facts.requirements.items)"
for f in gate tests components ratio dependencies requirements; do
  url="$(jq -r ".checked.facts.$f.proof" "$c/.cerebro/evidence/cb-x.json")"
  [[ "$url" == proof/* && -s "$c/.cerebro/evidence/cb-x/${url#proof/}" ]] || fail "$f has a proof file, got $url"
done
grep -q "tests/new.sh" "$c/.cerebro/evidence/cb-x/tests.log" || fail "the test proof names the test"
pass "the collector records every fact with its proof"

c="$(fixture failing-gate)"
printf 'echo broken; exit 1\n' > "$c/tests/gate.sh" && git_q -C "$c" commit -q -am "red gate"
collect "$c" >/dev/null 2>&1 || fail "a red gate is a fact, not a refusal"
[ "$(fact "$c" .checked.facts.gate.passed)" = false ] || fail "a red gate is recorded as failed"
grep -q broken "$c/.cerebro/evidence/cb-x/gate.log" || fail "the gate's output is its proof"
pass "a red gate is recorded as failed"

c="$(fixture no-key)"
sed -i.bak '/^test_file_command/d' "$c/.cerebro/project.conf" && rm "$c/.cerebro/project.conf.bak"
git_q -C "$c" commit -q -am "no key"
status=0; collect "$c" > /dev/null 2> "$work_dir/no-key.err" || status=$?
[ "$status" = 3 ] || fail "an undeclared test_file_command exits 3, got $status"
grep -q test_file_command "$work_dir/no-key.err" || fail "the refusal names the key"
[ "$(fact "$c" .checked)" = null ] || fail "a refusal writes nothing"
pass "an undeclared key is refused, not guessed"

# Every consumer mounts a submodule: the exports carry it at its pinned commit.
c="$(fixture submodule)"
lib="$work_dir/sublib"
git_q init -q "$lib" && echo pinned > "$lib/x.txt" && git_q -C "$lib" add x.txt && git_q -C "$lib" commit -q -m lib
git_q -C "$c" -c protocol.file.allow=always submodule add -q "$lib" vendor
printf '[ "$(bash src/app.sh)" = new ] && [ "$(cat vendor/x.txt)" = pinned ]\n' > "$c/tests/new.sh"
git_q -C "$c" add -A && git_q -C "$c" commit -q -m "submodule"
collect "$c" > "$work_dir/sub.out" 2>&1 || { cat "$work_dir/sub.out" >&2; fail "a consumer with a submodule is collected"; }
[ "$(fact "$c" '.checked.facts.tests.items[0]')" = '{"file":"tests/new.sh","base":"failed","head":"passed"}' ] ||
  fail "the head export carries the submodule's files: $(fact "$c" .checked.facts.tests.items)"
cp "$c/.cerebro/evidence/cb-x/gate.log" "$work_dir/sub-gate.log"
git_q -C "$c" submodule deinit -q -f vendor
status=0; collect "$c" > /dev/null 2> "$work_dir/sub.err" || status=$?
[ "$status" = 1 ] || fail "a submodule that is not there exits 1, got $status"
grep -q "submodule vendor" "$work_dir/sub.err" || fail "the refusal names the submodule: $(cat "$work_dir/sub.err")"
! grep -q Traceback "$work_dir/sub.err" || fail "the refusal is a sentence, not a traceback"
cmp -s "$c/.cerebro/evidence/cb-x/gate.log" "$work_dir/sub-gate.log" || fail "a refused run leaves the previous proof as it was"
pass "submodules are exported at their pinned commit, and a missing one is refused, keeping the old proof"

# A gate that outlives the bound, or a collector that is stopped, takes what it started with it.
c="$(fixture bounded)"
printf 'sleep 300 &\necho $! > "%s"\nwait\n' "$work_dir/bounded.pid" > "$c/tests/gate.sh" && git_q -C "$c" commit -q -am "slow gate"
CEREBRO_EVIDENCE_RUN_SECONDS=2 "$c/.cerebro/cerebro/scripts/evidence-collect" cb-x >/dev/null 2>&1 || fail "a gate stopped at the bound is a result"
[ "$(fact "$c" .checked.facts.gate.passed)" = false ] || fail "a gate stopped at the bound is recorded as failed"
grep -q "stopped after 2s" "$c/.cerebro/evidence/cb-x/gate.log" || fail "the proof says the gate was stopped"
! kill -0 "$(cat "$work_dir/bounded.pid")" 2>/dev/null || fail "what the gate started is stopped with it"
pass "a run past the bound is stopped with everything it started"

printf 'sleep 300 &\necho $! > "%s"\nwait\n' "$work_dir/stopped.pid" > "$c/tests/gate.sh" && git_q -C "$c" commit -q -am "slow gate again"
"$c/.cerebro/cerebro/scripts/evidence-collect" cb-x >/dev/null 2>&1 &
collector=$!
for _ in $(seq 100); do if [ -s "$work_dir/stopped.pid" ]; then break; fi; sleep 0.1; done
[ -s "$work_dir/stopped.pid" ] || fail "the slow gate started"
kill -TERM "$collector"
status=0; wait "$collector" || status=$?
[ "$status" = 143 ] || fail "a stopped collector exits 143, got $status"
sleep 0.2
! kill -0 "$(cat "$work_dir/stopped.pid")" 2>/dev/null || fail "a stopped collector stops what its gate started"
pass "a stopped collector stops what it started"

c="$(fixture dirty)"
echo 'echo dirty' > "$c/src/app.sh"
status=0; collect "$c" >/dev/null 2>&1 || status=$?
[ "$status" = 2 ] || fail "a dirty tree exits 2, got $status"
pass "a dirty tree is refused"

suite_passed
