# cb-zeih.4 — retrospective

## A key a bead declares cannot be read by that bead's own scripts

**What happened.** `evidence-collect` refused with exit 3, "test_file_command is not declared",
although the bead's branch declares it in `.cerebro/project.conf`.

**Why.** `scripts/project-conf` reads the shared checkout (`consumer-root --shared`), not the
worktree it runs in. A key added on a branch is invisible to every script until it is merged.

**Cost.** One aborted collection (about ten minutes of gate), then a second run with
`CEREBRO_CONSUMER_ROOT` and `CEREBRO_CONSUMER_SHARED_ROOT` pointed at the worktree, which the
evidence records as a departure.

**Prevent by.** A bead that adds a `project.conf` key its own validation reads should say so in its
plan's *Validation*, with the hinted command. Alternatively, `project-conf` could gain a worktree
mode for keys that describe the tree under test (`gate_fast`, `test_file_command`).

**Seen before.** No.

## The agent environment reddens the gate through injected git configuration

**What happened.** The first `bash tests/gate` was red in `tests/ship.sh` and `tests/ux-deliver.sh`,
both untouched, with `fatal: cannot use bare repository ... (safe.bareRepository is 'explicit')`.

**Why.** The session's environment carries `GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_0=safe.bareRepository`
(`explicit`). CI does not, and the suites work on bare origins.

**Cost.** One full gate run (about eight minutes), and every later gate run with those variables unset.

**Prevent by.** `scripts/suite-runner` could unset `GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_*`/`GIT_CONFIG_VALUE_*`
for its suites, so local runs meet CI's conditions (as ah-4n2r's prevention suggests for the class).

**Seen before.** cb-zeih.3 (the same two suites, the same message).
