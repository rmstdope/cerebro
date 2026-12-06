#!/usr/bin/env bash
#
# Proves scripts/project-conf reads <consumer>/.cerebro/project.conf: the tracked file in
# which a consumer declares its own project facts (ah-qled.1, cerebro#58 §1).
#
# The whole point of this reader is that it NEVER fails - callers run under `set -euo pipefail`, so
# a missing file or a missing key must exit 0 with a fallback rather than take the caller down -
# and that a value runs to the end of the line, which is what separates it from launch's
# three-column `config_lookup`.
#
# No framework: plain bash, set -euo pipefail, exit non-zero on the first failed assertion. Run
# from the submodule root:
#
#     bash tests/project-conf.sh

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# fail, pass, git_q, $work_dir and its cleanup trap - see tests/lib/consumer.sh.
source "$repo_root/tests/lib/consumer.sh"

# --- a throwaway consumer repo, the way tests/consumer-root.sh builds one ---
consumer="$(consumer_new repo --link consumer-root project-conf)"
conf="$consumer/.cerebro/project.conf"
project_conf="$consumer/.cerebro/cerebro/scripts/project-conf"

cat > "$conf" <<'CONF'
# A whole-line comment, ignored.

project_name   Atlantis HUD
install        pnpm install --frozen-lockfile
default_branch main            # trailing comments are stripped
empty_key
CONF

# --- a configured key wins ---
out="$("$project_conf" project_name 2>/dev/null)"
[[ "$out" == "Atlantis HUD" ]] || fail "configured key: expected 'Atlantis HUD', got '$out'"
pass "a configured key wins"

# --- a value containing spaces survives: THE trap, launch's `read -r k m e` splits it ---
out="$("$project_conf" install 2>/dev/null)"
[[ "$out" == "pnpm install --frozen-lockfile" ]] \
  || fail "value with spaces: expected the whole command, got '$out'"
pass "a value containing spaces survives whole"

# --- a trailing comment is stripped from a value ---
out="$("$project_conf" default_branch 2>/dev/null)"
[[ "$out" == "main" ]] || fail "trailing comment: expected 'main', got '$out'"
pass "a trailing comment is stripped from a value"

# --- a whole-line comment is not a key ---
out="$("$project_conf" "#" fallback 2>/dev/null)"
[[ "$out" == "fallback" ]] || fail "comment line: expected 'fallback', got '$out'"
pass "a whole-line comment is ignored"

# --- a key with no value says nothing, so the default stands ---
out="$("$project_conf" empty_key fallback 2>/dev/null)"
[[ "$out" == "fallback" ]] || fail "empty value: expected 'fallback', got '$out'"
pass "a key with no value yields the default"

# --- a missing key returns the default, and exits 0 ---
set +e
out="$("$project_conf" nonexistent_key fallback 2>/dev/null)"
status=$?
set -e
[[ $status -eq 0 ]] || fail "missing key: expected exit 0, got $status"
[[ "$out" == "fallback" ]] || fail "missing key: expected 'fallback', got '$out'"
pass "a missing key returns the default and exits 0"

# --- a missing key with no default prints nothing, and still exits 0 ---
set +e
out="$("$project_conf" nonexistent_key 2>/dev/null)"
status=$?
set -e
[[ $status -eq 0 ]] || fail "missing key, no default: expected exit 0, got $status"
[[ -z "$out" ]] || fail "missing key, no default: expected nothing, got '$out'"
pass "a missing key with no default prints nothing and exits 0"

# --- the absence is SAID on stderr, naming the key: that is what makes a role ask the navigator ---
err="$("$project_conf" nonexistent_key 2>&1 >/dev/null)"
grep -q "nonexistent_key unset" <<<"$err" || fail "missing key: expected 'nonexistent_key unset' on stderr, got: $err"
err="$("$project_conf" nonexistent_key fallback 2>&1 >/dev/null)"
grep -q "nonexistent_key unset" <<<"$err" || fail "missing key, default: expected 'nonexistent_key unset' on stderr, got: $err"
pass "a missing key is reported as unset on stderr, with or without a default"

# --- the explanation goes to stderr, never stdout ---
err="$("$project_conf" project_name 2>&1 >/dev/null)"
[[ -n "$err" ]] || fail "explanation: expected something on stderr"
grep -q "project_name" <<<"$err" || fail "explanation: expected the key named, got: $err"
out="$("$project_conf" project_name 2>/dev/null)"
[[ "$out" == "Atlantis HUD" ]] || fail "explanation: stdout must carry the value alone, got '$out'"
pass "the explanation goes to stderr, and stdout carries the value alone"

# --- a missing file is not an error ---
mv "$conf" "$conf.aside"
set +e
out="$("$project_conf" project_name fallback 2>/dev/null)"
status=$?
set -e
[[ $status -eq 0 ]] || fail "missing file: expected exit 0, got $status"
[[ "$out" == "fallback" ]] || fail "missing file: expected 'fallback', got '$out'"
pass "a missing file is not an error"

# --- an unreadable file is not an error ---
# Skipped as root: chmod 000 does not make a file unreadable to uid 0, so the case cannot be
# staged there at all and the assertion would fail for a reason that is not about this script.
mv "$conf.aside" "$conf"
if [[ "$(id -u)" -eq 0 ]]; then
  echo "skip - an unreadable file is not an error (running as root)"
else
chmod 000 "$conf"
set +e
out="$("$project_conf" project_name fallback 2>/dev/null)"
status=$?
set -e
chmod 644 "$conf"
[[ $status -eq 0 ]] || fail "unreadable file: expected exit 0, got $status"
[[ "$out" == "fallback" ]] || fail "unreadable file: expected 'fallback', got '$out'"
pass "an unreadable file is not an error"
fi

# --- detection: `install` is inferred from a lockfile when unconfigured ---
detect_consumer="$(consumer_new detect --link consumer-root project-conf)"
detect_conf="$detect_consumer/.cerebro/cerebro/scripts/project-conf"

out="$("$detect_conf" install 2>/dev/null)"
[[ -z "$out" ]] || fail "no lockfile: expected nothing, got '$out'"
pass "no lockfile yields no install command"

touch "$detect_consumer/yarn.lock"
out="$("$detect_conf" install 2>/dev/null)"
[[ "$out" == "yarn install --immutable" ]] || fail "yarn.lock: got '$out'"
pass "yarn.lock is detected"

touch "$detect_consumer/package-lock.json"
out="$("$detect_conf" install 2>/dev/null)"
[[ "$out" == "npm ci" ]] || fail "package-lock.json: got '$out'"
pass "package-lock.json is detected"

touch "$detect_consumer/pnpm-lock.yaml"
out="$("$detect_conf" install 2>/dev/null)"
[[ "$out" == "pnpm install --frozen-lockfile" ]] || fail "pnpm-lock.yaml: got '$out'"
pass "pnpm-lock.yaml is detected, and wins over the others"

err="$("$detect_conf" install 2>&1 >/dev/null)"
grep -q "pnpm-lock.yaml" <<<"$err" \
  || fail "detection: expected the probe named on stderr, got: $err"
pass "the branch taken by detection is said out loud, on stderr"

# --- a configured install beats detection ---
echo "install make bootstrap" > "$detect_consumer/.cerebro/project.conf"
out="$("$detect_conf" install 2>/dev/null)"
[[ "$out" == "make bootstrap" ]] || fail "configured beats detected: got '$out'"
pass "a configured install beats detection"

# --- prewarm is NEVER inferred: nothing could guess build:wasm ---
out="$("$detect_conf" prewarm 2>/dev/null)"
[[ -z "$out" ]] || fail "prewarm: expected nothing, never a guess, got '$out'"
pass "prewarm is never inferred"

# --- no key at all is a usage error, and that one IS non-zero ---
set +e
out="$("$project_conf" 2>&1)"
status=$?
set -e
[[ $status -ne 0 ]] || fail "no arguments: expected a non-zero exit, got 0"
grep -q "usage:" <<<"$out" || fail "no arguments: expected a usage message, got: $out"
pass "calling it with no key is a usage error"

# --- CRLF line endings do not leak into the value: this file is TRACKED, so it will be edited on
# --- Windows checkouts, and a trailing \r turns `npm ci' into `npm ci\r' and `main' into a branch
# --- that does not exist - invisibly, in every message.
crlf_consumer="$(consumer_new crlf --link consumer-root project-conf)"
printf 'install npm ci\r\nproject_name Atlantis HUD\r\n' > "$crlf_consumer/.cerebro/project.conf"
out="$("$crlf_consumer/.cerebro/cerebro/scripts/project-conf" install 2>/dev/null)"
[[ "$out" == "npm ci" ]] || fail "CRLF: expected 'npm ci' with no carriage return, got '$(printf %s "$out" | cat -v)'"
pass "a CRLF file yields a value with no carriage return"

# --- the first line wins when a key is repeated, so appending a second one does not silently win ---
printf 'default_branch first\ndefault_branch second\n' > "$conf"
out="$("$project_conf" default_branch 2>/dev/null)"
[[ "$out" == "first" ]] || fail "duplicate keys: expected 'first', got '$out'"
pass "the first line wins when a key is repeated"

# --- nothing reaches stdout on a fallback path, where a stray echo would poison a substitution ---
out="$("$project_conf" nonexistent_key 2>/dev/null)"
[[ -z "$out" ]] || fail "fallback stdout: expected nothing, got '$out'"
pass "a fallback path puts nothing on stdout"

# --- release_watch: ABSENT means "there is nothing to watch after tagging", which is an ordinary
# --- state, not a misconfiguration. The whole rule rests on this exiting 0 and printing nothing:
# --- a reader that made an unknown key non-zero would turn every consumer's release into a failure.
set +e
out="$("$project_conf" release_watch 2>/dev/null)"
status=$?
set -e
[[ $status -eq 0 ]] || fail "release_watch absent: expected exit 0, got $status"
[[ -z "$out" ]] || fail "release_watch absent: expected nothing, got '$out'"
pass "an undeclared release_watch prints nothing and exits 0"

# --- and a declared one names the workflow ---
printf 'release_watch  Release\n' > "$conf"
out="$("$project_conf" release_watch 2>/dev/null)"
[[ "$out" == "Release" ]] || fail "release_watch declared: expected 'Release', got '$out'"
pass "a declared release_watch names the workflow"
# --- a declared gate is read whole, arguments included (ah-qled.7.1) ---
#
# The gate is a COMMAND LINE, exactly as `install' is: whatever the consumer declared runs to the
# end of the line, so a value with flags in it must survive intact.
cat >> "$conf" <<'CONF'
gate_fast      pnpm run check:fast
gate_full      pnpm run check
CONF
out="$("$project_conf" gate_fast 2>/dev/null)"
[[ "$out" == "pnpm run check:fast" ]] || fail "gate_fast: expected the whole command, got '$out'"
out="$("$project_conf" gate_full 2>/dev/null)"
[[ "$out" == "pnpm run check" ]] || fail "gate_full: expected the whole command, got '$out'"
pass "a declared gate is read whole"

# --- a detected gate SAYS it was detected (ah-qled.1's rule) ---
#
# Detection is a convenience, never a silent one: an agent about to trust a green result should know
# the harness chose the command rather than the project declaring it.
gate_repo="$(consumer_new gate --link consumer-root project-conf)"
gate_conf="$gate_repo/.cerebro/cerebro/scripts/project-conf"
cat > "$gate_repo/package.json" <<'JSON'
{ "name": "x", "scripts": { "check:fast": "eslint .", "check": "eslint . && vitest run" } }
JSON
touch "$gate_repo/package-lock.json"

out="$("$gate_conf" gate_fast 2>/dev/null)"
[[ "$out" == "npm run check:fast" ]] || fail "detected gate_fast: expected 'npm run check:fast', got '$out'"
err="$("$gate_conf" gate_fast 2>&1 >/dev/null)"
grep -q "detected" <<<"$err" || fail "detected gate_fast: expected stderr to say it was detected, got: $err"
pass "a detected gate says it was detected"

out="$("$gate_conf" gate_full 2>/dev/null)"
[[ "$out" == "npm run check" ]] || fail "detected gate_full: expected 'npm run check', got '$out'"
pass "the full gate is detected too"

# --- the runner comes from the lockfile: pnpm and yarn, not only npm ---
rm "$gate_repo/package-lock.json"
touch "$gate_repo/pnpm-lock.yaml"
out="$("$gate_conf" gate_fast 2>/dev/null)"
[[ "$out" == "pnpm run check:fast" ]] || fail "pnpm runner: expected 'pnpm run check:fast', got '$out'"
rm "$gate_repo/pnpm-lock.yaml"
touch "$gate_repo/yarn.lock"
out="$("$gate_conf" gate_fast 2>/dev/null)"
[[ "$out" == "yarn run check:fast" ]] || fail "yarn runner: expected 'yarn run check:fast', got '$out'"
rm "$gate_repo/yarn.lock"
touch "$gate_repo/package-lock.json"
pass "the runner is taken from the lockfile"

# --- a Makefile target is detected, and announced ---
rm "$gate_repo/package.json"
cat > "$gate_repo/Makefile" <<'MAKE'
check:
	true
MAKE
out="$("$gate_conf" gate_fast 2>/dev/null)"
[[ "$out" == "make check" ]] || fail "Makefile gate: expected 'make check', got '$out'"
err="$("$gate_conf" gate_fast 2>&1 >/dev/null)"
grep -q "detected" <<<"$err" || fail "Makefile gate: expected stderr to say it was detected, got: $err"
pass "a Makefile target is detected, and announced"

# --- a cargo project falls back to cargo test ---
rm "$gate_repo/Makefile"
echo '[package]' > "$gate_repo/Cargo.toml"
out="$("$gate_conf" gate_fast 2>/dev/null)"
[[ "$out" == "cargo test" ]] || fail "cargo gate: expected 'cargo test', got '$out'"
err="$("$gate_conf" gate_fast 2>&1 >/dev/null)"
grep -q "detected" <<<"$err" || fail "cargo gate: expected stderr to say it was detected, got: $err"
rm "$gate_repo/Cargo.toml"
pass "a cargo project falls back to cargo test"

# --- neither declared nor detectable yields nothing: the refusal's input ---
set +e
out="$("$gate_conf" gate_fast 2>/dev/null)"
status=$?
set -e
[[ $status -eq 0 ]] || fail "undetectable gate: expected exit 0, got $status"
[[ -z "$out" ]] || fail "undetectable gate: expected nothing, got '$out'"
pass "a gate that is neither declared nor detectable yields nothing"

# --- a declaration left at the retired .claude/ path refuses, loudly (cb-epr) ---
#
# The one case where this reader FAILS. Absence still exits 0 with the default, because absence is
# a fact about the consumer; a file sitting at the path the declarations moved away from is a
# MIGRATION ERROR, and falling back silently is exactly what would leave a consumer running on
# defaults it never declared.
old_consumer="$(consumer_new oldpath --link consumer-root project-conf)"
echo "default_branch trunk" > "$old_consumer/.cerebro/cerebro-project.conf"
set +e
out="$("$old_consumer/.cerebro/cerebro/scripts/project-conf" default_branch main 2>/tmp/oldpath.err)"
status=$?
set -e
err="$(cat /tmp/oldpath.err)"; rm -f /tmp/oldpath.err
[[ $status -eq 2 ]] || fail "old path: expected exit 2, got $status"
[[ -z "$out" ]] || fail "old path: expected nothing on stdout, got '$out'"
grep -q "mv .cerebro/cerebro-project.conf .cerebro/project.conf" <<<"$err" \
  || fail "old path: expected the mv line on stderr, got: $err"
pass "a conf left at the retired .claude/ path refuses with the mv line"

# --- and once it has moved, the same consumer reads normally again ---
mv "$old_consumer/.cerebro/cerebro-project.conf" "$old_consumer/.cerebro/project.conf"
out="$("$old_consumer/.cerebro/cerebro/scripts/project-conf" default_branch main 2>/dev/null)"
[[ "$out" == "trunk" ]] || fail "after the mv: expected 'trunk', got '$out'"
pass "after the mv, the declaration reads from .cerebro/project.conf"

# --- the launch path's shared-root hint is used instead of forking consumer-root (cb-ue0) ---
#
# `launch' resolves the roots once and exports them; every consumer script prefers the hint. The
# stub is how the suite proves the fork did not happen at all rather than merely happened to agree:
# with `consumer-root' guaranteed to fail, a value can only have come from the hint.
hint_consumer="$(consumer_new hinted --link consumer-root project-conf)"
echo "project_name Hinted" > "$hint_consumer/.cerebro/project.conf"
hint_conf="$hint_consumer/.cerebro/cerebro/scripts/project-conf"
rm -f "$hint_consumer/.cerebro/cerebro/scripts/consumer-root"
cat > "$hint_consumer/.cerebro/cerebro/scripts/consumer-root" <<'STUB'
#!/usr/bin/env bash
echo "consumer-root: the suite says this must not be forked" >&2
exit 1
STUB
chmod +x "$hint_consumer/.cerebro/cerebro/scripts/consumer-root"

out="$(CEREBRO_CONSUMER_ROOT="$hint_consumer" \
       CEREBRO_CONSUMER_SHARED_ROOT="$hint_consumer" \
       CEREBRO_CONSUMER_MOUNT=".cerebro/cerebro" \
       "$hint_conf" project_name 2>/dev/null)"
[[ "$out" == "Hinted" ]] || fail "shared-root hint: expected 'Hinted', got '$out'"
pass "a validated shared-root hint is read instead of forking consumer-root"

# --- a hint from another tree is rejected, and the fallback stands ---
#
# THE reason the hints are validated rather than trusted: an exported variable outlives the shell
# that set it, so a hint naming somebody else's checkout must read as no hint at all.
other="$(consumer_new elsewhere --link consumer-root)"
out="$(CEREBRO_CONSUMER_ROOT="$other" \
       CEREBRO_CONSUMER_SHARED_ROOT="$other" \
       CEREBRO_CONSUMER_MOUNT=".cerebro/cerebro" \
       "$hint_conf" project_name fallback 2>/dev/null)"
[[ "$out" == "fallback" ]] || fail "foreign hint: expected 'fallback', got '$out'"
pass "a hint describing another checkout is rejected"

# --- and a half-set hint is no hint either ---
out="$(CEREBRO_CONSUMER_SHARED_ROOT="$hint_consumer" \
       "$hint_conf" project_name fallback 2>/dev/null)"
[[ "$out" == "fallback" ]] || fail "half-set hint: expected 'fallback', got '$out'"
pass "a hint without its mount is rejected"

# --- --declared says whether the file itself carries the key, never an inferred one (cb-vxcn) ---
decl="$(consumer_new declared --link consumer-root project-conf)"
printf 'install pnpm install\nempty_key\n' > "$decl/.cerebro/project.conf"
project_conf="$decl/.cerebro/cerebro/scripts/project-conf"
"$project_conf" --declared install >/dev/null 2>&1 || fail "--declared: a declared key should exit 0"
st=0; "$project_conf" --declared empty_key >/dev/null 2>&1 || st=$?
[[ $st -eq 1 ]] || fail "--declared: a key with no value should exit 1, got $st"
st=0; "$project_conf" --declared prewarm >/dev/null 2>&1 || st=$?
[[ $st -eq 1 ]] || fail "--declared: an absent key should exit 1, got $st"
out="$("$project_conf" --declared install 2>/dev/null)"
[[ -z "$out" ]] || fail "--declared: expected no stdout, got '$out'"
pass "--declared answers by exit status for a declared, empty and absent key"

# an inferred install is not a declared one
infer="$(consumer_new inferred --link consumer-root project-conf)"
: > "$infer/pnpm-lock.yaml"
[[ -n "$("$infer/.cerebro/cerebro/scripts/project-conf" install 2>/dev/null)" ]] \
  || fail "--declared setup: install should be inferred from the lockfile"
st=0; "$infer/.cerebro/cerebro/scripts/project-conf" --declared install >/dev/null 2>&1 || st=$?
[[ $st -eq 1 ]] || fail "--declared: an inferred install is not declared, got $st"
pass "--declared is false for an inferred install"

suite_passed
