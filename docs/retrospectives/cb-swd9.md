# cb-swd9 — retrospective

- **Implementer:** Cyclops
- **Date:** 2026-11-29
- **PR:** #618

## A browser spec this diff does not touch failed in `clock.pauseAt`

**What happened.** In the second `bash tests/gate` run, `console.spec.ts` "a supervision answer that
could not be read is asked again" failed with `clock.pauseAt: Error: Cannot fast-forward to the
past`. The next full run at the same head was green (load average about 65).
**Why.** The spec calls `page.clock.install({ time: start })` and then `page.clock.pauseAt(start)`.
The installed clock can have moved past `start` by the second call, and `pauseAt` refuses to go
back. That this happens only under load is not established.
**Cost.** One gate run, about 5 minutes.
**Prevent by.** In that spec (`web-console/ui/tests/console.spec.ts`), pause at a time later than
the one installed (`pauseAt(new Date(start.getTime() + 1000))`).
**Seen before.** None found.

## Two gate runs red on bash suites under load, on a diff that is one TypeScript spec

**What happened.** The first run failed `fleet-role-triggers`, `fleet-retry`, `fleet-refused`,
`fleet-keys`, `fleet-launch` and `web-console` on timed waits, and `smoke-port` (`got '39190',
wanted 39180`), at a load average of about 40; all seven passed alone. The second failed
`tests/suite-runner.sh`, "the three kept runs are not the three newest", with kept runs
`…073251-98788`, `…073251-99520`, `…073252-2408`.
**Why.** For the timeouts, not established beyond the load. For `suite-runner`, probably the case
the script's own comment names: runs in one second sort by pid as a string, and the suite's
section 11 takes the last name in the listing as the newest run.
**Cost.** One more gate run and the seven suites run alone, about 10 minutes.
**Prevent by.** Section 11 of `tests/suite-runner.sh`: take each run's directory as the name that
was not there before the run, not `ls | tail -n 1`.
**Seen before.** cb-85ki (`smoke-port`, same two ports), cb-gyw0 and cb-d54o (suites red under
load), cb-4z6.1 (the pid-string ordering, in the runner itself).
