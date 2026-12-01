# cb-zeih.1 — retrospective

- **Implementer:** Rogue
- **Date:** 2026-12-01
- **PR:** #642

## The gate's temporary bare repositories were refused again

**What happened.** The first `bash tests/gate` was red on `tests/ship.sh` and `tests/ux-deliver.sh`
with `safe.bareRepository is 'explicit'`, alongside fleet-* suites timing out under load. Every
later gate ran with `GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.bareRepository
GIT_CONFIG_VALUE_0=all`, and was green three times.

**Why.** The same as cb-zeih.3: those suites address their own bare repositories without naming
them as git directories, and this machine's git refuses that.

**Cost.** One full gate and two isolated suite runs to tell this apart from the load timeouts.

**Prevent by.** The fixture setup in `tests/ship.sh` and `tests/ux-deliver.sh` (and
`tests/dependabot-sweep.sh`, which this bead also ran under the override): make every access to a
suite's own bare repository explicit (`--git-dir`), so the gate is green under the restrictive
setting. This is the second sighting, which per `CLAUDE.md` earns a mechanical check.

**Seen before.** cb-zeih.3 (the same two suites, the same day). The fleet-* load timeouts are
recorded many times (cb-6z49, cb-7jmm, cb-8484), so nothing new is said about them here.
