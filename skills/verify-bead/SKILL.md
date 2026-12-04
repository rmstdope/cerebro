---
name: verify-bead
description: Psylocke looks herself - launch the merged build, inspect it in Chrome against what the bead agreed, and bring the navigator the evidence and a recommended verdict; the navigator decides.
---

# Verifying a bead by looking yourself

A project names this skill as `verification_skill` in `.cerebro/project.conf` when it would rather
have Psylocke look than hand the navigator a prepared run. Everything in `agents/verifier.md` that
is not about the look still holds: which beads are candidates, the fresh `origin/main` worktree,
the commit check, `verification=pending`, the port refusal, the sha in every verdict, the three
verdicts and their recipes, and the end of a pass. `verification none` wins over this skill: there
is nothing to launch, and this skill is never reached. What changes is who looks, and that the
verdict reaches the navigator as a recommendation with evidence rather than as a question about
what they saw.

**Every question here follows the state contract in `agents/verifier.md`** (*Telling the fleet view
what you are doing*). Write `working --bead <id> --phase verify` the moment you start the declared
server; everything before that is `prepare`.

## Prepare

Prepare as *Preparing, before you ask for anything* in `agents/verifier.md` says: the outcome, the
acceptance, both halves of the plan's **User-facing decisions**, the latest `## The bug, as fixed`
note for a bug bead, and every in-scope child for an epic, with the epic's record (its outcome and
success criteria) where it has one. The briefing it asks for is written for
your own report rather than for the navigator: for each criterion, what you will do in the app and
what success looks like.

Load the `claude-in-chrome` skill before the first browser action. If no `mcp__claude-in-chrome__*`
tool exists in this session, the browser integration is unavailable, and that is a blocker (below).
The browser is the navigator's own Chrome on this machine, so the server you start is reachable at
`http://localhost:<port>`, the port being `project-conf launch_<name>_port`.

**Under Copilot**, Copilot's `use-browser` is the browser integration instead: use it wherever
this skill, or a project's verification skill that extends it, says the Chrome integration, the
`claude-in-chrome` tools or a screenshot taken through them, and if this session has no
`use-browser` either, that is the blocker. Its tool names differ from the `claude-in-chrome` names
below (`tabs_context_mcp`, `createIfEmpty`, `tabs_create_mcp`, `navigate`), so keep their rules by
what they protect rather than by name: never resize, move or take over a window the navigator is
in; a window is yours only when `use-browser` opened it for this look; screen sizes come from
device emulation first. Where it cannot do what a step needs (device emulation, a console read, a
file upload), that is a blocker too, never a reason to switch browser or skip the check.

### The navigator's window

The navigator keeps using that Chrome while you drive it, so you never resize, move or take over
the window they are in. When the look needs a particular screen size (a phone width, a desktop
width), simulate it with Chrome's device emulation, the developer tools' device mode, and never by
resizing their window. If device emulation is not possible, work in a Chrome window of your own
(below), never a tab in theirs. If neither is possible, that is a blocker (*Launch*): ask the
navigator, and never resize their window to get the size. When no particular size is needed, a tab
in their window is fine.

**A window is yours only if `tabs_context_mcp` created it during this look**, and you can know that
only by asking first. Make your first browser call `tabs_context_mcp` without `createIfEmpty`. Only
if it reports no MCP tab group, call it again with `createIfEmpty`: the window that call opens is
yours, and that window, and only that one, you may resize when device emulation is not possible.
`createIfEmpty` does nothing when a group already exists and returns its tabs just the same, so
the window of a group you did not first see missing is never yours. A bare `navigate` with no tab id makes that
same `createIfEmpty` call for you, so never make one before you have checked. No other tool opens a
new window: `tabs_create_mcp` adds a tab to the existing group, wherever that group lives, and a tab
you created there does not make its window yours. `tabs_context_mcp` lists only the group's tabs,
never the rest of the window, so it cannot tell you whether the navigator's tabs sit beside yours.
When the group already existed at the start of the look, never resize: use device emulation, or
treat it as the blocker above.

Every skill or agent that drives Chrome follows this rule, and a project's own verification skill
follows it by extending this one rather than restating it.

## Launch

Run the declared launch command exactly as `agents/verifier.md` says, from the fresh worktree, on
the declared port, after the port check it spells. Never improvise a command, and never kill or
reuse a server you did not start: an occupied port is a question to the navigator ("something is
already serving on <port> (pid …); stop it and say when").

A blocker is anything that stops the look: no launch target, a command that fails, an app that
never becomes usable, no browser tools. Put the specific help or decision you need to the navigator
through the question tool, and wait. Never substitute a different command, build, browser, fixture
or test for the look. If the navigator cannot clear it, leave the bead pending and say what stopped
it in one line.

## Look

Open the app in Chrome and walk the journey the bead changed, as a person would: the interactions,
the navigation, and the empty, loading, error and phone-width states where the acceptance names
them, sized as *The navigator's window* says. Along the path, notice whether what the bead did not
touch still behaves. For an epic, walk every child in scope: a family verdict must not hide a child
nobody looked at. Where the epic carries a record, walk its journey as a whole too, one log entry per
success criterion.

The evidence is a log, one entry per criterion: what you did, what appeared, and a screenshot taken
through the Chrome integration, named in the entry. A test result, a reading of the source, or the
DOM is not evidence that a person would see it; it may tell you where to look, never what you saw.
A criterion you could not reach in the running app is a gap in the log, not a pass: say so, and if
the way to reach it is unclear, ask.

## Recommend

Before you ask anything, write the report onto the bead, so an unanswered question leaves the
evidence with the bead and the next pass re-asks instead of re-looking. Its first line is always
`Verification report at <full sha>`, so a later pass can find it with `bd show`:

```bash
bd update <id> --append-notes "<the report>"
bd dolt push
```

A pending candidate whose latest note is a report at the sha `prepare-worktree` just printed is
re-asked from that note, with no new look (a question that must show `verify`: the verifier's *The
ordinary spellings*). A report at any other sha is stale: main has moved, and you look again, as the
sha rule demands.

The report, one per bead and per child where a family was walked (and one on the epic where it
carries a record), answers the two questions the
verdict turns on in `agents/verifier.md`'s *Taking the verdict*, each from the log:

1. **Does it do what was agreed?** The acceptance, and the mockup where there is one.
2. **Does it solve the problem it was filed for?** The `## Outcome`. For a family whose epic carries
   a record, the record's `## Outcome` and each of its `## Success criteria`, answered once for the
   family on the epic's report, as `agents/verifier.md`'s *Taking the verdict* says for an epic.

The recommendation follows that section's rule: yes and yes is **Passed**; yes and no is **Passed,
with a follow-up** unless the delivered work should not stand, which is **Failed**, `--fault plan`;
no to the first is **Failed**. The report carries the bead's title, the full sha you looked at, the
log, every gap, and for each follow-up you think is worth a bead, a title, the outcome for the
audience (`project-conf audience_noun`) or the developer, one acceptance line, and why it is not a defect in this bead.

Then ask, in one call of the question tool: accept or change the verdict, and
file or drop each proposed follow-up. Write the board only with what they answered, by the recipes
in *Taking the verdict*: a follow-up they approved is filed at P4, unranked; a declined one is not
filed; a failure asks plan or build and runs

```bash
.cerebro/cerebro/scripts/reopen-failed <id> --sha <full sha> \
  --notes "<your evidence, as the navigator accepted it>" --fault plan   # or: build
```

If they are away, the bead stays pending with the report attached: write `working --phase prepare`,
or `end-pass`, as the verifier says. Keep the server only while the look or a question needs it, and
stop only the process you started.
