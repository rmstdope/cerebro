# cb-zeih.7 — retrospective

## The gate's temporary bare repositories were refused a third time

**What happened.** The first full gate went red on `tests/ship.sh` (died, status 128) and
`tests/ux-deliver.sh`: `fatal: cannot use bare repository … (safe.bareRepository is 'explicit')`.
The session's environment carries `GIT_CONFIG_COUNT=3` with `safe.bareRepository=explicit`,
`credential.interactive=never` and `core.fsmonitor=false`, injected by the agent CLI. Run with
`env -u GIT_CONFIG_COUNT`, both suites and then the whole gate were green.

**Why.** The fixtures under `tests/lib/consumer.sh` use bare origins addressed by path; an
inherited `safe.bareRepository=explicit` refuses them. CI has no such override.

**Cost.** One red gate run (about five minutes) and the time to tell it from the bead's own
failure (`tests/producer-park.sh`, which was mine).

**Prevent by.** `tests/lib/consumer.sh` (or `scripts/suite-runner`) clearing `GIT_CONFIG_COUNT`
and its `GIT_CONFIG_KEY_n`/`VALUE_n` pairs for every suite, so a gate's result does not depend on
the agent CLI that runs it.

**Seen before.** `docs/retrospectives/cb-zeih.3.md`, `docs/retrospectives/cb-zeih.1.md`.

## The review sub-agents left scratch directories they could not remove

**What happened.** The cold-read reviewer ran `bd init` in `/tmp/rv-zeih7` to test `bd`, which
wrote a `.claude/settings.json`; the delta reviewer made a git worktree at `/tmp/cbz7-old` (and a
build at `/tmp/cbz7-target`). The machine's content-exclusion guard refused both clean-ups (hook
and settings files), so both are left for a person, and `/tmp/cbz7-old` is still registered in the
repository's worktree list.

**Why.** Nothing in the review sub-agent's definition says where it may make scratch boards or
worktrees, or that `bd init` writes agent settings.

**Cost.** Two leftovers a person must remove; a stray registered worktree.

**Prevent by.** `agents/review-subagent.md` saying a reviewer that needs to check old behaviour
uses `git stash`/a `git show` into a file under its own scratch directory, and never `bd init` or
`git worktree add`.

**Seen before.** Nothing like it yet.
