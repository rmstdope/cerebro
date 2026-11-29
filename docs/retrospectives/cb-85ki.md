# cb-85ki — retrospective

- **Implementer:** Cyclops
- **Date:** 2026-11-29
- **PR:** #607

## The gate was red four times on a diff of comments and prose

**What happened.** `bash tests/gate` was run five times. The first two were red on `fleet-*` suites timing out (16 then 3 failing suites; load averages up to 85, other worktrees' gates and unrelated builds running), the first also on `tests/ship.sh`. The three suites of the second run passed when run alone. The third and fourth were red only on `tests/smoke-port.sh`, in two different cases, each `got '39190', wanted 39180`; it passed three times out of three alone. The fifth run, started once no other `suite-runner` was seen, was green.
**Why.** The timeouts: load. `smoke-port.sh`: not established. The suite asserts absolute ports from a fixed `test_base=39170`, so a second copy of it running from another worktree, or any listener on that block, would produce this; no holder of the port was caught.
**Cost.** About 80 minutes of gate runs and waiting.
**Prevent by.** `tests/smoke-port.sh`: derive `test_base` from the fixture or the process so two worktrees' runs cannot name the same block.
**Seen before.** cb-1nuk (fleet-view timeouts under load, and `tests/ship.sh`).
