# cb-zeih.9 — retrospective

## Clearing the injected Git configuration wholesale breaks submodule clones

**What happened.** The session's environment carried `GIT_CONFIG_COUNT=3`, with
`core.fsmonitor=false`, `credential.interactive=never` and `safe.bareRepository=explicit`, as
recorded for cb-zeih.3, cb-zeih.4 and cb-zeih.7. Following cb-zeih.7, I ran the gate under a wrapper
that unset all three pairs. The gate went red in suites that build a consumer with a submodule
(`consumer_with_submodule`): the local submodule clone failed with `failed to copy file … objects`.
A wrapper that drops only the `safe.bareRepository` pair (key 2) and keeps the other two was green.

**Why.** Not fully established. With `core.fsmonitor=false` gone, the developer's global
`core.fsmonitor` applies to the throwaway clones, and the local clone's object copy fails under it.

**Cost.** One red gate run (about eight minutes), plus the time spent telling it apart from a fault
in the bead.

**Prevent by.** The prevention proposed in cb-zeih.4 and cb-zeih.7, where `tests/lib/consumer.sh` or
`scripts/suite-runner` clears every `GIT_CONFIG_*` pair, would bring this failure in. It has to
neutralise `safe.bareRepository` alone (for example, by setting it to `all` for the suites) and
leave the other injected keys in place.

**Seen before.** cb-zeih.3, cb-zeih.4 and cb-zeih.7 record the bare-repository half; none records
the fsmonitor half.

## Fleet suites time out under the parallel gate and pass alone

**What happened.** Three full gate runs each went red on one untouched fleet suite, which passed when
run alone: `tests/fleet-supervisor.sh` and `tests/launch-refused.sh` in one run, and
`tests/fleet-keys.sh` (`timed out waiting for: the stub agent to start again`) in another.

**Why.** Not established. They are timing-bound System suites, and the gate runs every suite in
parallel next to the cargo build.

**Cost.** Two extra gate runs, one of them a full eight minutes, and a judgement each time that the
red was not the bead's.

**Prevent by.** Listing these suites in `tests/slow-suites` so they start before the cargo build
competes for the machine, or widening their wait bounds. Which one is a QA decision.

**Seen before.** cb-zeih.1 ("fleet-* suites timing out under load").
