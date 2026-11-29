# cb-ye6d — retrospective

- **Implementer:** Wolverine
- **Date:** 2026-11-29
- **PR:** #621

## A bead whose acceptance is a requirements.md edit reached review without the navigator's yes

**What happened.** The bead's acceptance asked for `Proven by:` lines naming suites that already
existed. The producer planned and made the edit on the acceptance alone; the cold-read review
raised that nothing recorded the navigator's agreement, and the question was asked only then.
**Why.** `skills/produce-bead`, *The requirements list*, lets a producer fill `nothing yet` unasked
only for a system test the bead adds. The producer read the acceptance as the permission, and
nothing in the bead said whether filing and ranking it was one.
**Cost.** One review finding and a wait on the navigator after the review instead of at the plan.
**Prevent by.** `skills/produce-bead`, *The requirements list*: add "a bead whose acceptance names
a `Proven by:` line for a test that already exists asks before the first increment". Or have
`agents/qa.md` record the navigator's yes in the bead when it files such a finding.
**Seen before.** none found
