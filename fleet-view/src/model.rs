//! Pure parsing and derivation, ported from `emacs/cerebro.el` behavior rather than its
//! representation:
//!
//! - roster order and kinds: `cerebro--parse-fleet` (`emacs/cerebro.el:117-129`)
//! - marker name/root matching, GNU/Linux escaped spaces, consumer isolation, wrapper
//!   collapse: `emacs/cerebro.el:153-319`
//! - tri-state pid liveness and state mapping: `emacs/cerebro.el:414-560`,
//!   `emacs/cerebro.el:3191-3253`
//! - bead buckets and their precedence/exclusions: `emacs/cerebro.el:4652-4764`
//!
//! Reader I/O lives in `crate::readers`; nothing here touches a file or a subprocess.
//!
//! Marker parser contract: subscribed to `tests/lib/session-args.cases` via
//! `scripts/marker-readers`, and pinned by the `session_marker_cases_match_all_rows` test below.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

// --- Roster -----------------------------------------------------------------------------------

/// Whether a roster row is a role held by one interactive session, or an implementer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum AgentKind {
    Interactive,
    Implementer,
}

/// The board-routing capability a role declares in `role-policies.tsv`.
///
/// The table is shared with the shell fleet: role names choose agent definitions,
/// while policies choose queues and work lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RolePolicy {
    None,
    Ux,
    Producer,
}

impl RolePolicy {
    /// Every `(role, policy word)` row of the table, in file order.
    fn rows() -> impl Iterator<Item = (&'static str, &'static str)> {
        include_str!("../../role-policies.tsv").lines().filter_map(|line| {
            let line = line.trim();
            (!line.is_empty() && !line.starts_with('#')).then(|| line.split_once('\t')).flatten()
        })
    }

    /// The roles the table declares: the one list the view asks per-role questions of.
    pub fn declared_roles() -> Vec<&'static str> {
        Self::rows().map(|(role, _)| role).collect()
    }

    pub fn for_role(role: &str) -> Self {
        Self::rows()
            .find_map(|(name, policy)| (name == role).then_some(policy))
            .map_or(Self::None, |policy| match policy {
                "ux" => Self::Ux,
                "producer" => Self::Producer,
                _ => Self::None,
            })
    }

    pub fn is_builder(self) -> bool {
        matches!(self, Self::Producer)
    }

    pub fn is_planning(self) -> bool {
        matches!(self, Self::Ux)
    }
}

/// Roles that claim a bead and receive a prepared worktree.
pub fn is_builder_role(role: &str) -> bool {
    RolePolicy::for_role(role).is_builder()
}

/// One row of `scripts/roster`, in file order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RosterEntry {
    pub name: String,
    pub role: String,
    pub kind: AgentKind,
}

/// A failure to parse a whole roster or process-scan source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelError {
    MalformedRoster { line: usize, message: String },
    MalformedProcess { line: usize, message: String },
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ModelError::MalformedRoster { line, message } => {
                write!(f, "malformed roster row at line {line}: {message}")
            }
            ModelError::MalformedProcess { line, message } => {
                write!(f, "malformed process row at line {line}: {message}")
            }
        }
    }
}

impl std::error::Error for ModelError {}

/// Parse `scripts/roster`'s output into roster entries, preserving order.
///
/// Blank lines are skipped. Any other row must be exactly `NAME<TAB>ROLE<TAB>KIND`, with KIND
/// one of `interactive`/`implementer` — a malformed row is an error, never a silent drop, so a
/// torn read or a roster typo cannot quietly shrink the fleet.
pub fn parse_roster(output: &str) -> Result<Vec<RosterEntry>, ModelError> {
    let mut rows = Vec::new();
    for (idx, line) in output.split('\n').enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() != 3 {
            return Err(ModelError::MalformedRoster {
                line: idx + 1,
                message: format!("expected NAME<TAB>ROLE<TAB>KIND, got: {line:?}"),
            });
        }
        let kind = match fields[2] {
            "interactive" => AgentKind::Interactive,
            "implementer" => AgentKind::Implementer,
            other => {
                return Err(ModelError::MalformedRoster {
                    line: idx + 1,
                    message: format!("unknown kind {other:?}, expected interactive or implementer"),
                })
            }
        };
        rows.push(RosterEntry {
            name: fields[0].to_string(),
            role: fields[1].to_string(),
            kind,
        });
    }
    Ok(rows)
}

// --- Process scan -------------------------------------------------------------------------------

/// One row of `ps -axo pid=,ppid=,args=`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessRow {
    pub pid: u32,
    pub ppid: Option<u32>,
    pub args: String,
}

/// Parse padded, headerless `ps -axo pid=,ppid=,args=` output.
///
/// Every field is right-justified and column-padded to the widest value across all rows, so a
/// naive single-space split rejects ordinary rows once any pid or ppid needs fewer digits than
/// its neighbour. This walks past the leading padding, the pid's digits, the whitespace run that
/// follows, and the ppid's digits (absent is possible - not every platform reports a ppid, and
/// `ProcessRow::ppid` reflects that), then takes the remainder verbatim as the command line -
/// preserving any internal padding it may itself contain, since that padding belongs to the
/// process's own argv rather than to the table.
pub fn parse_processes(output: &str) -> Result<Vec<ProcessRow>, ModelError> {
    let mut rows = Vec::new();
    for (idx, line) in output.split('\n').enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match parse_process_line(line) {
            Some(row) => rows.push(row),
            None => {
                return Err(ModelError::MalformedProcess {
                    line: idx + 1,
                    message: format!("expected a leading pid, got: {line:?}"),
                })
            }
        }
    }
    Ok(rows)
}

fn parse_process_line(line: &str) -> Option<ProcessRow> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let pid_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == pid_start {
        return None;
    }
    let pid: u32 = line[pid_start..i].parse().ok()?;

    let sep_start = i;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i == sep_start {
        // A pid with nothing after it at all - no ppid column, no args column.
        return Some(ProcessRow {
            pid,
            ppid: None,
            args: String::new(),
        });
    }

    let ppid_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let ppid = if i > ppid_start {
        line[ppid_start..i].parse().ok()
    } else {
        None
    };

    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }

    Some(ProcessRow {
        pid,
        ppid,
        args: line[i..].to_string(),
    })
}

// --- Session marker -----------------------------------------------------------------------------

/// The tri-state answer to "is this one process cerebro's own marked session of NAME at ROOT?"
///
/// `emacs/cerebro.el:3191-3253` (`cerebro--session-liveness`) builds all three from the same
/// two-part test - does the field name this agent, and does it root the marker at this consumer:
///
/// - `Dead` — the field does not carry the marker naming this agent at all. Not proof of death,
///   only absence of evidence; a bare pid number is never trusted alone (a recycled pid can land
///   on someone else's process).
/// - `Unverified` — the field names this agent, but does not root the marker at this consumer's
///   own root (a wrapper can rewrite the discriminator away while leaving the agent's name
///   intact). There is no evidence against this being the session in question, only an absence of
///   proof beyond the name.
/// - `Proven` — the field names this agent AND roots the marker at this consumer. Exactly what
///   "alive" meant before the tri-state distinction existed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionLiveness {
    Proven,
    Unverified,
    Dead,
}

/// Display-only backslash-escaped spaces, folded back to plain spaces before any comparison.
///
/// GNU/Linux's `process-attributes` (and the `ps` output this crate reads instead) escape-quotes
/// the whitespace inside a single argv entry, so the very same session's marker reads
/// `This\ session\ is\ ...` there and `This session is ...` on macOS
/// (`emacs/cerebro.el:153-166`). Folding first means every needle below is spelled once, in its
/// plain form, rather than as a regex that has to know about the escape.
fn normalize_marker_spelling(field: &str) -> String {
    field.replace("\\ ", " ")
}

/// The needle naming NAME as this marker's agent: the sentence's opening, through the space after
/// "rooted at". Ending there (rather than at NAME alone) is what makes a name that is a prefix of
/// another (Cyclops / Cyclopsly) fail to match, the same guarantee the elisp reader's regexp
/// bought with the text that follows the name.
fn name_needle(name: &str) -> String {
    format!("This session is {name} of the cerebro fleet rooted at ")
}

/// The needle rooting the marker at ROOT: "cerebro fleet rooted at ROOT/", with ROOT normalized
/// to an absolute path carrying exactly one trailing slash, so `/repos/x` cannot match a sibling
/// checkout `/repos/x-hud` (`emacs/cerebro.el:220-260`).
fn root_needle(root: &Path) -> String {
    let canonical = root.to_string_lossy();
    let trimmed = canonical.trim_end_matches('/');
    format!("cerebro fleet rooted at {trimmed}/")
}

/// The whole marker sentence for NAME at ROOT, composed from the two needles above.
///
/// Test-only, and deliberately built rather than typed: `scripts/marker-readers` holds every file
/// that spells the sentence to being a declared reader, and this crate's one declared spelling is
/// the needles in this file. A fixture elsewhere in the crate asks for the sentence here instead
/// of writing a fourth copy of it.
#[cfg(test)]
pub(crate) fn marker_sentence(name: &str, root: &Path) -> String {
    fixture_marker_sentence(name, root)
}

/// The same sentence for fixtures outside this crate (the web console's tests), so they compose
/// it from these needles rather than typing another copy of it.
pub fn fixture_marker_sentence(name: &str, root: &Path) -> String {
    format!(
        "{}{}/.",
        name_needle(name),
        root.to_string_lossy().trim_end_matches('/')
    )
}

/// The agent whose marker sentence TEXT carries, rooted at ROOT: the name between the name
/// needle's two halves, accepted only where that same sentence goes on to root it at ROOT. A transcript names its
/// session this way and no other, so this is how a reader learns whose transcript it holds.
pub fn marker_agent(text: &str, root: &Path) -> Option<String> {
    let normalized = normalize_marker_spelling(text);
    let needle = name_needle("\0");
    let (opening, closing) = needle.split_once('\0')?;
    let mut rest = normalized.as_str();
    while let Some(at) = rest.find(opening) {
        let after = &rest[at + opening.len()..];
        if let Some(end) = after.find(closing) {
            let name = &after[..end];
            // The name's own sentence must carry the root: one needle here and the other in some
            // other sentence of the same text is not a session of this fleet.
            let rooted = format!("{}{}/", name_needle(name), root.to_string_lossy().trim_end_matches('/'));
            if !name.is_empty() && !name.contains(char::is_whitespace) && rest[at..].starts_with(&rooted)
            {
                return Some(name.to_string());
            }
        }
        rest = after;
    }
    None
}

/// Tri-state liveness for one process's command-line field as NAME's session of the fleet at
/// ROOT. `--name` alone is never evidence (a Claude Code flag, still passed, proves nothing); the
/// marker sentence `scripts/launch` opens every session's prompt with is the only proof.
pub fn session_liveness(args: &str, name: &str, root: &Path) -> SessionLiveness {
    let normalized = normalize_marker_spelling(args);
    if !normalized.contains(&name_needle(name)) {
        return SessionLiveness::Dead;
    }
    if normalized.contains(&root_needle(root)) {
        SessionLiveness::Proven
    } else {
        SessionLiveness::Unverified
    }
}

/// Every process in PROCESSES whose field is a `Proven` session of NAME at ROOT, collapsed to
/// leaves: a session is a process tree rather than a process (a launcher shim spawning the real
/// binary as its own child passes the whole argv down to both), so a process that is the parent
/// of another matched process is dropped, retaining only the leaf pid
/// (`cerebro--drop-wrappers`, `emacs/cerebro.el:270-300`).
fn live_leaf_pids(name: &str, root: &Path, processes: &[ProcessRow]) -> Vec<u32> {
    let matched: Vec<&ProcessRow> = processes
        .iter()
        .filter(|p| session_liveness(&p.args, name, root) == SessionLiveness::Proven)
        .collect();
    matched
        .iter()
        .filter(|p| !matched.iter().any(|q| q.ppid == Some(p.pid)))
        .map(|p| p.pid)
        .collect()
}

/// `pub` for `readers::read_sweep_snapshot`, which needs the answer for a row whose state file
/// did NOT parse: `derive_fleet` reports such a row as `Invalid` with no pid, and a sweep that
/// read that as "not running" would offer an `unclaim` against a working implementer - the exact
/// failure `cerebro--stalled-finding`'s membership test exists to prevent.
pub fn any_live(name: &str, root: &Path, processes: &[ProcessRow]) -> bool {
    processes
        .iter()
        .any(|p| session_liveness(&p.args, name, root) == SessionLiveness::Proven)
}

// --- State files ----------------------------------------------------------------------------

/// One agent's own `.cerebro/state/<name>.state.json`, deserialized.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct StateRecord {
    pub state: String,
    pub phase: Option<String>,
    pub bead: Option<String>,
    pub since: DateTime<Utc>,
    pub phase_since: Option<DateTime<Utc>>,
    pub pid: u32,
    /// When this session's most recent turn ended, if it has not started another since (cb-ykz.1).
    /// `None` means a turn is in progress, or none has ever ended. Stamped by
    /// `scripts/agent-turn` from a `Stop` hook and cleared by every `scripts/agent-state` write.
    /// Nothing derives from it yet.
    ///
    /// No `#[serde(default)]`: serde deserializes a missing `Option<T>` to `None`, so a state file
    /// written by an older `agent-state` parses exactly as before —
    /// `state_record_without_turn_ended_parses` is what pins that.
    pub turn_ended: Option<DateTime<Utc>>,
}

/// What was found reading one agent's state file.
///
/// `Missing` (no file — `NotFound`) is kept apart from `Invalid` (a file that exists but could
/// not be read or parsed) so that one bad state file produces one explicit invalid row rather
/// than being indistinguishable from an agent that has simply never run.
#[derive(Clone, Debug, PartialEq)]
pub enum StateObservation {
    Missing,
    Parsed(StateRecord),
    Invalid(String),
}

/// Per-agent state observations, keyed by name.
pub type StateInputs = BTreeMap<String, StateObservation>;

// --- Fleet rows -------------------------------------------------------------------------------

/// The state a fleet row is shown in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum RowState {
    Working,
    Asking,
    Waiting,
    Idle,
    Up,
    Dead,
    /// No session, and a trigger will start one. Never a state file's word -
    /// `scripts/agent-state` refuses `standby` like any unknown word, and `row_state_for` must
    /// NOT learn it. The only producer is `apply_standby`, exactly as `cerebro--apply-standby`
    /// (`emacs/cerebro.el`) is the only producer in elisp and `cerebro--derive` never is: the
    /// state file was deleted when the view ended the session, so a name with no file and no
    /// process is what a derivation calls `Dead`, and only the armed set can say otherwise.
    Standby,
    /// Handed a bead by this view, session not reported yet (cb-10d.1). Never a state file's
    /// word; the only producer is `apply_starting`.
    Starting,
    Unknown(String),
    Invalid,
}

impl RowState {
    /// The state word itself. What the row shows, and what cb-kcs.4.4 logs.
    ///
    /// NOT `ui::state_label`, which substitutes an implementer's phase for `working`: this is the
    /// STATE, and the phase is a different fact with a column of its own. An `Unknown` contributes
    /// the raw word the file carried, which is the whole point of keeping it.
    pub fn word(&self) -> &str {
        match self {
            Self::Working => "working",
            Self::Asking => "asking",
            Self::Waiting => "waiting",
            Self::Idle => "idle",
            Self::Up => "up",
            Self::Dead => "dead",
            Self::Standby => "standby",
            Self::Starting => "starting",
            Self::Invalid => "invalid",
            Self::Unknown(raw) => raw,
        }
    }
}

/// ROWS with every armed, dead row restated as `RowState::Standby`.
///
/// The port of `cerebro--apply-standby`. Pure, and run on the rows a successful fleet read
/// produced, before they reach the pane.
///
/// `armed` is `App::armed`. `failed` is `App::parked_names` - the names whose recorded exit has
/// something to say about the future: a refusal, and a give-up. A silent crash is NOT one of
/// them, and its row goes back to standby to be retried on the backoff (cb-ccl).
///
/// **It answers in both directions**, which is what makes it safe to run again over rows it has
/// already transformed: a `Standby` row whose name has left the armed set, or has since been
/// parked, is restated as `Dead`. `App::reapply_standby` needs exactly that - the fleet reader
/// never produces a `Standby` row, so this function is the only thing that can take one away
/// again, and a row promising a retry the view has just decided against is the one thing this
/// must never leave on the screen.
///
/// Emacs additionally excludes an `external` agent here. There is no counterpart and none is
/// needed: this only touches `RowState::Dead`, which already means no live process anywhere under
/// any name, so nothing external can reach it.
pub fn apply_standby(
    rows: Vec<FleetRow>,
    armed: &BTreeSet<String>,
    failed: &BTreeSet<String>,
) -> Vec<FleetRow> {
    rows.into_iter()
        .map(|mut row| {
            let standing_by = armed.contains(&row.name) && !failed.contains(&row.name);
            match row.state {
                RowState::Dead if standing_by => row.state = RowState::Standby,
                RowState::Standby if !standing_by => row.state = RowState::Dead,
                _ => {}
            }
            row
        })
        .collect()
}

/// Restate a row this view has handed a bead and that has not reported as `Starting`, and a
/// `Starting` row no longer handed as `Dead` - both directions, for `apply_standby`'s reason.
/// Runs BEFORE `apply_standby`, so a Dead row no longer handed can still become `Standby`.
///
/// It never writes `FleetRow::bead`: that field stays the state file's word, and the renderer
/// takes the handed id from `App::handed` (cb-10d.1).
pub fn apply_starting(rows: Vec<FleetRow>, handed: &BTreeMap<String, String>) -> Vec<FleetRow> {
    rows.into_iter()
        .map(|mut row| {
            let is_handed = handed.contains_key(&row.name);
            match row.state {
                RowState::Dead | RowState::Standby if is_handed => row.state = RowState::Starting,
                RowState::Starting if !is_handed => row.state = RowState::Dead,
                _ => {}
            }
            row
        })
        .collect()
}

#[cfg(test)]
mod starting_tests {
    use super::*;

    fn row(name: &str, state: RowState) -> FleetRow {
        FleetRow {
            name: name.into(),
            role: "implementer".into(),
            kind: AgentKind::Implementer,
            state,
            phase: None,
            bead: None,
            since: None,
            phase_since: None,
            turn_ended: None,
            pid: None,
            sessions: 0,
            diagnostic: None,
        }
    }

    fn handed(names: &[&str]) -> BTreeMap<String, String> {
        names.iter().map(|n| (n.to_string(), "cb-x".to_string())).collect()
    }

    #[test]
    fn a_handed_row_that_has_not_reported_reads_starting() {
        let mut working = row("Gambit", RowState::Working);
        working.bead = Some("cb-w".into());
        let rows = vec![
            row("Rogue", RowState::Dead),
            row("Storm", RowState::Standby),
            row("Cyclops", RowState::Up),
            working,
        ];
        let out = apply_starting(rows, &handed(&["Rogue", "Storm", "Cyclops", "Gambit"]));
        let states: Vec<_> = out.iter().map(|r| r.state.clone()).collect();
        assert_eq!(
            states,
            [RowState::Starting, RowState::Starting, RowState::Up, RowState::Working]
        );
        assert_eq!(out[0].bead, None, "the bead field is the state file's alone");
        assert_eq!(out[3].bead.as_deref(), Some("cb-w"));
    }

    #[test]
    fn a_starting_row_no_longer_handed_goes_back_to_dead() {
        let out = apply_starting(vec![row("Rogue", RowState::Starting)], &BTreeMap::new());
        assert_eq!(out[0].state, RowState::Dead);
        let armed: BTreeSet<String> = ["Rogue".to_string()].into_iter().collect();
        let standby = apply_standby(out, &armed, &BTreeSet::new());
        assert_eq!(standby[0].state, RowState::Standby);
    }
}

/// Hold each closing row's last word instead of the `Up` the process scan alone produces.
///
/// While the view is closing a session it has already deleted the state file
/// (`SessionHost::end`), so the derivation has nothing but a still-live process to go on and
/// answers `Up` with no bead - the same picture as an agent that is running and has taken
/// nothing, which is the one thing worth noticing. `SessionHost::supervisable` already documents
/// that window in prose; this is what makes the row honest across it.
///
/// A row is replaced only when ALL of these hold: its name is in CLOSING, its state is exactly
/// `RowState::Up`, PREVIOUS has a row of that name, and that row's state is not `Up`. Every other
/// state is the agent's own word and is honest already, and a `Dead` row must fall through so
/// `apply_standby` can restate it as `Standby`.
///
/// The previous row is substituted WHOLE rather than merged field by field: the bead, phase,
/// `since` and `pid` come with it, so the cell reads `waiting  cb-m0c` and not a third picture
/// nobody agreed.
///
/// **The hold is only as bounded as the reap is.** `SessionHost::ending` is cleared when the
/// child is reaped or when that name starts again, and nothing else ages it out - so a child that
/// ignores its signal keeps its name in `ending_names` and keeps this function re-serving its
/// last word. That is the deliberate direction to fail in: the alternative is the row this bead
/// exists to remove, a green `up` holding nothing, and the state file is already gone either way
/// so there is no fresher word to draw. Anything that escalates a child that will not die belongs
/// in the host, beside the reap. Called BEFORE `apply_standby` (cb-m0c): a held row is `Waiting`, which that
/// function leaves alone, where the reverse order would restate a row before deciding whether to
/// keep it at all.
pub fn hold_closing_rows(
    rows: Vec<FleetRow>,
    previous: &[FleetRow],
    closing: &BTreeSet<String>,
) -> Vec<FleetRow> {
    rows.into_iter()
        .map(|row| {
            if row.state != RowState::Up || !closing.contains(&row.name) {
                return row;
            }
            match previous.iter().find(|held| held.name == row.name) {
                Some(held) if held.state != RowState::Up => held.clone(),
                _ => row,
            }
        })
        .collect()
}

/// What a fleet refresh needs besides the rows it read (cb-n6ht).
pub struct FleetFacts<'a> {
    /// The rows the pane held before this read, which a closing row is held to.
    pub previous: &'a [FleetRow],
    /// The names whose session is being closed.
    pub closing: BTreeSet<String>,
    /// The bead each starting agent was handed.
    pub starting: BTreeMap<String, String>,
    /// The names this view will start again on their trigger.
    pub armed: BTreeSet<String>,
    /// The names a failed start parked.
    pub parked: BTreeSet<String>,
}

/// The rows to show: the read rows, held, then restated as starting, then as standby. The one
/// place that order is written - the fleet view and the web console both call it, so a change
/// to how a row is derived reaches both (cb-n6ht). It never writes `FleetRow::bead`; the bead to
/// draw is `bead_to_draw`.
pub fn compose_fleet(rows: Vec<FleetRow>, facts: &FleetFacts) -> Vec<FleetRow> {
    apply_standby(
        apply_starting(hold_closing_rows(rows, facts.previous, &facts.closing), &facts.starting),
        &facts.armed,
        &facts.parked,
    )
}

/// The bead a row shows: the state file's word, else the one this view handed the agent.
pub fn bead_to_draw(row: &FleetRow, handed: Option<&str>) -> Option<String> {
    row.bead.clone().or_else(|| handed.map(str::to_string))
}

/// One row of the fleet view.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FleetRow {
    pub name: String,
    pub role: String,
    pub kind: AgentKind,
    pub state: RowState,
    pub phase: Option<String>,
    pub bead: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub phase_since: Option<DateTime<Utc>>,
    pub pid: Option<u32>,
    /// `StateRecord::turn_ended`, carried through for a live pid and dropped for a dead one, the
    /// same rule `phase_since` follows. Read by nothing yet (cb-ykz.1).
    pub turn_ended: Option<DateTime<Utc>>,
    pub sessions: usize,
    pub diagnostic: Option<String>,
}

/// The raw `state` word, mapped to `RowState` — every string this fleet has ever written, and
/// `Unknown` for anything else, which must never read as `Idle` (`emacs/cerebro.el:414-449`: a
/// live process the view does not understand is worth the navigator's attention, not a green
/// "free, give it a bead").
fn row_state_for(raw: &str) -> RowState {
    match raw {
        "working" => RowState::Working,
        "asking" => RowState::Asking,
        "waiting" => RowState::Waiting,
        "idle" => RowState::Idle,
        other => RowState::Unknown(other.to_string()),
    }
}

/// Derive every roster entry's fleet row from its state observation and the process scan.
///
/// - `Invalid` state stays `RowState::Invalid` with its diagnostic kept, whether or not a live
///   process exists — malformed input must never look healthy.
/// - A `Parsed` record is trusted only while its own pid is `Proven` or `Unverified` (the latter
///   noted in `diagnostic`); a record whose pid reads `Dead` is stale: `Up` (dropping the stale
///   bead/phase) if a current same-name session exists, `Dead` otherwise.
/// - `Missing` state falls back to the process scan alone: `Up` if a current marker process
///   exists, `Dead` otherwise — for either `AgentKind`.
///
/// `sessions` is always the wrapper-collapsed leaf count for this name at this root, independent
/// of which branch above produced the row's state.
pub fn derive_fleet(
    roster: &[RosterEntry],
    states: &StateInputs,
    processes: &[ProcessRow],
    root: &Path,
) -> Vec<FleetRow> {
    roster
        .iter()
        .map(|entry| {
            let sessions = live_leaf_pids(&entry.name, root, processes).len();
            let live_here = any_live(&entry.name, root, processes);

            let (state, phase, bead, since, phase_since, turn_ended, pid, diagnostic) =
                match states.get(&entry.name) {
                    Some(StateObservation::Invalid(message)) => (
                        RowState::Invalid,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(message.clone()),
                    ),
                    Some(StateObservation::Parsed(record)) => {
                        let liveness = pid_liveness(record.pid, &entry.name, root, processes);
                        match liveness {
                            SessionLiveness::Dead => {
                                if live_here {
                                    (RowState::Up, None, None, None, None, None, None, None)
                                } else {
                                    (RowState::Dead, None, None, None, None, None, None, None)
                                }
                            }
                            SessionLiveness::Proven => (
                                row_state_for(&record.state),
                                record.phase.clone(),
                                record.bead.clone(),
                                Some(record.since),
                                record.phase_since,
                                record.turn_ended,
                                Some(record.pid),
                                None,
                            ),
                            SessionLiveness::Unverified => (
                                row_state_for(&record.state),
                                record.phase.clone(),
                                record.bead.clone(),
                                Some(record.since),
                                record.phase_since,
                                record.turn_ended,
                                Some(record.pid),
                                Some(format!(
                                    "pid {} names {} but not this consumer's root; trusting the state file",
                                    record.pid, entry.name
                                )),
                            ),
                        }
                    }
                    Some(StateObservation::Missing) | None => {
                        if live_here {
                            (RowState::Up, None, None, None, None, None, None, None)
                        } else {
                            (RowState::Dead, None, None, None, None, None, None, None)
                        }
                    }
                };

            FleetRow {
                name: entry.name.clone(),
                role: entry.role.clone(),
                kind: entry.kind,
                state,
                phase,
                bead,
                since,
                phase_since,
                turn_ended,
                pid,
                sessions,
                diagnostic,
            }
        })
        .collect()
}

/// `session_liveness` for the process PID names, looked up in PROCESSES; `Dead` when no process
/// carries that pid at all (`emacs/cerebro.el:3191-3253`: no args to read is the same "no
/// evidence" answer as args that fail the marker test).
fn pid_liveness(pid: u32, name: &str, root: &Path, processes: &[ProcessRow]) -> SessionLiveness {
    match processes.iter().find(|p| p.pid == pid) {
        Some(process) => session_liveness(&process.args, name, root),
        None => SessionLiveness::Dead,
    }
}

// --- Beads ------------------------------------------------------------------------------------

/// One `bd` issue, as read by `readers::read_beads` (`--brief --json`,
/// `emacs/cerebro.el:4708-4764`). The JSON field is `issue_type`, not `type` — the live `bd`
/// shape, not the retired preserved-branch renaming.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Bead {
    pub id: String,
    pub title: String,
    pub status: String,
    pub issue_type: String,
    #[serde(default)]
    pub labels: Vec<String>,
    pub priority: Option<u8>,
    pub updated_at: Option<DateTime<Utc>>,
    pub assignee: Option<String>,
    #[serde(default)]
    pub metadata: serde_json::Value,
    /// `gh-<n>` for a bead filed from a GitHub issue, absent otherwise. `bd list --brief --json`
    /// OMITS the key rather than printing a null, so it defaults — without that, the whole work
    /// read fails on the first unlinked bead, which is every board
    /// (`emacs/cerebro.el:2253-2256`).
    #[serde(default)]
    pub external_ref: Option<String>,
}

impl Bead {
    /// This bead's `metadata.paused_at`, or `None`.
    ///
    /// Nil-safe both ways, exactly as `cerebro--paused-at` is: the key is absent rather than null
    /// on a bead parked before the pause sites started writing it, and a value that is not an
    /// RFC 3339 time is no time at all rather than a guess. The renderer shows the absence as an
    /// em dash, never as a small age.
    pub fn paused_at(&self) -> Option<DateTime<Utc>> {
        let raw = self.metadata.get("paused_at")?.as_str()?;
        DateTime::parse_from_rfc3339(raw)
            .ok()
            .map(|t| t.with_timezone(&Utc))
    }
}

/// What `bd show --json` says about a pinned bead beyond the row the Work pane already holds:
/// the long texts, the dates and people, the relations and the comments. Everything the pane draws
/// from the `Bead` row (title, status, labels…) stays there, which is why the pane is never blank
/// while this is in flight.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct BeadDetailFields {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub design: Option<String>,
    #[serde(default)]
    pub acceptance_criteria: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub created_by: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub closed_at: Option<String>,
    #[serde(default)]
    pub close_reason: Option<String>,
    /// What this bead depends on: its parent (`parent-child`) and what blocks it (`blocks`).
    #[serde(default)]
    pub dependencies: Vec<BeadRelation>,
    /// What depends on this bead: its children (`parent-child`) and what it blocks (`blocks`).
    #[serde(default)]
    pub dependents: Vec<BeadRelation>,
    #[serde(default)]
    pub comments: Vec<BeadComment>,
}

/// One related bead, as `bd show --json --brief-deps` and `--include-dependents` give it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct BeadRelation {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub priority: Option<i64>,
    #[serde(default)]
    pub issue_type: String,
    #[serde(default)]
    pub dependency_type: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct BeadComment {
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub created_at: String,
}

impl BeadDetailFields {
    fn related<'a>(list: &'a [BeadRelation], kind: &'a str) -> impl Iterator<Item = &'a BeadRelation> {
        list.iter().filter(move |r| r.dependency_type == kind && r.issue_type != "event")
    }

    pub fn parent(&self) -> Vec<&BeadRelation> {
        Self::related(&self.dependencies, "parent-child").collect()
    }

    pub fn blocked_by(&self) -> Vec<&BeadRelation> {
        Self::related(&self.dependencies, "blocks").collect()
    }

    /// Children are `parent-child` dependents; an event is never one (as `epic-family.json`).
    pub fn children(&self) -> Vec<&BeadRelation> {
        Self::related(&self.dependents, "parent-child").collect()
    }

    /// What this bead blocks. A child that `bd` also lists under `blocks` is shown once, as a child.
    pub fn blocks(&self) -> Vec<&BeadRelation> {
        let children = self.children();
        Self::related(&self.dependents, "blocks")
            .filter(|r| !children.iter().any(|c| c.id == r.id))
            .collect()
    }
}

/// One complete `bd show` record. Its transparent JSON representation keeps the reader/service
/// boundary faithful to `bd`, while giving callers one named type instead of a raw map.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct BeadRecord(pub serde_json::Map<String, serde_json::Value>);

impl BeadRecord {
    pub fn get(&self, key: &str) -> Option<&serde_json::Value> {
        self.0.get(key)
    }
}

impl std::ops::Deref for BeadRecord {
    type Target = serde_json::Map<String, serde_json::Value>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// `bd show <id> --json` answers with a ONE-ELEMENT ARRAY, never a bare object. Parsing it as an
/// object fails on every bead, which would read as "bd is broken" rather than as a mistake.
/// An empty array is an id `bd` does not know, and is an error rather than an empty detail.
pub fn parse_bead_detail(json: &[u8]) -> Result<BeadDetailFields, String> {
    let rows: Vec<BeadDetailFields> = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    rows.into_iter()
        .next()
        .ok_or_else(|| "bd show answered with an empty array".to_string())
}

/// Parse the complete record `bd show` supplies for a single bead.
pub fn parse_bead_record(json: &[u8]) -> Result<BeadRecord, String> {
    let mut rows: Vec<BeadRecord> = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    match rows.len() {
        1 => Ok(rows.pop().expect("one record was counted")),
        0 => Err("bd show answered with an empty array".to_string()),
        _ => Err("bd show answered with more than one record".to_string()),
    }
}

// --- GitHub, and the beads linked to it -------------------------------------------------------

/// A `serde` deserializer for an instant that may be absent, null or unreadable, all of which
/// are `None`.
///
/// Lenient on purpose: one undateable item must leave the other ninety-nine usable, which is what
/// `cerebro--gh-instant` (`emacs/cerebro.el:2197`) achieves by returning nil per item. A plain
/// `Option<DateTime<Utc>>` would fail the WHOLE parse on one bad string, which reads as a `gh`
/// that is down.
fn lenient_instant<'de, D>(d: D) -> Result<Option<DateTime<Utc>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Through `Value`, not through `Option<String>`: a failed `deserialize_string` has only
    // PEEKED the offending token, so swallowing its error leaves the parser sitting on a `{` and
    // the enclosing array fails - which is the whole-read failure this function exists to
    // prevent. A `Value` consumes whatever is there, and anything that is not a readable instant
    // is `None`.
    let value = serde_json::Value::deserialize(d)?;
    Ok(value.as_str().and_then(|raw| {
        DateTime::parse_from_rfc3339(raw)
            .ok()
            .map(|t| t.with_timezone(&Utc))
    }))
}

/// One open GitHub issue, as `gh issue list --json number,updatedAt` prints it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct GhIssue {
    pub number: u64,
    #[serde(rename = "updatedAt", default, deserialize_with = "lenient_instant")]
    pub updated_at: Option<DateTime<Utc>>,
}

/// One open GitHub pull request, as `gh pr list --json number,author,isDraft,updatedAt` prints it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct GhPull {
    pub number: u64,
    #[serde(rename = "updatedAt", default, deserialize_with = "lenient_instant")]
    pub updated_at: Option<DateTime<Utc>>,
    /// `gh` prints `isDraft`. A draft is nobody's to review yet.
    #[serde(rename = "isDraft", default)]
    pub is_draft: bool,
    /// `{"login": "..."}`, and `None` for a deleted account - `gh` prints the key with a null or
    /// an empty login there. Authorship is the whole of what makes a pull request Cypher's, so an
    /// author this crate cannot name is one it must not act on.
    #[serde(default)]
    pub author: Option<GhAuthor>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct GhAuthor {
    #[serde(default)]
    pub login: Option<String>,
}

/// One whole answer from `gh`: what is open, and who the navigator is.
///
/// The three `gh` calls are one snapshot rather than three, because every rule that reads it reads
/// at least two of them: `me` is what makes a pull request somebody else's.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GhSnapshot {
    pub issues: Vec<GhIssue>,
    pub prs: Vec<GhPull>,
    /// The navigator's own login, or `None` while `gh api user` has never answered. `None`
    /// excludes every pull request (see `triggers::gh_moved`), which is the safe direction.
    pub me: Option<String>,
}

/// A bead filed from a GitHub issue, with the moment the bead itself last moved.
///
/// The port of `cerebro--linked-beads` (`emacs/cerebro.el:2240`). What Moira is started for
/// besides an issue that moved: her other job is keeping each linked issue's status comments in
/// step with its bead - CREATED, RANKED, DESIGNED, CLAIMED, MERGED, VERIFIED - and every one of those
/// happens on the board, so the issue's own `updatedAt` does not move for it. Without this the
/// hourly floor was the only thing covering them, an hour late (cb-b4m).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LinkedBead {
    pub id: String,
    pub issue: u64,
    pub updated_at: DateTime<Utc>,
}

/// Every bead in BEADS carrying an `external_ref` of exactly `gh-<digits>` and a readable
/// `updated_at`, in the order BEADS came.
///
/// A bead whose `updated_at` does not parse is left out rather than guessed at, the same way
/// `gh_moved` leaves out an item it cannot date. The match is anchored at both ends
/// (`emacs/cerebro.el:2260` uses `\`gh-\([0-9]+\)\'`): `gh-12` is linked, `gh-12b` and
/// `jira-12` are not.
pub fn linked_beads(beads: &[Bead]) -> Vec<LinkedBead> {
    beads
        .iter()
        .filter_map(|bead| {
            let digits = bead.external_ref.as_deref()?.strip_prefix("gh-")?;
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(LinkedBead {
                id: bead.id.clone(),
                issue: digits.parse().ok()?,
                updated_at: bead.updated_at?,
            })
        })
        .collect()
}

/// The panel's seven sections, in the order `emacs/cerebro.el:4652-4764`
/// (`cerebro--partition-beads`) builds them; a bead's input order is preserved within its bucket.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct WorkBuckets {
    pub claimed: Vec<Bead>,
    pub planned: Vec<Bead>,
    pub being_planned: Vec<Bead>,
    /// The beads a producer could take: `ux:agreed` or `ux:none`, or a ranked `bugfix` bead
    /// (cb-ua6d.3), unclaimed and unplanned yet (cb-lz5.1). Empty on every board not running the cb-lz5 trial, which is why the pane
    /// hides this section rather than drawing it as `(none)`.
    pub ux_agreed: Vec<Bead>,
    pub unplanned: Vec<Bead>,
    pub paused: Vec<Bead>,
    pub merged: Vec<Bead>,
    /// The id of every bead the navigator holds (`HUMAN_LABEL`), at any status, off the RAW list.
    /// The web console reads it so the page spells no label (cb-d54o).
    pub needs_navigator: Vec<String>,
    /// The beads linked to a GitHub issue, off the RAW list rather than out of the partition.
    ///
    /// Deliberately not a seventh bucket - nothing renders it. It travels with the buckets because
    /// it is derived from the same `bd` answer at the same moment, and Moira's trigger compares it
    /// against her own last pass. It must come off the raw list: a bead whose verification has
    /// settled appears in NO bucket, and a RELEASED comment is still owed on its issue.
    pub linked: Vec<LinkedBead>,
    /// The beads a builder may be handed, bugs and features alike, in `scripts/assignable-beads`'
    /// order (priority, then id). `partition_beads` leaves it empty; `readers::read_work` fills it (cb-10d.1). Each
    /// keeps its priority so a priority key can reorder the queue before the board is read again
    /// (cb-1nuk, `app::apply_pending_priority`).
    pub assignable: Vec<Candidate>,
    /// The open beads that need Psylocke's second look, in `scripts/second-look-beads`' order.
    /// `partition_beads` leaves it empty; `readers::read_work` fills it.
    pub second_look: Vec<String>,
    /// The beads drawn under *Second look*: every open bead carrying `verdict:stale` (put here
    /// by `partition_beads`), plus every id `second_look` names (moved here by
    /// `apply_second_look`). A hand-back is defined by what the bead lacks, so only the script can
    /// name it; without this bucket such a bead drew under Ready to produce while every builder
    /// queue refused it (cb-wf24).
    pub second_look_beads: Vec<Bead>,
    /// Each planning role's candidates, keyed by role, in its script's order (cb-10d.2.2).
    /// `partition_beads` leaves it empty; `readers::read_work` fills it for exactly the roles it
    /// was asked for, so a role absent from the map was not asked for - which is not the same as
    /// one with nothing to take.
    pub candidates: BTreeMap<String, Vec<Candidate>>,
    /// The title of every epic that has a child on the board, keyed by id; a child's epic is its
    /// id before the last dot. Nothing in the fleet view renders it; the web console groups by it.
    pub epics: BTreeMap<String, String>,
    /// Under the epic gate (`project.conf epic_ux on`, cb-lsbk.1): every bead with an open epic
    /// above it, at any depth, that is not yet past UX and not a bug. Empty with the gate off.
    /// The pane marks the rows still to be picked up; the queues hold them in the scripts.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub held: BTreeSet<String>,
    /// Under the epic gate: the split epics listed as work because they wait for their own design,
    /// and are not themselves held by an epic above them. Empty with the gate off.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub waiting_epics: BTreeSet<String>,
    /// Under the epic gate: `stage-candidates ux` offers one piece of a family at a time
    /// (cb-lsbk.6), so a start that takes a bead takes its siblings off the UX list for the rest of
    /// the tick (`TriggerFacts::take`). False with the gate off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub family_lock: bool,
}

/// One row of a queue script - the planning role's (`stage-candidates ux`) or `assignable-beads` -
/// in the script's own order: priority, then id. Only these fields are read. `updated_at` is the
/// bead's revision, what the unchanged-work guard compares (`triggers::Fingerprint`); `bug` is
/// `assignable-beads`' mark of a `bugfix` bead, absent (false) from every other queue.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Candidate {
    pub id: String,
    pub priority: Option<u8>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub bug: bool,
}

impl Candidate {
    pub fn new(id: impl Into<String>, priority: Option<u8>) -> Self {
        Self { id: id.into(), priority, updated_at: None, bug: false }
    }

    /// A `bugfix` bead in the builders' queue.
    pub fn bug(id: impl Into<String>, priority: Option<u8>) -> Self {
        Self { bug: true, ..Self::new(id, priority) }
    }
}

/// The script (relative to `scripts_dir`) and argv that list ROLE's candidates, or `None` for a
/// role that is not a planning role.
pub fn candidate_command(role: &str) -> Option<(&'static str, &'static [&'static str])> {
    match RolePolicy::for_role(role) {
        RolePolicy::Ux => Some(("stage-candidates", &["ux"])),
        _ => None,
    }
}

/// The planning roles that appear on at least one of ROWS - the roster the view is actually
/// showing, so a project with no `ux` row runs no `stage-candidates ux`.
pub fn planning_roles_of(rows: &[FleetRow]) -> BTreeSet<String> {
    rows.iter()
        .filter(|row| RolePolicy::for_role(&row.role).is_planning())
        .map(|row| row.role.clone())
        .collect()
}

/// A give-back this view has asked for (cb-10d.1): the bead, and when its write failed if it did.
/// Its bead is spoken for until the entry goes. Lives here because both `app` and `triggers`
/// already import `model` and neither imports the other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Releasing {
    pub bead: String,
    pub failed_at: Option<DateTime<Utc>>,
    /// Why it is being given back, so a retry says the same sentence the first attempt would.
    pub cause: crate::lifecycle::GiveBack,
}

/// The issue types that are bookkeeping rather than work. Every one is skipped outright EXCEPT
/// `epic`, whose arm is conditional - see `is_bookkeeping`, which skips an epic exactly while it
/// has a direct child (cb-hzl). `emacs/cerebro.el`'s `cerebro-skipped-issue-types` holds the same
/// two words, and `cerebro-test/the-panel-skips-exactly-what-work-beads-excludes` holds that list
/// to `scripts/work-beads --print-excluded-types`.
const SKIPPED_ISSUE_TYPES: [&str; 2] = ["epic", "event"];
const CONDITIONAL_ISSUE_TYPE: &str = "epic";
// Each route label this file reads is one const in `crate::labels`, held to
// `scripts/candidate-label-policy.sh` by `fleet-view/tests/reader_contracts.rs` (cb-t51j.3).
use crate::labels::{
    BUGFIX_LABEL, DRAWING_LABEL, HUMAN_LABEL, PLAN_LABEL, SKIP_LABEL, STAGE_LABEL,
    STALE_VERDICT_LABEL, VERIFIER_ONLY_LABEL,
};

/// Whether BEAD is past the UX stage: agreed by a designer, or filed as changing nothing a person
/// sees. The one Rust spelling of the question `scripts/assignable-beads` answers in the shell.
pub fn past_ux_stage(bead: &Bead) -> bool {
    bead.labels
        .iter()
        .any(|l| l == STAGE_LABEL || l == SKIP_LABEL)
}

/// The family of the bead ID: its direct parent by id prefix (`cb-a.1` and `cb-a.2` share `cb-a`;
/// `cb-a.1.1` is `cb-a.1`'s), `None` for a top-level bead. `candidate-label-policy.jq`'s
/// `family_id` is the script's answer; `tests/reader_contracts.rs` holds the two together.
pub fn family_of(id: &str) -> Option<&str> {
    id.rsplit_once('.').map(|(parent, _)| parent)
}

/// Whether BEAD is a bug (`bugfix`): a builder's, never UX's.
pub fn is_bug(bead: &Bead) -> bool {
    bead.labels.iter().any(|l| l == BUGFIX_LABEL)
}

/// The assignee that holds a bead `scripts/ship` is merging: the literal twin of that script's
/// `holder`, which no roster may use.
pub const SHIP_HOLDER: &str = "ship";

/// Whether BEAD is a UX agent's drawing on its way to the default branch: open, `mockup:shipping`
/// and held by `ship`. The label outlives the hold: a drawing ship parked for the navigator, and
/// one unparked back to the UX queue, still carry it (`candidate-label-policy.jq`'s
/// `family_holders` draws the same line).
pub fn is_drawing_in_flight(bead: &Bead) -> bool {
    bead.status == "open"
        && bead.assignee.as_deref() == Some(SHIP_HOLDER)
        && bead.labels.iter().any(|l| l == DRAWING_LABEL)
        && !bead.labels.iter().any(|l| l == HUMAN_LABEL)
}

/// Whether `scripts/ship` holds BEAD (cb-2ee2): built work in the merge step, or a drawing on its
/// way in. The Work pane draws these under *Being merged* rather than where the board files them.
pub fn is_being_merged(bead: &Bead) -> bool {
    (bead.status == "in_progress" && bead.assignee.as_deref() == Some(SHIP_HOLDER))
        || is_drawing_in_flight(bead)
}

/// The beads `scripts/ship` holds (`is_being_merged`), in the order they were handed over: by
/// `metadata.ship_at` (unix seconds, a number or a string), one without it last, then by id. The
/// beads a quit stops merging (cb-cgpy).
pub fn beads_with_ship(buckets: &WorkBuckets) -> Vec<&Bead> {
    let ship_at = |bead: &Bead| -> Option<i64> {
        match bead.metadata.get("ship_at")? {
            serde_json::Value::Number(n) => n.as_i64(),
            serde_json::Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    };
    let mut beads: Vec<&Bead> = [
        &buckets.claimed,
        &buckets.planned,
        &buckets.being_planned,
        &buckets.ux_agreed,
        &buckets.unplanned,
    ]
    .into_iter()
    .flatten()
    .filter(|bead| is_being_merged(bead))
    .collect();
    beads.sort_by(|a, b| {
        let key = |bead: &Bead| (ship_at(bead).is_none(), ship_at(bead));
        key(a).cmp(&key(b)).then_with(|| a.id.cmp(&b.id))
    });
    beads.dedup_by(|a, b| a.id == b.id);
    beads
}

/// Whether BEAD is ranked: P0-P3. P4, or no priority, is the navigator's still (beads-workflow).
pub fn is_ranked(priority: Option<u8>) -> bool {
    priority.is_some_and(|p| p < 4)
}
const SETTLED_LABELS: [&str; 2] = ["verification:passed", "verification:not-needed"];

/// Whether BEAD has been handed to somebody: a non-empty `assignee`. On an `open` bead that is a
/// planning role's assignment (cb-10d.2.2); an implementer's is `in_progress` and never reaches
/// this test.
fn is_assigned(bead: &Bead) -> bool {
    bead.assignee.as_deref().is_some_and(|name| !name.is_empty())
}

/// The id of every bead in BEADS that another bead names as its direct parent.
///
/// A child's id is `<parent>.<n>`, the convention `bd create --parent` writes and every reader in
/// this repository already walks. Everything before an id's LAST `.` is that bead's direct parent,
/// so this is exactly the set of ids with at least one direct child (an `event` is none) -
/// `cb-1or.1.1` puts `cb-1or.1` in it and says nothing about `cb-1or`, which `cb-1or.1` puts in it
/// instead.
///
/// The id is the only route to the question from this read: `bd list --json` carries no `parent`
/// field, `--brief` or not, and `dependency_count`/`dependent_count` count `blocks` edges alone
/// (`cb-kcs` has 45 descendants and `dependent_count` 0). A second `bd` call per five-second
/// refresh is not affordable (cb-boc). `scripts/work-beads`, which is not on a tick and whose list
/// is status-scoped, asks `bd children` instead.
fn parent_ids(beads: &[Bead]) -> BTreeSet<String> {
    beads
        .iter()
        .filter(|bead| !is_event(bead))
        .filter_map(|bead| family_of(&bead.id).map(str::to_string))
        .collect()
}

/// Whether BEAD is bd's audit record of a state change rather than a bead of its own.
///
/// `bd set-state` files one under the bead it changed with a dotted child id, so an id alone would
/// make it that bead's child; it never is (cb-cng9 in `scripts/work-beads`, cb-u64g here).
fn is_event(bead: &Bead) -> bool {
    bead.issue_type == "event"
}

/// The ids whose DIRECT children are all `closed`.
///
/// "Direct" is everything before a child's LAST dot, matching `parent_ids`. A parent with no
/// direct child is absent from both sets and so never appears here.
fn closed_parent_ids(beads: &[Bead]) -> BTreeSet<String> {
    let mut parents = BTreeSet::new();
    let mut open_or_inflight = BTreeSet::new();
    for bead in beads.iter().filter(|bead| !is_event(bead)) {
        let Some(parent) = family_of(&bead.id) else { continue };
        let parent = parent.to_string();
        parents.insert(parent.clone());
        if bead.status != "closed" {
            open_or_inflight.insert(parent);
        }
    }
    parents
        .difference(&open_or_inflight)
        .cloned()
        .collect()
}

/// Whether BEAD is bookkeeping rather than work, and so appears in no section.
///
/// An `event` always is - bd's own audit record of a state change, carrying the very labels the
/// buckets key on. An `epic` is bookkeeping over its CHILDREN while any child is not yet closed:
/// a split epic listed beside its children double-counts the same work. Once all direct children
/// are closed, that closed epic may carry the family's remaining unverified state and is allowed
/// through to the merged section. A childless epic is bookkeeping over nothing - nobody has broken
/// it down yet - so it partitions like any other bead at any status.
fn is_bookkeeping(
    bead: &Bead,
    parents: &BTreeSet<String>,
    closed_parents: &BTreeSet<String>,
) -> bool {
    let issue_type = bead.issue_type.as_str();
    if !SKIPPED_ISSUE_TYPES.contains(&issue_type) {
        return false;
    }
    if issue_type != CONDITIONAL_ISSUE_TYPE {
        return true;
    }
    if !parents.contains(&bead.id) {
        return false;
    }
    !(bead.status == "closed" && closed_parents.contains(&bead.id))
}

/// Move every bead `buckets.second_look` names out of the open queues into `second_look_beads`,
/// keeping the queues' order. An id the board does not carry is ignored: the script and the
/// `bd list` read are two moments, and a bead closed between them is nobody's to draw.
pub fn apply_second_look(buckets: &mut WorkBuckets) {
    let wanted: BTreeSet<&str> = buckets.second_look.iter().map(String::as_str).collect();
    if wanted.is_empty() {
        return;
    }
    let mut moved = Vec::new();
    for queue in [
        &mut buckets.planned,
        &mut buckets.being_planned,
        &mut buckets.ux_agreed,
        &mut buckets.unplanned,
    ] {
        let (take, keep): (Vec<Bead>, Vec<Bead>) = std::mem::take(queue)
            .into_iter()
            .partition(|bead| wanted.contains(bead.id.as_str()));
        *queue = keep;
        moved.extend(take);
    }
    buckets.second_look_beads.extend(moved);
}

/// Split BEADS into the fleet panel's seven buckets.
///
/// Exact precedence, matching `emacs/cerebro.el:4652-4764` except the verifier-driven closed-epic
/// carve-out in `is_bookkeeping`: an `event`, and an `epic` whose direct children are not all
/// closed, are skipped; a CHILDLESS epic and a closed eligible parented epic partition like any
/// other bead; `in_progress` is always claimed; for `open`, `human` wins over exact `planned`,
/// exact `planned` wins over an assignee (cb-10d.2.2), an assignee wins over the
/// `ux:agreed` stage label, and anything else open is unplanned; `closed` is merged unless it carries a settled verification label; every other
/// status (blocked, deferred, an unknown future status) appears in no bucket.
pub fn partition_beads(beads: Vec<Bead>) -> WorkBuckets {
    partition_beads_gated(beads, false)
}

/// Every dot-prefix of ID, nearest last: `cb-a.1.2` is under `cb-a` and `cb-a.1`. The parentage
/// rule `parent_ids` uses, walked all the way up.
fn ancestor_ids(id: &str) -> impl Iterator<Item = &str> {
    id.match_indices('.').map(move |(at, _)| &id[..at])
}

/// The open epics that hold what is under them under the epic gate: not past UX (`planned`
/// counts, as in `candidate-label-policy.sh`'s `past_ux_labels`) and not a bug. The one Rust
/// spelling of `gate_holders` in `scripts/candidate-label-policy.jq`, held to it by
/// `tests/lib/epic-gate.json`.
fn gate_holders(beads: &[Bead]) -> BTreeSet<String> {
    beads
        .iter()
        .filter(|bead| bead.issue_type == CONDITIONAL_ISSUE_TYPE && bead.status == "open")
        .filter(|bead| !past_ux_stage(bead) && !bead.labels.iter().any(|l| l == PLAN_LABEL))
        .filter(|bead| !is_bug(bead))
        .map(|bead| bead.id.clone())
        .collect()
}

/// `partition_beads`, and with EPIC_UX the epic gate (cb-lsbk.1): an open split epic not yet past
/// UX is work waiting for its design, routed like any open bead (Backlog, Designing UX when a
/// UX agent holds it, Waiting on you when parked), and every bead under one is named in `held`.
/// With EPIC_UX false this is `partition_beads` exactly.
pub fn partition_beads_gated(beads: Vec<Bead>, epic_ux: bool) -> WorkBuckets {
    let mut buckets = WorkBuckets { family_lock: epic_ux, ..WorkBuckets::default() };
    let holders = if epic_ux { gate_holders(&beads) } else { BTreeSet::new() };
    buckets.held = beads
        .iter()
        .filter(|bead| !is_event(bead))
        .filter(|bead| ancestor_ids(&bead.id).any(|a| holders.contains(a)))
        .map(|bead| bead.id.clone())
        .collect();
    buckets.linked = linked_beads(&beads);
    buckets.needs_navigator = beads
        .iter()
        .filter(|bead| bead.labels.iter().any(|l| l == HUMAN_LABEL))
        .map(|bead| bead.id.clone())
        .collect();
    let parents = parent_ids(&beads);
    let closed_parents = closed_parent_ids(&beads);
    buckets.epics = beads
        .iter()
        .filter(|bead| bead.issue_type == CONDITIONAL_ISSUE_TYPE && parents.contains(&bead.id))
        .map(|bead| (bead.id.clone(), bead.title.clone()))
        .collect();
    buckets.waiting_epics = holders
        .iter()
        .filter(|id| parents.contains(*id) && !buckets.held.contains(*id))
        .cloned()
        .collect();
    for bead in beads {
        if is_bookkeeping(&bead, &parents, &closed_parents) && !holders.contains(&bead.id) {
            continue;
        }
        match bead.status.as_str() {
            "in_progress" => buckets.claimed.push(bead),
            "open" => {
                if bead.labels.iter().any(|l| l == HUMAN_LABEL) {
                    buckets.paused.push(bead);
                } else if bead
                    .labels
                    .iter()
                    .any(|l| l == STALE_VERDICT_LABEL || l == VERIFIER_ONLY_LABEL)
                {
                    buckets.second_look_beads.push(bead);
                } else if bead.labels.iter().any(|l| l == PLAN_LABEL) {
                    buckets.planned.push(bead);
                } else if is_assigned(&bead) {
                    buckets.being_planned.push(bead);
                } else if past_ux_stage(&bead) || (is_bug(&bead) && is_ranked(bead.priority)) {
                    buckets.ux_agreed.push(bead);
                } else {
                    buckets.unplanned.push(bead);
                }
            }
            "closed" => {
                if !bead
                    .labels
                    .iter()
                    .any(|l| SETTLED_LABELS.contains(&l.as_str()))
                {
                    buckets.merged.push(bead);
                }
            }
            _ => {}
        }
    }
    buckets
}

// --- History ----------------------------------------------------------------------------------

/// One `(agent, state)` row of `scripts/fleet-history --summary`. The four aggregates describe
/// FINISHED intervals; `open_min` is the interval running right now, or `None` when this agent is
/// not in this state at the moment.
///
/// Every numeric field is optional because the script emits `null` for a state nothing has
/// finished in — `median_min` and `max_min` especially, which is why neither may be a plain
/// `f64`. `PartialEq` and never `Eq`: `f64` is neither `Eq` nor `Ord`, so nothing here may be
/// sorted or put in a `BTreeSet`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct HistoryRow {
    pub agent: String,
    pub state: String,
    #[serde(default)]
    pub count: i64,
    #[serde(default)]
    pub total_min: Option<f64>,
    #[serde(default)]
    pub median_min: Option<f64>,
    #[serde(default)]
    pub max_min: Option<f64>,
    #[serde(default)]
    pub open_min: Option<f64>,
}

/// How many times its own median an open interval must reach to be called long.
///
/// `cerebro-history-long-multiple`, a `const` here for `lifecycle::END_GRACE_SECONDS`' reason:
/// this crate has no place to declare a customisation and must not invent one.
///
/// Not one. An interval is past the median half the time by construction, so a mark that fired on
/// the median would fire on half of every ordinary day and stop meaning anything.
pub const HISTORY_LONG_MULTIPLE: f64 = 2.0;

/// This row's History line, and whether it is long — or `None` when the agent is not in this state
/// right now. The Rust `cerebro--history-row-line` (`emacs/cerebro.el:1181-1201`), and
/// byte-identical to it:
///
/// ```text
///   Cyclops working 2m
///   Psylocke asking 537m - long, median 2m
/// ```
///
/// A hyphen, not an em dash, and no leading `+`: the panel's own spelling.
///
/// A state nothing has finished in has no median and is never called long, however far it runs —
/// there is nothing to judge it against, and a first interval judged against itself would be
/// marked always or never depending on the arithmetic rather than on the fleet. A median of zero
/// is the same case: it is not a scale anything can be twice of.
///
/// The text and the flag rather than a styled line, because `ui.rs` owns colour and `model.rs`
/// owns words.
pub fn history_line(row: &HistoryRow) -> Option<(String, bool)> {
    // A question waits until it is answered (cb-0q1), so History does not measure the wait: an
    // `asking` row is absent from the section entirely rather than present-but-not-gold. The one
    // place that judgement is made, ahead of the open-interval test, because a waiting session is
    // not a slow one however long it has waited.
    if row.state == "asking" {
        return None;
    }
    let open = row.open_min?;
    let median = row.median_min.filter(|m| *m > 0.0);
    let long = median.is_some_and(|m| open >= HISTORY_LONG_MULTIPLE * m);
    let tail = if long {
        // `long` is only ever true when `median` is `Some`.
        format!(" - long, median {}m", median.unwrap_or(0.0).round() as i64)
    } else {
        String::new()
    };
    let text = format!(
        "  {} {} {}m{}",
        row.agent,
        row.state,
        open.round() as i64,
        tail
    );
    Some((text, long))
}

// --- Fleet health -------------------------------------------------------------------------------

/// What `scripts/fleet-health --json` says, in its own shape and its own order (cb-xhu.4.2).
///
/// Deserialization mirrors `HistoryRow`: `#[serde(default)]` on every optional field, so a
/// renamed one deserializes silently to its default — which is why the reader contract case in
/// `fleet-view/tests/reader_contracts.rs` asserts the REAL object's key set against these field
/// names rather than merely deserializing it.
///
/// `PartialEq` and never `Eq`: `HealthRunning::minutes` is an `f64`.
///
/// **Preserve the script's order everywhere this is rendered.** It is already the order the
/// report wants, and re-sorting here would be a second opinion about the same question.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct FleetHealth {
    pub since: String,
    pub until: String,
    #[serde(default)]
    pub start_ceiling: i64,
    #[serde(default)]
    pub long_minutes: i64,
    #[serde(default)]
    pub starts: Vec<HealthStarts>,
    #[serde(default)]
    pub passes: Vec<HealthPasses>,
    #[serde(default)]
    pub running: Vec<HealthRunning>,
    #[serde(default)]
    pub disarmed: Vec<HealthDisarmed>,
}

/// One row of the report's `Starts per name` section.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct HealthStarts {
    pub agent: String,
    #[serde(default)]
    pub count: i64,
    #[serde(default)]
    pub over: bool,
}

/// One row of the report's `Passes that held no bead` section. `holds_beads` is false for a role
/// that never holds one, and such a row is counted nowhere.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct HealthPasses {
    pub agent: String,
    #[serde(default)]
    pub noop: i64,
    #[serde(default)]
    pub total: i64,
    #[serde(default)]
    pub holds_beads: bool,
}

/// One row of the report's `Running now` section.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct HealthRunning {
    pub agent: String,
    pub state: String,
    #[serde(default)]
    pub phase: Option<String>,
    #[serde(default)]
    pub minutes: f64,
    #[serde(default)]
    pub bead: Option<String>,
    #[serde(default)]
    pub long: bool,
}

/// One row of the report's `Disarmed or given up on` section.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct HealthDisarmed {
    pub ts: String,
    #[serde(default)]
    pub event: String,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub detail: String,
}

/// How urgently one Health finding reads. `ui.rs` owns colour; this owns the words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthTone {
    Alert,
    Warn,
}

/// One Health finding: the line as drawn (without its two-space indent) and how it reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HealthFinding {
    pub text: String,
    pub tone: HealthTone,
}

/// A no-op-pass finding needs at least this many completed passes. One no-op pass is never a
/// finding.
const HEALTH_PASSES_FLOOR: i64 = 2;

/// Which of the report's numbers are worth putting on the Work pane, in order.
///
/// Three kinds, GROUPED in this order — running-long, started-too-often, passes-held-no-bead —
/// each keeping the script's own order within it. Grouping is deterministic, explainable, and
/// puts the red line first.
///
/// `disarmed` produces no finding at all: a `give-up` is a past event that does not clear until
/// the window rolls past it, so as a finding it would sit on the pane for a day after the fleet
/// was fixed. The section exists to say *something is stuck right now*; the `h` report says what
/// happened.
pub fn health_findings(health: &FleetHealth) -> Vec<HealthFinding> {
    let span = health_span(health);
    let mut findings = Vec::new();
    for row in health.running.iter().filter(|row| row.long) {
        let tail = match &row.bead {
            Some(bead) => format!(" — {bead}"),
            None => String::new(),
        };
        findings.push(HealthFinding {
            text: format!(
                "{} {} {}m{}",
                row.agent,
                row.state,
                row.minutes.round() as i64,
                tail
            ),
            tone: HealthTone::Alert,
        });
    }
    for row in health.starts.iter().filter(|row| row.over) {
        findings.push(HealthFinding {
            text: format!("{} started {}× in {}", row.agent, row.count, span),
            tone: HealthTone::Warn,
        });
    }
    for row in health.passes.iter().filter(|row| health_passes_finding(row)) {
        findings.push(HealthFinding {
            text: format!("{}: {} of {} passes held no bead", row.agent, row.noop, row.total),
            tone: HealthTone::Warn,
        });
    }
    findings
}

/// Whether this `passes` row is worth reporting: a role that holds beads at all, at least two
/// completed passes, and MORE THAN HALF of them holding none.
pub fn health_passes_finding(row: &HealthPasses) -> bool {
    row.holds_beads && row.total >= HEALTH_PASSES_FLOOR && row.noop * 2 > row.total
}

/// `24h`, `90m`, `7d` — the window's own span, from `until - since`.
///
/// Whole days read `{n}d`, whole hours `{n}h`, anything else `{n}m`. The script's own default
/// window is exactly one day and reads `24h` rather than `1d`, which is the mockup's own
/// spelling and the way a navigator says it; `{n}d` starts at two days.
///
/// A span that will not parse, or is not positive, reads `the window`, so the line still says
/// something true: `Xavier started 15× in the window`.
pub fn health_span(health: &FleetHealth) -> String {
    let Ok(since) = DateTime::parse_from_rfc3339(&health.since) else {
        return "the window".into();
    };
    let Ok(until) = DateTime::parse_from_rfc3339(&health.until) else {
        return "the window".into();
    };
    let seconds = (until - since).num_seconds();
    if seconds <= 0 {
        return "the window".into();
    }
    if seconds % 86_400 == 0 && seconds >= 2 * 86_400 {
        format!("{}d", seconds / 86_400)
    } else if seconds % 3_600 == 0 {
        format!("{}h", seconds / 3_600)
    } else {
        format!("{}m", seconds / 60)
    }
}

/// The approved mockup's own fleet (`docs/ui/cb-xhu.4-tui.html`), as one `FleetHealth`.
///
/// At the top level rather than inside `mod tests`, so `app.rs`' and `ui.rs`' own test modules
/// can call it as `crate::model::mockup_report()` instead of keeping a second literal of the
/// same report.
#[cfg(test)]
pub(crate) fn mockup_report() -> FleetHealth {
    serde_json::from_str(MOCKUP_REPORT_JSON).expect("the mockup report parses")
}

#[cfg(test)]
pub(crate) const MOCKUP_REPORT_JSON: &str = r#"{
  "since": "2026-09-03T13:20:00Z", "until": "2026-09-04T13:20:00Z",
  "start_ceiling": 8, "long_minutes": 60,
  "starts": [
    {"agent":"Xavier","count":15,"over":true},   {"agent":"Cyclops","count":9,"over":true},
    {"agent":"Storm","count":8,"over":false},    {"agent":"Beast","count":7,"over":false},
    {"agent":"Wolverine","count":4,"over":false},{"agent":"Psylocke","count":3,"over":false},
    {"agent":"Forge","count":3,"over":false},    {"agent":"Rogue","count":2,"over":false},
    {"agent":"Cerebro","count":2,"over":false},  {"agent":"Moira","count":1,"over":false}
  ],
  "passes": [
    {"agent":"Storm","noop":5,"total":8,"holds_beads":true},
    {"agent":"Cyclops","noop":3,"total":9,"holds_beads":true},
    {"agent":"Forge","noop":3,"total":3,"holds_beads":false},
    {"agent":"Wolverine","noop":2,"total":4,"holds_beads":true},
    {"agent":"Rogue","noop":1,"total":2,"holds_beads":true},
    {"agent":"Beast","noop":1,"total":7,"holds_beads":true},
    {"agent":"Cerebro","noop":1,"total":1,"holds_beads":false},
    {"agent":"Moira","noop":1,"total":1,"holds_beads":false}
  ],
  "running": [
    {"agent":"Psylocke","state":"asking","phase":"verify","minutes":74.2,"bead":"cb-5kk","long":true},
    {"agent":"Cyclops","state":"working","phase":"build","minutes":17.4,"bead":"cb-2e9","long":false},
    {"agent":"Storm","state":"working","phase":"build","minutes":16.1,"bead":"cb-cz7","long":false}
  ],
  "disarmed": []
}"#;

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    // --- roster --------------------------------------------------------------------------------

    #[test]
    fn parse_roster_preserves_order_and_kinds() {
        let out = "Cerebro\torchestrator\tinteractive\nCyclops\timplementer\timplementer\n";
        let rows = parse_roster(out).unwrap();
        assert_eq!(
            rows,
            vec![
                RosterEntry {
                    name: "Cerebro".into(),
                    role: "orchestrator".into(),
                    kind: AgentKind::Interactive,
                },
                RosterEntry {
                    name: "Cyclops".into(),
                    role: "implementer".into(),
                    kind: AgentKind::Implementer,
                },
            ]
        );
    }

    #[test]
    fn parse_roster_skips_blank_lines() {
        let out = "Cerebro\torchestrator\tinteractive\n\n\nXavier\tplanner\tinteractive\n";
        let rows = parse_roster(out).unwrap();
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn parse_roster_rejects_a_row_with_too_few_fields() {
        let err = parse_roster("Cerebro\torchestrator\n").unwrap_err();
        assert!(matches!(err, ModelError::MalformedRoster { line: 1, .. }));
    }

    #[test]
    fn parse_roster_rejects_an_unknown_kind() {
        let err = parse_roster("Cerebro\torchestrator\trobot\n").unwrap_err();
        assert!(matches!(err, ModelError::MalformedRoster { line: 1, .. }));
    }

    // --- session marker --------------------------------------------------------------------------

    struct SessionCase {
        alive: bool,
        name: String,
        root_token: String,
        field: String,
    }

    fn parse_session_args_cases() -> Vec<SessionCase> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/lib/session-args.cases");
        let text = std::fs::read_to_string(path).unwrap_or_else(|e| {
            panic!("cannot read {path}: {e}");
        });
        let mut cases = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let fields = split_leading_fields(line, 4)
                .unwrap_or_else(|| panic!("session-args.cases: malformed row: {line}"));
            let alive = match fields[0] {
                "alive" => true,
                "dead" => false,
                other => panic!("session-args.cases: expected alive or dead, got {other}"),
            };
            cases.push(SessionCase {
                alive,
                name: fields[1].to_string(),
                root_token: fields[2].to_string(),
                field: fields[3].to_string(),
            });
        }
        cases
    }

    fn split_leading_fields(line: &str, n: usize) -> Option<Vec<&str>> {
        let mut rest = line;
        let mut fields = Vec::new();
        for _ in 0..n - 1 {
            rest = rest.trim_start_matches(|c: char| c.is_whitespace());
            let end = rest.find(|c: char| c.is_whitespace())?;
            fields.push(&rest[..end]);
            rest = &rest[end..];
        }
        rest = rest.trim_start_matches(|c: char| c.is_whitespace());
        fields.push(rest);
        Some(fields)
    }

    fn substitute(field: &str, root: &str, other: &str) -> String {
        field.replace("{root}", root).replace("{other}", other).replace("\\n", "\n")
    }

    // The table pins the strict, two-part `cerebro--session-args-p` (alive requires BOTH the name
    // and the root to match); `session_liveness` answers a tri-state instead, so this compares
    // `alive` against "proven" rather than against the enum directly - `Unverified` (name matches,
    // root does not) and `Dead` (name does not match) both count as "not alive" for this table's
    // purposes, and neither is asserted separately here.
    #[test]
    fn session_marker_cases_match_all_rows() {
        let root = PathBuf::from("/Users/x/repos/cerebro");
        let other = "/Users/x/repos/elsewhere";
        let cases = parse_session_args_cases();
        assert!(cases.iter().any(|c| c.alive), "table has no alive row");
        assert!(cases.iter().any(|c| !c.alive), "table has no dead row");
        for case in &cases {
            let root_str = root.to_string_lossy();
            let chosen_root = substitute(&case.root_token, &root_str, other);
            let field = substitute(&case.field, &root_str, other);
            let proven = session_liveness(&field, &case.name, Path::new(&chosen_root))
                == SessionLiveness::Proven;
            assert_eq!(
                proven, case.alive,
                "row expected {} for name={} root={} field={field:?}",
                if case.alive { "alive" } else { "dead" },
                case.name,
                chosen_root
            );
        }
    }

    #[test]
    fn session_marker_reads_gnu_linux_escaped_whitespace() {
        // process-attributes on GNU/Linux escape-quotes the whitespace inside one argv entry;
        // the very same session reads with backslash-spaces there and plain spaces on macOS
        // (emacs/cerebro.el:153-166). Both spellings must answer the same way.
        let escaped = concat!(
            "bash\\ /tmp/s.sh --name Rogue",
            " This\\ session\\ is\\ Rogue\\ of\\ the\\ cerebro\\",
            " fleet\\ rooted\\ at\\ /Users/x/repos/cerebro/.\\ This\\",
            " sentence\\ is\\ how\\ the\\ fleet\\ view\\ proves\\ it.",
        );
        let root = Path::new("/Users/x/repos/cerebro");
        assert_eq!(session_liveness(escaped, "Rogue", root), SessionLiveness::Proven);
        assert_eq!(session_liveness(escaped, "Beast", root), SessionLiveness::Dead);
        // A sibling root is never proof of THIS consumer's session - the escaping buys the name
        // needle nothing a plain reading would not also refuse for the root needle. It still
        // names "Rogue", so the tri-state correctly reads it as unverified rather than proven;
        // what must never happen is Proven.
        assert_ne!(
            session_liveness(escaped, "Rogue", Path::new("/Users/x/repos/cerebro-hud")),
            SessionLiveness::Proven
        );
    }

    #[test]
    fn marker_agent_needs_this_root() {
        let root = Path::new("/Users/x/repos/cerebro");
        let text = format!("hello\n{} This sentence is how it proves it.", marker_sentence("Storm", root));
        assert_eq!(marker_agent(&text, root).as_deref(), Some("Storm"));
        assert_eq!(marker_agent(&text, Path::new("/Users/x/repos/cerebro-hud")), None);
        assert_eq!(marker_agent("no marker here", root), None);
        let spaced = marker_sentence("Storm", root).replace(' ', "\\ ");
        assert_eq!(marker_agent(&spaced, root).as_deref(), Some("Storm"));
        let split = format!(
            "{} and elsewhere {}",
            marker_sentence("Storm", Path::new("/Users/x/repos/other")),
            marker_sentence("Beast", root)
        );
        assert_eq!(marker_agent(&split, root).as_deref(), Some("Beast"), "a name is rooted by its own sentence");
    }

    #[test]
    fn session_marker_name_only_is_unverified_not_dead() {
        // A wrapper can rewrite the root discriminator away (--settings inlined) while leaving
        // the agent's own name intact - unverified rather than dead, so a caller trusts the
        // state file rather than discarding it outright (ah-ybsr).
        let args = "This session is Xavier of the cerebro fleet rooted at /elsewhere/.";
        assert_eq!(
            session_liveness(args, "Xavier", Path::new("/Users/x/repos/cerebro")),
            SessionLiveness::Unverified
        );
    }

    #[test]
    fn wrapper_processes_collapse_to_the_leaf() {
        let root = Path::new("/r");
        let field = "This session is A of the cerebro fleet rooted at /r/.";
        let processes = vec![
            ProcessRow { pid: 1, ppid: Some(0), args: field.to_string() },
            ProcessRow { pid: 2, ppid: Some(1), args: field.to_string() },
        ];
        assert_eq!(live_leaf_pids("A", root, &processes), vec![2]);
    }

    // --- process parsing -------------------------------------------------------------------------

    #[test]
    fn parse_processes_handles_padded_columns() {
        let out = "    1     0 /sbin/launchd\n  123     1 some prog --flag a  b\n";
        let rows = parse_processes(out).unwrap();
        assert_eq!(
            rows,
            vec![
                ProcessRow { pid: 1, ppid: Some(0), args: "/sbin/launchd".into() },
                ProcessRow { pid: 123, ppid: Some(1), args: "some prog --flag a  b".into() },
            ]
        );
    }

    #[test]
    fn parse_processes_rejects_a_line_with_no_leading_pid() {
        let err = parse_processes("not a process row\n").unwrap_err();
        assert!(matches!(err, ModelError::MalformedProcess { line: 1, .. }));
    }

    #[test]
    fn parse_processes_skips_blank_lines() {
        let out = "  1   0 a\n\n  2   1 b\n";
        assert_eq!(parse_processes(out).unwrap().len(), 2);
    }

    // --- state derivation ------------------------------------------------------------------------

    fn entry(name: &str, kind: AgentKind) -> RosterEntry {
        RosterEntry { name: name.into(), role: "role".into(), kind }
    }

    fn proven_field(name: &str, root: &str) -> String {
        format!("This session is {name} of the cerebro fleet rooted at {root}/.")
    }

    fn record(state: &str, pid: u32) -> StateRecord {
        StateRecord {
            state: state.into(),
            phase: Some("build".into()),
            bead: Some("cb-1".into()),
            since: "2026-01-01T00:00:00Z".parse().unwrap(),
            phase_since: Some("2026-01-01T00:00:00Z".parse().unwrap()),
            pid,
            turn_ended: None,
        }
    }

    #[test]
    fn derive_fleet_distinguishes_missing_invalid_stale_and_live_state() {
        let root = Path::new("/r");
        let roster = vec![
            entry("Proven", AgentKind::Interactive),
            entry("Unverified", AgentKind::Interactive),
            entry("StaleWithNewProcess", AgentKind::Implementer),
            entry("MissingWithLiveProcess", AgentKind::Implementer),
            entry("MissingDead", AgentKind::Interactive),
            entry("Invalid", AgentKind::Interactive),
            entry("UnknownState", AgentKind::Interactive),
        ];

        let mut states = StateInputs::new();
        states.insert("Proven".into(), StateObservation::Parsed(record("working", 10)));
        states.insert("Unverified".into(), StateObservation::Parsed(record("asking", 20)));
        // pid 30 is dead (not in the process list at all); a *different*, new pid (31) is live.
        states.insert(
            "StaleWithNewProcess".into(),
            StateObservation::Parsed(record("working", 30)),
        );
        states.insert("Invalid".into(), StateObservation::Invalid("torn JSON".into()));
        states.insert("UnknownState".into(), StateObservation::Parsed(record("confused", 60)));
        // MissingWithLiveProcess and MissingDead have no entry at all.

        let processes = vec![
            ProcessRow { pid: 10, ppid: None, args: proven_field("Proven", "/r") },
            // Unverified: names the agent, but roots the marker somewhere else entirely.
            ProcessRow {
                pid: 20,
                ppid: None,
                args: "This session is Unverified of the cerebro fleet rooted at /elsewhere/."
                    .into(),
            },
            ProcessRow { pid: 31, ppid: None, args: proven_field("StaleWithNewProcess", "/r") },
            ProcessRow {
                pid: 40,
                ppid: None,
                args: proven_field("MissingWithLiveProcess", "/r"),
            },
            ProcessRow { pid: 60, ppid: None, args: proven_field("UnknownState", "/r") },
        ];

        let rows = derive_fleet(&roster, &states, &processes, root);
        assert_eq!(rows.len(), roster.len(), "roster order must be preserved");
        assert_eq!(rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), vec![
            "Proven", "Unverified", "StaleWithNewProcess", "MissingWithLiveProcess",
            "MissingDead", "Invalid", "UnknownState",
        ]);

        let proven = &rows[0];
        assert_eq!(proven.state, RowState::Working);
        assert_eq!(proven.bead.as_deref(), Some("cb-1"));
        assert_eq!(proven.pid, Some(10));
        assert_eq!(proven.diagnostic, None);

        let unverified = &rows[1];
        assert_eq!(unverified.state, RowState::Asking);
        assert_eq!(unverified.bead.as_deref(), Some("cb-1"));
        assert!(unverified.diagnostic.is_some());

        let stale = &rows[2];
        assert_eq!(stale.state, RowState::Up);
        assert_eq!(stale.bead, None, "stale bead must not carry over");
        assert_eq!(stale.phase, None);

        let missing_live = &rows[3];
        assert_eq!(missing_live.state, RowState::Up);
        assert_eq!(missing_live.bead, None);

        let missing_dead = &rows[4];
        assert_eq!(missing_dead.state, RowState::Dead);

        let invalid = &rows[5];
        assert_eq!(invalid.state, RowState::Invalid);
        assert_eq!(invalid.diagnostic.as_deref(), Some("torn JSON"));

        let unknown = &rows[6];
        assert_eq!(unknown.state, RowState::Unknown("confused".into()));
    }

    #[test]
    fn derive_fleet_keeps_invalid_state_even_with_a_live_process() {
        // Malformed input must never look healthy, even when a live marker process exists.
        let root = Path::new("/r");
        let roster = vec![entry("Ghost", AgentKind::Interactive)];
        let mut states = StateInputs::new();
        states.insert("Ghost".into(), StateObservation::Invalid("bad json".into()));
        let processes = vec![ProcessRow { pid: 5, ppid: None, args: proven_field("Ghost", "/r") }];
        let rows = derive_fleet(&roster, &states, &processes, root);
        assert_eq!(rows[0].state, RowState::Invalid);
        assert_eq!(rows[0].diagnostic.as_deref(), Some("bad json"));
    }

    #[test]
    fn derive_fleet_counts_sessions_after_dropping_wrappers() {
        let root = Path::new("/r");
        let roster = vec![entry("A", AgentKind::Implementer)];
        let field = proven_field("A", "/r");
        let processes = vec![
            ProcessRow { pid: 1, ppid: Some(0), args: field.clone() },
            ProcessRow { pid: 2, ppid: Some(1), args: field.clone() },
            ProcessRow { pid: 3, ppid: Some(0), args: field },
        ];
        let rows = derive_fleet(&roster, &StateInputs::new(), &processes, root);
        assert_eq!(rows[0].sessions, 2, "one wrapped session plus one standalone session");
    }

    // --- bead partition --------------------------------------------------------------------------

    #[test]
    fn partition_beads_puts_a_ranked_bug_in_ready_to_produce_and_an_unranked_one_in_unplanned() {
        let ranked = bead("cb-bug", "open", "bug", &["bugfix"]);
        let unranked = Bead { priority: Some(4), ..bead("cb-p4", "open", "bug", &["bugfix"]) };
        let unprioritised = Bead { priority: None, ..bead("cb-none", "open", "bug", &["bugfix"]) };
        let feature = bead("cb-feature", "open", "feature", &["ux:agreed"]);
        let buckets = partition_beads(vec![ranked, unranked, unprioritised, feature]);
        let ids = |v: &Vec<Bead>| v.iter().map(|b| b.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&buckets.ux_agreed), vec!["cb-bug", "cb-feature"]);
        assert_eq!(ids(&buckets.unplanned), vec!["cb-p4", "cb-none"]);
    }

    fn bead(id: &str, status: &str, issue_type: &str, labels: &[&str]) -> Bead {
        Bead {
            id: id.into(),
            title: format!("{id} title"),
            status: status.into(),
            issue_type: issue_type.into(),
            labels: labels.iter().map(|l| l.to_string()).collect(),
            priority: Some(1),
            updated_at: None,
            assignee: None,
            metadata: serde_json::Value::Null,
            external_ref: None,
        }
    }

    /// A test-only spelling of "this bead, handed to NAME".
    struct Bean;
    impl Bean {
        fn assigned(bead: Bead, name: &str) -> Bead {
            Bead { assignee: Some(name.to_string()), ..bead }
        }
    }

    /// cb-2ee2: what `scripts/ship` holds is built work it is merging and a drawing on its way in;
    /// a producer's claim, and a drawing ship parked for the navigator, are not.
    #[test]
    fn being_merged_is_ship_held_work_and_drawings_on_their_way_in() {
        let merging = Bean::assigned(bead("merging", "in_progress", "task", &["shipping"]), "ship");
        let building = Bean::assigned(bead("building", "in_progress", "task", &[]), "Cyclops");
        let drawing = Bean::assigned(bead("drawing", "open", "task", &["mockup:shipping"]), "ship");
        let parked = bead("parked", "open", "task", &["mockup:shipping", "human"]);
        let unparked = bead("unparked", "open", "task", &["mockup:shipping"]);
        let redesigning = Bean::assigned(bead("redesign", "open", "task", &["mockup:shipping"]), "Jean");
        let agreed = bead("agreed", "open", "task", &["ux:agreed"]);
        assert!(!is_being_merged(&unparked), "an unparked drawing waits for the UX queue");
        assert!(!is_being_merged(&redesigning), "a UX agent holds it, not ship");
        assert!(is_being_merged(&merging));
        assert!(!is_being_merged(&building));
        assert!(is_being_merged(&drawing) && is_drawing_in_flight(&drawing));
        assert!(!is_drawing_in_flight(&merging), "built work carries no drawing mark");
        assert!(!is_being_merged(&parked), "a parked drawing is the navigator's");
        assert!(!is_being_merged(&agreed));
    }

    /// cb-cgpy: the beads a quit would stop merging, in the order ship was handed them.
    #[test]
    fn beads_with_ship_are_ship_held_in_hand_over_order() {
        let at = |bead: Bead, ship_at: serde_json::Value| Bead {
            metadata: serde_json::json!({ "ship_at": ship_at }),
            ..bead
        };
        let late = at(Bean::assigned(bead("cb-late", "in_progress", "task", &[]), "ship"), 300.into());
        let early = at(Bean::assigned(bead("cb-early", "in_progress", "task", &[]), "ship"), "100".into());
        let drawing = at(
            Bean::assigned(bead("cb-draw", "open", "task", &["mockup:shipping"]), "ship"),
            200.into(),
        );
        let unstamped = Bean::assigned(bead("cb-none", "in_progress", "task", &[]), "ship");
        let building = Bean::assigned(bead("cb-build", "in_progress", "task", &[]), "Cyclops");
        let buckets = WorkBuckets {
            claimed: vec![unstamped, late, building],
            planned: vec![early],
            unplanned: vec![drawing],
            ..WorkBuckets::default()
        };
        let ids: Vec<&str> = beads_with_ship(&buckets).iter().map(|b| b.id.as_str()).collect();
        assert_eq!(ids, ["cb-early", "cb-draw", "cb-late", "cb-none"]);
        assert!(beads_with_ship(&WorkBuckets::default()).is_empty());
    }

    /// cb-10d.2.2: the fleet view hands a planning session its bead by assignee, so an assignee
    /// on an open bead - and no label - is what puts it in `Designing UX`.
    #[test]
    fn an_open_bead_with_an_assignee_is_being_planned() {
        let beads = vec![
            Bean::assigned(bead("plain", "open", "feature", &[]), "Iceman"),
            Bean::assigned(bead("agreed", "open", "feature", &["ux:agreed"]), "Beast"),
            Bean::assigned(bead("planned", "open", "feature", &["planned"]), "Xavier"),
            Bean::assigned(bead("parked", "open", "feature", &["human"]), "Xavier"),
            Bean::assigned(bead("empty", "open", "feature", &[]), ""),
            bead("labelled", "open", "feature", &["planning:Xavier"]),
        ];
        let buckets = partition_beads(beads);
        let ids = |v: &Vec<Bead>| v.iter().map(|b| b.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&buckets.being_planned), vec!["plain", "agreed"]);
        assert_eq!(ids(&buckets.planned), vec!["planned"]);
        assert_eq!(ids(&buckets.paused), vec!["parked"]);
        assert_eq!(ids(&buckets.unplanned), vec!["empty", "labelled"]);
    }

    #[test]
    fn partition_beads_flags_every_bead_the_navigator_holds() {
        let buckets = partition_beads(vec![
            bead("held-open", "open", "feature", &["human"]),
            bead("free", "open", "feature", &["planned"]),
            bead("held-claimed", "in_progress", "feature", &["human"]),
            bead("held-merged", "closed", "feature", &["human"]),
        ]);
        assert_eq!(buckets.needs_navigator, vec!["held-open", "held-claimed", "held-merged"]);
    }

    #[test]
    fn partition_beads_matches_every_existing_bucket_shape() {
        let beads = vec![
            bead("claimed-1", "in_progress", "feature", &["planned"]),
            bead("planned-1", "open", "feature", &["planned"]),
            Bean::assigned(bead("assigned-1", "open", "feature", &[]), "Xavier"),
            Bean::assigned(bead("assigned-empty", "open", "feature", &[]), ""),
            bead("label-no-longer-holds", "open", "feature", &["planning:Xavier"]),
            bead("unplanned-1", "open", "feature", &[]),
            bead("paused-over-planned", "open", "feature", &["human", "planned"]),
            Bean::assigned(bead("paused-over-assigned", "open", "feature", &["human"]), "Xavier"),
            Bean::assigned(bead("planned-over-assigned", "open", "feature", &["planned"]), "Xavier"),
            bead("merged-1", "closed", "feature", &[]),
            bead("settled-passed", "closed", "feature", &["verification:passed"]),
            bead("settled-not-needed", "closed", "feature", &["verification:not-needed"]),
            bead("skipped-epic", "open", "epic", &[]),
            bead("skipped-epic.1", "in_progress", "feature", &[]),
            bead("skipped-event", "closed", "event", &[]),
            bead("blocked-1", "blocked", "feature", &[]),
            bead("deferred-1", "deferred", "feature", &[]),
            bead("future-status", "on-hold-in-2030", "feature", &[]),
        ];
        let buckets = partition_beads(beads);

        assert_eq!(
            buckets.claimed.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
            vec!["claimed-1", "skipped-epic.1"]
        );
        assert_eq!(
            buckets.planned.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
            vec!["planned-1", "planned-over-assigned"]
        );
        assert_eq!(
            buckets.being_planned.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
            vec!["assigned-1"]
        );
        assert_eq!(
            buckets.unplanned.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
            vec!["assigned-empty", "label-no-longer-holds", "unplanned-1"]
        );
        assert_eq!(
            buckets.paused.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
            vec!["paused-over-planned", "paused-over-assigned"]
        );
        assert_eq!(
            buckets.merged.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
            vec!["merged-1"]
        );
    }

    /// An epic is bookkeeping over its CHILDREN while some child is still not closed. A childless
    /// epic is bookkeeping over nothing and partitions like any other bead; a CLOSED parented epic
    /// with all children closed also partitions, so verifier triggers can see an unverified family.
    /// An `event` never does.
    #[test]
    fn closed_eligible_parented_epics_reach_merged() {
        let beads = vec![
            bead("cb-p", "open", "epic", &[]),
            bead("cb-p.1", "open", "feature", &["planned"]),
            bead("cb-lone", "open", "epic", &[]),
            bead("cb-c", "closed", "epic", &[]),
            bead("cb-c.1", "closed", "feature", &[]),
            bead("cb-done", "closed", "epic", &[]),
            bead("cb-ev", "closed", "event", &[]),
            bead("cb-ord", "open", "feature", &[]),
        ];
        let buckets = partition_beads(beads);

        assert_eq!(
            buckets.unplanned.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
            vec!["cb-lone", "cb-ord"],
            "a childless epic is unplanned work; a parented one appears nowhere"
        );
        assert_eq!(
            buckets.merged.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
            vec!["cb-c", "cb-c.1", "cb-done"],
            "a closed eligible parented epic reaches Merged, unverified"
        );
        assert_eq!(
            buckets.planned.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
            vec!["cb-p.1"]
        );
        for bucket in [&buckets.claimed, &buckets.being_planned, &buckets.paused] {
            assert!(bucket.is_empty());
        }
    }

    /// `bd set-state` files its audit `event` under the bead it changed, with a dotted child id
    /// (`cb-dr8.6` is an event whose parent is `cb-dr8`). It is not a child: an unsplit epic with a
    /// state change is still childless, partitions like any other bead and is no family in
    /// `epics`, as `scripts/work-beads` has held since cb-cng9 (cb-u64g).
    #[test]
    fn an_event_under_an_epic_is_not_its_child() {
        let beads = vec![
            bead("cb-u", "open", "epic", &[]),
            bead("cb-u.1", "closed", "event", &[]),
            bead("cb-s", "open", "epic", &[]),
            bead("cb-s.1", "open", "feature", &[]),
            bead("cb-s.2", "closed", "event", &[]),
        ];
        let buckets = partition_beads(beads);
        assert_eq!(
            buckets.unplanned.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
            vec!["cb-u", "cb-s.1"],
            "an epic whose only dotted bead is an event is childless; a real child still hides one"
        );
        assert_eq!(
            buckets.epics.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
            vec!["cb-s"],
            "only an epic with a real child is a family"
        );
        assert!(buckets.merged.is_empty(), "an event appears in no section");
    }

    /// The closed side of the same rule: a closed epic whose only dotted bead is an event is no
    /// family, and an event (even one not closed) never holds a closed family back from Merged.
    #[test]
    fn an_event_neither_makes_nor_holds_back_a_closed_family() {
        let beads = vec![
            bead("cb-c", "closed", "epic", &[]),
            bead("cb-c.1", "closed", "event", &[]),
            bead("cb-e", "closed", "epic", &[]),
            bead("cb-e.1", "closed", "feature", &[]),
            bead("cb-e.2", "open", "event", &[]),
        ];
        let buckets = partition_beads(beads);
        assert_eq!(
            buckets.merged.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
            vec!["cb-c", "cb-e", "cb-e.1"]
        );
        assert_eq!(
            buckets.epics.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
            vec!["cb-e"],
            "an epic with only an event under it is no family"
        );
    }

    /// One row of `tests/lib/epic-family.json`: an epic, everything bd files under it, and which
    /// of those are its family. The bash readers' expectation fields this crate has no use for
    /// (`last_child_closed_at`) are ignored.
    #[derive(Deserialize)]
    struct EpicFamilyRow {
        name: String,
        epic: EpicFamilyBead,
        under: Vec<EpicFamilyBead>,
        family: Vec<String>,
        family_closed: bool,
    }

    #[derive(Deserialize)]
    struct EpicFamilyBead {
        id: String,
        status: String,
        #[serde(default = "epic_issue_type")]
        issue_type: String,
    }

    fn epic_issue_type() -> String {
        "epic".into()
    }

    /// The rule the fleet view, `scripts/work-beads`, `scripts/verifier-epic-candidates` and
    /// `scripts/sweep-epics.sh` all answer, row by row: an `event` under an epic is never its
    /// child (cb-cng9, cb-z330, cb-u64g - one defect, three fixes, hence the one table, cb-7iv1).
    /// Here the family decides three things: whether the epic is in `epics`, whether an open epic
    /// is work of its own (unplanned), and whether a closed one reaches Merged.
    #[test]
    fn the_epic_family_table_is_answered() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/lib/epic-family.json");
        let text =
            std::fs::read_to_string(path).unwrap_or_else(|e| panic!("epic-family.json: {e}"));
        let values: Vec<serde_json::Value> =
            serde_json::from_str(&text).expect("epic-family.json is a JSON array");
        let rows: Vec<EpicFamilyRow> = values
            .into_iter()
            // An element carrying `_` is the file's own comment - JSON has none.
            .filter(|value| value.get("_").is_none())
            .map(|value| serde_json::from_value(value).expect("a well-formed row"))
            .collect();
        assert!(!rows.is_empty(), "epic-family.json has no rows");

        for row in rows {
            let epic_id = row.epic.id.clone();
            let epic_open = row.epic.status == "open";
            let beads = std::iter::once(&row.epic)
                .chain(&row.under)
                .map(|b| bead(&b.id, &b.status, &b.issue_type, &[]))
                .collect();
            let buckets = partition_beads(beads);
            let childless = row.family.is_empty();
            let has = |list: &[Bead]| list.iter().any(|b| b.id == epic_id);

            assert_eq!(buckets.epics.contains_key(&epic_id), !childless, "{}: in epics", row.name);
            if epic_open {
                assert_eq!(has(&buckets.unplanned), childless, "{}: open epic as work", row.name);
            } else {
                assert_eq!(
                    has(&buckets.merged),
                    childless || row.family_closed,
                    "{}: closed epic in Merged",
                    row.name
                );
            }
        }
    }

    /// One row of `tests/lib/epic-gate.json`. The queues' expectations (`ux`, `producer`) are the
    /// scripts'; this crate answers the pane's two.
    #[derive(Deserialize)]
    struct EpicGateRow {
        name: String,
        epic_ux: bool,
        beads: Vec<Bead>,
        held: Vec<String>,
        waiting: Vec<String>,
    }

    /// The epic gate (cb-lsbk.1) the queues and the pane share: which beads an unagreed epic
    /// holds, and which epics are listed as waiting for their own design - and that every open
    /// epic the gate keeps is drawn in some open section, so a held bead is never held by
    /// something out of sight.
    #[test]
    fn the_epic_gate_table_is_answered() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/lib/epic-gate.json");
        let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("epic-gate.json: {e}"));
        let values: Vec<serde_json::Value> =
            serde_json::from_str(&text).expect("epic-gate.json is a JSON array");
        let rows: Vec<EpicGateRow> = values
            .into_iter()
            .filter(|value| value.get("_").is_none())
            .map(|value| serde_json::from_value(value).expect("a well-formed row"))
            .collect();
        assert!(!rows.is_empty(), "epic-gate.json has no rows");

        for row in rows {
            let ids = |set: &BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>();
            let mut want_held = row.held.clone();
            want_held.sort();
            let mut want_waiting = row.waiting.clone();
            want_waiting.sort();
            let buckets = partition_beads_gated(row.beads.clone(), row.epic_ux);
            assert_eq!(ids(&buckets.held), want_held, "{}: held", row.name);
            assert_eq!(ids(&buckets.waiting_epics), want_waiting, "{}: waiting", row.name);
            for epic in &row.waiting {
                assert!(
                    buckets.unplanned.iter().any(|b| &b.id == epic),
                    "{}: {epic} is not listed under Backlog",
                    row.name
                );
            }
            if !row.epic_ux {
                assert_eq!(buckets, partition_beads(row.beads), "{}: off is today", row.name);
            }
        }
    }

    /// An epic a UX agent holds is Designing UX; one inside an unagreed epic is listed, held.
    #[test]
    fn a_gated_epic_is_routed_like_open_work() {
        let mut outer = bead("eg-a", "open", "epic", &[]);
        outer.assignee = Some("Xavier".into());
        let beads = vec![
            outer,
            bead("eg-a.1", "open", "epic", &[]),
            bead("eg-a.1.1", "open", "task", &["ux:agreed"]),
        ];
        let buckets = partition_beads_gated(beads, true);
        assert_eq!(buckets.being_planned.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(), ["eg-a"]);
        let unplanned: Vec<_> = buckets.unplanned.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(unplanned, ["eg-a.1"]);
        assert!(buckets.held.contains("eg-a.1"));
        assert_eq!(
            buckets.ux_agreed.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
            ["eg-a.1.1"],
            "a held piece keeps its section"
        );
    }

    /// The set is DIRECT parents, not ancestors: everything before an id's LAST dot. A
    /// `starts_with("cb-p.")` spelling would call `cb-p` parented by its grandchild and skip it.
    #[test]
    fn a_grandchild_names_only_its_own_parent() {
        let beads = vec![
            bead("cb-p", "open", "epic", &[]),
            bead("cb-p.1.1", "open", "feature", &[]),
        ];
        let buckets = partition_beads(beads);
        assert_eq!(
            buckets.unplanned.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
            vec!["cb-p", "cb-p.1.1"],
            "cb-p.1.1's direct parent is cb-p.1, which is not in the list, so cb-p is childless"
        );
    }

    /// The `ux:agreed` stage label gets a bucket of its own, and it loses to every bucket that
    /// already exists: `human`, exact `planned` and an assignee all win over it, because the
    /// fleet view hands both cb-lz5 agents their bead by assignee and a bead must show under
    /// `Designing UX` while one of them has it (cb-10d.2.2).
    #[test]
    fn partition_beads_puts_an_agreed_bead_in_its_own_bucket() {
        let beads = vec![
            bead("agreed", "open", "feature", &["ux:agreed"]),
            bead("agreed-planned", "open", "feature", &["ux:agreed", "planned"]),
            Bean::assigned(bead("agreed-held", "open", "feature", &["ux:agreed"]), "Beast"),
            bead("agreed-paused", "open", "feature", &["ux:agreed", "human"]),
            bead("plain", "open", "feature", &[]),
        ];
        let buckets = partition_beads(beads);
        let ids = |v: &Vec<Bead>| v.iter().map(|b| b.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&buckets.ux_agreed), vec!["agreed"]);
        assert_eq!(ids(&buckets.planned), vec!["agreed-planned"]);
        assert_eq!(ids(&buckets.being_planned), vec!["agreed-held"]);
        assert_eq!(ids(&buckets.paused), vec!["agreed-paused"]);
        assert_eq!(ids(&buckets.unplanned), vec!["plain"]);
    }

    /// A bead carrying `verdict:stale` is Psylocke's until she records a verdict, whatever else
    /// it carries: every builder queue excludes it, so drawing it under Ready to produce showed
    /// a producer's bead nobody would be started on (cb-wf24).
    #[test]
    fn partition_beads_puts_a_stale_verdict_bead_under_second_look() {
        let buckets = partition_beads(vec![
            bead("stale-agreed", "open", "task", &["ux:agreed", crate::labels::VERIFICATION_FAILED_LABEL, "verdict:stale"]),
            bead("stale-planned", "open", "task", &["planned", "verdict:stale"]),
            bead("stale-paused", "open", "task", &["human", "verdict:stale"]),
            bead("agreed", "open", "task", &["ux:agreed"]),
        ]);
        let ids = |v: &Vec<Bead>| v.iter().map(|b| b.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&buckets.second_look_beads), vec!["stale-agreed", "stale-planned"]);
        assert_eq!(ids(&buckets.paused), vec!["stale-paused"]);
        assert_eq!(ids(&buckets.ux_agreed), vec!["agreed"]);
        assert!(buckets.planned.is_empty());
    }

    /// The producer's hand-back mark is the other label that makes a bead the verifier's; a
    /// parked one is still the navigator's first (cb-wf24).
    #[test]
    fn partition_beads_puts_a_handed_back_bead_under_second_look() {
        let buckets = partition_beads(vec![
            bead("handed", "open", "task", &["ux:agreed", crate::labels::VERIFICATION_FAILED_LABEL, "second-look"]),
            bead("handed-paused", "open", "task", &["second-look", "human"]),
            bead("agreed", "open", "task", &["ux:agreed"]),
        ]);
        let ids = |v: &Vec<Bead>| v.iter().map(|b| b.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&buckets.second_look_beads), vec!["handed"]);
        assert_eq!(ids(&buckets.paused), vec!["handed-paused"]);
        assert_eq!(ids(&buckets.ux_agreed), vec!["agreed"]);
    }

    /// The script's own list is the other way onto the second look: a hand-back is defined by
    /// what the bead lacks, so only `scripts/second-look-beads` can say it. Its ids are moved out
    /// of the open queues into the same bucket, and an id it names that is not on the board is
    /// ignored (cb-wf24).
    #[test]
    fn apply_second_look_moves_the_scripts_ids_out_of_the_open_queues() {
        let mut buckets = partition_beads(vec![
            bead("handed-back", "open", "task", &["ux:agreed", crate::labels::VERIFICATION_FAILED_LABEL]),
            bead("agreed", "open", "task", &["ux:agreed"]),
            bead("plain", "open", "task", &[]),
        ]);
        buckets.second_look = vec!["handed-back".into(), "plain".into(), "gone".into()];
        apply_second_look(&mut buckets);
        let ids = |v: &Vec<Bead>| v.iter().map(|b| b.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&buckets.second_look_beads), vec!["handed-back", "plain"]);
        assert_eq!(ids(&buckets.ux_agreed), vec!["agreed"]);
        assert!(buckets.unplanned.is_empty());
    }

    /// `ux:none` is the navigator's word at filing that there is nothing to agree, so it lands
    /// where an agreed bead does and loses to the same buckets (cb-uump).
    #[test]
    fn partition_beads_treats_ux_none_as_past_the_ux_stage() {
        let buckets = partition_beads(vec![
            bead("none", "open", "task", &["ux:none"]),
            bead("none-planned", "open", "task", &["ux:none", "planned"]),
            bead("none-paused", "open", "task", &["ux:none", "human"]),
            bead("plain", "open", "task", &[]),
        ]);
        let ids = |v: &Vec<Bead>| v.iter().map(|b| b.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&buckets.ux_agreed), vec!["none"]);
        assert_eq!(ids(&buckets.planned), vec!["none-planned"]);
        assert_eq!(ids(&buckets.paused), vec!["none-paused"]);
        assert_eq!(ids(&buckets.unplanned), vec!["plain"]);
    }

    #[test]
    fn candidate_command_names_each_planning_roles_script() {
        assert_eq!(candidate_command("ux"), Some(("stage-candidates", &["ux"][..])));
        assert_eq!(candidate_command("planner"), None, "the planner role is retired");
        assert_eq!(candidate_command("build-design"), None);
        assert_eq!(candidate_command("verifier"), None);
        assert_eq!(candidate_command("implementer"), None);
    }

    #[test]
    fn declared_role_policies_are_the_routing_boundary() {
        let roles = RolePolicy::declared_roles();
        assert!(roles.contains(&"producer") && roles.contains(&"ux") && roles.contains(&"qa"));
        assert!(!roles.contains(&"bugfixer"));
        assert_eq!(RolePolicy::for_role("producer"), RolePolicy::Producer);
        assert_eq!(RolePolicy::for_role("implementer"), RolePolicy::None);
        assert_eq!(RolePolicy::for_role("bugfixer"), RolePolicy::None, "retired: refused by roster");
        assert_eq!(RolePolicy::for_role("build-design"), RolePolicy::None);
        assert_eq!(RolePolicy::for_role("planner"), RolePolicy::None);
        assert_eq!(RolePolicy::for_role("ux"), RolePolicy::Ux);
        assert_eq!(RolePolicy::for_role("verifier"), RolePolicy::None);
        assert_eq!(RolePolicy::for_role("consumer-only-role"), RolePolicy::None);
        assert!(RolePolicy::Producer.is_builder());
        assert!(!RolePolicy::Producer.is_planning());
    }

    #[test]
    fn planning_roles_are_the_ones_the_fleet_shows() {
        let row = |name: &str, role: &str| FleetRow {
            name: name.into(),
            role: role.into(),
            kind: AgentKind::Interactive,
            state: RowState::Idle,
            phase: None,
            bead: None,
            since: None,
            phase_since: None,
            pid: None,
            turn_ended: None,
            sessions: 0,
            diagnostic: None,
        };
        let rows = vec![
            row("Xavier", "ux"),
            row("Iceman", "planner"),
            row("Rogue", "producer"),
            row("Beast", "ux"),
        ];
        // `planner` is a retired role with no policy, so it runs no candidate script.
        let want: BTreeSet<String> = ["ux"].iter().map(|r| r.to_string()).collect();
        assert_eq!(planning_roles_of(&rows), want);
        assert!(planning_roles_of(&[]).is_empty());
    }

    #[test]
    fn partition_beads_preserves_order_within_a_bucket() {
        let beads = vec![
            bead("b", "open", "feature", &[]),
            bead("a", "open", "feature", &[]),
        ];
        let buckets = partition_beads(beads);
        assert_eq!(
            buckets.unplanned.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
            vec!["b", "a"]
        );
    }

    /// Every epic that has a child on the board is named, whether or not it is skipped as
    /// bookkeeping, so a reader can group the children under their epic's title.
    #[test]
    fn partition_beads_names_each_epic_with_children() {
        let beads = vec![
            bead("cb-1", "open", "epic", &[]),
            bead("cb-1.1", "open", "feature", &[]),
            bead("cb-2", "open", "epic", &[]),
            bead("cb-3", "open", "feature", &[]),
        ];
        let buckets = partition_beads(beads);
        assert_eq!(
            buckets.epics,
            BTreeMap::from([("cb-1".to_string(), "cb-1 title".to_string())])
        );
    }

    /// The paused section's age column comes from `metadata.paused_at`, and from nothing else. A
    /// bead parked before the pause sites wrote one has no age at all, which the panel shows as
    /// an em dash rather than as "just now".
    #[test]
    fn paused_at_is_read_from_metadata_or_absent() {
        let dated = Bead {
            metadata: serde_json::json!({ "paused_at": "2026-01-01T00:00:00Z" }),
            ..bead("dated", "open", "feature", &["human"])
        };
        assert_eq!(
            dated.paused_at(),
            Some(DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap().with_timezone(&Utc))
        );

        assert_eq!(bead("no-metadata", "open", "feature", &["human"]).paused_at(), None);
        for metadata in [
            serde_json::json!({}),
            serde_json::json!({ "paused_at": null }),
            serde_json::json!({ "paused_at": "yesterday" }),
            serde_json::json!({ "paused_at": 1767225600 }),
        ] {
            let bead = Bead { metadata, ..bead("odd", "open", "feature", &["human"]) };
            assert_eq!(bead.paused_at(), None, "an unusable value is no time at all");
        }
    }

    // --- turn_ended (cb-ykz.1) -----------------------------------------------------------------

    #[test]
    fn state_record_without_turn_ended_parses() {
        // A state file written by an older `agent-state' carries the six pre-cb-ykz.1 keys and no
        // `turn_ended'. serde_json deserializes a missing Option<T> to None, so no
        // #[serde(default)] is needed and none should be added - this case is what pins that.
        let json = r#"{"state":"working","phase":"build","bead":"cb-1",
            "since":"2026-01-01T00:00:00Z","phase_since":"2026-01-01T00:00:00Z","pid":42}"#;
        let record: StateRecord = serde_json::from_str(json).unwrap();
        assert_eq!(record.turn_ended, None);

        // An explicit null maps to None too.
        let json = r#"{"state":"working","phase":"build","bead":"cb-1",
            "since":"2026-01-01T00:00:00Z","phase_since":"2026-01-01T00:00:00Z","pid":42,
            "turn_ended":null}"#;
        let record: StateRecord = serde_json::from_str(json).unwrap();
        assert_eq!(record.turn_ended, None);
    }

    #[test]
    fn derive_fleet_carries_turn_ended() {
        let root = Path::new("/r");
        let roster = vec![entry("Proven", AgentKind::Interactive)];
        let ended: DateTime<Utc> = "2026-01-01T00:05:00Z".parse().unwrap();
        let mut rec = record("working", 11);
        rec.turn_ended = Some(ended);
        let states =
            BTreeMap::from([("Proven".to_string(), StateObservation::Parsed(rec))]);
        let processes =
            vec![ProcessRow { pid: 11, ppid: None, args: proven_field("Proven", "/r") }];
        let rows = derive_fleet(&roster, &states, &processes, root);
        assert_eq!(rows[0].turn_ended, Some(ended));
    }

    #[test]
    fn derive_fleet_drops_turn_ended_for_a_dead_pid() {
        // A row whose pid is dead is stale: carrying its turn-end forward would describe a session
        // that no longer exists, the same rule `phase_since' and `bead' already follow.
        let root = Path::new("/r");
        let roster = vec![entry("Gone", AgentKind::Implementer)];
        let mut rec = record("working", 404);
        rec.turn_ended = Some("2026-01-01T00:05:00Z".parse().unwrap());
        let states = BTreeMap::from([("Gone".to_string(), StateObservation::Parsed(rec))]);
        let rows = derive_fleet(&roster, &states, &[], root);
        assert_eq!(rows[0].state, RowState::Dead);
        assert_eq!(rows[0].turn_ended, None);
        assert_eq!(rows[0].bead, None);
        assert_eq!(rows[0].phase_since, None);
    }

    // --- standby -------------------------------------------------------------------------------

    fn standby_row(name: &str, state: RowState) -> FleetRow {
        FleetRow {
            name: name.into(),
            role: "planner".into(),
            kind: AgentKind::Interactive,
            state,
            phase: None,
            bead: None,
            since: None,
            phase_since: None,
            turn_ended: None,
            pid: None,
            sessions: 0,
            diagnostic: None,
        }
    }

    /// cb-m0c increment 3 — a closing session shows its last word, not a green `up`.
    #[test]
    fn a_closing_session_holds_its_last_word() {
        let previous = vec![FleetRow {
            bead: Some("cb-m0c".into()),
            ..standby_row("Xavier", RowState::Waiting)
        }];
        let closing: BTreeSet<String> = ["Xavier"].into_iter().map(String::from).collect();

        // The state file is gone and the child is not yet reaped, so the derivation has nothing
        // but a live process and answers `Up` with no bead.
        let incoming = || vec![standby_row("Xavier", RowState::Up)];

        let held = hold_closing_rows(incoming(), &previous, &closing);
        assert_eq!(held[0].state, RowState::Waiting, "the row keeps its last honest word");
        assert_eq!(held[0].bead.as_deref(), Some("cb-m0c"), "and the bead beside it");

        // Nothing closing: `up` is the right answer for a session started outside this view,
        // which has no state file of its own (cb-d59.3).
        let untouched = hold_closing_rows(incoming(), &previous, &BTreeSet::new());
        assert_eq!(untouched[0].state, RowState::Up);
        assert_eq!(untouched[0].bead, None);

        // A closing name whose row is already `Dead` falls through, or `apply_standby` could
        // never restate it as `Standby`.
        let dead = hold_closing_rows(
            vec![standby_row("Xavier", RowState::Dead)],
            &previous,
            &closing,
        );
        assert_eq!(dead[0].state, RowState::Dead);

        // A closing name this view has no previous row for has nothing to hold.
        let unknown = hold_closing_rows(incoming(), &[], &closing);
        assert_eq!(unknown[0].state, RowState::Up);
    }

    /// cb-n6ht — one composition for the view and the page: hold, then starting, then standby,
    /// and the row's own `bead` is never written.
    #[test]
    fn compose_fleet_holds_then_restates_and_never_writes_the_bead() {
        let previous = vec![FleetRow {
            bead: Some("cb-m0c".into()),
            ..standby_row("Xavier", RowState::Waiting)
        }];
        let names = |list: &[&str]| -> BTreeSet<String> { list.iter().map(|n| n.to_string()).collect() };
        let starting: BTreeMap<String, String> =
            [("Beast".to_string(), "cb-1".to_string())].into_iter().collect();
        let facts = FleetFacts {
            previous: &previous,
            closing: names(&["Xavier"]),
            starting,
            armed: names(&["Rogue"]),
            parked: BTreeSet::new(),
        };
        let rows = compose_fleet(
            vec![
                standby_row("Xavier", RowState::Up),
                standby_row("Beast", RowState::Dead),
                standby_row("Rogue", RowState::Dead),
            ],
            &facts,
        );
        assert_eq!(rows[0].state, RowState::Waiting, "a closing row is held");
        assert_eq!(rows[1].state, RowState::Starting, "a handed row is starting");
        assert_eq!(rows[1].bead, None, "the state file's word is never overwritten");
        assert_eq!(rows[2].state, RowState::Standby, "an armed dead row stands by");
        let parked = FleetFacts { parked: names(&["Rogue"]), ..facts };
        assert_eq!(compose_fleet(vec![standby_row("Rogue", RowState::Dead)], &parked)[0].state, RowState::Dead);
    }

    #[test]
    fn bead_to_draw_is_the_rows_own_bead_then_the_handed_one() {
        let handed: BTreeMap<String, String> =
            [("Beast".to_string(), "cb-1".to_string())].into_iter().collect();
        let own = FleetRow { bead: Some("cb-9".into()), ..standby_row("Beast", RowState::Working) };
        assert_eq!(bead_to_draw(&own, handed.get("Beast").map(String::as_str)).as_deref(), Some("cb-9"));
        assert_eq!(bead_to_draw(&standby_row("Beast", RowState::Up), handed.get("Beast").map(String::as_str)).as_deref(), Some("cb-1"));
        assert_eq!(bead_to_draw(&standby_row("Rogue", RowState::Up), handed.get("Rogue").map(String::as_str)), None);
    }

    #[test]
    fn a_standby_row_goes_back_to_dead_when_its_promise_is_withdrawn() {
        let rows = vec![
            standby_row("Xavier", RowState::Standby),
            standby_row("Beast", RowState::Standby),
            standby_row("Rogue", RowState::Standby),
        ];
        let armed: BTreeSet<String> = ["Beast", "Rogue"].into_iter().map(String::from).collect();
        let failed: BTreeSet<String> = ["Rogue"].into_iter().map(String::from).collect();
        let out = apply_standby(rows, &armed, &failed);
        let states: Vec<RowState> = out.iter().map(|r| r.state.clone()).collect();
        assert_eq!(
            states,
            vec![RowState::Dead, RowState::Standby, RowState::Dead],
            "disarmed and parked both take the promise away; the armed one keeps it"
        );
    }

    #[test]
    fn an_armed_dead_row_is_restated_as_standby() {
        let rows = vec![
            standby_row("Xavier", RowState::Dead),
            standby_row("Beast", RowState::Dead),
            standby_row("Rogue", RowState::Working),
            standby_row("Cerebro", RowState::Dead),
        ];
        let armed: BTreeSet<String> = ["Xavier", "Beast", "Rogue"]
            .into_iter()
            .map(String::from)
            .collect();
        // Beast's launch was refused: a row promising a trigger is coming would be untrue.
        let failed: BTreeSet<String> = ["Beast"].into_iter().map(String::from).collect();

        let out = apply_standby(rows, &armed, &failed);
        assert_eq!(out[0].state, RowState::Standby);
        assert_eq!(out[1].state, RowState::Dead);
        assert_eq!(out[2].state, RowState::Working);
        // Unarmed and dead stays dead.
        assert_eq!(out[3].state, RowState::Dead);
    }

    #[test]
    fn a_state_file_can_never_produce_standby() {
        assert_eq!(
            row_state_for("standby"),
            RowState::Unknown("standby".to_string())
        );
    }

    // --- linked beads and the `gh` shapes -------------------------------------------------------

    fn linkable(id: &str, external_ref: Option<&str>, updated_at: Option<&str>) -> Bead {
        Bead {
            id: id.into(),
            title: id.into(),
            status: "open".into(),
            issue_type: "task".into(),
            labels: Vec::new(),
            priority: Some(2),
            updated_at: updated_at
                .map(|raw| DateTime::parse_from_rfc3339(raw).unwrap().with_timezone(&Utc)),
            assignee: None,
            metadata: serde_json::Value::Null,
            external_ref: external_ref.map(str::to_string),
        }
    }

    #[test]
    fn a_bead_filed_from_an_issue_carries_its_number() {
        let beads = vec![
            linkable("cb-3qh", Some("gh-58"), Some("2026-09-01T10:00:00Z")),
            linkable("cb-und", Some("gh-58"), None),
            linkable("cb-suf", Some("gh-12b"), Some("2026-09-01T10:00:00Z")),
            linkable("cb-jra", Some("jira-9"), Some("2026-09-01T10:00:00Z")),
            linkable("cb-non", None, Some("2026-09-01T10:00:00Z")),
        ];
        let linked = linked_beads(&beads);
        assert_eq!(linked.len(), 1, "only an anchored gh-<digits> with a time counts");
        assert_eq!(linked[0].id, "cb-3qh");
        assert_eq!(linked[0].issue, 58);
    }

    #[test]
    fn an_unlinked_bead_parses_without_the_key() {
        let beads: Vec<Bead> = serde_json::from_str(
            r#"[{"id":"cb-1","title":"t","status":"open","issue_type":"task",
                 "priority":2,"updated_at":null,"assignee":null}]"#,
        )
        .expect("a null external_ref is omitted by bd, so the key must default");
        assert_eq!(beads[0].external_ref, None);
    }

    #[test]
    fn a_settled_bead_is_in_no_bucket_and_still_linked() {
        let mut settled = linkable("cb-3qh", Some("gh-58"), Some("2026-09-01T10:00:00Z"));
        settled.status = "closed".into();
        settled.labels = vec!["verification:passed".into()];
        let buckets = partition_beads(vec![settled]);
        assert!(buckets.merged.is_empty(), "a settled bead is in no bucket");
        assert_eq!(buckets.linked.len(), 1, "and a RELEASED comment is still owed on its issue");
    }

    #[test]
    fn an_item_gh_cannot_date_is_dropped_and_the_rest_survive() {
        let issues: Vec<GhIssue> = serde_json::from_str(
            r#"[{"number":212,"updatedAt":"2026-09-01T10:00:00Z"},
                {"number":213,"updatedAt":null},
                {"number":214,"updatedAt":"tomorrow"}]"#,
        )
        .expect("one undateable item must not fail the whole parse");
        assert_eq!(issues.len(), 3);
        assert!(issues[0].updated_at.is_some());
        assert_eq!(issues[1].updated_at, None);
        assert_eq!(issues[2].updated_at, None);

        // And a non-scalar, which is what a peeked-not-consumed token would have failed on.
        let issues: Vec<GhIssue> = serde_json::from_str(
            r#"[{"number":215,"updatedAt":{"at":"2026-09-01T10:00:00Z"}},
                {"number":216,"updatedAt":"2026-09-01T10:00:00Z"}]"#,
        )
        .expect("an updatedAt that is an object leaves the rest of the list usable");
        assert_eq!(issues[0].updated_at, None);
        assert!(issues[1].updated_at.is_some());
    }

    #[test]
    fn a_pull_request_by_a_deleted_account_has_no_login() {
        let prs: Vec<GhPull> = serde_json::from_str(
            r#"[{"number":244,"updatedAt":"2026-09-01T10:00:00Z","isDraft":false,
                 "author":{"login":"navigator"}},
                {"number":245,"updatedAt":"2026-09-01T10:00:00Z","isDraft":true,
                 "author":{"login":null}},
                {"number":246,"updatedAt":"2026-09-01T10:00:00Z","isDraft":false,"author":null}]"#,
        )
        .expect("a deleted account is a pull request gh still lists");
        assert_eq!(prs[0].author.as_ref().unwrap().login.as_deref(), Some("navigator"));
        assert!(prs[1].is_draft);
        assert_eq!(prs[1].author.as_ref().unwrap().login, None);
        assert_eq!(prs[2].author, None);
    }

    // --- history -------------------------------------------------------------------------------

    fn history_row(agent: &str, state: &str) -> HistoryRow {
        HistoryRow {
            agent: agent.to_string(),
            state: state.to_string(),
            ..HistoryRow::default()
        }
    }

    #[test]
    fn a_history_row_renders_only_when_something_is_running() {
        // Nothing running in this state: no line at all.
        let idle = HistoryRow {
            count: 4,
            total_min: Some(88.0),
            median_min: Some(21.9),
            max_min: Some(40.0),
            open_min: None,
            ..history_row("Cyclops", "working")
        };
        assert_eq!(history_line(&idle), None);

        // Running, and well inside its own median.
        let running = HistoryRow {
            median_min: Some(21.9),
            open_min: Some(2.4),
            ..history_row("Cyclops", "working")
        };
        assert_eq!(
            history_line(&running),
            Some(("  Cyclops working 2m".to_string(), false))
        );

        // Running far past twice its median: long, and the median is named.
        let long = HistoryRow {
            median_min: Some(2.2),
            open_min: Some(536.6),
            ..history_row("Psylocke", "working")
        };
        assert_eq!(
            history_line(&long),
            Some((
                "  Psylocke working 537m - long, median 2m".to_string(),
                true
            ))
        );

        // A session waiting for an answer is absent entirely, however long it has waited: a
        // question waits until it is answered, and History does not measure the wait (cb-0q1).
        let asking = HistoryRow {
            median_min: Some(2.2),
            open_min: Some(536.6),
            ..history_row("Xavier", "asking")
        };
        assert_eq!(history_line(&asking), None);
        let asking_short = HistoryRow {
            median_min: Some(2.2),
            open_min: Some(1.0),
            ..history_row("Xavier", "asking")
        };
        assert_eq!(history_line(&asking_short), None);

        // Exactly twice the median is long: the boundary is inclusive, as elisp's `>=` is.
        let boundary = HistoryRow {
            median_min: Some(10.0),
            open_min: Some(20.0),
            ..history_row("Beast", "plan")
        };
        assert_eq!(
            history_line(&boundary),
            Some(("  Beast plan 20m - long, median 10m".to_string(), true))
        );

        // A state nothing has finished in has no median, and is never long however far it runs.
        let no_median = HistoryRow {
            median_min: None,
            open_min: Some(9_000.0),
            ..history_row("Forge", "sweep")
        };
        assert_eq!(
            history_line(&no_median),
            Some(("  Forge sweep 9000m".to_string(), false))
        );

        // A zero median is not a scale anything can be twice of, and is the same case.
        let zero_median = HistoryRow {
            median_min: Some(0.0),
            open_min: Some(9_000.0),
            ..history_row("Forge", "sweep")
        };
        assert_eq!(
            history_line(&zero_median),
            Some(("  Forge sweep 9000m".to_string(), false))
        );
    }

    #[test]
    fn a_history_summary_row_parses_with_every_aggregate_null() {
        let rows: Vec<HistoryRow> = serde_json::from_str(
            r#"[{"agent":"Cyclops","state":"working","count":0,"total_min":null,
                 "median_min":null,"max_min":null,"open_min":3.5}]"#,
        )
        .unwrap();
        assert_eq!(
            rows,
            vec![HistoryRow {
                agent: "Cyclops".to_string(),
                state: "working".to_string(),
                count: 0,
                total_min: None,
                median_min: None,
                max_min: None,
                open_min: Some(3.5),
            }]
        );
    }

    #[test]
    fn a_bead_detail_is_parsed_from_a_one_element_array() {
        let parsed = parse_bead_detail(br#"[{"id":"cb-1","description":"d","design":"g"}]"#)
            .expect("a one-element array parses");
        assert_eq!(
            parsed,
            BeadDetailFields {
                description: Some("d".into()),
                design: Some("g".into()),
                ..Default::default()
            }
        );
    }

    #[test]
    fn a_bead_detail_with_neither_field_parses() {
        let parsed = parse_bead_detail(br#"[{"id":"cb-1"}]"#).expect("omitted keys are None");
        assert_eq!(parsed, BeadDetailFields::default());
    }

    #[test]
    fn a_bead_detail_carries_its_relations_comments_and_dates() {
        let parsed = parse_bead_detail(
            br#"[{"id":"cb-1","notes":"n","acceptance_criteria":"a","created_by":"X",
                 "dependencies":[{"id":"p","title":"P","status":"open","priority":1,"issue_type":"epic","dependency_type":"parent-child"}],
                 "comments":[{"author":"W","text":"t","created_at":"2026-12-02T10:31:00Z"}]}]"#,
        )
        .expect("parses");
        assert_eq!(parsed.notes.as_deref(), Some("n"));
        assert_eq!(parsed.acceptance_criteria.as_deref(), Some("a"));
        assert_eq!(parsed.parent()[0].id, "p");
        assert_eq!(parsed.comments[0].author, "W");
    }

    #[test]
    fn an_empty_array_is_an_error() {
        assert!(parse_bead_detail(b"[]").is_err());
    }

    #[test]
    fn a_complete_bead_record_is_parsed_from_a_one_element_object_array() {
        let record = parse_bead_record(
            br#"[{"id":"cb-1","runbook":"Deploy it.","effort":3,"metadata":{"k":"v"}}]"#,
        )
        .expect("a one-element object array parses");

        assert_eq!(record.get("id"), Some(&serde_json::json!("cb-1")));
        assert_eq!(record.get("runbook"), Some(&serde_json::json!("Deploy it.")));
        assert_eq!(record.get("effort"), Some(&serde_json::json!(3)));
        assert_eq!(record.get("metadata"), Some(&serde_json::json!({"k":"v"})));
        assert!(parse_bead_record(b"[]").is_err());
        assert!(parse_bead_record(b"[1]").is_err());
        assert!(parse_bead_record(br#"[{"id":"cb-1"},{"id":"cb-2"}]"#).is_err());
    }

    // --- fleet health --------------------------------------------------------------------------

    #[test]
    fn a_health_report_parses_every_section() {
        let health = mockup_report();
        assert_eq!(health.since, "2026-09-03T13:20:00Z");
        assert_eq!(health.until, "2026-09-04T13:20:00Z");
        assert_eq!(health.start_ceiling, 8);
        assert_eq!(health.long_minutes, 60);
        assert_eq!(health.starts.len(), 10);
        assert_eq!(
            health.starts[0],
            HealthStarts { agent: "Xavier".into(), count: 15, over: true }
        );
        assert_eq!(
            health.passes[2],
            HealthPasses { agent: "Forge".into(), noop: 3, total: 3, holds_beads: false }
        );
        assert_eq!(
            health.running[0],
            HealthRunning {
                agent: "Psylocke".into(),
                state: "asking".into(),
                phase: Some("verify".into()),
                minutes: 74.2,
                bead: Some("cb-5kk".into()),
                long: true,
            }
        );
        assert!(health.disarmed.is_empty());
    }

    #[test]
    fn a_health_report_parses_its_nullable_fields() {
        let json = r#"{"since":"a","until":"b","running":[{"agent":"Cerebro","state":"working",
            "phase":null,"minutes":1.0,"bead":null,"long":false}],
            "disarmed":[{"ts":"t","event":"retire","agent":null,"detail":"d"}]}"#;
        let health: FleetHealth = serde_json::from_str(json).expect("nulls parse");
        assert_eq!(health.running[0].phase, None);
        assert_eq!(health.running[0].bead, None);
        assert_eq!(health.disarmed[0].agent, None);
        assert_eq!(health.disarmed[0].detail, "d");
    }

    #[test]
    fn a_health_report_with_empty_sections_parses() {
        let json = r#"{"since":"a","until":"b","start_ceiling":8,"long_minutes":60,
            "starts":[],"passes":[],"running":[],"disarmed":[]}"#;
        let health: FleetHealth = serde_json::from_str(json).expect("empty sections parse");
        assert_eq!(health, FleetHealth {
            since: "a".into(),
            until: "b".into(),
            start_ceiling: 8,
            long_minutes: 60,
            ..FleetHealth::default()
        });
    }

    fn spanning(since: &str, until: &str) -> FleetHealth {
        FleetHealth { since: since.into(), until: until.into(), ..FleetHealth::default() }
    }

    #[test]
    fn the_window_span_is_days_hours_or_minutes() {
        assert_eq!(
            health_span(&spanning("2026-09-03T13:20:00Z", "2026-09-04T13:20:00Z")),
            "24h"
        );
        assert_eq!(
            health_span(&spanning("2026-08-28T13:20:00Z", "2026-09-04T13:20:00Z")),
            "7d"
        );
        assert_eq!(
            health_span(&spanning("2026-09-04T11:50:00Z", "2026-09-04T13:20:00Z")),
            "90m"
        );
        assert_eq!(health_span(&spanning("not a time", "2026-09-04T13:20:00Z")), "the window");
        assert_eq!(health_span(&spanning("2026-09-04T13:20:00Z", "also not")), "the window");
        assert_eq!(
            health_span(&spanning("2026-09-04T13:20:00Z", "2026-09-04T13:20:00Z")),
            "the window",
            "a window of no length is no window"
        );
    }

    fn finding_lines(health: &FleetHealth) -> Vec<(HealthTone, String)> {
        health_findings(health).into_iter().map(|f| (f.tone, f.text)).collect()
    }

    #[test]
    fn health_findings_are_the_three_kinds_grouped() {
        assert_eq!(
            finding_lines(&mockup_report()),
            vec![
                (HealthTone::Alert, "Psylocke asking 74m — cb-5kk".to_string()),
                (HealthTone::Warn, "Xavier started 15× in 24h".to_string()),
                (HealthTone::Warn, "Cyclops started 9× in 24h".to_string()),
                (HealthTone::Warn, "Storm: 5 of 8 passes held no bead".to_string()),
            ]
        );
    }

    #[test]
    fn a_name_exactly_at_the_ceiling_is_not_a_finding() {
        let health = FleetHealth {
            start_ceiling: 8,
            starts: vec![HealthStarts { agent: "Storm".into(), count: 8, over: false }],
            ..spanning("2026-09-03T13:20:00Z", "2026-09-04T13:20:00Z")
        };
        assert_eq!(finding_lines(&health), Vec::new(), "`over` is the script's own flag");
    }

    #[test]
    fn a_running_row_with_no_bead_drops_the_dash_clause() {
        let health = FleetHealth {
            running: vec![HealthRunning {
                agent: "Cerebro".into(),
                state: "working".into(),
                phase: Some("sweep".into()),
                minutes: 107.1,
                bead: None,
                long: true,
            }],
            ..spanning("2026-09-03T13:20:00Z", "2026-09-04T13:20:00Z")
        };
        assert_eq!(
            finding_lines(&health),
            vec![(HealthTone::Alert, "Cerebro working 107m".to_string())]
        );
    }

    #[test]
    fn half_the_passes_holding_no_bead_is_not_yet_a_finding() {
        let of = |noop: i64, total: i64| HealthPasses {
            agent: "Storm".into(),
            noop,
            total,
            holds_beads: true,
        };
        assert!(!health_passes_finding(&of(4, 8)), "half is not more than half");
        assert!(health_passes_finding(&of(5, 8)));
    }

    #[test]
    fn a_single_no_op_pass_is_never_a_finding() {
        assert!(!health_passes_finding(&HealthPasses {
            agent: "Rogue".into(),
            noop: 1,
            total: 1,
            holds_beads: true,
        }));
    }

    #[test]
    fn a_role_that_holds_no_bead_never_produces_a_pass_finding() {
        assert!(!health_passes_finding(&HealthPasses {
            agent: "Forge".into(),
            noop: 3,
            total: 3,
            holds_beads: false,
        }));
    }

    #[test]
    fn a_disarm_event_produces_no_finding() {
        let health = FleetHealth {
            disarmed: vec![HealthDisarmed {
                ts: "2026-09-04T09:02:11Z".into(),
                event: "give-up".into(),
                agent: Some("Xavier".into()),
                detail: "5 starts produced no pass".into(),
            }],
            ..spanning("2026-09-03T13:20:00Z", "2026-09-04T13:20:00Z")
        };
        assert_eq!(finding_lines(&health), Vec::new());
    }
}
