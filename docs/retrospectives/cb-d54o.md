# cb-d54o — retrospective

- **Implementer:** Rogue
- **Date:** 2026-11-29
- **PR:** #606

## `tests/ship.sh` failed "a head handed over a moment ago should wait quietly" on a loaded machine

**What happened.** `bash tests/gate` was red on `tests/ship.sh` (`a head handed over a moment ago should wait quietly, said: merged cb-x #7`), and red again run alone straight after, at a one-minute load average of about 63. The diff touched nothing `scripts/ship` runs. Alone at a load of about 32 it passed, in 176 s. The same first gate run also timed out `fleet-keys`, `fleet-board` and `fleet-retry`; those passed alone.

**Why.** Read from the code: the suite takes `now_epoch` once, near its top (`tests/ship.sh`, `now_epoch="$(date +%s)"`), and the case sets `ship_at` to that value many cases later. `scripts/ship` waits only while the head is younger than `settle_seconds=120`, so a suite that needs more than 120 s to reach the case sees an old head and merges.

**Cost.** About 45 minutes waiting for the load to fall, and a second full gate run.

**Prevent by.** In `tests/ship.sh`, the "a head handed over a moment ago" case taking its own `$(date +%s)` instead of the suite's `now_epoch`. The `fleet-*` reds are the known load-bound ones; cb-6z49 proposes the rule for them.

**Seen before.** The `tests/ship.sh` case: none found. The pty suites under load: cb-6z49, cb-8dha.
