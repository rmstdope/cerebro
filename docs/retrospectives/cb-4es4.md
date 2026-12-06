# cb-4es4 — retrospective

- **Implementer:** Wolverine
- **Date:** 2026-12-06
- **PR:** #679

## The gate went red four times on timing tests for a test-only change

**What happened.** `bash tests/gate` failed four times before passing at the same head. The failures
varied: `fleet-retry`, `fleet-producer-start`, `fleet-keys`, `fleet-role-triggers`, `ux-brief`
and two `session::tests` cases, each a wait that ran out or a bound exceeded. The diff was inside
`#[cfg(test)]` of `triggers.rs`. `uptime` showed one-minute load between 35 and 292 on 18 cores,
with other repositories' builds and tests running.
**Why.** Machine load is the likely cause: the failing set changed between runs, and the
`fleet-retry` and `session::tests` failures passed when run alone. Not established per test.
**Cost.** About two and a half hours of wall-clock, mostly waiting for the load to fall.
**Prevent by.** A machine-wide limit on concurrent gates (a lock or slot count taken by
`tests/gate`, shared across checkouts), or wait bounds in `tests/fleet-*.sh` that scale with load.
**Seen before.** Files that also mention load average: cb-1nuk, cb-2dn7, cb-3a2z, cb-6z49, cb-85ki, cb-70mv, cb-7jmm, cb-8484, cb-7r37, cb-aylr, cb-gyw0, cb-d54o, cb-pe3y, cb-swd9, cb-lt16, cb-ps3l, cb-u91v, cb-yb37.
