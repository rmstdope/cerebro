# cb-2dn7 — retrospective

- **Implementer:** Wolverine
- **Date:** 2026-11-29
- **PR:** #611

## Two more tests go red under gate load

**What happened.** `bash tests/gate` was red twice on a test-only diff to `fleet-view/src/app.rs`. The first run failed `tests/fleet-keys.sh` and `tests/ux-brief.sh` (known, see Seen before). A run after a two-line follow-up failed two tests no retrospective named: `session::tests::a_full_log_starts_again_from_the_current_screen` (`session.rs:1620`, "never recorded") and `web-console/ui/tests/console.spec.ts:282` ("the session's box is the size of its screen…", expected "smaller" within 5 s), at a load average of 75. All four passed alone (the web console UI as a whole leg), and the next full gate at the same head was green.

**Why.** Not established beyond load: each is a wall-clock wait on output that arrives asynchronously.

**Cost.** Two extra gate runs of up to 10 minutes each, plus the single reruns.

**Prevent by.** Widening the two bounds, or making each wait on the event rather than a clock: the recording wait behind `fleet-view/src/session.rs` line 1620, and the `toContainText` at `web-console/ui/tests/console.spec.ts` line 297.

**Seen before.** `fleet-keys.sh` under load: cb-6z49, cb-7jmm, cb-eguq. The `ux-brief.sh` hung-pull bound: cb-6bgn, cb-pe3y. Nothing found for the session log test or the console resize spec.
