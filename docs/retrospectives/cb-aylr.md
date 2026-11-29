# cb-aylr — retrospective

- **Implementer:** Storm
- **Date:** 2026-11-29
- **PR:** #605

## A larger awk regex took up to 50 seconds a script under macOS awk, and the suite looked hung

**What happened.** The first matcher in `tests/lib/place-scripts` was one regex: a nested
alternation for command position, applied with `match()` to every line. `bash tests/consumer-lib.sh`
passed its new cases and then ran past the two-minute tool timeout. Placing `install` alone took
50s and `fleet-cost` 19s, on a loaded machine. Matching only `(source|[.])[[:space:]]+` and
checking the text before it in a function brought each under a second.

**Why.** Established only as far as the timings: the system awk (`awk version 20200816`) was slow on
the large expression. `LC_ALL=C` did not remove it.

**Cost.** About ten minutes and a killed suite run.

**Prevent by.** A *Known traps* entry in `.cerebro/traps.md`: on macOS awk, a long alternation
matched against every line of `scripts/` can cost seconds per file; time one large script
(`scripts/install`) before running a suite that places many.

**Seen before.** None found.

## The gate went red in six time-bounded suites on a machine at load 90

**What happened.** The first `bash tests/gate` failed `fleet-retry`, `web-console`, `fleet-stale`,
`fleet-type`, `ship` and `ux-brief`, each on a wait or a time bound. The load average was 128 shortly
before and about 82 during the run. `ux-brief` still failed alone twice ("a hung pull is cut off at
its bound, took 18s", then 10s) before passing; the second whole gate was green with no change.

**Why.** Not established beyond the load: several sessions were running gates at once.

**Cost.** About thirty minutes.

**Prevent by.** `tests/ux-brief.sh`'s "hung pull" case asserts under 10s against a 20s sleep and a 1s
bound; any limit clearly below the sleep proves the same cut-off with more room.

**Seen before.** `grep -rilE "load average|under load|loaded machine" docs/retrospectives/` matches
more than twenty earlier files, among them cb-8dha, cb-yq4c and cb-u70.
