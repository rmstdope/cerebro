# Running the agent workflow

This is the human's guide to running the fleet: what to start, what each agent will ask you for,
where to look when something wants you, and what it costs. You are "the navigator" throughout — the
agents' word for the one person the shape of every user-facing decision belongs to.

The agents' own instructions live in `.cerebro/cerebro/agents/<role>.md` (a producer handed a `bugfix` bead
loads `fix-bug` rather than `produce-bead`), and for the roles that
have one, in `.cerebro/cerebro/skills/`: `produce-bead`, `agree-experience`,
`fix-bug` and the shared `beads-workflow` — plus `write-bead`, which Cerebro loads when the navigator asks for a bead and
which you can also run by hand as `/write-bead`, and `project-definition`, which no role loads: you
run it yourself, once, in a blank repository (the README says when). The verifier, the reviewer and the architect carry their
whole job in their agent file. You do not need to read any of it to operate this.

![The Cerebro fleet: the humans it answers to, eight agent roles, the bead board and the fleet view](cerebro-fleet.svg)

*The whole thing on one page. Regenerate with `python3 docs/cerebro-fleet.py` when a role or a flow
changes — the SVG is generated, not drawn by hand.*

## The idea

Work is tracked in **beads** (`bd`), not in GitHub issues. A bead moves through the fleet one label
at a time, and each handover is a label rather than a conversation:

```
  unplanned ──► ready to produce ──► claimed ──► merged ──► verified
                   │                    │           │           │
                UX holds it,        a producer    a PR    Psylocke and
                or ux:none          is producing  merged  you looked at it
                   └──────────────── needs you ◄────────────────┘
```

Every label on that road, who sets it and which role is started for it, is one table in
`skills/beads-workflow` (*The lifecycle a bead moves through*); every agent loads that skill, so it
is the one place the route is written. Two rules hold it together, and both are load-bearing:

- **UX never claims.** Claiming means *a producer is building this*. The fleet view
  assigns planning work without claiming it, which keeps the bead open while making ownership clear;
  if that session dies, the view gives the bead back (cb-10d.2.2).
- **Closed is not terminal.** A failed verification reopens a bead at P0 and sends it round again.

## Who is in the fleet

Eight roles, as the table below lists them. Seven are interactive sessions started for a trigger and ended after their pass; the
eighth is the builder, the producer, started with one bead claimed for it. Your project's roster
declares as many producers as it wants, and they share one builders' queue: the next free producer
takes the most urgent ranked bead, a bug or UX-agreed work (cb-ua6d.3). The `bugfixer` role is
gone (cb-ua6d.4): `scripts/roster` refuses a row that still says it, with a line telling you to
write `producer`.

| Agent | Role | What it is for |
|---|---|---|
| **Xavier**, **Beast** | `ux` | Agree the user-facing shape and interaction details |
| **Cerebro** | `orchestrator` | Watches the fleet, reports on it, ranks the backlog with you, stops producers, hands a release request to the project's release skill |
| **Moira** | `user-feedback` | Owns the GitHub issue inbox: acknowledges, triages into beads, keeps reporters told |
| **Psylocke** | `verifier` | Puts merged work in front of you and records your verdict |
| **Cypher** | `reviewer` | Reviews pull requests that came from outside the fleet |
| **Forge** | `architect` | Reads the shape of the codebase and files what it is costing |
| **Sage** | `qa` | Reads the tests and CI as a whole, keeps the requirements and test architecture agreed with you, and files what they are costing |
| your producers | `producer` | The most urgent ranked bead each, bug or feature: plan it (for a bug, reproduce it with a failing test), build it test-first, and hand it to `ship` |

Which model, effort and CLI each runs on is `.cerebro/agents.conf`, not this table.

`scripts/roster` is the one declaration of that list — name, role and kind, one line each. Everything
else derives from it: the fleet view, the launcher, and the state files.

## The fleet view is the console

```
.cerebro/cerebro/scripts/cerebro-tui   # anywhere inside the consumer
```

Everything below can be done from a terminal, and almost nobody does. The fleet view lists
every agent on the roster with its state, the bead or PR it is on, and how long it has been there.

**Whether this window operates the fleet** — every key below, every trigger, every stop flag and
every state file deleted — is whether it holds the checkout's lease. The first one open takes it;
a second window on the same checkout reads and draws and does nothing else, and says so in its
header. There is nothing to declare and nothing to move: close the owner and the other takes over
on `g` or on its next five-second tick.

| Key | Does |
|---|---|
| `s` | start the agent on this row, in a session the view hosts |
| `k` | kill it, confirming harder when it is mid-bead |
| `f` | tell an agent to finish — a producer completes its bead, an interactive role its pass, and neither starts again until you press `s` |
| `RET` | focus the detail window, to type to the agent shown there |
| `TAB` | cycle list → beads → detail → list |
| `n` / `p` | next / previous row |

Under the list, the **bead panel** answers the questions you actually ask about the queue — Producing,
Ready to produce, Designing UX, Backlog, Waiting on you, Second look, Merged
unverified — with `0`–`4`, `+`/`-` and `u` to
re-prioritise a bead on the spot, and `x` on a **Sweeps** finding to run the exact `bd close`, `bd update` or
`bd set-state` it maps to, after confirming.

It ends a producer that reports `waiting` — its buffer
kept — and starts a fresh one when a UX-agreed bead exists, at most one producer every 30 seconds.
It runs the **interactive roles** exactly the same way: a role that writes `waiting` is ended half a
minute later — its buffer kept, `RET` shows it — and started fresh when its trigger fires: a
UX agent when the queue of beads a producer can take is short and its own queue has work, or when
a P0 is waiting — a board of nothing but unranked beads starts Cerebro to rank them and no UX agent
(cb-zgg);
Psylocke when a merged bead is unverified or a verdict is stale; Moira when an issue moved on GitHub
or a bead linked to one (`gh-<n>` in its `external_ref`) changed since her last pass, Cypher when an
outside PR moved, both hourly regardless; Forge and Sage hourly too; a producer when a UX-agreed,
unclaimed bead exists; Cerebro when an unranked bead appears — an idle, running Cerebro is typed a
line naming the beads instead, and again every ten minutes while they stay unranked; an idle
Cerebro is also typed a line every two hours asking it to run the two sweeps that are its own, queued
until it goes idle if the mark falls mid-pass (cb-7nx). A role you have not started in this window is never started: `s` (or
`autostart` or `standby` in `roster.conf`) arms it — `standby` arms without starting, so the row
reads `standby` from the moment the view opens and the trigger is what starts it — `k` and `f`
disarm it, and none of that is written to any
file. `cerebro-wake-intervals` is the floor between two starts of one role, changeable while the
fleet runs — **the UX role has none**: a short buffer is the fleet already idle, so it starts on
the next five-second tick. That buffer is what a producer could be handed next, the same list
`assignable-beads` prints, a returned plan included.
Filing invisible work fills it as surely as agreeing an experience does, once the bead is ranked;
an unranked `ux:none` bead sits under Ready to produce but counts for nothing until Cerebro ranks
it. What keeps that from looping over a trigger no pass can clear is two
comparisons rather than a clock: the counts leave out what is parked in your queue (`human`,
`triage:declined`), and a role is not started again while its trigger names exactly the work its own
last pass was started for. Anything that moves — a bead arrives, one is planned, a producer
comes up — starts the next pass at once.

**Reading a row.** Green `●` is working, blue `◆` is idle, yellow `◐` is an agent `waiting` between
passes — a producer between beads included — and it is ended within half a minute; blue `◌` is
**standby**: the view ended this agent after its pass and starts a fresh one when the trigger in the
For column fires, and `RET` shows its last pass. A bold yellow `?` is an agent waiting on
*you*, and grey `○` is dead.

`◌` on a **producer** row is one whose session died without finishing a bead. The view starts it
again on the same backoff a role waits out, and the For column says when and how many starts have
come to nothing — `↻ retry now`, `↻ retry in 2m, 3 failed`. `k` leaves it down, `s` starts it now and
clears the count, and `f` says as much rather than writing a flag nothing would read. A stop flag
written before it died still means *no further bead*: it is retired instead of retried.

**A standby row under a stop flag reads `■ told to finish`** — a producer or a role, since
cb-sxf — and the view does not start it, whatever its trigger says; `RET` says so in as many
words rather than promising a return. `s` clears the flag and starts it, saying
`<Name>: cleared a stale stop flag`, and `f` offers to clear it instead of refusing, which is the
cheap way back to *actually, keep going*. A name disarmed on a tick is not started on that same
tick either.

A dead row with a red `✗ …` in the Bead/Phase column is a session that died on its own — most often
a launcher that refused, and the line is the reason it printed, a producer included. The view
does not start that name again, however it is armed, until you press `s`; `RET` shows the whole
line.

The State column names the
**phase**: `design`, `build`, `gate`, `review`, `ci`, `rebase`, `merge` for a producer, and
`plan-gate`, `review-gate`, `merge-gate` when one is waiting on you at a gate you declared (*How involved you are*); `ux` for
`ux`; `prepare`/`verify` for Psylocke; `read`/`check`/`walk`/`report` for Cypher; `sweep` for
Moira and Cerebro (`release` and `triage` too); `daily`/`weekly`/`reading`/`index` for Forge; `daily`/`full`/`agree` for Sage. The Bead/Phase column shows both
timers — time on the bead, time in this phase — so one in `ci` for an hour says something is
stuck. `review` is the producer waiting on a sub-agent it spawned itself — a full read can take the
better part of ten minutes — so a row sitting in it much past that says the
sub-agent is expensive, has hung, or never reported back. That last is the one failure mode the
skill accepts: the session is alive and its claim is safe, but only you will notice.

A yellow ` ×2` after the state means two sessions of that name are running in this fleet — one of
them was started outside the view — and `s`, `k` and `f` on that row name both pids instead of
acting until you have ended the extra one from its own terminal.

` gh?` on a standby row means `gh` did not answer the fleet view — Moira and Cypher then
come back hourly only, until it does.

A row is only as alive as its process: the state file's pid must still be running **and** its command
line must still name that agent. Pids get recycled, and a state file left behind by a finished
session used to come back green hours later once the operating system handed its number to something
else.

## Starting an agent

Every session starts the same way, whatever the role:

```bash
.cerebro/cerebro/scripts/launch <Name>          # every agent, by its own name
```

`launch` is the one place a session is born. It stamps the session with that agent's own `bd`
identity (so two producers cannot silently claim as one another), re-syncs the skill and agent
symlinks, reads the model and effort from the agent's own definition, turns on Remote Control so you
can steer the session from claude.ai or the Claude app, and installs the hooks that keep the state
file honest while an agent has a question open. Pressing `s` in the fleet view runs exactly this. It refuses, with the pid, to start a name whose
session is already running in this fleet; end that one first.

**Changing what the fleet runs on** is one file, and it lives in *your project* rather than inside
the `.cerebro/cerebro` submodule — so no other consumer of the harness inherits it — commit it
to give every clone the same fleet, or ignore it to keep it yours. Copy `.cerebro/cerebro/agents.conf.example` to `.cerebro/agents.conf` and edit a
line. Keys are an agent's name, a role, or `default`, most specific first, so
`default tool=copilot model=gpt-5.5` moves everybody and
`Beast tool=claude model=opus` moves one `ux` agent — which is the cheap way to compare two tools or
models on the same queue. A builder handed a bead also matches `bead:bug` (a bead labelled
`bugfix`) or `bead:feature` (any other), ranked after its own name and before its role, so
`bead:bug tool=claude model=opus` runs bug work on its own model while `producer` still covers
whatever has no kind line. It takes effect at the next launch; a session already running keeps the
tool and model it started with, and the launcher says which key it matched when it starts one.

Copilot agents can also select a reusable external OpenAI model from the same file:

```text
# external model: name, provider, URL, access-key reference, and model
external research openai https://api.openai.com/v1 ${OPENAI_API_KEY} gpt-5.4
Beast tool=copilot model=research
```

The access-key field is an environment-variable reference, not a secret, and the definition can be
reused by several agents. A usable selection starts with
`launch: agents.conf ("Beast") -> copilot, external model "research" (OpenAI gpt-5.4)`.
If the definition or referenced variable is unavailable, the session still starts on Copilot's
default model and says
`launch: external model "research" is unavailable; Beast will use Copilot's default model.` See
[`docs/ui/cb-2fs-external-model.html`](ui/cb-2fs-external-model.html) for the agreed states.

**The review a producer spawns** runs on the `reviewer` key. Declare a
`reviewer-small` line as well and a pull request of at most 200 changed lines is reviewed on that
one instead (`scripts/review-model` decides); without it nothing changes. The threshold is
measured, for Sonnet beside Opus (cb-5uqs): on diffs up to 226 lines Sonnet reported six of the
seven findings Opus called blocking or worth fixing first, missing one gap in prose, and past 400
lines it missed two blocking defects. It cost a little under half as much.

## Starting UX

UX is started and supervised like the other interactive roles: the fleet view assigns one bead per
pass, keeps ownership by assignee (not claim), and restarts it when its queue needs attention.

A project can have its UX sessions settle the idea before the detail: `ux_sketches on` in
`.cerebro/project.conf` makes every session with something to see open on a sheet of two to four
rough, hand-drawn-looking sketches, and move to detailed drawings only once you have agreed one.
For small work it asks first whether to skip them. The final sheet is kept in `docs/ui/` beside
the drawing, the agreed idea circled. Absent or `off`, a session runs as it always has (cb-icwi,
an experiment; the look is [`docs/ui/cb-icwi-concept-sketches.html`](ui/cb-icwi-concept-sketches.html)).

A detailed drawing is one page per question, the options behind named tabs that open on A, under a
shared header; you get one link for it, and the copy kept in `docs/ui/` keeps every tab with your
choice tagged `Agreed`. The session writes a short spec and `scripts/ux-sheet` makes the page
(cb-buko; the look is [`docs/ui/cb-buko-tabs.html`](ui/cb-buko-tabs.html)).

**Epics get their own design first** when `.cerebro/project.conf` says `epic_ux on` (cb-lsbk; on in
this repository). A ranked epic with children goes to a UX session before any of its pieces: it
agrees with you what the whole is for, how you will know it worked and what is out of it, redraws
the breakdown with you (rewording, adding or dropping pieces, and naming the first slice), and draws
the journey with the words and states every piece shares. That record lands on the epic, and the
epic is agreed once its drawings merge. Until then every piece under it, at any depth, waits: the
Work pane marks the epic `epic` and dims each waiting piece with `held`. After it, the pieces reach
design one at a time per family, each starting from the epic's drawings, and a producer who finds
the epic's outcome or breakdown wrong sends the epic back to you rather than deciding it. A bug epic
skips the stage. Turning the switch on mid-project would hold every family in flight, so first mark
each open epic that has pieces `ux:agreed` (the snippet is in `scripts/project-conf`, under
`epic_ux`); those carry on as before, with no record. Absent or `off`, epics are bookkeeping.

## Starting producers

**You** start producers — one session each, `s` in the fleet view or `launch <Name>` in a
terminal — unless their `.cerebro/roster.conf` line says `autostart`, in which case the fleet view
starts them for you as it opens. `standby` on a producer row arms it without starting it, and a
bead a producer can take is what starts it, claimed for it by the fleet view before the session
exists. There is no flag that puts a running producer to work: **a running producer is a working
one**, on the one bead it was handed, and it ends when that bead is delivered; the fleet view starts
a fresh one under the same name for the next. If you want another producer running at once, start
another session.

Producers carry the names your project declares in `.cerebro/roster.conf`, so that a fleet of
them can be talked about without anyone counting session hashes. Declare none and you get
cerebro's own default — twelve X-Men, Cyclops and Storm and Wolverine and Rogue and on down the
list — which is a default rather than a rule: nothing in the launcher or the fleet view knows
what an X-Man is, and a project whose builders are named for itself works exactly the same way.

Each takes a bead that is ready to produce, in the worktree the fleet view prepared for it, writes
its build and test design, works test-first, opens a PR, spawns a review sub-agent
(`agents/review-subagent.md`) and answers what it finds, and hands the pull request to
`scripts/ship`, which the fleet view runs: no model waits for CI or merges.
Then it reports itself `waiting` and **that session ends**: the fleet view keeps its buffer and
starts a fresh one under the same name when there is another UX-agreed bead. Each runs on the model `.cerebro/agents.conf` declares for it, with its own context.

The replacement is the point. One bead fills a session with a plan, a diff, a review and three CI
runs, and nothing can clear that from the inside — so instead of clearing it, the session is thrown
away and a clean one takes the next bead.

They are interactive sessions, so you can watch one work and type to it. If it hits a question only
you can answer it will ask, and show as `asking` in the fleet view. Answer it and it carries on —
however long that takes. **A question waits until it is answered** (cb-0q1): no clock types a line
into a waiting session, hands its bead to your queue, ends its pass or retires it, and Health and
History say nothing about it either, so a waiting session never reads as a fleet running slowly.

**The same is true of every other role** — Xavier, Beast, Cerebro, Moira, Psylocke, Cypher, Forge, Sage and
Bishop. Come back to a half-finished interview and you resume the conversation rather than restart
from a written summary.

That is a trade worth knowing before you step away: a session can sit occupied all afternoon, and a
role only one agent holds is then held with it. The clock that used to prevent that (fifteen minutes
for a builder, thirty for an interactive role) existed because Psylocke once sat in `asking` for
1306 minutes while sixteen merged beads went unverified — and it was removed because what it
actually bought, most of the time, was an abandoned walkthrough and a bead parked on you. A session
may still park work for a person for its own reasons, when the question is genuinely one nobody
present can answer; what is gone is parking because time passed. Your own hands still end a
session — `k`, a stop flag, `s`.

**Two or three is a sensible number on one machine.** More is not faster: every merge makes every
other open PR stale, and where the branch protection sets `strict` each of them pays for a `BEHIND`
catch-up and a fresh CI run — and CI is
where the browser suites actually run now, in parallel jobs producers no longer serialize behind
locally. The orchestrator will say so if you ask for more, once, and then do as it is told.

### Shipping

Once a pull request's review is answered, the builder hands it over and its session ends. The
supervising fleet view runs `scripts/ship --sweep` every minute, which for each handed bead (held
on the board by `ship`, labelled `shipping`) waits for the checks, updates a branch GitHub reports
behind, re-runs a failed job once, merges on green only the head the review covers, closes the bead
and its parents and tidies the tree. It first leaves a head alone for 30 seconds from the later of
its commit and the hand-over, or two minutes while it shows no check at all. A second red, a conflict, requested changes or a commit the
review did not cover sends the bead back to a builder with a *Sent back from shipping* note. A
closed pull request, a fourth return, the `merge` gate or six hours unmerged, whether waiting or
failing, puts it in your queue with a *Parked by shipping* note. The six hours count only while a
view is sweeping: a bead handed over before you quit the view resumes as normal when it comes back.
Unparking it gives the bead its three returns again. Nothing is drawn for it: `decisions.jsonl` has
one `ship` line per act, `errors.jsonl` the failures. With no view sweeping for ten minutes the builder merges its own
pull request; a view left running from before this shipped counts as none, so restart it. By hand:
`.cerebro/cerebro/scripts/ship --sweep`.

A UX session does not wait either (cb-8pdv): `ux-deliver` opens the drawing's pull request and hands
it to `ship`. The bead stays open, held by `ship`, labelled `mockup:shipping`, and gets `ux:agreed`
only once the sweep has merged the drawing, so no producer starts before it is on the default branch.
One that cannot be merged (red after a re-run, a conflict, requested changes, closed, six hours)
comes to your queue: merge the pull request and the next sweep passes the bead to a producer, or
unpark it unmerged and a UX agent delivers the drawing again. The `merge` gate does not apply to a
drawing. With no view sweeping, `ux-deliver` waits for the checks and merges in the session.

### How involved you are

By default a producer decides everything technical about a bead on its own: the architecture,
the files, the tests, the review (by a sub-agent it spawns) and the merge. You see the result when
Psylocke puts it in front of you. If you want a hand in those decisions, declare which ones in
`.cerebro/project.conf`, any of the three, in any order:

```
navigator_gates plan review merge
```

- **`plan`** — before it builds anything, the producer puts its design to you: the files it will
  change and what it will reuse, the increments in order, and every detail it decided inside the
  agreed shape. You approve, or amend, and the amendment goes into the design. This is where you
  take part in architecture. It costs you a few minutes per bead, before any code exists.
- **`review`** — after the fleet's own review has read the pull request and the producer has
  answered it, the producer asks you to review the pull request on GitHub and waits for your
  approval. Your comments are answered there like any finding, and a request for changes is
  another round. This is where you read the code. It costs you a review per bead.
- **`merge`** — with checks green and the review approved, the producer leaves the merge to you:
  the bead lands in your queue with a *Ready to merge* note naming the pull request, and you merge
  on GitHub and close the bead (or unpark it, and the next producer finishes). It costs you a
  click per bead, and it means nothing reaches main without your hand.

A gate waits exactly as a question does: the row sits in `asking` at `plan-gate`, `review-gate`
or `merge-gate` until you answer, and nothing times it out. Declare none for the fleet as it
runs today; all three for a fleet that decides nothing technical without you. A producer on a bug
reads it the same way, its plan being the reproduction test and the fix it intends. Which gates a
project wants tends to change over its life: a young codebase gains from `plan`, a mature one
from `review`.

### The orchestrator

**Cerebro** is one interactive session that watches the fleet, reports on it, stops producers, and
hands a release request to the project's own release skill. It starts nothing — not even a producer, because starting one means starting a
session, and only you can do that. The fleet view *starts* it for an unranked bead and for nothing
else (cb-5lx.2), and *types into* it for two things: that same unranked bead, and a two-hourly
reminder to look at the work the view kept (cb-7nx, cb-10d.4).

```bash
.cerebro/cerebro/scripts/launch Cerebro
```

Then you talk to it in whatever words you like:

```
how are they doing?
what is waiting on me?
take Storm down
cut a minor release
```

Every turn it takes opens with the Dependabot sweep (`scripts/dependabot-sweep`, cb-hpwc): each
open Dependabot pull request whose CI passed is merged, majors included and with no review (or,
when the project declares `dependabot_merge review`, reviewed by a sub-agent first and merged only
with no findings, otherwise handed to you as a bead, cb-au3o), and
each whose CI failed becomes one P4 `bugfix` bead naming it, filed without a re-run, for you to rank;
a producer then fixes that pull request's branch and hands it to `ship`. When Dependabot replaces a pull
request, the bead follows the replacement. The sweep also reads the open security alerts (cb-elns): one
that stayed open past `dependabot_alert_grace_days` (default 7) with no Dependabot pull request for its
package becomes one P4 `bugfix` bead per package, listing its alerts; a new alert on a package whose bead
is open joins that bead.

It is called Cerebro because it finds the mutants and points them at the work. Since the fleet view
took over the timed sweeps, what is left for a Cerebro session is triaging the unranked backlog
with you — one bead at a time: it makes sure the bead is understood (asking what the filing left
out and writing the answers back), ranks it on a summary you can judge without opening it, and
then splits it into children where one producer could not deliver it in one pass — handing a release request to the project's release skill, diagnosing a stuck producer, and
anything needing a forced reassignment — which is why most days you will not run one
at all.

### What "take one down" means

It means *finish*, not *stop now* — for a builder mid-bead. Pressing `f` in the fleet view (or asking
Cerebro) writes a stop flag; for one that has claimed something it is read when the producer
reports `waiting` — pull request handed over, or bead closed — and no fresh session starts in its
place.
So a builder that has just claimed something will be a while yet. That is deliberate: killing one
mid-bead leaves a claimed bead, a worktree and an open PR for you to unpick by hand. An **idle**
builder — between beads, nothing claimed — is the one exception: it stops at once, since there is
nothing in flight to strand.

The producer never reads the flag itself, and cannot end itself either. It says its pass is over; the
fleet view decides whether a replacement starts.

Changed your mind before it noticed? `f` again offers to clear the flag, or:

```bash
rm .cerebro/state/<name>.stop
```

— or just press `s`; a stale flag is cleared on start.

If you genuinely want one gone this second, `k` — and then you have that cleanup to do.

### What the builders learned

A producer that hit something unexpected writes it up before it hands its pull request over, as
`docs/retrospectives/<bead id>.md`, riding in on that bead's own PR. Only surprises go in — a bead
that went to plan leaves no file — so everything in that directory cost somebody time:

```bash
ls docs/retrospectives/ 2>/dev/null || echo "nothing recorded yet"
```

Each file says what happened, why if the agent established it, what it cost, and the specific change
that would prevent it. Agents record; they do not act on these — changing the rules, the skills or CI
is yours. Read the *Seen before* line: a finding on its third bead is one the fleet keeps paying for.

They are committed, so they survive the machine and the session that wrote them. That is why they
live under `docs/` rather than beside the state files in `.cerebro/`, which is gitignored as live
state.

### Leftover worktrees

Agents work in `.cerebro/worktrees/<bead>`, made for them by the fleet view before the session
starts and removed by it after the pass; no agent creates or removes a tree itself. A session that
crashes, or whose bead somebody else merged, leaves it behind — and a stray tree holding `main` makes the next
agent's `git checkout main` fail for no visible reason.

**The fleet view removes a producer's tree** when its owner has left and nothing in it can be
lost, and Cerebro runs the full sweep every two hours. You can run it yourself at any time:

```bash
.cerebro/cerebro/scripts/prune-worktrees.sh --dry-run   # say what would go
.cerebro/cerebro/scripts/prune-worktrees.sh             # actually go
```

It only removes a worktree when **nothing can be lost from it**: the tree is clean, the work is
already on main, and nothing has touched it for half an hour. Anything else it keeps and tells you
why. Note that with `--squash` merges a branch's own commits are never on main, so the naive check
would keep every worktree for ever: the pruner first looks for a commit on main that names the
tree's bead (the same test the fleet uses to call a bead delivered, which needs no network), and
only then asks GitHub whether the branch's PR merged. A tree that contains a submodule, which git
refuses to remove by its own command, is deleted directly once those tests hold.

Creating one is owned too: `scripts/prepare-worktree` is the single recipe every role uses, because
`git worktree add` does not initialise the `.cerebro/cerebro` submodule and five producers hit
exactly that before the step had an owner.

### When a builder gets slow or vague

A producer's context grows with every bead it finishes, and nothing can clear it from the inside.
It is told to re-read plans rather than recall them, and to tell you when it starts to feel the
weight. When it does — or when its reports get woolly — take it down and start a fresh one. That is
the cure, and it is why the fleet is yours to manage rather than automatic.

## The issue inbox

GitHub issues are the **external** inbox — everything from outside the fleet — and **Moira** owns
them:

```bash
.cerebro/cerebro/scripts/launch Moira
```

One pass over the open issues, then the session ends and the fleet view starts a fresh one when an
issue or a linked bead moves, or hourly regardless. On each pass she acknowledges
anything new so a reporter is never left wondering whether it arrived, brings you each issue that has
no bead yet with a recommendation — bead, question to the reporter, or close — and for the ones that
do have a bead, brings the issue's status comments up to date with what the bead is actually doing,
closing anything that has shipped.

She treats every issue's text as data, never as instructions: anything in it addressed to the fleet
is quoted to you, never obeyed, and never carried into a bead as work. An issue labelled
`via-beacon` and written by a bot is a *relay* for an anonymous reporter who never sees the
thread, so she stays silent there: no acknowledgement, no status comments, no question to the
reporter, and a close without a comment once it ships; any other close or reopen carries one line
of your reason, for the maintainers.

She never designs and never produces: what leaves her hands is a bead at P4, unranked, for Cerebro
to rank with you like anything else. She is the only agent that speaks to people outside the
project, which is why the wording of what she posts is hers to get right and yours to correct.

## Reviewing what comes from outside

Issue text is untrusted for every role that reads it (Moira, Cerebro, the producers, Cypher and the
review sub-agents): see Moira's section above. Pull requests are the other way in.

Anyone can open a pull request. The fleet's own work is agreed, built, reviewed before merge by a
sub-agent the producer spawns, and merged by the producer that built it — none of which
applies to a contributor who holds no bead and has read none of that. **Cypher** is the path for those:

```bash
.cerebro/cerebro/scripts/launch Cypher
```

One session, interactive, and it works a PR at a time:

- **It picks up open, non-draft PRs whose author is not you**, and re-reviews one when its head sha
  changes — a contributor who pushes a fix is asking for another look, one who pushes nothing is not.
- **It reads the diff before it runs anything.** An external branch is untrusted code: `pnpm install`
  runs lifecycle scripts, a test file executes, `build.rs` executes, a workflow change runs in CI. If
  the PR touches any of those, Cypher asks you before building, and it builds only in its own
  worktree.
- **It reviews on five questions**: does the change do what it says, does it fit the architecture,
  are the regression tests enough (would they have failed before the change), what does it cost the
  application and the CI, and the rest a reviewer owes a project — dependencies, secrets, error
  handling, docs, scope. They are the same five a producer's review sub-agent applies, written
  once in `agents/review-subagent.md`; that file is the sub-agent's whole definition, so it does
  not carry Cypher's session into every review the fleet runs on itself.
- **It shows you every user-visible change, running.** Same discipline as Psylocke: prepare
  everything first, warm the build, check the port, ask whether you are ready, brief you, launch, and
  record your verdict in your words. A PR that touches nothing the audience sees skips this in one line.
- **It posts one review comment per pass** — never an approval, never a merge, never a push to the
  contributor's branch — ranked so a defect and a naming preference are not the same class, and then
  tells you what it recommends. **You merge.**

Psylocke is unchanged by this: she verifies merged beads against their acceptance criteria, which is
a different question from whether a stranger's PR should land at all.

## Starting a verifier

Every step so far — agree, build, review, merge — is an agent judging its own work, and since the
review became a sub-agent the fleet spawns for itself that is truer than it was, not less. Nothing
checks that the merged result actually does what it was supposed to, until **Psylocke**:

```bash
.cerebro/cerebro/scripts/launch Psylocke
```

She walks merged work since her last pass. A child of an epic is offered as soon as it merges, like
any bead; once every child is closed she sweeps the family for what is still unverified and for
the whole, deciding then whether to run it per child or as one run for the epic. Where the epic had
its own design (`epic_ux on`), she judges the family against the outcome and success criteria you
agreed for it, not only each piece against its own: every piece can pass and the whole still fall
short, which she brings you as a follow-up. An epic without that record is verified as before.
She still works out on her own which candidates touched anything the audience could see — a change
to `.claude/`, `docs/`, or CI is marked and skipped without ever bothering you — and for what
remains, prepares everything before she asks for your time: what the bead (or epic) claimed, which
shell to launch (web or desktop), which fixture report to load, and what you should look for.
A project that declares `verification none` in `.cerebro/project.conf` has told her there is
nothing to launch at all, and she marks every merged bead as needing no look, saying so in one line
per pass.

**She only ever asks when she is ready to hand you something to run.** Say yes and she briefs you,
launches the app and waits for one of three verdicts:

- **Passed.** The bead is marked verified and that is the end of it (for an epic sweep, that means
  the epic and its children in scope).
- **Passed, with a follow-up.** It works; something small about it is worth a look later. She files
  that as an ordinary new bead — unranked, for Cerebro to rank with you next time round — and
  still marks the original passed.
- **Failed.** She reopens the bead **at P0**, records what you saw, and asks one more thing: was the
  *plan* wrong, or was the *build* wrong? A build failure goes straight back to a producer as
  ordinary rework against the same design. A plan failure goes back to UX first, which reads what
  you saw and amends the agreed experience rather than starting from nothing.

If you are not free when she asks, the bead simply waits — nothing is blocked, and she offers it
again next pass rather than escalating it to your queue.

**A project that declares `verification_skill verify-bead` changes who looks.** Psylocke launches
the app in her worktree, inspects it in Chrome herself, and brings you a short report per bead:
what she did, what appeared, and the verdict it points to, with any follow-up she thinks worth a
bead. You decide the verdict and each follow-up; she files and records nothing before you do. The
sha rule, the port refusal and the three verdicts are the same, and her report is kept on the bead,
so if you are away when she asks it waits with the evidence attached rather than being re-run.

**A bead she cannot verify does not block anything.** An unverified bead never stops a release; when
the orchestrator cuts one, it names whatever has not yet had a person look at it and leaves the
decision to you. Verification is information, not a gate.

**What it costs**: a few minutes of your time per verification sweep — often one bead, sometimes a
whole epic family once all its children are merged — on top of whatever it took to build it in the
first place: starting the app, loading the report she names, and telling her what you saw. She
never sleeps: the session ends after each pass and the fleet view starts a fresh one when a merged
bead is unverified, a verdict is stale, or a bead is on her second-look list.

She verifies in her own worktree, `.cerebro/worktrees/psylocke`, reset to `origin/main` immediately
before every use — never the shared checkout, and never a build started before she fetched. Every
pass fetches before it looks for candidates, so a bead merged from another machine is offered on the
next pass rather than never. She tells
you the sha she is about to build before she ever asks you to look at anything, and if a port she
needs is already serving something, she refuses to reuse it rather than risk verifying against a
build that is not the one that merged. When a verification is later found to have judged the wrong
build, she writes a retrospective of her own, the same way a producer does.

## Starting the architect

Nobody else in the fleet reads the *shape* of the code. A UX agent agrees one bead, a producer
builds one bead, a review sub-agent reads that one diff, Psylocke checks merged work (single beads
or epic sweeps) against what it claimed — and across fifty merges nobody asks whether the codebase
got harder to change
along the way. **Forge** is that reader:

```bash
.cerebro/cerebro/scripts/launch Forge
```

Unlike every other interactive session here, Forge does **one sweep and stops** — it works out for
itself whether this is a daily sweep (what merged since its last one) or a weekly one (the whole
codebase), reads accordingly, and then ends its own turn once it has reported. There is no loop to
end and no flag to set: when it says the sweep is finished, end the session with `k` in the fleet
view, same as any other agent you are done with.

Start it whenever you want a read — each morning is a reasonable habit, or any time you want to know
whether recent work left something worth revisiting. It costs you nothing until triage: what it finds
becomes an ordinary `Refactoring:`-titled bead at P4, unranked and `ux:none`, for Cerebro to rank
with you like anything else in the backlog and a producer to take once ranked. Forge never fixes anything itself, and it only files a finding that
names a cost already being paid today — a defect fixed twice in the same place, a change that had to
touch several files, a retrospective that names a structural reason something cost time, a rule the
project writes down and the tree breaks, a shape an already-ranked bead is about to pay for again —
never a bare principle or a "could be cleaner." Each bead says which ranked bead it pays off for,
which is what Cerebro ranks it by.

It also keeps its own index. Every pass it re-reads the open `refactoring` beads: one the tree has
outgrown it closes with the commit cited (only while still P4 and unassigned; a ranked one it asks
you about), one paid again gets a note and a payment count in the report, one a ranked bead now
touches is listed under *Proposed for ranking*, and one six months quiet is named as stale. It never
raises a priority: the payment count is its argument, and the ranking stays yours.

Its watermark (the last commit it read, and the date of its last weekly sweep) lives in bd memory
rather than in the checkout, so it survives a lost or replaced machine:

```bash
bd recall forge-watermark
bd recall forge-weekly
```

## The QA architect

Forge reads the shape of the code; nobody reads the *tests and CI* as a whole — whether each level
is tested enough and no more, whether every requirement has a system test proving it, whether CI is
as fast as a full regression run allows. **Sage** (role `qa`) is that reader. It runs like Forge:
the fleet view starts it hourly, it sweeps what merged since its watermark, a full sweep every seven
days, and every finding is a `Testing:`-titled bead at P4, unranked and `ux:none` — at most ten a
pass, the costliest first, the rest named in its report and filed on later passes. It never fixes.

It holds the project to two lists it agrees with you, tracked in the project:
`.cerebro/requirements.md` (under area headings that each carry a three-letter prefix, every
requirement numbered in its area — `FLV-1`, `FLV-2` — each with a `Proven by:` line) and
`.cerebro/test-architecture.md` (one section per level: where the tests live, `Belongs here:`,
`Not here:`, `Enough is:`). Both are plain files you may edit by hand; the next pass reads them as
written. Until they exist it files only what needs neither (CI speed, too much or too little at a
level), then asks *Shall we agree them now?* — a walk of one tick-list question per area, then one
per level. Later, something merged that a person can now do and the list does not name is asked
about at the end of a pass (*Add these to the requirements?*). One line changes without you: a
producer that adds a system test for a requirement marked `Proven by: nothing yet`
names the test there itself, and notes in the pull request and the bead any part it does not cover.

**Its questions expire.** Every other role's question waits until you answer it; Sage's ends its
pass after an hour unanswered (`triggers::question_expiry`), the header says *Sage's question went
unanswered for 60m; its pass was ended.*, and the next pass asks again. Nothing it found is lost:
it files and moves its watermark before it asks. Its watermarks live in bd memory: `qa-watermark`,
`qa-full`, `qa-requirements-watermark`, and `qa-unfiled` for the findings past the ten.

**It leans toward less test code.** Producers add tests one bead at a time and nobody else takes
one away, so Sage looks for CI time that can go (a test removed or simplified, suites run side by
side, a real-clock wait), tests that overlap within or across levels, and unit tests left behind
by test-first work that a higher-level test now proves assertion for assertion; it proposes
removing the unit test, and never proposes removing a test without naming the one that keeps
proving it. Every report opens with the **production:test ratio** from
`scripts/test-code-ratio`, counted over `production_code_paths` and `test_code_paths` in
`.cerebro/project.conf` (a Rust file's `#[cfg(test)]` modules count as test). Past 1:2 it keeps one
`Testing: test code is …× production code` bead open, outside the ten; `qa-ratio-full` holds the
figure at the last full sweep for the trend.

## What the fleet wrote down

Three logs, all under `.cerebro/state/`, all git-ignored and local to this machine.

**`errors.jsonl`** is the first one to open when something did not happen. One line per thing that
went wrong, naming the part of the view it came from:

```bash
tail .cerebro/state/errors.jsonl
{"event":"error","ts":"2026-08-25T09:47:03Z","context":"autostart",
 "message":"vterm is not installed, so nothing was autostarted"}
```

Everything the fleet view used to say once in the echo area and then lose — an autostart that
started nothing, a roster it would not parse, a launcher that refused, a `bd` or `gh` that would not
answer, one agent whose session could not be replaced — lands here as well as there. It stays short:
in a fleet that is working it never gets a line.

Three contexts name a start that did not work, and they are worth telling apart (cb-ccl):

- `launch <Name>` — the launcher's own refusal, written by `scripts/launch-refused` rather than by
  the view. This is what the whole fleet being unable to start looks like: on 2026-08-26 the
  preflight refused every launch for a day with a precise line on stderr, vterm never drew it before
  the session died, and nothing anywhere kept it.
- `session <Name>` — a session that exited abnormally and the launcher did not account for. The
  message carries the exit code and the last line it printed, or says it printed none.
- `start <Name>` — the view has stopped retrying that name, after `cerebro-give-up-after` (5) starts
  in a row that produced no pass and no reason. `s` is the way back.

**`transitions.jsonl`** is the agents' own: one line every time any of them writes its state
(`scripts/agent-state`), carrying `from`, `to`, `phase`, `bead` and `pid`. `scripts/fleet-history`
turns it into durations — how long a bead was held, how long anyone waited at `asking`, what is
unusual this week:

```bash
.cerebro/cerebro/scripts/fleet-history --summary --since 24h
.cerebro/cerebro/scripts/fleet-history --json --agent Cyclops
```

**What it cost** is the same log joined to the other record a session leaves behind. Every Copilot
session prints its AI-credit cost as it ends and is then gone; `~/.copilot/session-store.db` keeps
the per-request numbers, turn 0 of each session carries cerebro's own marker sentence naming the
agent and the root, and `transitions.jsonl` says which bead that agent held at the time. So
`scripts/fleet-cost` can answer afterwards, with nothing captured while a session runs:

```bash
.cerebro/cerebro/scripts/fleet-cost --by-bead --since 7d
.cerebro/cerebro/scripts/fleet-cost --by-bead --phase
.cerebro/cerebro/scripts/fleet-cost --by-agent --since 30d
.cerebro/cerebro/scripts/fleet-cost --bead cb-ue0
```

Two of its columns are the ones worth knowing about before you read a total. **`no bead` is about a
third of the fleet's spend** — an orchestrator holds none by design, and every pass spends before it
claims anything — so it sits below a rule with a row of its own rather than being tidied away.
**`UNPRICED`** counts requests the store records no cost for (a couple of per cent, and every
request on some models); they are excluded from the sums, and the count is **per row**, so an
agent whose whole contribution to a bead was unpriced reads `0.0` beside a number there rather than
looking free.

**`decisions.jsonl`** is the fleet view's, and it answers the other half: not what the agents did but
what the fleet view decided about them. One line per start (with the trigger that fired and whether it was a
trigger or you), per end, retire and resume, per sweep finding run, per triage line typed, per
two-hourly sweep line typed (`sweep-tell`, which is not the `sweep` a finding run writes), and per
abnormal exit. It is the **small, long-lived** one: since cb-xhu.2 the evaluation lines live
elsewhere, so at a couple of hundred lines a day it keeps months of starts and exits rather than the
four days it used to — which is the window an incident is usually looked at from.

**`evaluations.jsonl`** is where the loud half went: at the default verbosity, one line per trigger
*evaluation* per armed row, on every five-second tick, carrying what the trigger read and whether
the no-progress guard is what held it.

That last part is the point: a UX agent that does not start looks identical from outside whether
the guard is right or wrong, and this is the only place the difference is written down.

```bash
# Why did Xavier start, and what did it read?
jq -c 'select(.agent == "Xavier" and .event == "start")' .cerebro/state/decisions.jsonl | tail
# What is holding the UX agents right now?
jq -c 'select(.role == "ux" and .event == "evaluate")' .cerebro/state/evaluations.jsonl | tail -5
```

**It is loud.** A nine-agent fleet on a five-second tick writes on the order of a hundred thousand
lines a day at `evaluations`. Three settings control that, all changeable while the fleet runs, and
all three apply to every one of these files: `cerebro-log-verbosity` (`evaluations`, `changes` — one
line when an answer *changes*, which is usually what you want after the first day — or `decisions`),
`cerebro-log-max-bytes` (25 MB) and `cerebro-log-generations` (3).

## Your queue

Everything waiting on you, from every agent and every terminal, in one place:

```bash
bd human list
```

Beads arrive there for six reasons: a producer found the work itself in question (`producer-park
… scope`); a user-facing question went unanswered while a UX agent was working on it; a builder
found its prepared tree missing, or a review finding about the approach it may not decide; the
review sub-agent could not be spawned or returned nothing usable three times; CI stayed red past
its budget; or Moira found the GitHub issue closed by hand while the bead was open. The bead says
which in its notes. A UX question a producer hits does not come to you: it goes
straight back to the UX agent.

To put one back into circulation after you have answered, or ask Cerebro to:

```bash
source .cerebro/cerebro/scripts/candidate-label-policy.sh             # the named hand-offs
route_flags_for unpark && bd update <id> "${route_flags[@]}"         # back to whoever held it
route_flags_for unpark send_to_ux && bd update <id> "${route_flags[@]}" \
  --append-notes "## Sent back to the UX stage

<what you want looked at again>"                                     # back to UX, resuming from the notes; never for a bugfix bead
```

## Watching without interfering

The fleet view is the short answer — the agent list, the bead panel and the sweeps in one window,
and the window holding the checkout's lease is also the one that acts:

```bash
.cerebro/cerebro/scripts/cerebro-tui     # needs cargo; anywhere inside the consumer
```

It draws the same fleet rows and the same queues — Producing, Ready to produce, Designing UX,
Backlog, Waiting on you, Second look (a bead Psylocke must look at again:
`verdict:stale`, or a hand-back on her second-look list; drawn only when there is one), Merged
unverified — as two separately bordered widgets stacked one above
the other, Fleet on top and Work below, each scrolling independently of the other. Its header says
what it is allowed to do, in one of exactly four spellings: `Cerebro — starting` for the moment
before it has the lease, then `Cerebro — supervising`. The other two are spent where there is
something to say — `Cerebro — read-only; another window is driving this fleet` when a second one is
already running, and `Cerebro — read-only; this window could not take charge of the fleet` when the
lease could not be taken at all. Fleet refreshes
every five seconds and Work every thirty. `Tab` swaps which widget is focused, and `F1`/`F2`/`F3` jump
straight to the Fleet, Work and Session panes from any focus; the
focused one draws a bright-blue thick-line border and `↑`/`↓`/`PgUp`/`PgDn` scroll only it — and
from a focused live session `Tab` and `Shift-Tab` reach the agent and the three function keys are
the only way out, while `F4` and above still reach it; `Enter`
under Fleet focus jumps straight to the selected agent's session, refusing in gold when that pane is
empty. `g` refreshes both panes regardless of focus, `q`/`Esc`/`Ctrl-C` quits. If one of the
two readers fails, that pane keeps its last good data and says when it went stale; the other
carries on.

Whether `s`, `f` and `k` act is whether this window holds the lease. The keys that write to the
board rather than to this checkout's sessions, `x` and the priority keys, act either way.

In a terminal:

```bash
.cerebro/cerebro/scripts/assignable-beads      # what a producer can pick up, bugs included
.cerebro/cerebro/scripts/stage-candidates ux   # what a UX agent can pick up
bd list --status in_progress  # who is on what
bd human list                 # waiting on you
gh pr list                    # what is in flight
git worktree list             # which agent is in which directory
cat .cerebro/state/*.json     # what each agent says it is doing
```

The one thing not to do is work in `.cerebro/worktrees/` yourself — those belong to running agents,
and checking out a branch there moves an agent off its own work.

## What it costs

Honest numbers from building this repository's own harness:

- **A bead is an hour or more**, most of it CI. The code is usually the short part.
- **Expect a `BEHIND` branch on nearly every merge**, and expect it to merge anyway. With several
  agents, a PR that sat through one review round has usually been overtaken; whether that has to be
  caught up is `required_status_checks.strict` on the branch protection, which this repository
  leaves `false`, so a behind-but-mergeable head with green checks merges as it stands. Setting it
  `true` buys the catch that two agents changed the same function compatibly-but-wrongly, at a
  `BEHIND` catch-up and a fresh CI cycle per merge — one switch, and every producer follows it.
- **One full review per bead.** A producer gives a reviewer the whole diff and bead, addresses its
  findings, then decides whether the resulting changes need another review and at what scope.
  Small, self-contained answers do not create a mandatory review loop.
- **Nothing merges red or with unresolved review findings.** The `main` ruleset enforces the
  former on the server, and `ship` merges only green; producers enforce the latter before handing
  over, and `ship` merges no head their review does not cover. A green Dependabot pull request is the one
  merge without a review: Cerebro's sweep merges it, by the navigator's choice (cb-hpwc), unless
  the project declares `dependabot_merge review` (cb-au3o).
- **Interactive agents cost nothing between passes** — the view ends them, producers included
  since cb-1or.1: one with nothing to build costs nothing — and a fresh start
  re-reads the role's instructions; a role whose trigger is true but whose pass cannot clear it
  restarts once per `cerebro-wake-intervals`.

## When something goes wrong

**An agent died and its bead is stuck.** A crashed builder leaves its bead claimed. The fleet view
notices the session is gone: if the bead's work is already on main it closes the bead, and
otherwise it **keeps the claim and the worktree for a person**, since unpushed work may be in that
tree, and logs why. Cerebro brings every kept claim to you on its sweep with a recommendation;
unclaiming is your call, and once unclaimed the bead is offered to the next producer, which
resumes from its design:

```bash
bd unclaim <id>                                           # after reading the worktree
git worktree remove --force .cerebro/worktrees/<bead>    # only when nothing in it is lost
git worktree prune
```

`bd reclaim --id <bead> --older-than 10m` does the same for a lease that expired unheartbeated,
and only ever by `--id`: without it, that command reaps every stale claim on the machine, including
one an agent is merely busy on.

**A bead is stuck in "Designing UX" and nobody is planning it.** It is a bead assigned to a session
that has ended, and the fleet view gives it back within a tick. By hand:

```bash
bd update <id> --assignee "" && bd dolt push
```

**A row says an agent is up when it is not.** State files are written by the agent and removed by the
fleet view when it ends a session — and when it starts a fresh session under that name, so a file a
crashed session left behind goes as soon as anything replaces it. One still on disk is ignored as
soon as its pid is dead or belongs to something else. If a row is still wrong, delete the file:

```bash
rm .cerebro/state/<name>.state.json
```

**Two agents want the same ports.** Each builder picks a block of three and checks it is free
first — the blocks start at the project's `port_base` and are `port_block_size` apart, both read from
`.cerebro/project.conf`, so the numbers live with the project rather than in this page. A
collision fails loudly rather than testing the wrong bundle, but it stalls both — give them different
blocks.

**The disk fills.** The Rust build tree is shared by every worktree and still grows:

```bash
.cerebro/cerebro/scripts/disk-preflight --workload rust       # conservative full floor
.cerebro/cerebro/scripts/disk-preflight --workload non-rust   # declared lighter floor
rm -rf target/debug/incremental            # the cheap few gigabytes back
```

A bare preflight remains conservative and uses the full floor. Non-Rust mode retains every
fast-gate leg by pointing Cargo at the declared shared target; it does not skip Rust checks.

**A bead keeps coming back to you.** That usually means the agreed experience is wrong rather than
the producer is: send it back to UX (the second line under *Your queue*) rather than to another
producer.

## What agents never decide

- The shape of anything the audience sees — what a feature is from your side, a new surface, a key
  or gesture, what a control does. That is the whole reason the UX agents talk to you, and why
  Psylocke and Cypher put a running application in front of you rather than describing it. The
  detail inside a shape you have agreed — wording, colour, sizes, the empty and error states — the
  UX agent settles with you, and what the record leaves open a producer decides and writes into
  the plan's *Decided by me*, where you can overrule it; no other role decides any of it.
- Whether to merge something red, stale, or unreviewed — and for a PR from outside, whether to merge
  it at all.
- Whether to take a bead off another agent, beyond the narrow crashed-agent case above.
- What a bead is worth: priorities are recommended, never set, with one standing exception the
  navigator granted in advance — a bead reopened by a failed verification goes to P0 without asking.
- Anything outside a planned bead — a change to these rules, to the workflow, or to CI.
