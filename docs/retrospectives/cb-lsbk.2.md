# cb-lsbk.2 — the gate went red on ship.sh and ux-deliver.sh under the agent CLI's git config

## What happened

`bash tests/gate` failed `tests/ship.sh` (status 128, before `suite_passed`) and one case of
`tests/ux-deliver.sh` with `fatal: cannot use bare repository '…-origin.git' (safe.bareRepository
is 'explicit')`. The diff touched neither suite nor anything they read. The session's environment
carried `GIT_CONFIG_KEY_0=safe.bareRepository` / `GIT_CONFIG_VALUE_0=explicit` from the agent CLI.
With the `GIT_CONFIG_*` variables unset, both suites and then the whole gate went green.

## Why

The same cause as cb-ua6d.1 and cb-ua6d.2: the agent CLI injects `safe.bareRepository=explicit`,
the suites inherit it, and their fixtures work inside bare remotes by discovery. CI has no such
variable.

## Cost

One full gate run (about five minutes) spent red, a diagnosis, and a second full gate run.

## Prevent by

Unchanged from cb-ua6d.2: `scripts/suite-runner` (or `tests/lib/consumer.sh`) normalises
`safe.bareRepository` for the suites it runs, or the fixtures address their bare remotes with
`--git-dir`. This is the third sighting, past CLAUDE.md's "second time earns a mechanical check".

## Seen before

`docs/retrospectives/cb-ua6d.1.md`, `docs/retrospectives/cb-ua6d.2.md`.
