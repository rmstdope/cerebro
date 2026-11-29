# cb-yb37 — retrospective

- **Implementer:** Storm
- **Date:** 2026-11-29
- **PR:** #622

## No single local gate run went green on a shell-only diff, on a loaded machine

**What happened.** `bash tests/gate` was red three times at one head, 591714c: 11 fleet-view suites,
then 9, then 5, almost all waits of 30 to 90 s that ran out ("still waiting for: Rogue's first
session"). `suite-runner --jobs 3 tests` failed one, `fleet-role-triggers.sh` ("Cypher was ended 72s
after it wrote waiting"), which passed alone, as did the five of the third run. Load averages were
31 to 73 on 18 cores. CI ran every leg green at that head. The review packet's `--gated` sentence
("`bash tests/gate` passed") was therefore true only leg by leg and suite by suite, and the PR body
and review comment had to say so.

**Why.** Load, from outside the diff. `ps` showed other worktrees' builds and browser suites,
`pmd` (Palo Alto Traps) near 400% CPU, and pid 60754, a `content-studio` test fixture
(`.cerebro/worktrees/as-b2o8/test/fixtures/fake-whisper.ts`) orphaned to pid 1, running for two
days at 80 to 98% of a core. That these suites fail only because of load is not established.

**Cost.** About 50 minutes of gate runs and re-runs for a change of a few lines.

**Prevent by.** `scripts/suite-runner`: re-run a failed suite once, alone, after the parallel pass,
and report it as passed-on-retry. `tests/gate` would then give one honest result at one head.
Separately, the orphaned fixture is the navigator's to kill, and its suite in content-studio
should reap it.

**Seen before.** cb-1nuk, cb-u91v, cb-swd9, cb-aylr, cb-kmxs, cb-70mv, cb-6bgn.
