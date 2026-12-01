# cb-zeih.3 — retrospective

- **Implementer:** Storm
- **Date:** 2026-12-01
- **PR:** #634

## The gate's temporary bare repositories were refused

**What happened.** `bash tests/gate` failed `tests/ship.sh` and `tests/ux-deliver.sh` with
`safe.bareRepository is 'explicit'`. Both passed with the test-process Git configuration
`safe.bareRepository=all`; the full gate then passed with the same temporary override.

**Why.** The suites invoke Git against their own temporary bare repositories without explicitly
selecting them as Git directories, and this machine's configuration disallows that.

**Cost.** Two isolated suite runs and another full gate.

**Prevent by.** In the fixture setup for those suites, make accesses to their own bare repositories
explicit, so they work under Git's restrictive setting without changing the caller's configuration.

**Seen before.** None found.

## The reviewer started in the main checkout instead of the assigned worktree

**What happened.** The reviewer twice refused the packet because its HEAD check ran in the main
checkout. After being given the producer worktree's path, it checked that tree and reviewed the
packet. The 41 KB packet was passed as a file rather than pasted despite the skill's 50 KB cutoff.

**Why.** The subagent started with the main checkout as its working directory, and the packet did
not identify the producer's worktree. The tool takes a literal prompt rather than a file attachment.

**Cost.** Two unusable review attempts, and a packet-pasting rule not followed.

**Prevent by.** `scripts/review-packet` and `skills/produce-bead`'s review loop: include the
producer worktree's path in the packet and let the review prompt point to the unmodified packet.

**Seen before.** cb-pe3y recorded the packet-pasting limitation.
