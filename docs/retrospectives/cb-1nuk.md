# cb-1nuk: a bead raised to P2 in the fleet view is started before the P3 beads

## `tests/ship.sh` fails locally whenever the suite runs longer than two minutes

**What happened.** `bash tests/gate` went red on a diff that touches only `fleet-view/`, so it changes no script. Most of the reds were fleet-view suites timing out at load averages of 80 to 125, and all of those passed when run alone. `tests/ship.sh` was different: it failed on all three local runs, alone as well, at the same line: `FAIL: a head handed over a moment ago should wait quietly, said: merged cb-x #7`. CI passed it.

**Why.** Established by reading. The suite reads `now_epoch="$(date +%s)"` once, near the top (`tests/ship.sh`, line 135). About 170 lines later it stamps `ship_at = $now_epoch` and expects `scripts/ship` to treat the head as fresh. `scripts/ship` only waits for a head younger than `settle_seconds=120`. On a loaded machine the suite takes more than two minutes to get from line 135 to line 302, so the "fresh" head is already old enough to merge.

**Cost.** Two whole-gate runs of about 20 minutes each, a serial re-run of 16 suites, and a paragraph in the PR saying the red was not this bead's.

**Prevent by.** `tests/ship.sh` line 302: stamp the freshness case with `$(date +%s)` at the moment it runs, not the suite-start `now_epoch`. Any other case that relies on `now_epoch` being "now" needs the same.

**Seen before.** Not for `ship.sh`. The fleet-view suites failing under gate load are cb-8484, cb-gkhx and cb-7jmm.
