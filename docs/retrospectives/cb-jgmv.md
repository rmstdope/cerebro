# cb-jgmv — retrospective

- **Implementer:** Storm
- **Date:** 2026-11-29
- **PR:** #627

## No local gate went green for about five hours on a machine at load 80-225

**What happened.** The diff is one case in `tests/ship.sh` and four lines of
`.cerebro/requirements.md`. `bash tests/gate` at the same head went red twice on timeouts in
fleet-view and web suites (and, the first time, four `cerebro-tui` binary tests);
`tests/fleet-keys.sh` and all 185 binary tests passed when rerun alone. A third run of the same
three legs at `--jobs 4` was also failing, and was stopped. The fourth run, at load 8 before it
started, was green in about six minutes.
**Why.** Other worktrees on the machine, this project's and others', were building and testing at
once (18 cores, swap nearly full), with a two-day-old `fake-whisper.ts` test fixture from another
project still running. The suites' waits are wall-clock bounds. That load caused each failure was
not established beyond the reruns passing.
**Cost.** About five hours of wall-clock from the first gate to the green one, and a question to
the navigator.
**Prevent by.** A machine-wide cap in `scripts/suite-runner` on concurrent gate runs (a lock or a
job count shared by every worktree), or `tests/gate` refusing to start, with the load stated, above
a load bound, so the wait happens before a run rather than as a red one.
**Seen before.** cb-yb37, cb-u91v, cb-3a2z, cb-swd9, cb-aylr, cb-1nuk, among many.
