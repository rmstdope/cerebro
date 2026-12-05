//! Whether a role is due to be started, and what to say about it.
//!
//! Pure throughout: it reads no file, runs no program and asks no clock, exactly as `ui` does, so
//! its tests are literals. It is a module of its own rather than part of `lifecycle` because that
//! module's contract is "everything this crate *writes*" and this one writes nothing.


use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

use crate::model::{
    AgentKind, Candidate, FleetRow, GhSnapshot, LinkedBead, RolePolicy, RosterEntry, WorkBuckets,
};

#[cfg(test)]
use crate::model::{GhAuthor, GhIssue, GhPull};

/// `cerebro-wake-interval-default`: seconds a role is left alone between two STARTS of it, when
/// nothing more specific is declared.
pub const WAKE_INTERVAL_DEFAULT: i64 = 600;

/// The fewest beads a producer can take that the fleet keeps ready, however small the fleet: the
/// floor under `ux_want`. This is the one copy - the trigger runs once per standby row per
/// five-second tick and may not fork, and the shell no longer owns a buffer rule (cb-uhhm).
pub const UX_BUFFER_FLOOR: usize = 2;

/// The project.conf key that scales the UX buffer (cb-3in). ABSENT means 1 - the rule every
/// consumer had before the key existed. The key is still spelled `planner_buffer_multiple`, the
/// name it had when a planner filled the buffer: renaming it would silently reset every consumer
/// that declares one, so the name is historical and the meaning is "beads per producer".
pub const UX_MULTIPLE_KEY: &str = "planner_buffer_multiple";

/// RAW as a buffer multiple: `Ok(None)` for a project that declares none, `Ok(Some(n))` for a
/// whole number above zero, `Err(raw)` for anything else - zero included, since a zero taken at
/// face value would pin `ux_want` to the floor for ever.
pub fn parse_ux_multiple(raw: &str) -> Result<Option<usize>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match trimmed.parse::<usize>() {
        Ok(n) if n > 0 => Ok(Some(n)),
        _ => Err(trimmed.to_string()),
    }
}

/// `cerebro-parked-labels`: a bead wearing one of these is the navigator's rather than a
/// planner's, and counting it starts a session to find nothing to do.
pub const PARKED_LABELS: [&str; 2] = [crate::labels::HUMAN_LABEL, "triage:declined"];

// The label that parks a bead in front of the verifier (`cerebro--stale-verdict-p`).
use crate::labels::STALE_VERDICT_LABEL;

/// `cerebro-cadence-triggers` (`emacs/cerebro.el:1717`): seconds after which a role on standby is
/// started again whatever else is true, or `None` for a role with no floor.
///
/// Moira and Cypher hourly, because what they watch moves outside this fleet and a floor covers
/// what no timestamp this view reads can show - a RELEASED comment, which follows a git tag rather
/// than an issue or a bead, and a `gh` reader that failed or has never answered. It is a floor and
/// NOT the trigger: both of Moira's conditions answer within a tick. Forge hourly too: its
/// watermark makes a sweep with nothing new in it nearly free, and an hourly floor keeps a day's
/// debt from arriving in one lump.
///
/// The four roles cb-kcs.4.1 armed have no floor, deliberately: their conditions are true whenever
/// there is work, so a floor would only start them with nothing to do.
pub fn cadence(role: &str) -> Option<i64> {
    match role {
        "user-feedback" | "reviewer" | "architect" | "qa" => Some(3600),
        _ => None,
    }
}

/// Seconds after which ROLE's unanswered question ends its pass, or `None` for a question that
/// waits until it is answered (cb-0q1, every role but one).
///
/// `qa` alone (cb-0n1n): the navigator agreed that Sage asks about the requirements and the test
/// architecture at the end of a pass whose findings are already filed, and that "no answer ends
/// the pass; the next pass asks again" - a row stalled on an unanswered question was the rejected
/// alternative. The bound is the role's own cadence, so the countdown that follows is the hour the
/// next pass would have waited anyway. `lifecycle::supervise_action` is what acts on it.
///
/// DECLARED is the project's `role_cadence_<role>` map (`cadence_for`): the bound follows a
/// declared cadence, so it stays the role's own (cb-kmxs).
pub fn question_expiry(role: &str, declared: &BTreeMap<String, u64>) -> Option<i64> {
    match role {
        "qa" => cadence_for(role, declared),
        _ => None,
    }
}

/// The cadence in force for ROLE: what the project declared (`role_cadence_<role>`, read once at
/// startup), else `cadence(role)`.
///
/// Only a role that HAS a built-in cadence takes a declaration. The others start on a condition,
/// and a clock there would start them with nothing to do - the reason they have no floor at all.
/// A declared `0` is a real answer: the role is due as soon as its wake interval allows.
pub fn cadence_for(role: &str, declared: &BTreeMap<String, u64>) -> Option<i64> {
    let built_in = cadence(role)?;
    Some(declared.get(role).map_or(built_in, |seconds| i64::try_from(*seconds).unwrap_or(i64::MAX)))
}

/// Does ROLE's trigger read `gh`? The two GitHub-backed roles; the ` gh?` suffix is theirs alone.
fn reads_gh(role: &str) -> bool {
    matches!(role, "user-feedback" | "reviewer")
}

/// SECONDS as the figure a cadence reason names: `"60m"`, `"24h"`.
///
/// Minutes under a day and hours at or over one (`cerebro--cadence-figure`,
/// `emacs/cerebro.el:1739`), which is what makes an hourly cadence read as "60m since its last
/// pass" rather than "1h": the point of the line is how long the role has been down, and an hour
/// of it is still counted in minutes by anyone reading the fleet.
pub fn cadence_figure(seconds: i64) -> String {
    if seconds < 86_400 {
        format!("{}m", seconds / 60)
    } else {
        format!("{}h", seconds / 3600)
    }
}

/// What ROLE calls the thing it does once per cadence: `"sweep"` for `architect`, `"pass"` for
/// everything else (`cerebro--cadence-noun`, `emacs/cerebro.el:1750`).
pub fn cadence_noun(role: &str) -> &'static str {
    if matches!(role, "architect" | "qa") { "sweep" } else { "pass" }
}

/// LEFT seconds as the BEAD cell of a row counting down, verbatim from
/// `docs/ui/cb-kcs.4.3-cadence-rows.html` section 1:
///
///     → 43m        under an hour
///     → 21h04      an hour or more, as hours and zero-padded minutes
///     → due        the moment has passed and the start has not happened yet
///
/// U+2192, **a space**, then the figure. That space is this view's own and is not
/// `cerebro--countdown`'s (`emacs/cerebro.el:760`), which writes `→43m`: the navigator chose one
/// spacing rule for the whole BEAD column, so this cell sits under `→ buffer<4` and reads as the
/// same kind of thing. The two views deliberately differ here.
///
/// `→ due` rather than `→ 0m` for a deadline already past: between falling due and the next tick
/// acting on it there is a real, visible moment, and counting downwards through zero would show a
/// negative or a lie.
pub fn countdown(left: i64) -> String {
    if left <= 0 {
        return "→ due".to_string();
    }
    let minutes = left / 60;
    if minutes < 60 {
        format!("→ {minutes}m")
    } else {
        format!("→ {}h{:02}", minutes / 60, minutes % 60)
    }
}

/// What the `gh` reader has to say, as a trigger sees it.
///
/// Three answers and not two, because the row says something different for the middle one. It is
/// built by `App::gh_answer` from `Pane<GhSnapshot>`, whose four content states map onto these
/// exactly: `Loading` is `Unanswered`, `Fresh` is `Answered`, and BOTH `Stale` (a value, and a
/// newer failure) and `Unavailable` (a failure and no value) are `Failed`. That mapping is the
/// whole of `cerebro--gh-resolver`'s stamp comparison (`emacs/cerebro.el:5843-5862`) - "the last
/// good answer stands until a newer one replaces it, and it is the ORDER of the two that says
/// whether what the trigger has is current" - said by a type this crate already has.
#[derive(Clone, Debug, PartialEq)]
pub enum GhAnswer {
    Unanswered,
    Failed,
    Answered(GhSnapshot),
}

/// The open issues, and the open non-draft pull requests by an author other than `snapshot.me`,
/// whose `updated_at` is after ENDED_AT. Numbers in the order `gh` listed them, so the reason
/// `trigger` names is the first one `gh` would show the navigator.
///
/// The port of `cerebro--gh-moved` (`emacs/cerebro.el:2209`). Two `None`s, each excluding rather
/// than including:
///
/// - **`ended_at` of `None`** - a role this view has no end for - counts nothing. There is no
///   moment to compare against, and "I cannot tell what has changed" is a reason not to start a
///   session rather than a reason to start one on everything. Read the other way round it started
///   Moira every ten minutes for a day off one open issue (cb-b4m).
/// - **`snapshot.me` of `None`** excludes every pull request. Authorship is the whole of what
///   makes one Cypher's, and one that cannot be shown to be somebody else's must not start him on
///   the navigator's own.
///
/// An item whose `updated_at` is `None` is left out: undateable is not moved.
pub fn gh_moved(
    snapshot: &GhSnapshot,
    ended_at: Option<DateTime<Utc>>,
) -> (Vec<u64>, Vec<u64>) {
    let moved = |at: Option<DateTime<Utc>>| match (at, ended_at) {
        (Some(at), Some(ended)) => at > ended,
        _ => false,
    };
    let issues = snapshot
        .issues
        .iter()
        .filter(|issue| moved(issue.updated_at))
        .map(|issue| issue.number)
        .collect();
    let prs = snapshot
        .prs
        .iter()
        .filter(|pr| {
            let Some(me) = snapshot.me.as_deref() else { return false };
            let author = pr.author.as_ref().and_then(|a| a.login.as_deref());
            !pr.is_draft && author != Some(me) && moved(pr.updated_at)
        })
        .map(|pr| pr.number)
        .collect();
    (issues, prs)
}

/// The entries of LINKED whose `updated_at` is after ENDED_AT, in LINKED's order.
///
/// The port of `cerebro--linked-moved` (`emacs/cerebro.el:2266`). `None` ended_at is nothing
/// moved, for the reason `gh_moved` gives.
pub fn linked_moved<'a>(
    linked: &'a [LinkedBead],
    ended_at: Option<DateTime<Utc>>,
) -> Vec<&'a LinkedBead> {
    let Some(ended) = ended_at else { return Vec::new() };
    linked.iter().filter(|entry| entry.updated_at > ended).collect()
}
/// `cerebro-retry-backoff` (`emacs/cerebro.el`): seconds to wait before starting a role again, by
/// consecutive failed starts.
///
/// **The first entry is 0 on purpose.** A session that died once should come back immediately, and
/// a clock there would cost the fleet a pass every time anything went wrong once. What escalates
/// is the second failure and every one after it.
pub const RETRY_BACKOFF: [i64; 4] = [0, 30, 120, 600];

/// `cerebro-give-up-after`: consecutive starts that produced no pass before the view stops
/// retrying a name.
pub const GIVE_UP_AFTER: u32 = 5;

/// `cerebro-wake-intervals`, keyed by ROLE.
///
/// A name-keyed override exists in elisp and is deliberately not ported: no consumer uses one,
/// and a table with one column is clearer than a two-level lookup nothing exercises. The UX
/// agents and the builders are at 0 on purpose - a short buffer is the fleet already idle, and a
/// clock there costs ten minutes on every trigger a pass CAN clear.
pub fn wake_interval(role: &str) -> i64 {
    match role {
        "verifier" => 300,
        "producer" | "ux" => 0,
        _ => WAKE_INTERVAL_DEFAULT,
    }
}

/// `cerebro-role-start-spacing`, the fallback for a role the project declares nothing about.
pub fn default_spacing(role: &str) -> Option<u64> {
    match role {
        "producer" | "ux" => Some(30),
        _ => None,
    }
}

/// What every role's condition is judged against. The port of `cerebro--trigger-context`, less
/// the `gh` resolver and `linked` ledger, which are cb-kcs.4.3's.
///
/// Built from a `WorkBuckets` this view actually has. **There is no "the board has not answered"
/// value**: Emacs sets `planned` to `most-positive-fixnum` so that no rule can fire, and refusing
/// to build a `TriggerFacts` at all says the same thing without a sentinel.
#[derive(Clone, Debug, PartialEq)]
pub struct TriggerFacts {
    /// Ids of the planning roles' candidates at priority 0 - across every list in
    /// `planning_candidates`, roles in map order, first sighting kept (cb-10d.2.2). On the
    /// evaluation line; the P0 arm itself reads the role's own first candidate.
    pub p0_unplanned: Vec<String>,
    /// Each planning role's candidates as the work reader listed them, in the scripts' order,
    /// minus every id in `spoken_for`. A role the reader was not asked about is absent. What the
    /// view hands a planning session (`bead_for`) and what its condition reads are this one list,
    /// so a session is never started for a bead it cannot be given (cb-10d.2.2).
    pub planning_candidates: BTreeMap<String, Vec<Candidate>>,
    /// How many features the next producer could be handed - the `ux` role's own buffer. It is
    /// the count of `assignable`'s non-bug entries, which is `scripts/assignable-beads`' answer
    /// minus what is spoken for: ranked, unblocked, `ux:agreed` or `ux:none`, the second look
    /// excluded, planned rework included. A bug never passed through UX, so it fills no part of
    /// UX's buffer (cb-ua6d.3). Counting the Ready-to-produce bucket instead let a backlog of unranked
    /// `ux:none` beads read as a full buffer while no producer could be started (cb-f43t.2).
    pub ux_agreed: usize,
    /// How many planned, unclaimed, unparked beads there are.
    pub planned: usize,
    /// The beads the next producer start may be handed, bugs and features alike:
    /// `WorkBuckets::assignable` minus every bead already spoken for (`spoken_for`), in the
    /// script's order. `take` removes one handed out earlier in the same tick.
    pub assignable: Vec<Candidate>,
    /// The unplanned, unparked beads at priority 4, sorted by id (`unranked`).
    pub unranked: Vec<Candidate>,
    /// Beads merged and not yet verified.
    pub merged_unverified: usize,
    /// Beads in any OPEN bucket - paused included - carrying `verdict:stale`. Paused included
    /// because a bead can carry `verdict:stale` and `human` at once, and a stale verdict does not
    /// stop being one because the navigator was asked something about the bead.
    pub stale_verdicts: usize,
    /// Open beads the second-look script says are reachable by no standby role and need Psylocke.
    pub second_look: usize,
    /// Implementers on the roster that have not been told to finish. State is deliberately not
    /// read: a builder between beads has no session (cb-1or.1), so `standby`, `dead`, `idle` and
    /// `working` all count.
    pub implementers: usize,
    /// The buffer multiple this project declares (`UX_MULTIPLE_KEY`), 1 when it declares
    /// none. Read once at startup, never per tick.
    pub ux_multiple: usize,
    /// What the `gh` reader has to say this tick, for the whole fleet. Per-role filtering happens
    /// in `trigger`, because "what moved" is measured against the role's own last pass - which is
    /// why `M-x cerebro` has to pass a closure here (`emacs/cerebro.el:5955`) and this does not.
    pub gh: GhAnswer,
    /// The linked beads as the work reader last saw them (`WorkBuckets::linked`). Filtered per
    /// role by `linked_moved`, for the same reason.
    pub linked: Vec<LinkedBead>,
    /// The project's `role_cadence_<role>` declarations, read once at startup like `ux_multiple`
    /// and set by the edge with `with_cadences`; empty means every cadence role keeps its hour.
    /// Read through `cadence_for`, never directly.
    pub cadences: BTreeMap<String, u64>,
    /// `WorkBuckets::family_lock` (cb-lsbk.6): `take` removes a taken bead's siblings from the
    /// planning lists too, as `stage-candidates ux` will once the hold is on the board.
    pub family_lock: bool,
}

fn parked(labels: &[String]) -> bool {
    labels.iter().any(|l| PARKED_LABELS.contains(&l.as_str()))
}

fn stale(labels: &[String]) -> bool {
    labels.iter().any(|l| l == STALE_VERDICT_LABEL)
}

/// The unplanned, unparked beads at priority 4, sorted by id.
///
/// Sorted so the same set in a different bucket order is the same set
/// (`cerebro--trigger-context`'s own note). Extracted from `TriggerFacts::derive` in cb-kcs.5.2
/// because the triage path needs exactly this set from exactly these buckets and nothing else -
/// and a second copy of the rule is a set the two could disagree about. Since cb-lz5.1 it reads
/// BOTH open unplanned buckets: a P4 carrying `ux:agreed` is still a bead nobody has ranked.
fn unranked(buckets: &WorkBuckets) -> Vec<Candidate> {
    let mut beads: Vec<Candidate> = buckets
        .unplanned
        .iter()
        .chain(buckets.ux_agreed.iter())
        .filter(|bead| !parked(&bead.labels) && bead.priority == Some(4))
        .map(|bead| Candidate { updated_at: bead.updated_at, ..Candidate::new(bead.id.clone(), bead.priority) })
        .collect();
    beads.sort_by(|a, b| a.id.cmp(&b.id));
    beads
}

/// The ids of `unranked`, which is all the triage path says and compares.
pub fn unranked_ids(buckets: &WorkBuckets) -> Vec<String> {
    unranked(buckets).into_iter().map(|bead| bead.id).collect()
}

impl TriggerFacts {
    /// Derive them. `flagged` answers "is this name's stop flag set" and is the only impure thing
    /// the caller supplies; everything else is the snapshot.
    ///
    /// `bd`'s own `paused` bucket already holds `human` but NOT `triage:declined`, so both parked
    /// labels are filtered here rather than assumed handled by the partition.
    pub fn derive(
        buckets: &WorkBuckets,
        roster: &[RosterEntry],
        spoken_for: &std::collections::BTreeSet<String>,
        flagged: impl Fn(&str) -> bool,
        gh: GhAnswer,
        ux_multiple: usize,
    ) -> Self {
        let free = |list: &[Candidate]| -> Vec<Candidate> {
            list.iter().filter(|c| !spoken_for.contains(&c.id)).cloned().collect()
        };
        let assignable = free(&buckets.assignable);
        let planned: Vec<_> = buckets
            .planned
            .iter()
            .filter(|bead| !parked(&bead.labels))
            .collect();
        // Not `paused`: `second-look-beads` skips `human`, so a parked stale bead is not on the
        // list this count starts her for (cb-0elv.3).
        let stale_verdicts = [
            &buckets.claimed,
            &buckets.planned,
            &buckets.being_planned,
            &buckets.ux_agreed,
            &buckets.unplanned,
            &buckets.second_look_beads,
        ]
        .into_iter()
        .flatten()
        .filter(|bead| stale(&bead.labels))
        .count();

        let planning_candidates: BTreeMap<String, Vec<Candidate>> = buckets
            .candidates
            .iter()
            .map(|(role, list)| (role.clone(), free(list)))
            .collect();
        let mut p0_unplanned: Vec<String> = Vec::new();
        for candidate in planning_candidates.values().flatten() {
            if candidate.priority == Some(0) && !p0_unplanned.contains(&candidate.id) {
                p0_unplanned.push(candidate.id.clone());
            }
        }
        Self {
            p0_unplanned,
            planning_candidates,
            planned: planned.len(),
            ux_agreed: assignable.iter().filter(|c| !c.bug).count(),
            assignable,
            unranked: unranked(buckets),
            merged_unverified: buckets.merged.len(),
            stale_verdicts,
            second_look: buckets.second_look.len(),
            implementers: roster
                .iter()
                .filter(|entry| entry.kind == AgentKind::Implementer && !flagged(&entry.name))
                .count(),
            ux_multiple,
            gh,
            linked: buckets.linked.clone(),
            cadences: BTreeMap::new(),
            family_lock: buckets.family_lock,
        }
    }

    /// These facts with the project's declared cadences (`cadence_for`).
    pub fn with_cadences(mut self, cadences: BTreeMap<String, u64>) -> Self {
        self.cadences = cadences;
        self
    }

    /// How many beads a producer could take the fleet wants ready: `ux_multiple` per producer,
    /// never fewer than `UX_BUFFER_FLOOR`.
    pub fn ux_want(&self) -> usize {
        // Saturating, so an absurd declaration cannot wrap to a number BELOW the floor - which
        // would silently pin the buffer - where elisp would have grown a bignum.
        self.implementers.saturating_mul(self.ux_multiple).max(UX_BUFFER_FLOOR)
    }
}

/// What is this row's rather than the fleet's. The port of `cerebro--agent-context`, less its
/// `gh` and `linked-moved`.
#[derive(Clone, Copy, Debug)]
pub struct AgentFacts<'a> {
    pub role: &'a str,
    /// When this name's last session ended: the moment the view ended it, or failing that the
    /// last successful fleet read that saw it up. `None` for a name never seen at all.
    pub ended_at: Option<DateTime<Utc>>,
    /// When this view last launched it. `None` if it never has.
    pub started_at: Option<DateTime<Utc>>,
    /// What this role's own last start was triggered by.
    pub last_fingerprint: Option<&'a Fingerprint>,
}

/// The work a pass found: each bead in its role's queue, with its revision.
///
/// ONE rule for every guarded role (cb-nlya): the work changed if a bead came, went, or was
/// written to by anything but the pass itself (`still_holds`). Not a per-role pick of facts - that was fixed five times by adding the field it had
/// left out, and one of those fields was later dropped again (d0102cf, 8226b9b). Order and counts
/// are deliberately absent: whatever moves them writes a bead or changes the set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    work: BTreeMap<String, Option<DateTime<Utc>>>,
    handed: Option<String>,
}

impl Fingerprint {
    /// The print of a pass handed BEAD, or of one handed none.
    pub fn handed(self, bead: Option<&str>) -> Self {
        Self { handed: bead.map(str::to_string), ..self }
    }

    /// Is NOW still the work this pass found, the pass having ENDED then? The same beads, each at
    /// the revision found, or at a later one the pass may have written itself: dated no later than
    /// the end, on the bead it was handed - the claim it was started with, a give-back of it
    /// untouched. A pass handed no bead (Cerebro's) walks its whole queue, so for it that is any
    /// bead. Everything else is news: a bead returned afterwards, and one somebody else ranked or
    /// returned while the pass ran.
    fn still_holds(&self, now: &Fingerprint, ended: DateTime<Utc>) -> bool {
        self.work.len() == now.work.len()
            && now.work.iter().all(|(id, revision)| {
                let may_be_its_own = self.handed.as_ref().is_none_or(|handed| handed == id);
                self.work.get(id).is_some_and(|found| {
                    found == revision || (may_be_its_own && revision.is_some_and(|at| at <= ended))
                })
            })
    }
}

/// The queue ROLE's guard watches, and the one place that names it.
///
/// `None` for a role with no guard, and that is load-bearing rather than incidental. cb-kcs.4.3's
/// roles start on a clock, and what they watch moves outside this fleet, so the fleet looking
/// unchanged is evidence of nothing about them and they must never be held here. The verifier has
/// none for a different reason: unchanged work is not evidence that it cannot be done. A pass ends
/// with beads unverified because the sitting ended or the navigator said "later", and either way
/// those beads are reason enough to start again. Its wake interval, not this guard, is what keeps
/// it from starting too often.
fn queue<'a>(role: &str, facts: &'a TriggerFacts) -> Option<&'a [Candidate]> {
    match role {
        "producer" => Some(&facts.assignable),
        "orchestrator" => Some(&facts.unranked),
        "ux" => Some(facts.planning_candidates.get(role).map_or(&[], Vec::as_slice)),
        _ => None,
    }
}

pub fn fingerprint(role: &str, facts: &TriggerFacts) -> Option<Fingerprint> {
    let queue = queue(role, facts)?;
    let work = queue.iter().map(|c| (c.id.clone(), c.updated_at)).collect();
    Some(Fingerprint { work, handed: None })
}

/// Why this role should start now - the sentence the header notice carries after the em dash -
/// or `None`. The port of `cerebro--trigger` for the four board-backed roles.
pub fn trigger(
    facts: &TriggerFacts,
    agent: AgentFacts<'_>,
    now: DateTime<Utc>,
) -> Option<String> {
    // The floor, first and for every role. A role this view has never started has none to clear.
    if let Some(started) = agent.started_at {
        if (now - started).num_seconds() < wake_interval(agent.role) {
            return None;
        }
    }
    if let Some(reason) = condition(facts, &agent) {
        if !unchanged(facts, &agent) {
            return Some(reason);
        }
    }
    // The cadence floor is the `else` of the whole guarded expression above
    // (`emacs/cerebro.el:2192-2195`), and its placement is load-bearing twice over. It is
    // OUTSIDE `unchanged`: a clock is not evidence about the fleet, and holding it because
    // nothing on the board changed would disable the floor entirely. It is INSIDE the wake
    // interval, copied rather than reasoned about, because a role a consumer gives a longer wake
    // interval than its cadence must obey the longer one. And it needs an `ended_at`: a role this
    // view has no end for never starts on its floor, which `StartLedger::note_armed` makes a
    // corner rather than the normal case.
    if let (Some(cadence), Some(ended)) = (cadence_for(agent.role, &facts.cadences), agent.ended_at) {
        if (now - ended).num_seconds() >= cadence {
            return Some(format!(
                "{} since its last {}",
                cadence_figure(cadence),
                cadence_noun(agent.role)
            ));
        }
    }
    None
}

/// The role's own condition, first arm true winning.
fn condition(facts: &TriggerFacts, agent: &AgentFacts<'_>) -> Option<String> {
    match agent.role {
        // The one planning role's shape (cb-10d.2.2): nothing to hand is no reason to start, a
        // P0 first in the queue is reason whatever the buffer says, and otherwise a short buffer
        // is. The pick and the condition read the same list, so a blocked or unranked bead never
        // starts a session with nothing to take.
        "ux" => {
            let pick = bead_for(facts, agent.role)?;
            if first_candidate(facts.planning_candidates.get(agent.role)?)?.priority == Some(0) {
                return Some(format!("P0 {pick} unplanned"));
            }
            let want = facts.ux_want();
            (facts.ux_agreed < want).then(|| format!("UX {} of {want}", facts.ux_agreed))
        }
        // Stale first: a stale verdict is a bead the fleet cannot act on until she looks again.
        "verifier" => {
            if facts.stale_verdicts > 0 {
                let n = facts.stale_verdicts;
                return Some(format!(
                    "{n} stale verdict{}",
                    if n == 1 { "" } else { "s" }
                ));
            }
            if facts.second_look > 0 {
                let n = facts.second_look;
                return Some(format!(
                    "{n} need{} second look",
                    if n == 1 { "s" } else { "" }
                ));
            }
            (facts.merged_unverified > 0)
                .then(|| format!("{} merged, unverified", facts.merged_unverified))
        }
        "producer" => (!facts.assignable.is_empty())
            .then(|| format!("{} buildable, unclaimed", facts.assignable.len())),
        "orchestrator" => (!facts.unranked.is_empty())
            .then(|| format!("{} unranked", facts.unranked.len())),
        // First true wins, and the order is who is waiting: an issue is a person, a linked bead
        // is the fleet's own bookkeeping.
        "user-feedback" => {
            if let GhAnswer::Answered(snapshot) = &facts.gh {
                if let Some(number) = gh_moved(snapshot, agent.ended_at).0.first() {
                    return Some(format!("issue #{number} moved"));
                }
            }
            linked_moved(&facts.linked, agent.ended_at)
                .first()
                .map(|entry| format!("bead {} moved (issue #{})", entry.id, entry.issue))
        }
        "reviewer" => {
            let GhAnswer::Answered(snapshot) = &facts.gh else { return None };
            gh_moved(snapshot, agent.ended_at)
                .1
                .first()
                .map(|number| format!("PR #{number} moved"))
        }
        // `architect` has no condition at all: the cadence floor in `trigger` is its whole
        // trigger.
        _ => None,
    }
}

/// The unchanged-work guard (`cerebro--unless-unchanged`): a pass that RAN and changed nothing
/// the role reads holds the next start.
///
/// The `ended_at > started_at` clause is what makes it hold a pass that ran and never a launch
/// that never became one. The fingerprint is recorded when a launch is *attempted*, so without it
/// a launch that died silently would buy this guard's silence for nothing.
///
/// The record is the queue as the pass FOUND it, the bead it was handed included (cb-r9ac). A
/// pass that closes that bead therefore reads as changed, and one that gives it back untouched
/// as unchanged (`Fingerprint::still_holds`); a record taken after the hand-off cannot tell the two apart and held the only
/// builder while three candidates waited.
fn unchanged(facts: &TriggerFacts, agent: &AgentFacts<'_>) -> bool {
    let (Some(last), Some(now_print)) = (agent.last_fingerprint, fingerprint(agent.role, facts))
    else {
        return false;
    };
    let (Some(started), Some(ended)) = (agent.started_at, agent.ended_at) else {
        return false;
    };
    ended > started && last.still_holds(&now_print, ended)
}

/// Whether ROLE's condition WAS true and the unchanged-work guard is what dropped it.
///
/// The one thing cb-kcs.4.4's evaluation line cannot see from outside: `trigger` answers `None`
/// for a condition that was false and for one the guard held, and those are two different answers
/// to "why did nothing happen". Both halves are this module's own private rules, which is why the
/// question is answered here rather than reconstructed by the caller.
pub fn held_by_unchanged_work(facts: &TriggerFacts, agent: AgentFacts<'_>) -> bool {
    condition(facts, &agent).is_some() && unchanged(facts, &agent)
}

/// The gold header notice for a start the view decided on: `Started Beast — buffer 2 of 4.`
///
/// An em dash (U+2014) with a space either side, and a full stop. The reason is the trigger's own
/// phrase, unchanged, so the two views say one thing and cb-kcs.4.4 logs the same string.
pub fn start_notice(name: &str, reason: &str) -> String {
    format!("Started {name} — {reason}.")
}

/// Did the start at STARTED produce no pass by ENDED? The port of `cerebro--start-failed-p`.
///
/// A pass that ran leaves an end LATER than its start; a launch that never became a session leaves
/// the previous pass's end, or nothing. `None` for STARTED is `false`: a name this view has never
/// started has not failed to start it.
pub fn start_failed(started: Option<DateTime<Utc>>, ended: Option<DateTime<Utc>>) -> bool {
    let Some(started) = started else { return false };
    !matches!(ended, Some(ended) if ended > started)
}

/// Seconds to wait after FAILURES consecutive failed starts (`cerebro--retry-delay`). The indexing
/// is exact and easy to get wrong:
///
///     failures 0 or 1  -> RETRY_BACKOFF[0]     = 0    (comes straight back)
///     failures 2       -> RETRY_BACKOFF[1]     = 30
///     failures 3       -> RETRY_BACKOFF[2]     = 120
///     failures >= 4    -> RETRY_BACKOFF[last]  = 600
///
/// i.e. `RETRY_BACKOFF[failures - 1]`, the first entry at or below 1 and the last at or above its
/// length - a ceiling, so a launch refused all morning is retried at a steady interval rather than
/// at an ever-growing one nobody would see end. **`failures` is the count BEFORE the start being
/// decided**, everywhere in this module.
pub fn retry_delay(failures: u32) -> i64 {
    let index = (failures.max(1) as usize - 1).min(RETRY_BACKOFF.len() - 1);
    RETRY_BACKOFF[index]
}

/// Seconds until a start after FAILURES failed starts is due at NOW, measured from STARTED - the
/// failed start itself, so the wait a row counts down and the wait `start_due` enforces are one
/// calculation (`cerebro--retry-wait`). Never negative; 0 for a `None` STARTED, which is a name
/// this view has never started and so has nothing to wait out.
pub fn retry_wait(failures: u32, started: Option<DateTime<Utc>>, now: DateTime<Utc>) -> i64 {
    let Some(started) = started else { return 0 };
    (retry_delay(failures) - (now - started).num_seconds()).max(0)
}

/// SECONDS as the figure a retry row names: `45s`, `2m` (`cerebro--retry-figure`). Below a minute,
/// whole seconds rounded up; at a minute and above, whole minutes rounded up - so a row never
/// names a smaller figure than the wait actually left. `1m` shown with 61 seconds to go would come
/// due a minute after it said it would.
pub fn retry_figure(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m", (seconds + 59) / 60)
    }
}

/// Would the start being decided be one failed start too many (`cerebro--give-up-p`)? FAILED is
/// whether the LAST start produced no pass, FAILURES the count behind it - so the start under
/// consideration would be number `failures + 1`.
pub fn give_up(failed: bool, failures: u32) -> bool {
    failed && failures + 1 >= GIVE_UP_AFTER
}

/// The BEAD cell of a row that is backing off:
///
///     ↻ retry in 30s, 2 failed
///
/// U+21BB, a space, `retry in `, `retry_figure(left)`, then `, {failures} failed`. The count clause
/// is dropped when FAILURES is 0, which cannot happen while `left > 0` under `retry_delay` but is
/// the shape `cerebro--for-column` has and costs one branch. No plural: the noun is not there to
/// need one.
pub fn retry_label(failures: u32, left: i64) -> String {
    let figure = retry_figure(left);
    match failures {
        0 => format!("\u{21bb} retry in {figure}"),
        n => format!("\u{21bb} retry in {figure}, {n} failed"),
    }
}

/// The BEAD cell of any standby row: the countdown if one is running, else the role's own
/// condition.
///
/// **The countdown comes first for every kind, whether or not the role's trigger is currently
/// true** (the navigator's choice, round 2): a planner backing off in front of a full buffer reads
/// `↻ retry in 2m, 3 failed` and not `→ buffer<4`. While a backoff is running the row says so, and
/// a failure is never invisible. The accepted cost is a countdown that reaches zero and visibly
/// does nothing, because nothing was due anyway.
///
/// LEFT is `retry_wait(...)`. At `left <= 0` this is exactly `standby_label`.
pub fn standby_cell(
    role: &str,
    facts: &TriggerFacts,
    agent: AgentFacts<'_>,
    now: DateTime<Utc>,
    failures: u32,
    left: i64,
) -> Option<String> {
    // A role with no cell of its own gets no countdown either: it is not armed at all, and a cell
    // in a vocabulary its row never speaks would be this view inventing one. Since cb-kcs.4.3
    // that is no role the roster can arm - every one of them has a cell - but the `None` is what
    // says so rather than a comment claiming it.
    let label = standby_label(role, facts, agent, now)?;
    Some(if left > 0 { retry_label(failures, left) } else { label })
}

/// The gold header notice when the view stops retrying a name:
///
///     Xavier: 5 starts produced no pass; the view has stopped trying.
///
/// TOTAL is `failures + 1`, the start that was not made. Beside `start_notice` so the loop cannot
/// spell either sentence twice.
pub fn give_up_notice(name: &str, total: u32) -> String {
    format!("{name}: {total} starts produced no pass; the view has stopped trying.")
}

/// The BEAD column of a standby row: what the agent is waiting for. The vocabulary is closed.
///
/// The arrow is U+2192. The `ux` role names the pile it fills and how full it is (cb-m0c) -
/// `→ agreed n/want`, longer than `BEAD_FLOOR` at a realistic fleet, which `ui::natural_bead`
/// sizes the column from. It says how full the pile is on purpose: a sleeping row with work
/// piling up must not look like one with nothing to do. A full pile still gets a note here -
/// `condition` is what answers `None`.
///
///     user-feedback | reviewer | architect | qa
///         -> `countdown(ended_at + cadence - now)`, or `→ hourly` when there is no `ended_at`
///            to count from, plus ` gh?` for the two GitHub-backed roles when `facts.gh` is
///            `GhAnswer::Failed`.
///
/// `→ hourly` is the fallback rather than an empty cell - `M-x cerebro` draws nothing there
/// (`cerebro--countdown`'s nil arm), and the navigator rejected that: a standby row with a blank
/// cell says nothing at all about why it is asleep. It names the floor instead of counting it.
///
/// ` gh?` in the cell's own blue, not red: nothing is broken - both roles still run hourly - so it
/// is part of what the row is waiting for rather than a fault, and red is already this view's
/// colour for a refused launch's verdict. It is absent for `GhAnswer::Unanswered`: a reader that
/// has not answered YET is not a reader that failed. `architect` and `qa` never carry it - their triggers
/// read no `gh` at all.
pub fn standby_label(
    role: &str,
    facts: &TriggerFacts,
    agent: AgentFacts<'_>,
    now: DateTime<Utc>,
) -> Option<String> {
    match role {
        "ux" => Some(format!("→ agreed {}/{}", facts.ux_agreed, facts.ux_want())),
        "producer" => Some("→ build or bug".to_string()),
        "verifier" => Some("→ merged".to_string()),
        "orchestrator" => Some("→ unranked".to_string()),
        _ => {
            let cadence = cadence_for(role, &facts.cadences)?;
            let cell = match agent.ended_at {
                Some(ended) => countdown(cadence - (now - ended).num_seconds()),
                None if cadence == 3600 => "→ hourly".to_string(),
                None => format!("→ every {}", cadence_figure(cadence)),
            };
            let blind = reads_gh(role) && facts.gh == GhAnswer::Failed;
            Some(if blind { format!("{cell} gh?") } else { cell })
        }
    }
}

/// The bead the next producer start is given: the first assignable one, or `None`.
pub fn next_bead(facts: &TriggerFacts) -> Option<&str> {
    facts.assignable.first().map(|c| c.id.as_str())
}

/// Whether ROLE is started with a bead the view picked: builders and the planning roles.
pub fn hands_a_bead(role: &str) -> bool {
    let policy = RolePolicy::for_role(role);
    policy.is_builder() || policy.is_planning()
}

/// The first candidate a planning role may be given: not P4 and not unranked (`priority` `None`)
/// - a P4 is a bead nobody has ranked, which is Cerebro's to rank and not a planner's to plan.
pub fn first_candidate(candidates: &[Candidate]) -> Option<&Candidate> {
    candidates.iter().find(|c| !matches!(c.priority, Some(4) | None))
}

/// The bead the next start of ROLE is given: a producer's first assignable bead, a planning
/// role's `first_candidate`, and `None` for any other role.
pub fn bead_for<'a>(facts: &'a TriggerFacts, role: &str) -> Option<&'a str> {
    if RolePolicy::for_role(role) == RolePolicy::Producer {
        return next_bead(facts);
    }
    first_candidate(facts.planning_candidates.get(role)?).map(|c| c.id.as_str())
}

impl TriggerFacts {
    /// Remove ID from `assignable` and from every planning role's candidates: a bead handed
    /// out earlier in THIS tick is not handed again, to any role. Under `family_lock` its
    /// siblings (the same id before the last dot) leave the planning lists too (cb-lsbk.6). A
    /// producer's bead does the same, which costs its UX siblings one tick; `take` stays role-free.
    pub fn take(&mut self, id: &str) {
        self.assignable.retain(|candidate| candidate.id != id);
        let family = id.rsplit_once('.').map(|(parent, _)| parent).filter(|_| self.family_lock);
        let sibling = |other: &str| {
            family.is_some() && other.rsplit_once('.').map(|(parent, _)| parent) == family
        };
        for list in self.planning_candidates.values_mut() {
            list.retain(|candidate| candidate.id != id && !sibling(&candidate.id));
        }
    }
}

/// Every bead a row's state file names, every bead in HANDED, and every bead a give-back is still
/// carrying (RELEASING) - the ids no start may be given. Releasing counts because a bead handed
/// straight back to the same name while its release runs would be unclaimed under a live session.
pub fn spoken_for(
    rows: &[FleetRow],
    handed: &BTreeMap<String, String>,
    releasing: &BTreeMap<String, crate::model::Releasing>,
) -> std::collections::BTreeSet<String> {
    rows.iter()
        .filter_map(|row| row.bead.clone())
        .chain(handed.values().cloned())
        .chain(releasing.values().map(|entry| entry.bead.clone()))
        .collect()
}

/// The other holders of ROLE, excluding NAME itself - who a start could race with
/// (`cerebro--role-peers`). A role with one holder has none, which is what makes this answer "no"
/// for every role but the UX agents and the builders without naming any of them. Producers have
/// no exemption: two started in one tick race each other's launch preflight (R13, cb-gkhx).
pub fn role_peers<'a>(name: &str, role: &str, roster: &'a [RosterEntry]) -> Vec<&'a str> {
    roster
        .iter()
        .filter(|entry| entry.role == role && entry.name != name)
        .map(|entry| entry.name.as_str())
        .collect()
}

/// Has a PEER of this role been started within SPACING seconds of NOW?
///
/// **Strictly less than**, so a peer started exactly `spacing` seconds ago is not too soon; and a
/// spacing of 0 is therefore "never space this role", which falls out of the comparison rather
/// than being special-cased. `None` spacing is no spacing at all.
pub fn role_start_too_soon(
    peers: &[&str],
    started_at: &BTreeMap<String, DateTime<Utc>>,
    spacing: Option<u64>,
    now: DateTime<Utc>,
) -> bool {
    let Some(spacing) = spacing else { return false };
    peers.iter().any(|peer| {
        started_at
            .get(*peer)
            .is_some_and(|started| (now - *started).num_seconds() < spacing as i64)
    })
}

/// The spacing in force for ROLE: what the project declared, else `default_spacing(role)`.
///
/// The project wins outright - a number in one navigator's init must not decide whether every
/// clone of a project races (cb-3m0). A declared `0` is a real answer and must not fall through
/// to the default, which is why this is `or_else` over `Option` rather than `unwrap_or` on a 0.
pub fn spacing_for(role: &str, declared: &BTreeMap<String, u64>) -> Option<u64> {
    declared
        .get(role)
        .copied()
        .or_else(|| default_spacing(role))
}

/// RAW as a spacing: `Ok(Some(n))` for a whole number of seconds, `Ok(None)` for an absent or
/// empty declaration, `Err(raw)` for anything else - a negative number, `4.5`, `30s`. Three
/// answers, not two: "declared nothing" and "declared nonsense" get different treatment.
pub fn parse_spacing(raw: &str) -> Result<Option<u64>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed
        .parse::<u64>()
        .map(Some)
        .map_err(|_| trimmed.to_string())
}

/// Everything one standby row's start decision reads that is not the fleet's facts. The edge
/// gathers it - the stop flag is a file, the rest is the ledger, the roster and the spacing map -
/// and `start_decision` composes it.
#[derive(Clone, Copy, Debug)]
pub struct StartInputs<'a> {
    pub agent: AgentFacts<'a>,
    /// The name's stop flag is set: `f` means never start it, whatever its trigger says.
    pub flagged: bool,
    /// Consecutive failed starts, counted BEFORE the start being decided (`StartLedger::failures`).
    pub failures: u32,
    /// The other holders of the role (`role_peers`), whom a start could race.
    pub peers: &'a [&'a str],
    /// When this view last started each name (`StartLedger::started_at_map`), as it stands NOW:
    /// a start earlier in this very pass is already in it.
    pub started_at: &'a BTreeMap<String, DateTime<Utc>>,
    /// The spacing in force for the role (`spacing_for`).
    pub spacing: Option<u64>,
}

/// What each guard said about one row - the evaluation line's fields. Every guard is consulted
/// before anything is decided, because a row that started nothing has to say which guard was the
/// reason. Each is asked only when the ones before it let the row through: `role_start_too_soon`
/// reads a map a start writes into, so asking it of a row that was never going to start would be
/// a different question.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartGuards {
    /// The trigger's reason, `None` when it is false.
    pub reason: Option<String>,
    /// The condition was true and the unchanged-work guard dropped it.
    pub held_by_guard: bool,
    pub spaced_out: bool,
    pub backed_off: bool,
    pub flagged: bool,
}

/// What the edge is to do about one standby row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartAction {
    /// Nothing: no trigger, a guard held it, or a bead role with nothing to hand.
    Hold,
    /// Stop retrying: this would be failed start number TOTAL (`failures + 1`).
    GiveUp { total: u32 },
    /// Launch it. FAILURES is what the ledger is set to before the launch - `failures + 1` after
    /// a start that produced no pass, else 0. FINGERPRINT is what the next start is measured
    /// against: the queue as this pass FOUND it, the handed bead included (cb-r9ac), so it is
    /// computed here, from the facts before the edge's `take`, and recorded by `note_started` as
    /// it stands.
    Start {
        reason: String,
        bead: Option<String>,
        failures: u32,
        fingerprint: Option<Fingerprint>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartDecision {
    pub guards: StartGuards,
    pub action: StartAction,
}

/// Whether, and how, one standby row starts at NOW: the guard composition and the start's
/// bookkeeping that `start_due` used to decide inline, as a value the edge carries out.
pub fn start_decision(
    facts: &TriggerFacts,
    inputs: StartInputs<'_>,
    now: DateTime<Utc>,
) -> StartDecision {
    let StartInputs { agent, flagged, failures, peers, started_at, spacing } = inputs;
    let reason = trigger(facts, agent, now);
    let held_by_guard = reason.is_none() && held_by_unchanged_work(facts, agent);
    let due = !flagged && reason.is_some();
    let spaced_out = due && role_start_too_soon(peers, started_at, spacing, now);
    let started = agent.started_at;
    let failed = start_failed(started, agent.ended_at);
    // Backed off BEFORE the give-up, so a name at four failures counts its ten minutes down and
    // gives up when the wait expires rather than when the fourth failure lands.
    let backed_off = due && !spaced_out && failed && retry_wait(failures, started, now) > 0;
    let guards = StartGuards { reason: reason.clone(), held_by_guard, spaced_out, backed_off, flagged };

    let action = match reason {
        Some(reason) if due && !spaced_out && !backed_off => {
            if give_up(failed, failures) {
                StartAction::GiveUp { total: failures + 1 }
            } else {
                let bead = if hands_a_bead(agent.role) {
                    bead_for(facts, agent.role).map(str::to_string)
                } else {
                    None
                };
                if hands_a_bead(agent.role) && bead.is_none() {
                    // Unreachable while each such condition requires a bead; harmless if not.
                    StartAction::Hold
                } else {
                    let fingerprint =
                        fingerprint(agent.role, facts).map(|print| print.handed(bead.as_deref()));
                    StartAction::Start {
                        reason,
                        bead,
                        failures: if failed { failures + 1 } else { 0 },
                        fingerprint,
                    }
                }
            }
        }
        _ => StartAction::Hold,
    };
    StartDecision { guards, action }
}

/// What this view has started and ended, per name. The port of `cerebro--started-at`,
/// `cerebro--start-fingerprints`, and the `ended-at` half of `cerebro--parked`/`cerebro--seen-up`.
/// Wall-clock throughout, because everything it is compared against already is.
#[derive(Debug, Default)]
pub struct StartLedger {
    started_at: BTreeMap<String, DateTime<Utc>>,
    parked_at: BTreeMap<String, DateTime<Utc>>,
    seen_up_at: BTreeMap<String, DateTime<Utc>>,
    fingerprints: BTreeMap<String, Fingerprint>,
    failures: BTreeMap<String, u32>,
    /// A bead this view gave back from NAME whose give-back is not yet seen on the board
    /// (cb-4yj4). See `settle_given_back`.
    given_back: BTreeMap<String, String>,
}

impl StartLedger {
    /// Record a launch: the moment, and what it was triggered by (`None` for a start the
    /// navigator made by hand, which is never compared against anything).
    pub fn note_started(&mut self, name: &str, at: DateTime<Utc>, fingerprint: Option<Fingerprint>) {
        self.started_at.insert(name.to_string(), at);
        self.given_back.remove(name);
        match fingerprint {
            Some(print) => {
                self.fingerprints.insert(name.to_string(), print);
            }
            None => {
                self.fingerprints.remove(name);
            }
        }
    }

    /// Forget the failures behind NAME once a pass has actually run.
    ///
    /// An end later than the start it followed is a start that produced a pass. A name this
    /// view never started is left alone: `start_failed` answers `false` for it, but there is no
    /// start here for a pass to have survived. Without this the count is only
    /// rewritten at the NEXT start decision, so a standby row's `failed_starts` stands in
    /// `evaluations.jsonl` for as long as the row stays asleep - hours, saying a name is backing
    /// off when it is not.
    fn clear_failures_if_a_pass_ran(&mut self, name: &str, at: DateTime<Utc>) {
        if self.started_at.get(name).is_some_and(|started| at > *started) {
            self.failures.remove(name);
        }
    }

    /// Record that the view ended NAME's pass - the authoritative `ended_at`.
    pub fn note_ended(&mut self, name: &str, at: DateTime<Utc>) {
        self.parked_at.insert(name.to_string(), at);
        self.clear_failures_if_a_pass_ran(name, at);
    }

    /// Record that a successful fleet read saw NAME up. The FALLBACK `ended_at`, and it is
    /// needed: a session that simply died, or one this process never ended, has no park at all,
    /// and a `None` there is what let a role read every open item as moved on every tick for a
    /// day (cb-b4m).
    pub fn note_seen_up(&mut self, name: &str, at: DateTime<Utc>) {
        self.seen_up_at.insert(name.to_string(), at);
        self.clear_failures_if_a_pass_ran(name, at);
    }

    /// The park if there is one, else the last tick that saw it up.
    pub fn ended_at(&self, name: &str) -> Option<DateTime<Utc>> {
        self.parked_at
            .get(name)
            .or_else(|| self.seen_up_at.get(name))
            .copied()
    }

    pub fn started_at(&self, name: &str) -> Option<DateTime<Utc>> {
        self.started_at.get(name).copied()
    }

    pub fn started_at_map(&self) -> &BTreeMap<String, DateTime<Utc>> {
        &self.started_at
    }

    pub fn fingerprint(&self, name: &str) -> Option<&Fingerprint> {
        self.fingerprints.get(name)
    }

    /// Record that this view gave BEAD back from NAME and the board took it (cb-4yj4): the
    /// release answered `released` or `free`. Never for `elsewhere` or `closed`, whose bead is not
    /// coming back to the queue on the strength of this give-back.
    pub fn note_given_back(&mut self, name: &str, bead: &str) {
        self.given_back.insert(name.to_string(), bead.to_string());
    }

    /// Absorb the revision the view's own give-back gave a bead into the fingerprint of the pass
    /// it was given back from (cb-4yj4).
    ///
    /// Unassigning a bead moves its `updated_at`, and every fingerprint carries that revision so
    /// a bead returned from a later stage breaks the unchanged-work guard. Left alone, the view's
    /// own give-back would read as such a return and start the row again on the very bead its
    /// pass left untouched.
    ///
    /// Settled against the first board that no longer shows the bead held by NAME
    /// (`still_held(name, bead)` false), which is the board after the give-back: if a queue there
    /// lists the bead, its revision replaces the one the pass was started with; if none does,
    /// there is nothing to absorb and the note goes, so it can never swallow a later return.
    /// Either way only a later write moves the revision again.
    ///
    /// The same replacement is made in every other fingerprint holding the revision NAME's pass
    /// found: two builders that each gave one bead back would otherwise start each other on it for
    /// ever. One that saw a different revision, or never saw the bead, is left alone.
    pub fn settle_given_back(&mut self, facts: &TriggerFacts, still_held: impl Fn(&str, &str) -> bool) {
        let fingerprints = &mut self.fingerprints;
        self.given_back.retain(|name, bead| {
            if still_held(name, bead) {
                return true;
            }
            let Some(&found) = fingerprints.get(name).and_then(|print| print.work.get(bead)) else {
                return false;
            };
            // The first listing is taken: a bead on two queues (a P4 is Cerebro's and the UX
            // script's) is one bead, at one revision.
            let listed = [&facts.assignable, &facts.unranked]
                .into_iter()
                .chain(facts.planning_candidates.values())
                .flatten()
                .find(|c| c.id == *bead);
            if let Some(listed) = listed {
                for print in fingerprints.values_mut() {
                    if let Some(revision) = print.work.get_mut(bead).filter(|r| **r == found) {
                        *revision = listed.updated_at;
                    }
                }
            }
            false
        });
    }

    /// Arm a name the roster declared `standby` but did not start: give it an `ended_at` of NOW
    /// so a rule measured against an end has a moment to count from, WITHOUT overwriting a real
    /// park. No `started_at`: it has never started.
    pub fn note_armed(&mut self, name: &str, at: DateTime<Utc>) {
        self.parked_at.entry(name.to_string()).or_insert(at);
    }

    /// Consecutive starts of NAME that produced no pass, as counted BEFORE the start being
    /// decided. 0 for a name with no entry (`cerebro--failed-starts`).
    pub fn failures(&self, name: &str) -> u32 {
        self.failures.get(name).copied().unwrap_or(0)
    }

    /// Write the count as `start_due` decided it: `failures + 1` when the last start failed, 0
    /// when a pass has run since. Called immediately before the launch, from what the LAST start
    /// did - not after, and not from this start's outcome, which is not known for five seconds.
    pub fn set_failures(&mut self, name: &str, n: u32) {
        self.failures.insert(name.to_string(), n);
    }

    /// A start with no trigger behind it - `s`, or the roster's `autostart` - clears the backoff.
    /// The navigator asking for a session is what says the last five do not count.
    pub fn clear_failures(&mut self, name: &str) {
        self.failures.remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{partition_beads, partition_beads_gated, AgentKind, Bead, Candidate, RosterEntry};
    use std::collections::BTreeSet;
    use crate::model::RowState;

    fn row(name: &str, role: &str, state: RowState, bead: Option<&str>) -> FleetRow {
        FleetRow {
            name: name.into(),
            role: role.into(),
            kind: if role == "producer" {
                AgentKind::Implementer
            } else {
                AgentKind::Interactive
            },
            state,
            phase: None,
            bead: bead.map(str::to_string),
            since: None,
            phase_since: None,
            pid: None,
            sessions: 1,
            diagnostic: None,
            turn_ended: None,
        }
    }

    fn facts_for(beads: Vec<Bead>, candidates: &[(&str, Vec<(&str, u8)>)]) -> TriggerFacts {
        facts_with_assignable(beads, candidates, &[])
    }

    /// `facts_for`, with `scripts/assignable-beads`' answer supplied too: the UX buffer counts
    /// that list (cb-f43t.2), and a partition alone cannot say what the script would offer.
    fn facts_with_assignable(
        beads: Vec<Bead>,
        candidates: &[(&str, Vec<(&str, u8)>)],
        assignable: &[&str],
    ) -> TriggerFacts {
        let roster = roster(&[("Xavier", "ux"), ("Cyclops", "producer")]);
        let mut buckets = partition_beads(beads);
        buckets.candidates = cands(candidates);
        buckets.assignable = assignable.iter().map(|id| Candidate::new(*id, Some(2))).collect();
        TriggerFacts::derive(&buckets, &roster, &BTreeSet::new(), |_| false, GhAnswer::Unanswered, 1)
    }

    /// Each role's candidates, as its script would list them.
    fn cands(list: &[(&str, Vec<(&str, u8)>)]) -> BTreeMap<String, Vec<Candidate>> {
        list.iter()
            .map(|(role, ids)| {
                let row = |(id, p): &(&str, u8)| Candidate::new(*id, Some(*p));
                (role.to_string(), ids.iter().map(row).collect())
            })
            .collect()
    }

    /// A queue of IDS, each ranked P2 and carrying no revision.
    fn queued(ids: &[&str]) -> Vec<Candidate> {
        ids.iter().map(|id| Candidate::new(*id, Some(2))).collect()
    }

    fn agent_of(role: &str) -> AgentFacts<'_> {
        AgentFacts { role, ended_at: None, started_at: None, last_fingerprint: None }
    }

    /// Cerebro's triage arm and Psylocke's stale-verdict arm read the open buckets too, and both
    /// lose a bead the moment `ux:agreed` moves it out of `unplanned`.
    #[test]
    fn an_agreed_bead_still_counts_as_unranked_and_as_a_stale_verdict() {
        let facts = facts_for(
            vec![
                bead("cb-p4", "open", &["ux:agreed"], 4),
                bead("cb-st", "open", &["ux:agreed", "verdict:stale"], 2),
            ],
            &[],
        );
        assert_eq!(facts.unranked, vec![Candidate::new("cb-p4", Some(4))]);
        assert_eq!(facts.stale_verdicts, 1);
    }

    /// A parked stale bead is the navigator's: `second-look-beads` skips `human`, so counting it
    /// started Psylocke every five minutes for a list she could not see (cb-0elv.3).
    #[test]
    fn a_parked_stale_verdict_does_not_start_the_verifier() {
        let facts = facts_for(
            vec![bead("cb-parked", "open", &["human", crate::labels::VERIFICATION_FAILED_LABEL, "verdict:stale"], 1)],
            &[],
        );
        assert_eq!(facts.stale_verdicts, 0);
    }

    /// The `ux` role's own queue is what it has NOT designed yet, and its buffer is how much
    /// work is waiting for a producer.
    #[test]
    fn the_ux_role_starts_while_the_agreed_queue_is_short() {
        let facts = facts_with_assignable(
            vec![
                bead("cb-u1", "open", &[], 2),
                bead("cb-u2", "open", &[], 2),
                bead("cb-u3", "open", &[], 2),
                bead("cb-a1", "open", &["ux:agreed"], 2),
            ],
            &[("ux", vec![("cb-u1", 2), ("cb-u2", 2), ("cb-u3", 2)])],
            &["cb-a1"],
        );
        assert_eq!(facts.ux_want(), 2);
        assert_eq!(condition(&facts, &agent_of("ux")), Some("UX 1 of 2".to_string()));
    }

    /// The buffer is what a producer can be handed, which is `scripts/assignable-beads`' answer
    /// and not the Ready-to-produce bucket: that bucket has no P4 filter, so a backlog of
    /// unranked `ux:none` beads read as a full buffer and no UX agent was started while the
    /// producer list was empty (cb-f43t.2).
    #[test]
    fn unranked_invisible_beads_do_not_fill_the_ux_buffer() {
        let facts = facts_with_assignable(
            vec![
                bead("cb-n1", "open", &["ux:none"], 4),
                bead("cb-n2", "open", &["ux:none"], 4),
                bead("cb-n3", "open", &["ux:none"], 4),
                bead("cb-u1", "open", &[], 2),
            ],
            &[("ux", vec![("cb-u1", 2)])],
            &[],
        );
        assert_eq!(facts.ux_agreed, 0);
        assert_eq!(condition(&facts, &agent_of("ux")), Some("UX 0 of 2".to_string()));
    }

    /// The family lock (cb-lsbk.6): under the epic gate a bead handed to a UX agent this tick
    /// takes its siblings off the UX list too, so a second UX row is not handed one before the
    /// hold is on the board. Off, only the bead itself goes.
    #[test]
    fn a_bead_taken_under_the_gate_takes_its_family_off_the_ux_list() {
        let ux = [("ux", vec![("eg-a.1", 2), ("eg-a.2", 2), ("eg-a.20.1", 2), ("eg-b.1", 2), ("eg-x", 2)])];
        let ids = |facts: &TriggerFacts| -> Vec<String> {
            facts.planning_candidates["ux"].iter().map(|c| c.id.clone()).collect()
        };
        let mut off = facts_for(vec![], &ux);
        off.take("eg-a.1");
        assert_eq!(ids(&off), ["eg-a.2", "eg-a.20.1", "eg-b.1", "eg-x"]);

        let roster = roster(&[("Xavier", "ux"), ("Cyclops", "producer")]);
        let mut buckets = partition_beads_gated(vec![], true);
        buckets.candidates = cands(&ux);
        let mut on =
            TriggerFacts::derive(&buckets, &roster, &BTreeSet::new(), |_| false, GhAnswer::Unanswered, 1);
        on.take("eg-a.1");
        assert_eq!(ids(&on), ["eg-a.20.1", "eg-b.1", "eg-x"]);
        on.take("eg-x");
        assert_eq!(ids(&on), ["eg-a.20.1", "eg-b.1"], "a top-level bead has no family");
    }

    #[test]
    fn the_ux_role_takes_a_p0_before_the_queue() {
        let facts = facts_with_assignable(
            vec![
                bead("cb-p0", "open", &[], 0),
                bead("cb-a1", "open", &["ux:agreed"], 2),
                bead("cb-a2", "open", &["ux:agreed"], 2),
            ],
            &[("ux", vec![("cb-p0", 0)])],
            &["cb-a1", "cb-a2"],
        );
        assert_eq!(
            condition(&facts, &agent_of("ux")),
            Some("P0 cb-p0 unplanned".to_string()),
            "the P0 arm wins over a buffer that is already full"
        );
    }

    #[test]
    fn the_ux_role_is_held_when_nothing_is_undesigned() {
        let facts =
            facts_with_assignable(vec![bead("cb-a1", "open", &["ux:agreed"], 2)], &[("ux", vec![])], &["cb-a1"]);
        assert_eq!(condition(&facts, &agent_of("ux")), None);
        assert_eq!(
            standby_label("ux", &facts, agent_of("ux"), at(0)),
            Some("\u{2192} agreed 1/2".to_string())
        );
    }

    /// cb-m0c increment 2 — the UX role names the pile it fills and how full it is.
    ///
    /// An earlier cell (`\u{2192} UX<4`) did not say how full the pile actually was, so a sleeping
    /// row with work piling up looked exactly like one with nothing to do.
    #[test]
    fn the_ux_role_names_the_pile_it_fills() {
        // Four implementers, so `ux_want` is 4 and the denominator is worth reading.
        let four = |beads: Vec<Bead>| {
            let roster = roster(&[
                ("Xavier", "ux"),
                ("Beast", "ux"),
                ("Cyclops", "producer"),
                ("Rogue", "producer"),
                ("Storm", "producer"),
                ("Gambit", "producer"),
            ]);
            // What `assignable-beads` would print for this board: the ranked agreed beads.
            let assignable: Vec<Candidate> = beads
                .iter()
                .filter(|b| {
                    b.labels.iter().any(|l| l == "ux:agreed" || l == "ux:none") && b.priority != Some(4)
                })
                .map(|b| Candidate::new(b.id.clone(), b.priority))
                .collect();
            let mut buckets = partition_beads(beads);
            buckets.assignable = assignable;
            TriggerFacts::derive(
                &buckets,
                &roster,
                &std::collections::BTreeSet::new(),
                |_| false,
                GhAnswer::Unanswered,
                1,
            )
        };

        let two = four(vec![
            bead("cb-u1", "open", &[], 2),
            bead("cb-a1", "open", &["ux:agreed"], 2),
            bead("cb-a2", "open", &["ux:agreed"], 2),
            bead("cb-p1", "open", &["planned"], 2),
            bead("cb-p2", "open", &["planned"], 2),
        ]);
        assert_eq!(two.ux_want(), 4);
        assert_eq!(
            standby_label("ux", &two, agent_of("ux"), at(0)),
            Some("\u{2192} agreed 2/4".to_string())
        );

        // A full pile still gets a note: `condition` is what returns `None`, not this.
        let full = four(vec![
            bead("cb-u1", "open", &[], 2),
            bead("cb-a1", "open", &["ux:agreed"], 2),
            bead("cb-a2", "open", &["ux:agreed"], 2),
            bead("cb-a3", "open", &["ux:agreed"], 2),
            bead("cb-a4", "open", &["ux:agreed"], 2),
            bead("cb-p1", "open", &["planned"], 2),
            bead("cb-p2", "open", &["planned"], 2),
            bead("cb-p3", "open", &["planned"], 2),
            bead("cb-p4", "open", &["planned"], 2),
        ]);
        assert_eq!(
            standby_label("ux", &full, agent_of("ux"), at(0)),
            Some("\u{2192} agreed 4/4".to_string())
        );

        // A bead filed as invisible fills the pile exactly as an agreed one does (cb-uump).
        let with_none = four(vec![
            bead("cb-u1", "open", &[], 2),
            bead("cb-a1", "open", &["ux:agreed"], 2),
            bead("cb-n1", "open", &["ux:none"], 2),
        ]);
        assert_eq!(
            standby_label("ux", &with_none, agent_of("ux"), at(0)),
            Some("\u{2192} agreed 2/4".to_string())
        );
    }

    #[test]
    fn the_ux_role_waits_out_no_wake_interval() {
        assert_eq!(wake_interval("ux"), 0);
        assert_eq!(default_spacing("ux"), Some(30));
        // The retired planning roles are nobody's: a consumer's own word, with the defaults.
        assert_eq!(wake_interval("planner"), WAKE_INTERVAL_DEFAULT);
        assert_eq!(default_spacing("build-design"), None);
    }

    #[test]
    fn the_ux_fingerprint_moves_with_its_own_queue() {
        let one = facts_for(vec![], &[("ux", vec![("cb-u1", 2)])]);
        let more_undesigned = facts_for(vec![], &[("ux", vec![("cb-u1", 2), ("cb-u2", 2)])]);
        assert_ne!(fingerprint("ux", &one), fingerprint("ux", &more_undesigned));
        assert!(fingerprint("ux", &one).is_some());
        assert_eq!(fingerprint("planner", &one), None);
        assert_eq!(fingerprint("build-design", &one), None);
    }

    fn assignable_facts(assignable: &[&str], spoken: &[&str]) -> TriggerFacts {
        let buckets = WorkBuckets {
            assignable: assignable.iter().map(|id| Candidate::new(*id, Some(2))).collect(),
            ..WorkBuckets::default()
        };
        TriggerFacts::derive(
            &buckets,
            &roster(&[("Cyclops", "producer")]),
            &spoken.iter().map(|id| id.to_string()).collect(),
            |_| false,
            GhAnswer::Unanswered,
            1,
        )
    }

    #[test]
    fn an_implementer_starts_only_for_a_bead_nobody_holds() {
        let one = assignable_facts(&["cb-a", "cb-b"], &["cb-a"]);
        assert_eq!(
            condition(&one, &agent_of("producer")),
            Some("1 buildable, unclaimed".to_string())
        );
        assert_eq!(next_bead(&one), Some("cb-b"));

        let none = assignable_facts(&["cb-a", "cb-b"], &["cb-a", "cb-b"]);
        assert_eq!(condition(&none, &agent_of("producer")), None);
        assert_eq!(next_bead(&none), None);
        assert_eq!(
            standby_label("producer", &none, agent_of("producer"), at(0)).as_deref(),
            Some("\u{2192} build or bug")
        );
    }

    /// One builder pool (cb-ua6d.3): a bug starts a producer and is handed to it in the queue's
    /// order, but fills no part of UX's buffer, since it never passed through UX.
    #[test]
    fn a_bug_starts_a_producer_and_fills_no_part_of_the_ux_buffer() {
        let buckets = WorkBuckets {
            assignable: vec![Candidate::bug("cb-bug", Some(1)), Candidate::new("cb-feature", Some(2))],
            candidates: cands(&[("ux", vec![("cb-u", 2)])]),
            ..WorkBuckets::default()
        };
        let roster = roster(&[("Xavier", "ux"), ("Cyclops", "producer")]);
        let facts =
            TriggerFacts::derive(&buckets, &roster, &BTreeSet::new(), |_| false, GhAnswer::Unanswered, 1);
        assert_eq!(bead_for(&facts, "producer"), Some("cb-bug"));
        assert_eq!(condition(&facts, &agent_of("producer")), Some("2 buildable, unclaimed".to_string()));
        assert_eq!(facts.ux_agreed, 1, "the bug is not UX's buffer");
    }

    #[test]
    fn taking_a_bead_removes_it_for_the_rest_of_the_tick() {
        let mut facts = assignable_facts(&["cb-a", "cb-b"], &[]);
        facts.take("cb-a");
        assert_eq!(next_bead(&facts), Some("cb-b"));
        facts.take("cb-b");
        assert_eq!(next_bead(&facts), None);
        assert_eq!(condition(&facts, &agent_of("producer")), None);
    }

    #[test]
    fn a_planning_role_is_given_its_first_ranked_candidate() {
        let list = || vec![("cb-4", 4), ("cb-2", 2), ("cb-3", 3)];
        let facts = facts_for(vec![], &[("ux", list())]);
        assert_eq!(bead_for(&facts, "ux"), Some("cb-2"));

        let mut buckets = WorkBuckets::default();
        buckets.candidates = cands(&[("ux", list())]);
        let spoken: BTreeSet<String> = ["cb-2".to_string()].into_iter().collect();
        let roster = roster(&[("Iceman", "ux")]);
        let without =
            TriggerFacts::derive(&buckets, &roster, &spoken, |_| false, GhAnswer::Unanswered, 1);
        assert_eq!(bead_for(&without, "ux"), Some("cb-3"));

        let only_p4 = facts_for(vec![], &[("ux", vec![("cb-4", 4)])]);
        assert_eq!(bead_for(&only_p4, "ux"), None);
        assert_eq!(condition(&only_p4, &agent_of("ux")), None);

        let mut unranked = facts_for(vec![], &[("ux", vec![("cb-n", 2), ("cb-m", 2)])]);
        unranked.planning_candidates.get_mut("ux").unwrap()[0].priority = None;
        assert_eq!(bead_for(&unranked, "ux"), Some("cb-m"), "an unranked candidate is skipped");

        assert_eq!(bead_for(&facts, "verifier"), None);
        for role in ["ux", "producer"] {
            assert!(hands_a_bead(role), "{role} is handed a bead");
        }
        assert!(!hands_a_bead("verifier"));
        assert!(!hands_a_bead("planner"), "the retired planner is handed nothing");
    }

    #[test]
    fn a_p0_candidate_fires_whatever_the_buffer() {
        let mut facts = facts_for(vec![], &[("ux", vec![("cb-z", 0)])]);
        facts.ux_agreed = facts.ux_want();
        assert_eq!(condition(&facts, &agent_of("ux")), Some("P0 cb-z unplanned".to_string()));
        assert_eq!(facts.p0_unplanned, vec!["cb-z".to_string()]);
    }

    #[test]
    fn the_buffer_arm_needs_a_candidate() {
        let none = facts_for(vec![], &[("ux", vec![])]);
        assert_eq!(none.ux_agreed, 0);
        assert_eq!(condition(&none, &agent_of("ux")), None);

        let one = facts_for(vec![], &[("ux", vec![("cb-u", 2)])]);
        assert_eq!(condition(&one, &agent_of("ux")), Some("UX 0 of 2".to_string()));

        // A role the reader was not asked about has nothing to hand and starts nothing.
        assert_eq!(condition(&facts_for(vec![], &[]), &agent_of("ux")), None);
    }

    #[test]
    fn taking_a_bead_removes_it_from_every_queue() {
        let mut facts = facts_for(vec![], &[("ux", vec![("cb-a", 2), ("cb-b", 2)])]);
        facts.take("cb-a");
        assert_eq!(bead_for(&facts, "ux"), Some("cb-b"));
        facts.take("cb-b");
        assert_eq!(bead_for(&facts, "ux"), None);
    }

    #[test]
    fn standby_cells_no_longer_read_zero_free() {
        let facts = facts_for(vec![], &[]);
        let cell = |role: &'static str| standby_label(role, &facts, agent_of(role), at(0));
        assert_eq!(cell("ux").as_deref(), Some("\u{2192} agreed 0/2"));
        assert_eq!(cell("planner"), None, "a retired role has no cell");
    }

    #[test]
    fn spoken_for_is_row_beads_handed_and_releasing() {
        let rows = vec![
            row("Cyclops", "producer", RowState::Working, Some("cb-1")),
            row("Storm", "producer", RowState::Standby, None),
        ];
        let handed: BTreeMap<String, String> =
            [("Storm".to_string(), "cb-2".to_string())].into_iter().collect();
        let releasing: BTreeMap<String, crate::model::Releasing> = [(
            "Rogue".to_string(),
            crate::model::Releasing {
                bead: "cb-3".to_string(),
                failed_at: None,
                cause: crate::lifecycle::GiveBack::DidNotStart,
            },
        )]
        .into_iter()
        .collect();
        let spoken: Vec<String> = spoken_for(&rows, &handed, &releasing).into_iter().collect();
        assert_eq!(spoken, ["cb-1", "cb-2", "cb-3"]);
    }

    fn bead(id: &str, status: &str, labels: &[&str], priority: u8) -> Bead {
        Bead {
            id: id.into(),
            title: id.into(),
            status: status.into(),
            issue_type: "task".into(),
            labels: labels.iter().map(|l| (*l).to_string()).collect(),
            priority: Some(priority),
            updated_at: None,
            assignee: None,
            metadata: serde_json::Value::Null,
            external_ref: None,
        }
    }

    fn typed_bead(
        id: &str,
        status: &str,
        issue_type: &str,
        labels: &[&str],
        priority: u8,
    ) -> Bead {
        Bead {
            issue_type: issue_type.into(),
            ..bead(id, status, labels, priority)
        }
    }

    fn roster(names: &[(&str, &str)]) -> Vec<RosterEntry> {
        names
            .iter()
            .map(|(name, role)| RosterEntry {
                name: (*name).to_string(),
                role: (*role).to_string(),
                kind: if *role == "producer" {
                    AgentKind::Implementer
                } else {
                    AgentKind::Interactive
                },
            })
            .collect()
    }

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_767_225_600 + seconds, 0).expect("a valid timestamp")
    }

    #[test]
    fn facts_are_derived_from_the_buckets_the_work_reader_gives() {
        let mut buckets = crate::model::partition_beads(vec![
            bead("cb-9zz", "open", &[], 0),
            bead("cb-decl", "open", &["triage:declined"], 4),
            bead("cb-rank", "open", &[], 4),
            bead("cb-park", "open", &["human"], 2),
            bead("cb-stale", "open", &["ux:agreed", "verdict:stale"], 0),
            bead("cb-p1", "open", &["planned"], 2),
            bead("cb-p2", "open", &["planned"], 2),
            bead("cb-done", "closed", &[], 2),
        ]);
        let roster = roster(&[
            ("Xavier", "ux"),
            ("Cyclops", "producer"),
            ("Rogue", "producer"),
            ("Storm", "producer"),
        ]);
        buckets.candidates = cands(&[("ux", vec![("cb-9zz", 0)])]);
        // Storm has been told to finish: it takes no further bead, so it is not counted.
        let facts = TriggerFacts::derive(&buckets, &roster, &std::collections::BTreeSet::new(), |name| name == "Storm", GhAnswer::Unanswered, 1);

        assert_eq!(facts.p0_unplanned, vec!["cb-9zz".to_string()]);
        assert_eq!(facts.planned, 2);
        // What a UX agent may take is the candidate script's list, carried as it came.
        assert_eq!(
            facts.planning_candidates["ux"],
            vec![Candidate::new("cb-9zz", Some(0))]
        );
        assert_eq!(facts.unranked, vec![Candidate::new("cb-rank", Some(4))]);
        assert_eq!(facts.merged_unverified, 1);
        // A stale verdict on a bead nobody has parked; a parked one is the navigator's and is
        // not counted (cb-0elv.3), which `a_parked_stale_verdict_does_not_start_the_verifier` pins.
        assert_eq!(facts.stale_verdicts, 1);
        assert_eq!(facts.second_look, 0);
        assert_eq!(facts.implementers, 2);
        assert_eq!(facts.ux_want(), 2);
    }

    #[test]
    fn an_eligible_closed_epic_counts_as_merged_unverified() {
        let buckets = crate::model::partition_beads(vec![
            typed_bead("cb-ep", "closed", "epic", &[], 2),
            typed_bead("cb-ep.1", "closed", "feature", &["verification:passed"], 2),
        ]);
        let facts = TriggerFacts::derive(
            &buckets,
            &roster(&[("Psylocke", "verifier")]),
            &std::collections::BTreeSet::new(),
            |_| false,
            GhAnswer::Unanswered,
            1,
        );
        assert_eq!(facts.merged_unverified, 1);
        assert_eq!(
            trigger(&facts, agent_of("verifier"), at(0)),
            Some("1 merged, unverified".to_string())
        );
    }

    /// Ranking a bead is what Cerebro does when the fleet view wakes it, and it has to be able to
    /// wake a UX agent. Before cb-zgg the fingerprint carried every unplanned bead's id alone, so a
    /// P4 -> P2 ranking left the whole fingerprint identical and the unchanged-work guard held the
    /// start - observed holding for 45 minutes over one ranked bead.
    #[test]
    fn ranking_a_bead_breaks_the_ux_hold_during_the_pass_or_after_it() {
        let board = |agg: u8, revision: i64| {
            let mut facts = facts_for(vec![], &[("ux", vec![("cb-x", 2), ("cb-agg", agg)])]);
            let queue = facts.planning_candidates.get_mut("ux").unwrap();
            queue[0].updated_at = Some(at(0));
            queue[1].updated_at = Some(at(revision));
            facts
        };
        // The pass was handed cb-x and ran from 0 to 10; Cerebro ranks cb-agg meanwhile.
        let print = fingerprint("ux", &board(4, 0)).map(|p| p.handed(Some("cb-x")));
        let after_pass = AgentFacts {
            role: "ux",
            started_at: Some(at(0)),
            ended_at: Some(at(10)),
            last_fingerprint: print.as_ref(),
        };
        assert!(held_by_unchanged_work(&board(4, 0), after_pass));
        // `bd update --priority` moves the revision with the rank.
        for ranked_at in [5, 30] {
            assert!(!held_by_unchanged_work(&board(2, ranked_at), after_pass), "ranked at {ranked_at}");
        }
    }

    /// The unranked rule, extracted so the triage path and `TriggerFacts::derive` cannot drift
    /// (cb-kcs.5.2): one set, one sort, one definition of "parked".
    #[test]
    fn unranked_ids_are_the_unplanned_p4s_sorted() {
        let buckets = partition_beads(vec![
            bead("cb-z4", "open", &[], 4),
            bead("cb-a4", "open", &[], 4),
            bead("cb-parked", "open", &["triage:declined"], 4),
            bead("cb-human", "open", &["human"], 4),
            bead("cb-p1", "open", &[], 1),
            bead("cb-planned4", "open", &["planned"], 4),
        ]);
        assert_eq!(unranked_ids(&buckets), vec!["cb-a4".to_string(), "cb-z4".to_string()]);
    }

    #[test]
    fn the_buffer_is_one_per_producer_and_never_fewer_than_the_floor() {
        let mut facts = empty_facts();
        facts.implementers = 0;
        assert_eq!(facts.ux_want(), UX_BUFFER_FLOOR);
        facts.implementers = 4;
        assert_eq!(facts.ux_want(), 4);
    }

    #[test]
    fn a_declared_multiple_scales_the_buffer() {
        let mut facts = empty_facts();
        facts.ux_multiple = 2;
        facts.implementers = 4;
        assert_eq!(facts.ux_want(), 8);
        facts.implementers = 0;
        assert_eq!(facts.ux_want(), UX_BUFFER_FLOOR);
        facts.ux_multiple = 1;
        facts.implementers = 4;
        assert_eq!(facts.ux_want(), 4);
        // An absurd declaration saturates rather than wrapping below the floor.
        facts.ux_multiple = usize::MAX;
        facts.implementers = 2;
        assert_eq!(facts.ux_want(), usize::MAX);
    }

    #[test]
    fn a_ux_multiple_is_a_whole_number_above_zero() {
        assert_eq!(parse_ux_multiple("1"), Ok(Some(1)));
        assert_eq!(parse_ux_multiple("  3  "), Ok(Some(3)));
        assert_eq!(parse_ux_multiple("01"), Ok(Some(1)));
        assert_eq!(parse_ux_multiple(""), Ok(None));
        assert_eq!(parse_ux_multiple("   "), Ok(None));
        // Zero is refused rather than taken at face value: it would pin the
        // wanted number to the floor for ever.
        assert_eq!(parse_ux_multiple("0"), Err("0".to_string()));
        assert_eq!(parse_ux_multiple("-1"), Err("-1".to_string()));
        assert_eq!(parse_ux_multiple("1.5"), Err("1.5".to_string()));
        assert_eq!(parse_ux_multiple("2x"), Err("2x".to_string()));
    }

    fn empty_facts() -> TriggerFacts {
        TriggerFacts {
            p0_unplanned: Vec::new(),
            planning_candidates: BTreeMap::new(),
            ux_agreed: 0,
            planned: 0,
            assignable: Vec::new(),
            unranked: Vec::new(),
            merged_unverified: 0,
            stale_verdicts: 0,
            second_look: 0,
            implementers: 4,
            ux_multiple: 1,
            gh: GhAnswer::Unanswered,
            linked: Vec::new(),
            cadences: BTreeMap::new(),
            family_lock: false,
        }
    }

    /// The cb-4yj4 give-back guard, over plain data. Xavier's pass was started on cb-ux (and
    /// cb-other) at `started`; the view then gave cb-ux back, which moved its revision.
    mod give_back {
        use super::*;

        fn at(seconds: i64) -> DateTime<Utc> {
            DateTime::from_timestamp(1_800_000_000 + seconds, 0).unwrap()
        }

        /// A queue of BEADS, each with its revision.
        fn revised(beads: &[(&str, i64)]) -> Vec<Candidate> {
            beads
                .iter()
                .map(|(id, revision)| Candidate { updated_at: Some(at(*revision)), ..Candidate::new(*id, Some(2)) })
                .collect()
        }

        /// The board's UX queue.
        fn listing(beads: &[(&str, i64)]) -> TriggerFacts {
            let mut facts = empty_facts();
            facts.planning_candidates.insert("ux".to_string(), revised(beads));
            facts
        }

        fn print(beads: &[(&str, i64)]) -> Fingerprint {
            fingerprint("ux", &listing(beads)).expect("the UX role is guarded")
        }

        fn ux_print(cb_ux: i64) -> Fingerprint {
            print(&[("cb-ux", cb_ux), ("cb-other", 0)])
        }

        fn given_back_from_xavier() -> StartLedger {
            let mut ledger = StartLedger::default();
            ledger.note_started("Xavier", at(0), Some(ux_print(0)));
            ledger.note_given_back("Xavier", "cb-ux");
            ledger
        }

        #[test]
        fn a_give_back_still_held_on_the_board_is_kept_and_absorbs_nothing() {
            let mut ledger = given_back_from_xavier();
            // A board read before the give-back landed, though it lists a newer revision.
            ledger.settle_given_back(&listing(&[("cb-ux", 30)]), |name, bead| {
                name == "Xavier" && bead == "cb-ux"
            });
            assert_eq!(ledger.fingerprint("Xavier"), Some(&ux_print(0)), "nothing absorbed");
            assert_eq!(ledger.given_back.get("Xavier").map(String::as_str), Some("cb-ux"), "kept");

            // The first board after it settles the note that was kept.
            ledger.settle_given_back(&listing(&[("cb-ux", 30)]), |_, _| false);
            assert_eq!(ledger.fingerprint("Xavier"), Some(&ux_print(30)));
        }

        #[test]
        fn a_settled_give_back_absorbs_the_listed_revision_into_the_fingerprint() {
            let mut ledger = given_back_from_xavier();
            ledger.settle_given_back(&listing(&[("cb-ux", 30), ("cb-other", 40)]), |_, _| false);
            assert_eq!(
                ledger.fingerprint("Xavier"),
                Some(&ux_print(30)),
                "only the given-back bead takes the board's revision; cb-other keeps its own"
            );
            assert!(ledger.given_back.is_empty(), "settled once, then gone");

            // A later write moves the revision again, and nothing absorbs it.
            ledger.settle_given_back(&listing(&[("cb-ux", 60)]), |_, _| false);
            assert_eq!(ledger.fingerprint("Xavier"), Some(&ux_print(30)));
        }

        #[test]
        fn a_give_back_not_listed_is_dropped_and_cannot_swallow_a_later_return() {
            let mut ledger = given_back_from_xavier();
            // The release answered as if returned, but the bead is not on the UX queue.
            ledger.settle_given_back(&listing(&[("cb-other", 40)]), |_, _| false);
            assert_eq!(ledger.fingerprint("Xavier"), Some(&ux_print(0)), "nothing to absorb");
            assert!(ledger.given_back.is_empty(), "the note goes all the same");

            // A producer parks it back to UX later: that return is not absorbed.
            ledger.settle_given_back(&listing(&[("cb-ux", 90)]), |_, _| false);
            assert_eq!(ledger.fingerprint("Xavier"), Some(&ux_print(0)));
        }

        #[test]
        fn a_give_back_with_no_fingerprint_naming_the_bead_is_dropped() {
            let mut ledger = StartLedger::default();
            ledger.note_started("Cyclops", at(0), Some(print(&[("cb-other", 0)])));
            ledger.note_given_back("Cyclops", "cb-ux");
            ledger.note_given_back("Rogue", "cb-ux"); // never started: no fingerprint at all
            ledger.settle_given_back(&listing(&[("cb-ux", 30)]), |_, _| false);
            assert_eq!(ledger.fingerprint("Cyclops"), Some(&print(&[("cb-other", 0)])), "untouched");
            assert_eq!(ledger.fingerprint("Rogue"), None, "no print is invented");
            assert!(ledger.given_back.is_empty());
        }

        #[test]
        fn a_builders_give_back_is_absorbed_like_any_other() {
            let mut facts = empty_facts();
            facts.assignable = revised(&[("cb-a", 0)]);
            let mut ledger = StartLedger::default();
            ledger.note_started("Rogue", at(0), fingerprint("producer", &facts));
            ledger.note_given_back("Rogue", "cb-a");
            facts.assignable = revised(&[("cb-a", 30)]);
            ledger.settle_given_back(&facts, |_, _| false);
            assert_eq!(ledger.fingerprint("Rogue"), fingerprint("producer", &facts).as_ref());
        }

        /// Two holders that each gave cb-ux back would otherwise start each other on it for ever:
        /// whoever saw what the giver saw takes the give-back's revision too.
        #[test]
        fn a_give_back_is_absorbed_by_every_pass_that_found_the_same_revision() {
            let mut ledger = given_back_from_xavier();
            ledger.note_started("Jean", at(0), Some(ux_print(0)));
            ledger.note_started("Emma", at(0), Some(ux_print(-30)));
            ledger.settle_given_back(&listing(&[("cb-ux", 30)]), |_, _| false);
            assert_eq!(ledger.fingerprint("Jean"), Some(&ux_print(30)));
            assert_eq!(
                ledger.fingerprint("Emma"),
                Some(&ux_print(-30)),
                "a pass that saw another revision still has the return to see"
            );
        }

        #[test]
        fn a_second_give_back_replaces_the_first() {
            let mut ledger = given_back_from_xavier();
            ledger.note_given_back("Xavier", "cb-other");
            ledger.settle_given_back(&listing(&[("cb-ux", 30), ("cb-other", 40)]), |_, _| false);
            assert_eq!(
                ledger.fingerprint("Xavier"),
                Some(&print(&[("cb-ux", 0), ("cb-other", 40)])),
                "one note per name: the later give-back is the one absorbed"
            );
        }

        #[test]
        fn a_new_start_forgets_the_give_back_note() {
            let mut ledger = given_back_from_xavier();
            ledger.note_started("Xavier", at(10), Some(ux_print(10)));
            ledger.settle_given_back(&listing(&[("cb-ux", 30)]), |_, _| false);
            assert_eq!(
                ledger.fingerprint("Xavier"),
                Some(&ux_print(10)),
                "the new pass's print is not rewritten by the old pass's give-back"
            );
        }
    }

    fn agent(role: &'static str) -> AgentFacts<'static> {
        AgentFacts { role, ended_at: None, started_at: None, last_fingerprint: None }
    }

    #[test]
    fn every_role_answers_its_own_condition() {
        let mut p0 = empty_facts();
        p0.p0_unplanned = vec!["cb-9zz".into()];
        p0.planning_candidates = cands(&[("ux", vec![("cb-9zz", 0)])]);
        assert_eq!(
            trigger(&p0, agent("ux"), at(0)),
            Some("P0 cb-9zz unplanned".to_string())
        );

        let mut buffer = empty_facts();
        buffer.ux_agreed = 2;
        buffer.planning_candidates = cands(&[("ux", vec![("cb-a", 2)])]);
        assert_eq!(
            trigger(&buffer, agent("ux"), at(0)),
            Some("UX 2 of 4".to_string())
        );

        // A short buffer is a reason to design only while there is something to design.
        let mut nothing_to_design = buffer.clone();
        nothing_to_design.planning_candidates.clear();
        assert_eq!(trigger(&nothing_to_design, agent("ux"), at(0)), None);

        let mut stale = empty_facts();
        stale.stale_verdicts = 1;
        stale.merged_unverified = 2;
        assert_eq!(
            trigger(&stale, agent("verifier"), at(0)),
            Some("1 stale verdict".to_string())
        );
        stale.stale_verdicts = 2;
        assert_eq!(
            trigger(&stale, agent("verifier"), at(0)),
            Some("2 stale verdicts".to_string())
        );
        stale.stale_verdicts = 0;
        stale.second_look = 1;
        assert_eq!(
            trigger(&stale, agent("verifier"), at(0)),
            Some("1 needs second look".to_string())
        );
        stale.second_look = 2;
        assert_eq!(
            trigger(&stale, agent("verifier"), at(0)),
            Some("2 need second look".to_string())
        );
        stale.second_look = 0;
        assert_eq!(
            trigger(&stale, agent("verifier"), at(0)),
            Some("2 merged, unverified".to_string())
        );

        let mut planned = empty_facts();
        planned.assignable = queued(&["cb-a", "cb-b", "cb-c"]);
        assert_eq!(
            trigger(&planned, agent("producer"), at(0)),
            Some("3 buildable, unclaimed".to_string())
        );

        let mut unranked = empty_facts();
        unranked.unranked = queued(&["cb-a", "cb-b", "cb-c", "cb-d"]);
        assert_eq!(
            trigger(&unranked, agent("orchestrator"), at(0)),
            Some("4 unranked".to_string())
        );

        // The three GitHub-backed roles are cb-kcs.4.3's, and are not armed at all until then.
        for role in ["user-feedback", "reviewer", "architect"] {
            assert_eq!(trigger(&unranked, agent(role), at(0)), None, "{role}");
        }

        // The floor, first and for every role.
        let verifier_just_started = AgentFacts { started_at: Some(at(0)), ..agent("verifier") };
        stale.stale_verdicts = 1;
        assert_eq!(
            trigger(&stale, AgentFacts { started_at: Some(at(0)), ..verifier_just_started }, at(299)),
            None
        );
        assert_eq!(
            trigger(&stale, verifier_just_started, at(300)),
            Some("1 stale verdict".to_string())
        );
        // The UX agents and the builders have no floor: a short buffer is the fleet idle.
        assert_eq!(
            trigger(&planned, AgentFacts { started_at: Some(at(0)), ..agent("producer") }, at(1)),
            Some("3 buildable, unclaimed".to_string())
        );
    }

    #[test]
    fn the_start_notice_is_the_triggers_own_phrase() {
        assert_eq!(
            start_notice("Beast", "buffer 2 of 4"),
            "Started Beast — buffer 2 of 4."
        );
    }

    #[test]
    fn a_pass_that_changed_nothing_does_not_start_another() {
        let mut facts = empty_facts();
        facts.assignable = queued(&["cb-a"]);
        let print = fingerprint("producer", &facts).expect("a producer has one");
        let held = AgentFacts {
            role: "producer",
            started_at: Some(at(0)),
            ended_at: Some(at(60)),
            last_fingerprint: Some(&print),
        };
        assert_eq!(trigger(&facts, held, at(120)), None);

        // One more agreed bead is work the last pass did not see.
        let mut moved = facts.clone();
        moved.assignable.push(Candidate::new("cb-b", Some(2)));
        assert_eq!(
            trigger(&moved, held, at(120)),
            Some("2 buildable, unclaimed".to_string())
        );
    }

    #[test]
    fn a_launch_that_never_became_a_pass_is_not_held() {
        let mut facts = empty_facts();
        facts.assignable = queued(&["cb-a"]);
        let print = fingerprint("producer", &facts).expect("a producer has one");
        // Started, and no end recorded after it: the launch died before it became a pass.
        let never_ran = AgentFacts {
            role: "producer",
            started_at: Some(at(60)),
            ended_at: Some(at(10)),
            last_fingerprint: Some(&print),
        };
        assert_eq!(
            trigger(&facts, never_ran, at(120)),
            Some("1 buildable, unclaimed".to_string())
        );
        // And a role this view has never started has no fingerprint to be held by.
        assert_eq!(
            trigger(&facts, agent("producer"), at(120)),
            Some("1 buildable, unclaimed".to_string())
        );
    }

    #[test]
    fn a_newly_agreed_bead_breaks_the_producer_guard() {
        let mut before = empty_facts();
        before.assignable = queued(&["cb-a"]);
        let print = fingerprint("producer", &before).expect("a producer has one");
        let held = AgentFacts {
            role: "producer",
            started_at: Some(at(0)),
            ended_at: Some(at(60)),
            last_fingerprint: Some(&print),
        };

        let mut after = before.clone();
        after.assignable.push(Candidate::new("cb-b", Some(2)));
        assert_eq!(
            trigger(&after, held, at(120)),
            Some("2 buildable, unclaimed".to_string())
        );
    }

    /// The rule every guarded role shares (cb-nlya), asked of every role in the policy table so
    /// that retiring one cannot take the case with it: a bead that comes back under the same id
    /// with a new revision is work the last pass did not see. From the board as read, through
    /// `derive`, so the revision is proven to travel.
    #[test]
    fn a_bead_returned_under_the_same_id_breaks_every_roles_hold() {
        let board = |revision: i64| {
            let beads = [("cb-unranked", "open", 4), ("cb-merged", "closed", 2)]
                .into_iter()
                .map(|(id, status, priority)| {
                    let mut bead = bead(id, status, &[], priority);
                    bead.updated_at = Some(at(revision));
                    bead
                })
                .collect();
            let queued = |id: &str| Candidate { updated_at: Some(at(revision)), ..Candidate::new(id, Some(2)) };
            let mut buckets = partition_beads(beads);
            buckets.assignable = vec![queued("cb-build")];
            buckets.candidates = [("ux".to_string(), vec![queued("cb-design")])].into_iter().collect();
            let roster = roster(&[("Xavier", "ux"), ("Cyclops", "producer")]);
            TriggerFacts::derive(&buckets, &roster, &BTreeSet::new(), |_| false, GhAnswer::Unanswered, 1)
        };
        let (found, returned) = (board(0), board(30));
        let roles = include_str!("../../role-policies.tsv")
            .lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.split_once('\t').map(|(role, _)| role));

        let mut guarded = Vec::new();
        for role in roles {
            let Some(print) = fingerprint(role, &found) else { continue };
            // What `start_decision` records: the print, and the bead the pass is handed, if any.
            let print = print.handed(bead_for(&found, role));
            guarded.push(role);
            let after_pass = AgentFacts {
                role,
                started_at: Some(at(0)),
                ended_at: Some(at(10)),
                last_fingerprint: Some(&print),
            };
            assert!(held_by_unchanged_work(&found, after_pass), "{role}: an unchanged queue is held");
            // A claim and a give-back by the pass itself move the revision too (FLV-11).
            assert!(held_by_unchanged_work(&board(10), after_pass), "{role}: the pass's own write is held");
            assert!(!held_by_unchanged_work(&returned, after_pass), "{role}: a new revision is held");
            assert!(trigger(&returned, after_pass, at(3_000)).is_some(), "{role}: and starts it");
        }
        assert_eq!(guarded, ["orchestrator", "producer", "ux"]);
    }

    #[test]
    fn the_cadence_roles_have_no_fingerprint_to_be_held_by() {
        let facts = empty_facts();
        for role in ["user-feedback", "reviewer", "architect"] {
            assert_eq!(fingerprint(role, &facts), None, "{role}");
        }
        assert!(fingerprint("ux", &facts).is_some());
        // Not a cadence role: its unverified beads are reason enough on their own (cb-6ey's reason, in the doc on Fingerprint).
        assert_eq!(fingerprint("verifier", &facts), None);
        assert!(fingerprint("orchestrator", &facts).is_some());
    }

    fn verifier_after_pass<'a>(ledger: &'a StartLedger) -> AgentFacts<'a> {
        AgentFacts {
            role: "verifier",
            started_at: ledger.started_at("Psylocke"),
            ended_at: ledger.ended_at("Psylocke"),
            last_fingerprint: ledger.fingerprint("Psylocke"),
        }
    }

    #[test]
    fn a_verifier_pass_that_left_beads_unverified_starts_another() {
        let mut facts = empty_facts();
        facts.merged_unverified = 24;
        let mut ledger = StartLedger::default();
        ledger.note_started("Psylocke", at(0), fingerprint("verifier", &facts));
        ledger.note_ended("Psylocke", at(2_280));
        let after = verifier_after_pass(&ledger);
        assert_eq!(trigger(&facts, after, at(2_310)), Some("24 merged, unverified".to_string()));
        assert!(!held_by_unchanged_work(&facts, after));
    }

    #[test]
    fn a_verifier_pass_that_left_stale_verdicts_starts_another() {
        let mut facts = empty_facts();
        facts.stale_verdicts = 1;
        let mut ledger = StartLedger::default();
        ledger.note_started("Psylocke", at(0), fingerprint("verifier", &facts));
        ledger.note_ended("Psylocke", at(2_280));
        let after = verifier_after_pass(&ledger);
        assert_eq!(trigger(&facts, after, at(2_310)), Some("1 stale verdict".to_string()));
    }

    #[test]
    fn a_verifier_pass_that_left_second_look_beads_starts_another() {
        let mut facts = empty_facts();
        facts.second_look = 1;
        let mut ledger = StartLedger::default();
        ledger.note_started("Psylocke", at(0), fingerprint("verifier", &facts));
        ledger.note_ended("Psylocke", at(2_280));
        let after = verifier_after_pass(&ledger);
        assert_eq!(trigger(&facts, after, at(2_310)), Some("1 needs second look".to_string()));
    }

    #[test]
    fn the_verifier_still_waits_out_its_wake_interval_after_a_short_pass() {
        let mut facts = empty_facts();
        facts.merged_unverified = 3;
        let mut ledger = StartLedger::default();
        ledger.note_started("Psylocke", at(0), fingerprint("verifier", &facts));
        ledger.note_ended("Psylocke", at(60));
        let after = verifier_after_pass(&ledger);
        assert_eq!(trigger(&facts, after, at(299)), None);
        assert_eq!(trigger(&facts, after, at(300)), Some("3 merged, unverified".to_string()));
    }

    #[test]
    fn the_standby_label_is_a_closed_vocabulary() {
        let facts = empty_facts();
        assert_eq!(standby_label("ux", &facts, agent("ux"), at(0)).as_deref(), Some("→ agreed 0/4"));
        assert_eq!(standby_label("producer", &facts, agent("producer"), at(0)).as_deref(), Some("→ build or bug"));
        assert_eq!(standby_label("verifier", &facts, agent("verifier"), at(0)).as_deref(), Some("→ merged"));
        assert_eq!(standby_label("orchestrator", &facts, agent("orchestrator"), at(0)).as_deref(), Some("→ unranked"));
        // A role this view has no rule for - a consumer's own word - has no cell at all, and
        // that arm is now the catch-all every role in existence falls through (review finding 4).
        assert_eq!(standby_label("stargazer", &facts, agent("stargazer"), at(0)), None);
        // The retired planning roles fall through the same catch-all.
        assert_eq!(standby_label("planner", &facts, agent("planner"), at(0)), None);
        assert_eq!(standby_label("build-design", &facts, agent("build-design"), at(0)), None);
    }

    #[test]
    fn a_peer_started_inside_the_window_holds_the_second_start() {
        let fleet = roster(&[
            ("Xavier", "ux"),
            ("Beast", "ux"),
            ("Rogue", "producer"),
            ("Gambit", "producer"),
            ("Moira", "user-feedback"),
        ]);
        let peers = role_peers("Beast", "ux", &fleet);
        assert_eq!(peers, vec!["Xavier"]);
        // Producers are spaced like any other role (R13, cb-gkhx): two of them started in one
        // tick raced each other's launch preflight, and one session died on startup.
        assert_eq!(role_peers("Rogue", "producer", &fleet), vec!["Gambit"]);
        // A role with one holder has no peers, which is what makes this answer "no" for every
        // role but the UX agents and the builders without naming any of them.
        assert!(role_peers("Moira", "user-feedback", &fleet).is_empty());

        let mut started = BTreeMap::new();
        started.insert("Xavier".to_string(), at(0));
        assert!(role_start_too_soon(&peers, &started, Some(30), at(10)));
        // Strictly less than: a peer started exactly `spacing` seconds ago is not too soon.
        assert!(!role_start_too_soon(&peers, &started, Some(30), at(30)));
        // A spacing of 0 is "never space this role", which falls out of the comparison.
        assert!(!role_start_too_soon(&peers, &started, Some(0), at(0)));
        assert!(!role_start_too_soon(&peers, &started, None, at(0)));
    }

    #[test]
    fn a_declared_spacing_beats_the_default_including_zero() {
        let mut declared = BTreeMap::new();
        assert_eq!(spacing_for("ux", &declared), Some(30));
        assert_eq!(spacing_for("producer", &declared), Some(30));
        assert_eq!(spacing_for("verifier", &declared), None);
        declared.insert("ux".to_string(), 0);
        assert_eq!(spacing_for("ux", &declared), Some(0));
        declared.insert("verifier".to_string(), 90);
        assert_eq!(spacing_for("verifier", &declared), Some(90));
    }

    #[test]
    fn a_spacing_that_is_not_a_whole_number_of_seconds_is_a_third_answer() {
        assert_eq!(parse_spacing("30"), Ok(Some(30)));
        assert_eq!(parse_spacing("  30  "), Ok(Some(30)));
        assert_eq!(parse_spacing(""), Ok(None));
        assert_eq!(parse_spacing("   "), Ok(None));
        assert_eq!(parse_spacing("30s"), Err("30s".to_string()));
        assert_eq!(parse_spacing("4.5"), Err("4.5".to_string()));
        assert_eq!(parse_spacing("-1"), Err("-1".to_string()));
    }

    #[test]
    fn the_end_of_a_pass_is_the_park_or_the_last_sighting() {
        let mut ledger = StartLedger::default();
        assert_eq!(ledger.ended_at("Rogue"), None);
        ledger.note_seen_up("Rogue", at(100));
        assert_eq!(ledger.ended_at("Rogue"), Some(at(100)));
        ledger.note_ended("Rogue", at(200));
        ledger.note_seen_up("Rogue", at(300));
        // The park wins: it is the moment the view actually ended the pass.
        assert_eq!(ledger.ended_at("Rogue"), Some(at(200)));
    }

    #[test]
    fn arming_a_name_does_not_overwrite_a_real_park() {
        let mut ledger = StartLedger::default();
        ledger.note_ended("Xavier", at(100));
        ledger.note_armed("Xavier", at(500));
        assert_eq!(ledger.ended_at("Xavier"), Some(at(100)));

        let mut fresh = StartLedger::default();
        fresh.note_armed("Beast", at(500));
        assert_eq!(fresh.ended_at("Beast"), Some(at(500)));
        // Armed is not started.
        assert_eq!(fresh.started_at("Beast"), None);
    }

    #[test]
    fn the_failure_ledger_forgets_a_start_a_pass_has_survived() {
        // A pass that ran: the end is later than the start it followed.
        let mut ledger = StartLedger::default();
        ledger.set_failures("Xavier", 3);
        ledger.note_started("Xavier", at(100), None);
        ledger.note_ended("Xavier", at(160));
        assert_eq!(ledger.failures("Xavier"), 0);

        // A launch that never became a session leaves the PREVIOUS pass's end behind it.
        let mut stale = StartLedger::default();
        stale.set_failures("Xavier", 3);
        stale.note_started("Xavier", at(100), None);
        stale.note_ended("Xavier", at(40));
        assert_eq!(stale.failures("Xavier"), 3);

        // A name this view never started keeps whatever count it was given.
        let mut unstarted = StartLedger::default();
        unstarted.set_failures("Xavier", 3);
        unstarted.note_ended("Xavier", at(160));
        assert_eq!(unstarted.failures("Xavier"), 3);

        // `note_seen_up` is the fallback end, and clears the same way.
        let mut seen = StartLedger::default();
        seen.set_failures("Storm", 2);
        seen.note_started("Storm", at(100), None);
        seen.note_seen_up("Storm", at(160));
        assert_eq!(seen.failures("Storm"), 0);
    }

    #[test]
    fn a_start_is_recorded_with_what_triggered_it() {
        let mut facts = empty_facts();
        facts.assignable = queued(&["cb-a"]);
        let mut ledger = StartLedger::default();
        ledger.note_started("Rogue", at(10), fingerprint("producer", &facts));
        assert_eq!(ledger.started_at("Rogue"), Some(at(10)));
        assert_eq!(ledger.fingerprint("Rogue"), fingerprint("producer", &facts).as_ref());
        assert_eq!(ledger.started_at_map().get("Rogue"), Some(&at(10)));
    }

    // --- cb-kcs.4.3: the outside roles ---------------------------------------------------------

    fn at_iso(iso: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(iso).unwrap().with_timezone(&Utc)
    }

    fn issue(number: u64, updated: Option<&str>) -> GhIssue {
        GhIssue { number, updated_at: updated.map(at_iso) }
    }

    fn pull(number: u64, updated: Option<&str>, draft: bool, login: Option<&str>) -> GhPull {
        GhPull {
            number,
            updated_at: updated.map(at_iso),
            is_draft: draft,
            author: Some(GhAuthor { login: login.map(str::to_string) }),
        }
    }

    fn snapshot() -> GhSnapshot {
        GhSnapshot {
            issues: vec![
                issue(212, Some("2026-09-01T11:00:00Z")),
                issue(213, Some("2026-09-01T09:00:00Z")),
                issue(214, None),
            ],
            prs: vec![
                pull(244, Some("2026-09-01T11:00:00Z"), false, Some("someone")),
                pull(245, Some("2026-09-01T11:00:00Z"), true, Some("someone")),
                pull(246, Some("2026-09-01T11:00:00Z"), false, Some("navigator")),
                pull(247, Some("2026-09-01T09:00:00Z"), false, Some("someone")),
            ],
            me: Some("navigator".into()),
        }
    }

    fn ux_facts(ux_agreed: usize, implementers: usize) -> TriggerFacts {
        TriggerFacts {
            ux_agreed,
            planning_candidates: cands(&[("ux", vec![("cb-1", 2)])]),
            implementers,
            ..empty_facts()
        }
    }

    #[test]
    fn what_moved_is_measured_against_this_roles_own_pass() {
        let snap = snapshot();
        let ended = Some(at_iso("2026-09-01T10:00:00Z"));
        assert_eq!(gh_moved(&snap, ended), (vec![212], vec![244]));
        assert_eq!(
            gh_moved(&snap, None),
            (Vec::new(), Vec::new()),
            "no end to measure against is nothing moved, in both lists (cb-b4m)"
        );
        let anonymous = GhSnapshot { me: None, ..snapshot() };
        assert_eq!(
            gh_moved(&anonymous, ended),
            (vec![212], Vec::new()),
            "an unknown login excludes every pull request and no issue"
        );
    }

    #[test]
    fn a_linked_bead_that_moved_is_moira_s_too() {
        let linked = vec![
            LinkedBead { id: "cb-3qh".into(), issue: 58, updated_at: at_iso("2026-09-01T11:00:00Z") },
            LinkedBead { id: "cb-old".into(), issue: 59, updated_at: at_iso("2026-09-01T09:00:00Z") },
        ];
        let moved = linked_moved(&linked, Some(at_iso("2026-09-01T10:00:00Z")));
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].id, "cb-3qh");
        assert!(linked_moved(&linked, None).is_empty());
    }

    #[test]
    fn the_cadence_figure_counts_in_minutes_under_a_day() {
        assert_eq!(cadence_figure(3600), "60m");
        assert_eq!(cadence_figure(86399), "1439m");
        assert_eq!(cadence_figure(86400), "24h");
        assert_eq!(cadence("user-feedback"), Some(3600));
        assert_eq!(cadence("reviewer"), Some(3600));
        assert_eq!(cadence("architect"), Some(3600));
        assert_eq!(cadence("ux"), None);
        assert_eq!(cadence_noun("architect"), "sweep");
        assert_eq!(cadence_noun("user-feedback"), "pass");
    }

    /// cb-0n1n: Sage, the QA architect, is a cadence row exactly like Forge's - hourly, a
    /// "sweep", no condition of its own, and no ` gh?` suffix, since it reads no GitHub.
    #[test]
    fn qa_is_an_hourly_sweep_role() {
        assert_eq!(cadence("qa"), Some(3600));
        assert_eq!(cadence_noun("qa"), "sweep");
        let now = at_iso("2026-09-01T12:00:00Z");
        let facts = cadence_facts(GhAnswer::Answered(snapshot()));
        let agent = |ended| AgentFacts {
            role: "qa",
            ended_at: Some(at_iso(ended)),
            started_at: None,
            last_fingerprint: None,
        };
        assert_eq!(trigger(&facts, agent("2026-09-01T11:30:00Z"), now), None, "not due yet");
        assert_eq!(
            trigger(&facts, agent("2026-09-01T11:00:00Z"), now).as_deref(),
            Some("60m since its last sweep")
        );
    }

    #[test]
    fn qa_never_carries_the_gh_suffix() {
        let now = at_iso("2026-09-01T12:00:00Z");
        let facts = cadence_facts(GhAnswer::Failed);
        let agent = AgentFacts {
            role: "qa",
            ended_at: Some(at_iso("2026-09-01T11:43:00Z")),
            started_at: None,
            last_fingerprint: None,
        };
        assert_eq!(standby_label("qa", &facts, agent, now).as_deref(), Some("→ 43m"));
        let unknown = AgentFacts { ended_at: None, ..agent };
        assert_eq!(standby_label("qa", &facts, unknown, now).as_deref(), Some("→ hourly"));
    }

    /// cb-0n1n: only Sage's question expires; every other role keeps cb-0q1, a question that
    /// waits until it is answered.
    #[test]
    fn only_qa_declares_a_question_expiry() {
        assert_eq!(question_expiry("qa", &BTreeMap::new()), Some(3600));
        for role in [
            "architect", "user-feedback", "reviewer", "verifier", "orchestrator", "ux",
            "producer",
        ] {
            assert_eq!(question_expiry(role, &BTreeMap::new()), None, "{role}");
        }
    }

    fn declared(pairs: &[(&str, u64)]) -> BTreeMap<String, u64> {
        pairs.iter().map(|(role, seconds)| ((*role).to_string(), *seconds)).collect()
    }

    /// cb-kmxs: a project's `role_cadence_<role>` replaces the built-in hour for that role, and
    /// only for it.
    #[test]
    fn a_declared_cadence_replaces_the_hour() {
        let now = at_iso("2026-09-01T12:00:00Z");
        let facts = cadence_facts(GhAnswer::Answered(snapshot()))
            .with_cadences(declared(&[("architect", 60)]));
        let agent = |role, ended| AgentFacts {
            role,
            ended_at: Some(at_iso(ended)),
            started_at: None,
            last_fingerprint: None,
        };
        assert_eq!(trigger(&facts, agent("architect", "2026-09-01T11:59:01Z"), now), None, "59s");
        assert_eq!(
            trigger(&facts, agent("architect", "2026-09-01T11:59:00Z"), now).as_deref(),
            Some("1m since its last sweep")
        );
        assert_eq!(
            trigger(&facts, agent("qa", "2026-09-01T11:30:00Z"), now),
            None,
            "an undeclared role keeps the hour"
        );
    }

    #[test]
    fn a_cadence_is_declared_only_for_a_cadence_role() {
        let declared = declared(&[("qa", 60), ("ux", 60), ("verifier", 0)]);
        assert_eq!(cadence_for("qa", &declared), Some(60));
        assert_eq!(cadence_for("architect", &declared), Some(3600));
        assert_eq!(cadence_for("ux", &declared), None, "a condition role gains no clock");
        assert_eq!(cadence_for("verifier", &declared), None);
        assert_eq!(cadence_for("reviewer", &self::declared(&[("reviewer", 0)])), Some(0));
    }

    #[test]
    fn the_cadence_countdown_counts_the_declared_cadence() {
        let now = at_iso("2026-09-01T12:00:00Z");
        let facts = cadence_facts(GhAnswer::Answered(snapshot()))
            .with_cadences(declared(&[("qa", 1800)]));
        let agent = AgentFacts {
            role: "qa",
            ended_at: Some(at_iso("2026-09-01T11:43:00Z")),
            started_at: None,
            last_fingerprint: None,
        };
        assert_eq!(standby_label("qa", &facts, agent, now).as_deref(), Some("→ 13m"));
        let unknown = AgentFacts { ended_at: None, ..agent };
        assert_eq!(standby_label("qa", &facts, unknown, now).as_deref(), Some("→ every 30m"));
    }

    #[test]
    fn the_question_expiry_follows_the_declared_cadence() {
        assert_eq!(question_expiry("qa", &declared(&[("qa", 90)])), Some(90));
        assert_eq!(question_expiry("architect", &declared(&[("architect", 90)])), None);
    }

    #[test]
    fn the_countdown_is_spaced_like_the_conditions() {
        assert_eq!(countdown(2580), "→ 43m");
        assert_eq!(countdown(75840), "→ 21h04");
        assert_eq!(countdown(0), "→ due");
        assert_eq!(countdown(-5), "→ due");
    }

    fn cadence_facts(gh: GhAnswer) -> TriggerFacts {
        let mut facts = TriggerFacts::derive(&WorkBuckets::default(), &[], &std::collections::BTreeSet::new(), |_| false, gh, 1);
        facts.linked = Vec::new();
        facts
    }

    #[test]
    fn a_cadence_row_counts_down_and_says_when_gh_is_down() {
        let now = at_iso("2026-09-01T12:00:00Z");
        let ended = at_iso("2026-09-01T11:43:00Z"); // 17 minutes ago: 43 to the hourly floor
        for role in ["user-feedback", "reviewer", "architect"] {
            let gh_role = role != "architect";
            for (answer, suffix) in [
                (GhAnswer::Answered(snapshot()), ""),
                (GhAnswer::Unanswered, ""),
                (GhAnswer::Failed, if gh_role { " gh?" } else { "" }),
            ] {
                let facts = cadence_facts(answer);
                let agent = AgentFacts {
                    role,
                    ended_at: Some(ended),
                    started_at: None,
                    last_fingerprint: None,
                };
                assert_eq!(
                    standby_label(role, &facts, agent, now).as_deref(),
                    Some(format!("→ 43m{suffix}").as_str()),
                    "{role} with an end counts down"
                );
                let unknown = AgentFacts { ended_at: None, ..agent };
                assert_eq!(
                    standby_label(role, &facts, unknown, now).as_deref(),
                    Some(format!("→ hourly{suffix}").as_str()),
                    "{role} with no end names its floor"
                );
            }
        }
    }

    fn outside_facts(gh: GhAnswer, linked: Vec<LinkedBead>) -> TriggerFacts {
        let mut facts = cadence_facts(gh);
        facts.linked = linked;
        facts
    }

    #[test]
    fn the_widest_cadence_cell_is_wider_than_the_bead_floor() {
        // The plan's one thing to check rather than assume: the widest cadence cell is wider
        // than a `BEAD_FLOOR` of ten, and it is the COLUMN that grows (review finding 5). The
        // plan and the review both said thirteen cells; it is twelve - `→`, a space, six, a
        // space, three - which is why this is a measurement rather than a sentence.
        let facts = cadence_facts(GhAnswer::Failed);
        let agent = AgentFacts {
            role: "user-feedback",
            ended_at: None,
            started_at: None,
            last_fingerprint: None,
        };
        let cell = standby_label("user-feedback", &facts, agent, at_iso("2026-09-01T12:00:00Z"))
            .expect("a cadence role always has a cell");
        assert_eq!(cell, "→ hourly gh?");
        assert_eq!(unicode_width::UnicodeWidthStr::width(cell.as_str()), 12);
    }

    #[test]
    fn the_outside_roles_answer_their_own_condition() {
        let now = at_iso("2026-09-01T12:00:00Z");
        let ended = at_iso("2026-09-01T10:30:00Z");
        let linked = vec![LinkedBead {
            id: "cb-3qh".into(),
            issue: 58,
            updated_at: at_iso("2026-09-01T11:45:00Z"),
        }];
        let row = |role| AgentFacts {
            role,
            ended_at: Some(ended),
            started_at: None,
            last_fingerprint: None,
        };

        let facts = outside_facts(GhAnswer::Answered(snapshot()), linked.clone());
        assert_eq!(
            trigger(&facts, row("user-feedback"), now).as_deref(),
            Some("issue #212 moved"),
            "an issue is a person waiting, and comes first"
        );
        assert_eq!(
            trigger(&facts, row("reviewer"), now).as_deref(),
            Some("PR #244 moved")
        );
        let fresh_forge = AgentFacts {
            role: "architect",
            ended_at: Some(at_iso("2026-09-01T11:30:00Z")),
            started_at: None,
            last_fingerprint: None,
        };
        assert_eq!(
            trigger(&facts, fresh_forge, now),
            None,
            "Forge has no condition: an issue and a pull request are nothing to it"
        );

        // gh down, so only the linked ledger is left of Moira's trigger.
        let blind = outside_facts(GhAnswer::Failed, linked);
        assert_eq!(
            trigger(&blind, row("user-feedback"), now).as_deref(),
            Some("bead cb-3qh moved (issue #58)")
        );
        let fresh_cypher = AgentFacts {
            role: "reviewer",
            ended_at: Some(at_iso("2026-09-01T11:30:00Z")),
            started_at: None,
            last_fingerprint: None,
        };
        assert_eq!(
            trigger(&blind, fresh_cypher, now),
            None,
            "a gh that failed leaves Cypher nothing but his floor"
        );

        // Nothing moved at all, and the floor not yet due: no start.
        let quiet = outside_facts(GhAnswer::Failed, Vec::new());
        let recent = AgentFacts {
            role: "user-feedback",
            ended_at: Some(at_iso("2026-09-01T11:30:00Z")),
            started_at: None,
            last_fingerprint: None,
        };
        assert_eq!(trigger(&quiet, recent, now), None);
        let due = |role| AgentFacts {
            role,
            ended_at: Some(at_iso("2026-09-01T11:00:00Z")),
            started_at: None,
            last_fingerprint: None,
        };
        assert_eq!(
            trigger(&quiet, due("architect"), now).as_deref(),
            Some("60m since its last sweep")
        );
        assert_eq!(
            trigger(&quiet, due("user-feedback"), now).as_deref(),
            Some("60m since its last pass")
        );
        assert_eq!(
            trigger(&quiet, due("reviewer"), now).as_deref(),
            Some("60m since its last pass")
        );
    }

    #[test]
    fn the_backoff_schedule_indexes_by_failures_before_the_start() {
        for (failures, wait) in [(0, 0), (1, 0), (2, 30), (3, 120), (4, 600), (9, 600)] {
            assert_eq!(retry_delay(failures), wait, "failures {failures}");
        }
    }

    #[test]
    fn a_wait_is_measured_from_the_failed_start() {
        // Never started: nothing to wait out.
        assert_eq!(retry_wait(3, None, at(0)), 0);
        // 120s owed from the start at 0, 30s gone.
        assert_eq!(retry_wait(3, Some(at(0)), at(30)), 90);
        // Already elapsed, and never negative.
        assert_eq!(retry_wait(3, Some(at(0)), at(600)), 0);
        // One failure waits nothing at all.
        assert_eq!(retry_wait(1, Some(at(0)), at(0)), 0);
    }

    #[test]
    fn a_retry_figure_never_names_a_smaller_wait_than_is_left() {
        for (seconds, figure) in [
            (0, "0s"),
            (45, "45s"),
            (59, "59s"),
            (60, "1m"),
            (61, "2m"),
            (600, "10m"),
        ] {
            assert_eq!(retry_figure(seconds), figure, "{seconds} seconds");
        }
    }

    #[test]
    fn a_start_that_left_no_end_after_it_failed() {
        // A pass that ran leaves an end later than its start.
        assert!(!start_failed(Some(at(0)), Some(at(10))));
        // An end at the same moment is the PREVIOUS pass's end: the start produced nothing.
        assert!(start_failed(Some(at(10)), Some(at(10))));
        assert!(start_failed(Some(at(10)), Some(at(5))));
        assert!(start_failed(Some(at(10)), None));
        // Never started here: not a failure of this view's.
        assert!(!start_failed(None, Some(at(5))));
        assert!(!start_failed(None, None));
    }

    #[test]
    fn five_in_a_row_is_where_it_stops() {
        assert!(!give_up(false, 9));
        assert!(!give_up(true, 3));
        assert!(give_up(true, 4));
        assert!(give_up(true, 7));
    }

    #[test]
    fn the_retry_cell_is_the_arrow_the_figure_and_the_count() {
        assert_eq!(retry_label(2, 30), "\u{21bb} retry in 30s, 2 failed");
        assert_eq!(retry_label(3, 120), "\u{21bb} retry in 2m, 3 failed");
        assert_eq!(retry_label(0, 30), "\u{21bb} retry in 30s");
    }

    #[test]
    fn a_backing_off_row_counts_down_ahead_of_its_condition() {
        // A full buffer: the condition is false, and the countdown wins anyway.
        let facts = ux_facts(4, 4);
        assert_eq!(
            standby_cell("ux", &facts, agent("ux"), at(0), 3, 120).as_deref(),
            Some("\u{21bb} retry in 2m, 3 failed")
        );
        assert_eq!(
            standby_cell("ux", &facts, agent("ux"), at(0), 0, 0).as_deref(),
            standby_label("ux", &facts, agent("ux"), at(0)).as_deref()
        );
        assert_eq!(
            standby_cell("producer", &facts, agent("producer"), at(0), 0, 0).as_deref(),
            Some("\u{2192} build or bug")
        );
        // A cadence role backs off the same way, and its own cell is what the countdown replaces
        // (cb-kcs.4.3 gave every armable role a cell; a role this view has no rule for still has
        // none, and none is invented for it).
        assert_eq!(
            standby_cell("user-feedback", &facts, agent("user-feedback"), at(0), 3, 120).as_deref(),
            Some("\u{21bb} retry in 2m, 3 failed")
        );
        assert_eq!(
            standby_cell("user-feedback", &facts, agent("user-feedback"), at(0), 0, 0).as_deref(),
            Some("\u{2192} hourly")
        );
        assert_eq!(standby_cell("stargazer", &facts, agent("stargazer"), at(0), 3, 120), None);
    }

    #[test]
    fn the_give_up_notice_is_the_sentence_the_navigator_approved() {
        assert_eq!(
            give_up_notice("Xavier", 5),
            "Xavier: 5 starts produced no pass; the view has stopped trying."
        );
    }

    #[test]
    fn the_cadence_floor_is_not_held_by_the_unchanged_work_guard() {
        let now = at_iso("2026-09-01T12:00:00Z");
        let facts = outside_facts(GhAnswer::Failed, Vec::new());
        assert_eq!(fingerprint("architect", &facts), None, "and stays None");
        let agent = AgentFacts {
            role: "architect",
            ended_at: Some(at_iso("2026-09-01T11:00:00Z")),
            started_at: Some(at_iso("2026-09-01T10:00:00Z")),
            last_fingerprint: None,
        };
        assert_eq!(
            trigger(&facts, agent, now).as_deref(),
            Some("60m since its last sweep"),
            "a clock is not evidence about the fleet, so nothing holds it"
        );
    }

    #[test]
    fn the_cadence_floor_still_obeys_the_wake_interval() {
        let now = at_iso("2026-09-01T12:00:00Z");
        let facts = outside_facts(GhAnswer::Failed, Vec::new());
        let agent = AgentFacts {
            role: "architect",
            ended_at: Some(at_iso("2026-09-01T11:00:00Z")),
            started_at: Some(at_iso("2026-09-01T11:59:50Z")),
            last_fingerprint: None,
        };
        assert_eq!(trigger(&facts, agent, now), None, "started ten seconds ago");
    }

    #[test]
    fn the_ledger_counts_consecutive_failed_starts() {
        let mut ledger = StartLedger::default();
        assert_eq!(ledger.failures("Rogue"), 0);
        ledger.set_failures("Rogue", 3);
        assert_eq!(ledger.failures("Rogue"), 3);
        ledger.clear_failures("Rogue");
        assert_eq!(ledger.failures("Rogue"), 0);
    }

    #[test]
    fn clearing_a_count_leaves_the_start_and_end_alone() {
        let mut ledger = StartLedger::default();
        ledger.note_started("Rogue", at(10), None);
        ledger.note_ended("Rogue", at(20));
        ledger.set_failures("Rogue", 2);
        ledger.clear_failures("Rogue");
        assert_eq!(ledger.started_at("Rogue"), Some(at(10)));
        assert_eq!(ledger.ended_at("Rogue"), Some(at(20)));
    }

    // --- the start decision (cb-tnrx) ------------------------------------------------------

    /// Facts with BUGS as the builders' queue and nothing else on the board.
    fn bug_queue(bugs: &[&str]) -> TriggerFacts {
        let mut facts = facts_for(Vec::new(), &[]);
        facts.assignable = queued(bugs).into_iter().map(|c| Candidate { bug: true, ..c }).collect();
        facts
    }

    /// A producer with no history, nobody to race and no stop flag: the start every guard lets
    /// through. Each case changes the one field its guard reads.
    fn plain_inputs<'a>(
        agent: AgentFacts<'a>,
        started_at: &'a BTreeMap<String, DateTime<Utc>>,
    ) -> StartInputs<'a> {
        StartInputs { agent, flagged: false, failures: 0, peers: &[], started_at, spacing: None }
    }

    fn no_starts() -> BTreeMap<String, DateTime<Utc>> {
        BTreeMap::new()
    }

    #[test]
    fn start_decision_holds_a_row_whose_trigger_is_false() {
        let starts = no_starts();
        let decision =
            start_decision(&bug_queue(&[]), plain_inputs(agent_of("producer"), &starts), at(0));
        assert_eq!(decision.action, StartAction::Hold);
        assert_eq!(decision.guards, StartGuards::default());
    }

    #[test]
    fn start_decision_starts_a_due_row_with_the_first_bead() {
        let starts = no_starts();
        let facts = bug_queue(&["cb-a", "cb-b"]);
        let decision = start_decision(&facts, plain_inputs(agent_of("producer"), &starts), at(0));
        assert_eq!(
            decision.action,
            StartAction::Start {
                reason: "2 buildable, unclaimed".into(),
                bead: Some("cb-a".into()),
                failures: 0,
                fingerprint: fingerprint("producer", &facts).map(|p| p.handed(Some("cb-a"))),
            }
        );
        assert_eq!(decision.guards.reason.as_deref(), Some("2 buildable, unclaimed"));
    }

    #[test]
    fn start_decision_starts_a_cadence_role_with_no_bead() {
        let starts = no_starts();
        let agent = AgentFacts { ended_at: Some(at(0)), ..agent_of("architect") };
        let decision = start_decision(&bug_queue(&[]), plain_inputs(agent, &starts), at(3600));
        let StartAction::Start { bead, fingerprint, .. } = decision.action else {
            panic!("the floor is due: {:?}", decision.action)
        };
        assert_eq!(bead, None);
        assert_eq!(fingerprint, None, "a clock role is never compared against the board");
    }

    #[test]
    fn start_decision_reports_a_trigger_held_by_unchanged_work() {
        let starts = no_starts();
        let facts = bug_queue(&["cb-a"]);
        let last = fingerprint("producer", &facts).unwrap();
        let agent = AgentFacts {
            started_at: Some(at(0)),
            ended_at: Some(at(700)),
            last_fingerprint: Some(&last),
            ..agent_of("producer")
        };
        let decision = start_decision(&facts, plain_inputs(agent, &starts), at(800));
        assert_eq!(decision.action, StartAction::Hold);
        assert!(decision.guards.held_by_guard);
        assert_eq!(decision.guards.reason, None);
    }

    #[test]
    fn start_decision_never_starts_a_flagged_row() {
        let starts: BTreeMap<String, DateTime<Utc>> = [("Rogue".to_string(), at(0))].into();
        let facts = bug_queue(&["cb-a"]);
        // And a failed start still inside its wait: neither spacing nor backoff is asked.
        let mut inputs = StartInputs {
            flagged: true,
            peers: &["Rogue"],
            spacing: Some(60),
            failures: 2,
            ..plain_inputs(agent_of("producer"), &starts)
        };
        inputs.agent.started_at = Some(at(5));
        let decision = start_decision(&facts, inputs, at(10));
        assert_eq!(decision.action, StartAction::Hold);
        assert!(decision.guards.flagged);
        assert!(!decision.guards.spaced_out, "a flagged row's spacing is not asked");
        assert!(!decision.guards.backed_off);
    }

    #[test]
    fn start_decision_spaces_out_a_peer_started_too_recently() {
        let starts: BTreeMap<String, DateTime<Utc>> = [("Rogue".to_string(), at(0))].into();
        let facts = bug_queue(&["cb-a"]);
        // A failed start still inside its wait too: a spaced-out row's backoff is not asked.
        let mut inputs = StartInputs {
            peers: &["Rogue"],
            spacing: Some(60),
            failures: 2,
            ..plain_inputs(agent_of("producer"), &starts)
        };
        inputs.agent.started_at = Some(at(50));
        let decision = start_decision(&facts, inputs, at(59));
        assert_eq!(decision.action, StartAction::Hold);
        assert!(decision.guards.spaced_out);
        assert!(!decision.guards.backed_off, "a spaced-out row's backoff is not asked");

        let inputs = StartInputs {
            peers: &["Rogue"],
            spacing: Some(60),
            ..plain_inputs(agent_of("producer"), &starts)
        };
        let decision = start_decision(&facts, inputs, at(60));
        assert!(!decision.guards.spaced_out, "exactly the spacing is not too soon");
        assert!(matches!(decision.action, StartAction::Start { .. }));
    }

    #[test]
    fn start_decision_backs_off_after_a_failed_start() {
        let starts = no_starts();
        // Started ten seconds ago and never ended: a launch that produced no pass, with two
        // failures behind it, so thirty seconds are owed. A producer's wake interval is 0, so the
        // trigger itself is true and the backoff is what holds it.
        let mut inputs = plain_inputs(agent_of("producer"), &starts);
        inputs.agent.started_at = Some(at(690));
        inputs.failures = 2;
        let decision = start_decision(&bug_queue(&["cb-a"]), inputs, at(700));
        assert!(decision.guards.reason.is_some());
        assert!(decision.guards.backed_off);
        assert_eq!(decision.action, StartAction::Hold);
    }

    #[test]
    fn start_decision_counts_a_failed_start_into_the_next_one() {
        let starts = no_starts();
        let mut inputs = plain_inputs(agent_of("producer"), &starts);
        inputs.agent.started_at = Some(at(0));
        inputs.failures = 2;
        let decision = start_decision(&bug_queue(&["cb-a"]), inputs, at(31));
        let StartAction::Start { failures, .. } = decision.action else {
            panic!("the thirty seconds are spent: {:?}", decision.action)
        };
        assert_eq!(failures, 3, "counted before the launch, from what the last start did");
    }

    #[test]
    fn start_decision_resets_the_count_after_a_pass_ran() {
        let starts = no_starts();
        let mut inputs = plain_inputs(agent_of("producer"), &starts);
        inputs.agent.started_at = Some(at(0));
        inputs.agent.ended_at = Some(at(50));
        inputs.failures = 3;
        let decision = start_decision(&bug_queue(&["cb-a"]), inputs, at(60));
        let StartAction::Start { failures, .. } = decision.action else {
            panic!("nothing is owed after a pass that ran: {:?}", decision.action)
        };
        assert_eq!(failures, 0);
    }

    #[test]
    fn start_decision_gives_up_on_the_fifth_failed_start() {
        let starts = no_starts();
        let mut inputs = plain_inputs(agent_of("producer"), &starts);
        inputs.agent.started_at = Some(at(0));
        inputs.failures = 4;
        let decision = start_decision(&bug_queue(&["cb-a"]), inputs, at(599));
        assert_eq!(decision.action, StartAction::Hold, "the tenth minute is still owed");
        assert!(decision.guards.backed_off);

        let mut inputs = plain_inputs(agent_of("producer"), &starts);
        inputs.agent.started_at = Some(at(0));
        inputs.failures = 4;
        let decision = start_decision(&bug_queue(&["cb-a"]), inputs, at(600));
        assert_eq!(decision.action, StartAction::GiveUp { total: 5 });
    }

    /// cb-r9ac, without a pty: the fingerprint a start records is the queue as the pass FOUND it,
    /// handed bead included, so a pass that did exactly its one bead reads as changed and the
    /// only builder is not held while candidates wait.
    #[test]
    fn start_decision_fingerprints_the_queue_as_found() {
        let starts = no_starts();
        let mut facts = bug_queue(&["cb-a", "cb-b"]);
        let decision = start_decision(&facts, plain_inputs(agent_of("producer"), &starts), at(0));
        let StartAction::Start { bead: Some(bead), fingerprint: print, .. } = decision.action else {
            panic!("the producer is due: {:?}", decision.action)
        };
        assert_eq!(
            print,
            fingerprint("producer", &bug_queue(&["cb-a", "cb-b"])).map(|p| p.handed(Some("cb-a")))
        );
        // What the edge does with a launch that succeeded, in its order.
        facts.take(&bead);
        let mut ledger = StartLedger::default();
        ledger.note_started("Rogue", at(0), print);
        ledger.note_ended("Rogue", at(600));

        // The pass closed cb-a; the board still lists cb-b.
        let live = bug_queue(&["cb-b"]);
        let agent = AgentFacts {
            role: "producer",
            ended_at: ledger.ended_at("Rogue"),
            started_at: ledger.started_at("Rogue"),
            last_fingerprint: ledger.fingerprint("Rogue"),
        };
        assert!(!held_by_unchanged_work(&live, agent), "the pass changed what the role reads");
        assert!(trigger(&live, agent, at(605)).is_some(), "the remaining bug starts the next pass");

        // The pass gave its bead back untouched: the queue is as it was found, and the guard holds.
        let untouched = bug_queue(&["cb-a", "cb-b"]);
        assert!(held_by_unchanged_work(&untouched, agent));
    }
}
