# cb-4d3l — retrospective

- **Implementer:** Storm
- **Date:** 2026-11-29
- **PR:** #612

## CI was red on `tests/smoke-port.sh` for a diff of two Rust test blocks

**What happened.** The `Bash suites (ubuntu-latest)` job failed with
`FAIL: smoke-port-skips-a-block-whose-port-is-listening: could not bind 39180`. The suite passed
when run alone locally. The diff touched only `fleet-view/src/app.rs` and `main.rs` tests.
**Why.** The holder of the port was not established. The suite binds fixed ports from
`test_base=39170`, so any socket on the runner holding 39180 fails the case.
**Cost.** One red CI run and a second full one, about five minutes.
**Prevent by.** `tests/smoke-port.sh`: derive `test_base` from a block found free at run time, and
retry with another block on `AddrInUse`, as `.cerebro/traps.md` asks of probed ports.
**Seen before.** cb-yq4c (same suite and port, red locally).
