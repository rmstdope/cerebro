# cb-jcm6 — retrospective

- **Implementer:** Storm
- **Date:** 2026-11-29
- **PR:** #615

## The gate went red in `tests/suite-runner.sh` on "the three kept runs are not the three newest"

**What happened.** `bash tests/gate` was red on that one case, on a change that only touches
`tests/ship.sh`. It reported kept `20261129-070336-375`, `…-99578`, `…-99927` and wanted
`…-99578`, `…-99927`, `…-99927`. The suite passed run alone, and the next full gate was green with
no change.

**Why.** Process ids wrapped between the case's five runs, all inside one second. The case takes
each run's name as `ls "$work_dir/retain" | tail -n 1`, which is the last name in string order and
not the newest run, so after the wrap (`375` sorts before `99578`) it recorded `99927` twice.
`scripts/suite-runner` prunes by the same name order, which its own comment (cb-1h8) already says is
not creation order within a second.

**Cost.** One extra full gate run on a loaded machine, about three minutes.

**Prevent by.** `tests/suite-runner.sh` case 11: assert what the runner promises within one second
(three directories remain, and this run's own is among them) rather than that string order is
creation order, or give the case's runs a fixed order to compare.

**Seen before.** `docs/retrospectives/cb-4z6.1.md`, the same name ordering in the runner's pruning
(fixed there by cb-1h8); the test's assumption remained.
