# cb-ua6d.1 — an agent CLI's injected git config reddens `ship.sh` and `ux-deliver.sh` locally

**What happened.** The fast gate (`bash tests/gate`) came back red in a producer session: only
`tests/ship.sh` and `tests/ux-deliver.sh` failed, and neither suite reads anything this bead
changed. Both passed when re-run with the session's injected git configuration removed:

    env -u GIT_CONFIG_COUNT -u GIT_CONFIG_KEY_0 -u GIT_CONFIG_VALUE_0 \
        -u GIT_CONFIG_KEY_1 -u GIT_CONFIG_VALUE_1 -u GIT_CONFIG_KEY_2 -u GIT_CONFIG_VALUE_2 \
        bash tests/ship.sh

CI, which has no such variables, is unaffected.

**Why.** The agent CLI (Copilot) runs every command with `GIT_CONFIG_COUNT=3`, one entry being
`safe.bareRepository=explicit`. Under that setting git refuses to discover a bare repository from
its working directory, and those two suites' fixtures work inside bare remotes they build under
`$work_dir`. Which exact command refuses was not established; the variables were the only
difference between red and green.

**Cost.** One full gate run read as red, plus the time to tell an environmental failure from a
regression, before the PR could be opened.

**Prevent by.** `tests/lib/consumer.sh` clearing the inherited `GIT_CONFIG_COUNT` /
`GIT_CONFIG_KEY_*` / `GIT_CONFIG_VALUE_*` (or `GIT_CONFIG_GLOBAL`-style isolation) for every suite,
so a suite's git behaves as on CI whatever the agent CLI injects; or a fixture that addresses its
bare remotes with `--git-dir` rather than by discovery.

**Seen before.** Not in `docs/retrospectives/`; `ah-4n2r.md` mentions `GIT_CONFIG_COUNT` only as a
way to set fixture keys, not this failure.
