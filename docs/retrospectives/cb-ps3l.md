# cb-ps3l — retrospective

- **Implementer:** Wolverine
- **Date:** 2026-11-29
- **PR:** #624

## `bash tests/gate` could not go green while other projects loaded the machine

**What happened.** Three runs of the gate's legs on a head that adds one browser spec and one line
of `.cerebro/requirements.md` were red in the bash half, at load averages of 100-260 (the busiest
processes belonged to other repositories' builds and tests). The first failed six bash suites and
four tests in `fleet-view/src/main.rs`; a `--jobs 4` rerun failed seven `fleet-*` suites; a third
full run failed fourteen. The seven run one at a time all passed. CI was green on the first push.

**Why.** The failures read as time bounds expiring on an oversubscribed machine; not established
suite by suite.

**Cost.** About two and a half hours, mostly waiting, and a review packet that said the gate passed
when it had only passed piecewise.

**Prevent by.** `skills/produce-bead`, *Building*: say what a producer does when local reds are
time bounds under outside load — run the red suites one at a time, record that, and let CI decide —
and give `scripts/review-packet --gated` a way to say so.

**Seen before.** `docs/retrospectives/cb-pe3y.md`, `cb-8484.md`, `cb-3a2z.md`, and `cb-6z49.md`, which names
the same prevention.
