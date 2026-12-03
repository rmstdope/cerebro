# cb-ua6d.2 — the gate went red on suites the change never touched

## What happened

`bash tests/gate` failed `tests/ship.sh` and `tests/ux-deliver.sh` with
`fatal: cannot use bare repository '…/s1-origin.git' (safe.bareRepository is 'explicit')`. Neither
suite reads a file the bead changed. `git config --show-origin safe.bareRepository` answered
`command line: explicit`: the session's environment carried `GIT_CONFIG_COUNT=3` with
`GIT_CONFIG_KEY_0=safe.bareRepository`, `GIT_CONFIG_VALUE_0=explicit`, set by the agent CLI that
hosts the session, not by the repository or the user's git config. Re-run with
`GIT_CONFIG_VALUE_0=all`, both suites passed.

## Why

The agent CLI injects `safe.bareRepository=explicit` through `GIT_CONFIG_*`, and every suite inherits
it. Suites whose fixtures run git with a bare origin as the working directory (or `--git-dir`
implied) are refused under it; CI has no such variable, so it is red only inside an agent session.

## Cost

One gate run read as red, about ten minutes to find the cause, and a re-run of two suites by hand.

## Prevent by

`tests/lib/consumer.sh` (or `scripts/suite-runner`) clearing `safe.bareRepository` for the suites it
runs — for example `GIT_CONFIG_PARAMETERS`/`GIT_CONFIG_*` normalised, or the fixtures' bare-origin
git calls given `--git-dir` explicitly — so the gate answers the same inside a session as in CI.

## Seen before

Not in `docs/retrospectives/` or `.cerebro/traps.md`.
