# cb-u91v — retrospectives

## A test filed as wholly duplicated was the only one holding two edge hand-offs

**What happened.** The bead listed `a_cadence_row_that_is_not_due_counts_down_and_says_gh_is_down`
as a test whose every assertion a core test makes. Removing it left nothing failing when
`start_due` stopped passing the ledger's end to the standby cell (found by the producer's mutation
check) or stopped passing a failed `gh` read (found by the review). Both are now asserted in
`forge_starts_on_a_declared_cadence`.

**Why.** The comparison was of asserted strings. `triggers.rs` pins the same strings from facts it
builds itself, so it says nothing about the arguments `start_due` hands it.

**Cost.** A second gate run and two red gates behind it.

**Prevent by.** `agents/qa.md`: before filing an edge test as duplicated by a core one, check each
argument the edge passes to the core function against a surviving test, by mutating it.

**Seen before.** No.

## Fleet-view suites timed out on "Loading fleet..." under load

**What happened.** The second `bash tests/gate` at `e45d29f` went red in `tests/fleet-launch.sh`
and `tests/fleet-keys.sh`, both `timed out waiting for: Forge's row` with the pane still reading
`Loading fleet...`, at a load average near 49. Both passed alone and the next full gate passed.
The run before it went red on `tests/web-console.sh` with the message cb-pe3y records.

**Why.** Not established beyond the load.

**Cost.** Three full gate runs for one added assertion.

**Prevent by.** The fleet-view system suites' wait for a first fleet row: a bound that does not
fail a view still loading, or fewer views started at once by `scripts/suite-runner`.

**Seen before.** `docs/retrospectives/cb-pe3y.md` and `cb-8484.md`, other load-bound reds in the
same suites.
