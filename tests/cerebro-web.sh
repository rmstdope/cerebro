#!/usr/bin/env bash
#
# Proves `scripts/cerebro-web' - the one command a person types to start the web console - resolves
# the consumer's roots once, has Cargo build the service, builds the page with pnpm only when it is
# missing or changed since it was last built, and execs the built binary itself with the four roots
# the binary refuses to run without (cb-cfch). Stub cargo, pnpm and binary; nothing real is built.
#
#     bash tests/cerebro-web.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

stub_dir="$work_dir/stubs"
mkdir -p "$stub_dir"
record="$work_dir/called"
bin="$stub_dir/cerebro-web-bin"

cat > "$stub_dir/cargo" <<'STUB'
#!/usr/bin/env bash
{ printf 'CARGO_PWD:%s\n' "$(pwd -P)"; for a in "$@"; do printf 'CARGO_ARG:%s\n' "$a"; done; } >> "$CEREBRO_TEST_RECORD"
if [ -n "${CEREBRO_TEST_CARGO_EXIT:-}" ]; then echo "error: could not compile cerebro-web" >&2; exit "$CEREBRO_TEST_CARGO_EXIT"; fi
printf '{"reason":"compiler-artifact","target":{"name":"cerebro-web","kind":["bin"]},"executable":"%s","fresh":false}\n' "$CEREBRO_TEST_BIN"
STUB
cat > "$stub_dir/pnpm" <<'STUB'
#!/usr/bin/env bash
printf 'PNPM:%s\n' "$*" >> "$CEREBRO_TEST_RECORD"
echo "pnpm says hello"
if [ -n "${CEREBRO_TEST_PNPM_EXIT:-}" ]; then exit "$CEREBRO_TEST_PNPM_EXIT"; fi
case "$*" in
  *build*) mkdir -p "$2/dist"; echo built > "$2/dist/index.html" ;;
esac
STUB
cat > "$bin" <<'STUB'
#!/usr/bin/env bash
{
  printf 'PWD:%s\n' "$(pwd -P)"
  for a in "$@"; do printf 'ARG:%s\n' "$a"; done
  for n in CEREBRO_CONSUMER_ROOT CEREBRO_CONSUMER_SHARED_ROOT CEREBRO_CONSUMER_MOUNT CEREBRO_SCRIPTS CARGO_PKG_NAME; do
    printf 'ENV:%s=%s\n' "$n" "${!n-<unset>}"
  done
} >> "$CEREBRO_TEST_RECORD"
STUB
chmod +x "$stub_dir/cargo" "$stub_dir/pnpm" "$bin"

env_value() { awk -v n="ENV:$2=" 'index($0, n) == 1 { print substr($0, length(n) + 1); exit }' "$1"; }

# The mount of a fixture consumer, given a workspace and a page source.
give_workspace() {
  printf '[workspace]\nmembers = ["web-console"]\n' > "$1/Cargo.toml"
  mkdir -p "$1/web-console/ui/src"
  echo "export {}" > "$1/web-console/ui/src/main.tsx"
  echo "<html></html>" > "$1/web-console/ui/index.html"
  echo '{}' > "$1/web-console/ui/package.json"
}

run_web() {
  local from="$1" launcher="$2"; shift 2
  rm -f "$record"
  ( cd "$from" && PATH="$stub_dir:$PATH" CEREBRO_TEST_RECORD="$record" CEREBRO_TEST_BIN="$bin" bash "$launcher" "$@" )
}

refused() {
  # <label> <expected line> <command...>: exit 2, exactly one approved line, nothing reached.
  local label="$1" line="$2" out status; shift 2
  set +e; out="$("$@" 2>&1)"; status=$?; set -e
  [[ $status -eq 2 ]] || fail "$label: expected exit 2, got $status ($out)"
  [[ "$out" == "$line" ]] || fail "$label: expected '$line', got: $out"
}

consumer="$(consumer_new web --link cerebro-web consumer-root)"
mount="$(cd "$consumer/.cerebro/cerebro" && pwd -P)"
give_workspace "$mount"
launcher="$consumer/.cerebro/cerebro/scripts/cerebro-web"

# --- never built: the line, pnpm's output, then the binary with the four roots -------------------
out="$(run_web "$consumer" "$launcher" 2>&1)"
[[ "$out" == *"cerebro-web: the page is not built yet - building it with pnpm"* ]] || fail "never built: no line: $out"
[[ "$out" == *"pnpm says hello"* ]] || fail "never built: pnpm's output was hidden: $out"
grep -q "^PNPM:--dir $mount/web-console/ui install --frozen-lockfile$" "$record" || fail "no pnpm install: $(cat "$record")"
grep -q "^PNPM:--dir $mount/web-console/ui build$" "$record" || fail "no pnpm build: $(cat "$record")"
args="$(grep '^CARGO_ARG:' "$record" | sed 's/^CARGO_ARG://' | tr '\n' ' ')"
[[ "$args" == "build --release --locked --message-format=json-render-diagnostics --manifest-path $mount/Cargo.toml --package cerebro-web --bin cerebro-web " ]] \
  || fail "cargo args: $args"
[[ "$(env_value "$record" CEREBRO_CONSUMER_ROOT)" == "$consumer" ]] || fail "consumer root"
[[ "$(env_value "$record" CEREBRO_CONSUMER_SHARED_ROOT)" == "$consumer" ]] || fail "shared root"
[[ "$(env_value "$record" CEREBRO_CONSUMER_MOUNT)" == ".cerebro/cerebro" ]] || fail "mount"
[[ "$(env_value "$record" CEREBRO_SCRIPTS)" == "$mount/scripts" ]] || fail "scripts"
[[ "$(grep '^PWD:' "$record" | sed 's/^PWD://')" == "$consumer" ]] || fail "binary cwd"
! grep -q '^ARG:' "$record" || fail "the binary got arguments"
pass "never built: builds the page visibly, then execs the binary with the four roots"

# --- up to date: nothing rebuilt --------------------------------------------------------------------
out="$(run_web "$consumer" "$launcher" 2>&1)"
! grep -q '^PNPM:' "$record" || fail "up to date: pnpm ran again"
[[ "$out" != *"cerebro-web:"* ]] || fail "up to date: the launcher said something: $out"
pass "an up-to-date page is not rebuilt, and it is quiet"

# --- changed: rebuilt, from a subdirectory ----------------------------------------------------------
echo "export const x = 1" >> "$mount/web-console/ui/src/main.tsx"
mkdir -p "$consumer/sub/dir"
out="$(run_web "$consumer/sub/dir" "$launcher" 2>&1)"
[[ "$out" == *"cerebro-web: the page has changed since it was built - building it with pnpm"* ]] || fail "changed: no line: $out"
grep -q '^PNPM:.*build$' "$record" || fail "changed: no build"
[[ "$(grep '^PWD:' "$record" | sed 's/^PWD://')" == "$consumer" ]] || fail "subdir: binary cwd"
pass "a changed page is rebuilt, from a subdirectory too"

# --- a tsconfig change is a page change ---------------------------------------------------------------
run_web "$consumer" "$launcher" >/dev/null 2>&1
echo '{"changed":1}' > "$mount/web-console/ui/tsconfig.app.json"
out="$(run_web "$consumer" "$launcher" 2>&1)"
[[ "$out" == *"has changed since it was built"* ]] || fail "tsconfig change did not rebuild: $out"
pass "a change to a tsconfig file rebuilds the page"

# --- no pnpm: only matters when the page needs building --------------------------------------------
echo "export const y = 1" >> "$mount/web-console/ui/src/main.tsx"
nopnpm="$work_dir/nopnpm"; mkdir -p "$nopnpm"
cp "$stub_dir/cargo" "$nopnpm/cargo"
# Every tool the launcher uses, linked, and no pnpm: a PATH that cannot pass on a machine that has it.
for t in bash dirname cat rm find sort xargs cksum git; do ln -sf "$(command -v $t)" "$nopnpm/$t"; done
rm -f "$record"
refused "no pnpm" "cerebro-web: the page is not built and pnpm is not on PATH - install pnpm (https://pnpm.io/installation)" \
  env -C "$consumer" PATH="$nopnpm" \
  CEREBRO_TEST_RECORD="$record" CEREBRO_TEST_BIN="$bin" bash "$launcher"
! grep -q '^PWD:' "$record" 2>/dev/null || fail "no pnpm: the binary started"
pass "a page that needs building with no pnpm is refused with the approved line"

# --- the page build fails: one line, nothing served, no stamp ---------------------------------------
set +e
out="$(CEREBRO_TEST_PNPM_EXIT=3 run_web "$consumer" "$launcher" 2>&1)"; status=$?
set -e
[[ $status -eq 1 ]] || fail "failed page build: expected exit 1, got $status"
[[ "$out" == *"pnpm says hello"* && "${out##*$'\n'}" == "cerebro-web: the page did not build - pnpm's output is above" ]] || fail "failed page build: $out"
! grep -q '^PWD:' "$record" || fail "failed page build: the binary started"
out="$(run_web "$consumer" "$launcher" 2>&1)"
[[ "$out" == *"building it with pnpm"* ]] || fail "a failed build must leave the page needing a build: $out"
pass "a failed page build stops with the approved line and is retried next start"

# --- a failed cargo build: cargo's status ------------------------------------------------------------
set +e
out="$(CEREBRO_TEST_CARGO_EXIT=101 run_web "$consumer" "$launcher" 2>&1)"; status=$?
set -e
[[ $status -eq 101 ]] || fail "failed cargo: expected 101, got $status"
pass "a failed service build exits with cargo's status"

# --- refusals -----------------------------------------------------------------------------------------
refused "argument" "usage: cerebro-web (no arguments; run it from anywhere inside the consumer)" \
  run_web "$consumer" "$launcher" --wide

loose="$work_dir/loose/scripts"; mkdir -p "$loose"
cp "$repo_root/scripts/cerebro-web" "$repo_root/scripts/consumer-root" "$repo_root/scripts/root-hints.sh" "$loose/"
refused "outside a consumer" "cerebro-web: not inside a consumer - run this from a repository that mounts cerebro" \
  run_web "$work_dir/loose" "$loose/cerebro-web"

bare="$work_dir/bare"; mkdir -p "$bare"
ln -s "$(command -v bash)" "$bare/bash"; ln -s "$(command -v dirname)" "$bare/dirname"
refused "no cargo" "cerebro-web: cargo is not on PATH - install Rust and Cargo" \
  env -C "$consumer" PATH="$bare" "$(command -v bash)" "$launcher"
partial="$(consumer_new partial --link cerebro-web consumer-root)"
refused "no workspace" "cerebro-web: $(cd "$partial/.cerebro/cerebro" && pwd -P)/Cargo.toml is missing - this checkout of cerebro has no web console" \
  run_web "$partial" "$partial/.cerebro/cerebro/scripts/cerebro-web"
pass "arguments, no consumer, no cargo and no workspace are each refused with the approved line"

# --- a worktree keeps enclosing and shared roots apart --------------------------------------------
wt="$work_dir/wt-checkout"
git_q -C "$consumer" worktree add -q -b a-bead "$wt" HEAD
wt="$(cd "$wt" && pwd -P)"
mkdir -p "$wt/.cerebro"; rm -rf "$wt/.cerebro/cerebro"; cp -R "$mount" "$wt/.cerebro/cerebro"
run_web "$wt" "$wt/.cerebro/cerebro/scripts/cerebro-web" >/dev/null 2>&1
[[ "$(env_value "$record" CEREBRO_CONSUMER_ROOT)" == "$wt" ]] || fail "worktree: enclosing root"
[[ "$(env_value "$record" CEREBRO_CONSUMER_SHARED_ROOT)" == "$consumer" ]] || fail "worktree: shared root"
pass "a worktree keeps its enclosing and shared roots distinct"

suite_passed
