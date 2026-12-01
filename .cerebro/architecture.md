# Architecture

Agreed with the navigator 2026-12-01 (cb-zeih.1).

This file has two halves. **The rules** are the navigator's decision: a change to anything outside
`## Map` waits for their approval in the fleet view's Team decisions before it ships. **The map**
is kept by whoever changes the system: a map-only update ships on its own and the team sees it.

## Rules

- The map below is accurate: every part it names exists and does what it says, and every part a
  reader needs to find their way is on it.
- A change that makes the map untrue updates the map in the same pull request.

No other architecture principles are agreed. The invariants in the root `CLAUDE.md` still hold;
they are kept by reading that file, not by this one.

## Map

Two connected areas: **the agent framework**, which runs the fleet, and **the web view**, which
shows it in a browser. Both read the same files under a consumer's `.cerebro/`; neither keeps a
store of its own.

### The agent framework

| Part | Responsibility | Connects to |
|------|----------------|-------------|
| `agents/` | One definition per role (producer, bugfixer, ux, orchestrator, verifier, reviewer, user-feedback, architect, qa) and the review sub-agent. | Loads `skills/`; run by `scripts/launch`. |
| `skills/` | How a role does its work: `produce-bead`, `fix-bug`, `agree-experience`, `write-bead`, `verify-bead`, `beads-workflow`, `project-definition`. | Calls `scripts/`; reads `templates/`. |
| `scripts/` | Every rule the fleet acts on, in bash: the consumer's declarations (`project-conf`, `roster`, `agents-conf`), starting a session (`launch`), the state file (`agent-state`), the board's queues and routes (`assignable-beads`, `assign-bead`, `candidate-label-policy.sh`), delivery (`ship`, `rules-gate`, `dependabot-sweep`), review (`review-packet`, `review-model`, `review-needed`, whether the navigator reviews a plan or an implementation, `plan-review`, a plan's park and the navigator's approval, and an epic's overview plan and its decisions, and `impl-review`, the navigator's approval or send-back of an implementation; `evidence-page`, which serves a bead's evidence at a head or since an approved one; `epic-evidence`, an epic's rolled-up evidence, `epic-review`, the navigator's approval or send-back of it, and `epic-review-page`, which serves the page they decide on). | Reads and writes `.cerebro/` and the bead board (`bd`); calls `gh` and `git`. Called by agents, the fleet view and the web view. |
| `hooks/`, `githooks/` | Agent-CLI hook settings that set the state file around a question and a turn's end; git hooks that keep a consumer's links in sync. | `hooks/` is passed by `scripts/launch`; `githooks/` by `core.hooksPath`. |
| `templates/` | What a consumer starts from: declarations, the state-file contract, drawings, evidence, and the starters for its own architecture and security rules. | Copied by `skills/project-definition` and synced by `scripts/state-contract-sync`. |
| `fleet-view/` (`cerebro-tui`) | The terminal fleet view: draws the fleet, the work queues (with the implementations and epics awaiting the navigator's review), Team decisions and the plan review page, hosts agent sessions in ptys, and — holding the supervision lease — starts, ends and nudges them and runs the ship sweep. | Reads state files, `bd` and `.cerebro/state/`; runs `scripts/`; writes session output logs, the navigator's rule decisions and plan decisions under `.cerebro/state/`, a plan decision to the board through `scripts/plan-review` and an implementation decision through `scripts/impl-review`; serves evidence pages through `scripts/evidence-page` and epic review pages through `scripts/epic-review-page`, and opens them with `open`/`xdg-open`. |
| `docs/` | How a person operates the fleet (`agent-workflow.md`), the fleet view key by key (`fleet-view.md`), the evidence page, the agreed drawings under `docs/ui/`, and builders' retrospectives. | Read by people and pointed at by `agents/` and `skills/`; drawings are committed by `scripts/ux-deliver`. |
| `tests/` | The gate: one bash suite per script behaviour against throwaway consumers, plus the Rust tests. | Runs `scripts/` and `cerebro-tui`; run by `tests/gate` and CI. |
| `.cerebro/` (in a consumer) | The project's declarations (`project.conf`, `roster.conf`, `agents.conf`, `traps.md`), its rule documents (this file, `security.md`, `test-architecture.md`) and, untracked, the runtime state (`state/`, `worktrees/`). | Read by everything above. |

### The web view

| Part | Responsibility | Connects to |
|------|----------------|-------------|
| `web-console/src` (`cerebro-web`) | A local HTTP service on loopback: the fleet, work, health and time snapshots, a bead's record, session output and an event stream, and the few writes the page offers (a bead's priority, an agent's start or stop, input to a session, and an epic plan's critical children, approval or send-back). | Reuses `cerebro-tui`'s readers (`cerebro_tui::ReaderPaths`) over the same `.cerebro/state/` files and `bd`; runs `scripts/` for its writes, `scripts/plan-review` for every epic plan read and decision, staging a send-back note under `.cerebro/state/plan-review/`. |
| `web-console/ui` | The browser page (React and TypeScript, built with Vite): the Fleet, Work and Time tabs, and Work's Plans to review with the epic plan page. | Calls only `cerebro-web`'s `/api`. |

### How the two connect

The fleet view is the one supervisor; the web view watches what it does. The web view reads the
session output logs a supervising fleet view writes under `.cerebro/state/sessions/`, and asks the
same scripts the fleet view runs for anything it changes. Nothing flows from the web view into the
fleet view except through those files and scripts.
