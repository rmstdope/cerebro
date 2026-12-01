//! `cerebro-tui`: the standalone fleet screen, started by
//! `.cerebro/cerebro/scripts/cerebro-tui` and never by hand.
//!
//! It owns five things and nothing else: the terminal, the event loop, the workers that keep the
//! readers off the drawing thread, the sessions it hosts (cb-kcs.2.2), and - since cb-kcs.1 - the
//! supervision lease, through `SupervisorController`. Since cb-kcs.2.3 `s`, `f` and `k` reach the
//! fleet through `route_key` and `lifecycle_key`: it starts an agent, writes and clears a stop
//! flag, and kills a session it hosts, each refused with a visible line unless the lease says it
//! may. It writes no state file - `scripts/agent-state` is the one author of those, and this view
//! only ever DELETES one whose session it is ending. Since cb-kcs.5.1 it DOES write a bead: `x`
//! on a sweep finding runs the exact `bd` the confirmation named, and then `bd dolt push`. That
//! one write is deliberately outside the lease - the board is shared, and a view that may start
//! nothing may still close a delivered bead. Holding the lease is what makes
//! any of it legal; a view that does not hold it is exactly the reader it always was. The
//! controller owns the lease because ownership must end when the process does, and `TerminalGuard` beside it is the proof that a `Drop` is the only cleanup
//! a `?`, an early return and a panic all respect.
//!
//! Everything it needs to find the fleet is handed to it by the launcher in the environment. It
//! deliberately does not resolve a consumer root of its own: `scripts/consumer-root` is the one
//! place that question is answered, and a second answer in Rust would be a second answer.

use std::collections::BTreeMap;
use std::io::{self, Stdout, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use crossterm::clipboard::CopyToClipboard;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    KeyCode, KeyEvent, KeyEventKind,
};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, ExecutableCommand};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::layout::Rect;
use ratatui::Terminal;

use cerebro_tui::app::{
    self, App, AppAction, DetailWorker, FleetWorker, GhWorker, HealthWorker, HistoryWorker,
    ShipWorker, SweepWorker, TidyWorker, WorkWorker, WriteWorker,
};
use cerebro_tui::lifecycle;
use cerebro_tui::log::{self, Logger};
use cerebro_tui::model::{AgentKind, RosterEntry, RowState};
use cerebro_tui::readers::{
    self, CommandRunner, Commands, Programs, ReadError, ReaderPaths, RealCommands,
};
use cerebro_tui::supervisor::{
    reconcile_supervision, AcquireError, ReadOnlyReason, ReconcileAction, SupervisionMode,
    SupervisorLease,
};
use cerebro_tui::session::{self, SessionHost};
use cerebro_tui::triggers::{self, StartLedger, TriggerFacts};
use cerebro_tui::ui;

/// How long the loop waits for a keystroke before drawing again. Short enough that an elapsed
/// time on screen is never more than this out of date, long enough that an idle screen is not a
/// busy loop.
const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// The variables the launcher exports, in the order a missing one is reported. Fixed on purpose:
/// a navigator who started the binary by hand, rather than through `scripts/cerebro-tui`, gets
/// the same first line every time, naming the launcher that would have set them all.
const REQUIRED: [&str; 4] = [
    "CEREBRO_CONSUMER_ROOT",
    "CEREBRO_CONSUMER_SHARED_ROOT",
    "CEREBRO_CONSUMER_MOUNT",
    "CEREBRO_SCRIPTS",
];

fn main() -> ExitCode {
    let paths = match reader_paths(|name| std::env::var(name).ok()) {
        Ok(paths) => paths,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };

    match start(paths) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // The guard has already restored the terminal by the time this prints: it is dropped
            // inside `start`, whatever went wrong in there.
            eprintln!("cerebro-tui: {error}");
            ExitCode::FAILURE
        }
    }
}

/// The launcher's environment, turned into the roots the readers use.
///
/// An empty value is missing: `export CEREBRO_SCRIPTS=` is the same accident as never exporting
/// it, and an empty path would send `roster` looking in the process's cwd.
fn reader_paths(read: impl Fn(&str) -> Option<String>) -> Result<ReaderPaths, String> {
    let mut values = Vec::new();
    for name in REQUIRED {
        match read(name) {
            Some(value) if !value.is_empty() => values.push(value),
            _ => {
                return Err(format!(
                    "cerebro-tui: {name} is missing - start it with .cerebro/cerebro/scripts/cerebro-tui"
                ))
            }
        }
    }
    Ok(ReaderPaths {
        consumer_root: values[0].clone().into(),
        // The SHARED root, not the enclosing one: state files live in the checkout every worktree
        // shares, and it is what `scripts/launch` roots every session's marker sentence at.
        shared_root: values[1].clone().into(),
        scripts_dir: values[3].clone().into(),
    })
}


/// The lease, and the one place this binary decides what to do with it (cb-kcs.1).
///
/// It owns the `SupervisorLease` because ownership must end when the process does: dropping this
/// releases the listener, and `TerminalGuard` already proves that a `Drop` is the only cleanup an
/// early return, a `?` and a panic all respect.
///
/// The endpoint, identity and record are looked up by `acquire`, wherever a lease attempt is
/// made, until they are known (cb-pd0f). They are facts about the checkout rather than about this
/// run, so once found they are kept; but a lookup that failed - one slow exec under gate load - is
/// asked again on the next tick instead of leaving the view read-only for life. `start` applies
/// before the first frame, so a window that owns the checkout still owns it on that frame.
struct SupervisorController {
    lease: Option<SupervisorLease>,
    paths: ReaderPaths,
    commands: Commands,
    endpoint: Option<SocketAddr>,
    identity: Option<String>,
    record: Option<PathBuf>,
    last_request: Option<Instant>,
    /// The last ownership diagnostic worth a navigator's attention, printed to stderr when the
    /// screen exits.
    ///
    /// The header says the short sentence the navigator approved; the detail - which endpoint,
    /// which other checkout, which record was malformed - has to go SOMEWHERE, or an endpoint
    /// collision between two checkouts is undiagnosable by design. It cannot go on the screen
    /// (an absolute path in a status line is unreadable) and it cannot be printed while the
    /// alternate screen is up, so it is kept and printed on the way out.
    diagnostic: Option<String>,
}

impl SupervisorController {
    /// Reads nothing: the lookup is `acquire`'s, so a failed one is retried rather than kept.
    fn new(paths: ReaderPaths, commands: Commands) -> Self {
        Self {
            lease: None,
            paths,
            commands,
            endpoint: None,
            identity: None,
            record: None,
            last_request: None,
            diagnostic: None,
        }
    }

    /// Keep the latest ownership fault, for the exit line.
    ///
    /// One slot, not a log: the screen exits once, and the parting line should be what was wrong
    /// when it exited rather than the first thing that ever went wrong.
    fn note_diagnostic(&mut self, message: String) {
        self.diagnostic = Some(message);
    }

    /// Forget it. A fault that resolved must not be the parting line of an hour-long session -
    /// Emacs re-arms on recovery the same way, and the two sides are meant to say the same thing.
    fn clear_diagnostic(&mut self) {
        self.diagnostic = None;
    }

    /// What to print on the way out, if anything.
    fn diagnostic(&self) -> Option<&str> {
        self.diagnostic.as_deref()
    }

    /// Is a fresh attempt on the lease due? Five seconds, the fleet pane's own cadence: a lease
    /// that a crashed owner released has to be picked up about as fast as a state file that moved
    /// an agent.
    fn due(&self, now: Instant) -> bool {
        match self.last_request {
            None => true,
            Some(last) => now.duration_since(last) >= SUPERVISION_INTERVAL,
        }
    }

    fn requested(&mut self, now: Instant) {
        self.last_request = Some(now);
    }

    /// Reconcile the lease this tick, and return what to display.
    ///
    /// One boolean in and one mode out: hold it and this window supervises, or try to take it.
    /// Two things can fail an attempt: the lookup of where the lease lives, while that is still
    /// unknown (cb-pd0f), and the bind. Either one's reason is a `LockError` the header shows.
    fn apply(&mut self) -> SupervisionMode {
        let (mode, action) = reconcile_supervision(self.lease.is_some());
        let mode = match action {
            ReconcileAction::Keep => mode,
            ReconcileAction::Acquire => self.acquire(),
        };
        if !Self::keeps_diagnostic(&mode) {
            self.clear_diagnostic();
        }
        mode
    }

    /// Is this mode one in which the exit diagnostic is still worth printing?
    ///
    /// Everything else is healthy - supervising, an honest owner - and a fault that resolved must
    /// not be the parting line of an hour-long session.
    fn keeps_diagnostic(mode: &SupervisionMode) -> bool {
        matches!(mode, SupervisionMode::ReadOnly(ReadOnlyReason::LockError(_)))
    }

    /// Fill in where the lease lives, if any of it is still unknown. `Err` is the mode to show.
    fn locate(&mut self) -> Result<(), SupervisionMode> {
        if self.endpoint.is_some() && self.identity.is_some() && self.record.is_some() {
            return Ok(());
        }
        match readers::read_supervisor_location(&self.paths, self.commands.as_ref()) {
            Ok(Some(found)) => {
                self.endpoint = Some(found.endpoint);
                self.identity = Some(found.identity);
                self.record = Some(found.record);
                Ok(())
            }
            // The documented degrade, answered below with no diagnostic.
            Ok(None) => Ok(()),
            // A failed read is never an empty answer: this one names its call on the exit line
            // and in `errors.jsonl`, and is asked again on the next tick.
            Err(e) => {
                self.note_diagnostic(format!(
                    "supervision lease lookup failed: {}",
                    e.log_message()
                ));
                Err(SupervisionMode::ReadOnly(ReadOnlyReason::LockError(e.to_string())))
            }
        }
    }

    fn acquire(&mut self) -> SupervisionMode {
        if let Err(mode) = self.locate() {
            return mode;
        }
        let (Some(endpoint), Some(identity), Some(record)) =
            (self.endpoint, self.identity.as_ref(), self.record.as_ref())
        else {
            // No diagnostic: this is the DOCUMENTED degrade path, not a fault. A consumer whose
            // submodule predates `scripts/fleet-supervisor` has no lease for anybody to hold, and
            // this is the behaviour every consumer had before ownership existed. Printing here
            // would make the output channel loudest where nothing is wrong.
            return SupervisionMode::ReadOnly(ReadOnlyReason::LockError(
                "cannot locate the supervision lease".to_string(),
            ));
        };
        match SupervisorLease::try_acquire(endpoint, record, identity) {
            Ok(lease) => {
                self.lease = Some(lease);
                SupervisionMode::Supervising
            }
            // An honest live owner is the ordinary case and says everything on the header.
            Err(AcquireError::OwnedBy) => SupervisionMode::ReadOnly(ReadOnlyReason::OwnedBy),
            // Everything else is a diagnosis the navigator cannot make from the header alone -
            // an endpoint collision naming another checkout above all, which the whole
            // two-checksum port design rests on being VISIBLE.
            Err(other) => {
                self.note_diagnostic(format!("supervision lease at {endpoint}: {other}"));
                SupervisionMode::ReadOnly(ReadOnlyReason::LockError(other.to_string()))
            }
        }
    }

}

/// Reconcile the lease and put the answer on the screen, the log and the exit line.
///
/// The one place ownership is applied, so the five-second clock and `g` cannot come to disagree
/// about what a mode implies for the logger or the diagnostic.
fn reconcile_ownership(app: &mut App, state: &mut LoopState, config: &LoopConfig, at: DateTime<Utc>) {
    state.controller.requested(Instant::now());
    let mode = state.controller.apply();
    // Before anything else this tick writes: a view that has just gone read-only must have
    // written nothing further, and one that has just taken the checkout may.
    state.logger.set_enabled(mode.may_supervise());
    match state.controller.diagnostic() {
        // Already one-per-fault by construction (`clear_diagnostic`); `Logger::error`'s own
        // dedupe is what keeps a persisting one to a single line.
        Some(diagnostic) => {
            let diagnostic = diagnostic.to_string();
            state.logger.error("supervision", &diagnostic, at);
        }
        None => state.logger.clear_error("supervision"),
    }
    app.set_supervision(mode);
    // A view that takes charge on a retry performs the roster's declaration exactly as one that
    // took it at startup; after the first, this is a no-op (cb-eguq).
    declare_if_in_charge(app, state, &config.paths, config.commands.as_ref(), at);
}

/// How often the lease is reconciled. The fleet pane's cadence, for the same reason.
const SUPERVISION_INTERVAL: Duration = Duration::from_secs(5);

/// Anything that can end the loop: a terminal that stopped working, an event source that failed.
/// Boxed because the terminal's own error type is the backend's, and the test backend's is
/// `Infallible` - a concrete type here would make the loop untestable without a real terminal.
type Fatal = Box<dyn std::error::Error>;

fn start(paths: ReaderPaths) -> Result<(), Fatal> {
    // One worker per pane: a thirty-second `bd` behind a five-second `ps` would make each wait
    // for the other, which is the one thing two independently refreshed panes must not do.
    // The one runner this process ever uses. Every reader takes it as a parameter (cb-x3u), so
    // that a test about parsing answers from a table instead of starting a process.
    let commands: Commands = Arc::new(RealCommands);
    let fleet_worker = FleetWorker::spawn(paths.clone(), Programs::default(), commands.clone());
    let work_worker = WorkWorker::spawn(paths.clone(), Programs::default(), commands.clone());
    // A fourth thread for `gh`, on its own ten-minute cadence: three network calls behind a
    // rate limit would otherwise freeze the screen, keys and all (cb-kcs.4.3).
    // A seventh thread for one bead's `bd show`, spawned per `Enter` rather than on a cadence
    // (cb-41r).
    let detail_worker = DetailWorker::spawn(paths.clone(), Programs::default(), commands.clone());
    let plan_worker = DetailWorker::spawn(paths.clone(), Programs::default(), commands.clone());
    let gh_worker = GhWorker::spawn(paths.clone(), Programs::default(), commands.clone());
    // A fifth thread for the six sweep scripts, on their own ten-minute cadence: three of them
    // fetch from origin (cb-kcs.5.1).
    let sweep_worker = SweepWorker::spawn(paths.clone(), Programs::default(), commands.clone());
    // A sixth thread for `scripts/fleet-history`, on its own five-minute cadence: a `jq` walk
    // over a log that grows without limit (cb-kcs.5.4).
    let history_worker = HistoryWorker::spawn(paths.clone(), commands.clone());
    // A NINTH thread for `scripts/fleet-health`, on its own five-minute cadence and for the same
    // reason: a `jq` walk over logs that grow without limit (cb-xhu.4.2).
    let health_worker = HealthWorker::spawn(paths.clone(), commands.clone());
    // A TWELFTH for the Team decisions queue (cb-zeih.1): local files, on the fleet's tick.
    let decisions_worker = app::DecisionsWorker::spawn(paths.clone());
    // An EIGHTH thread for the two board writes, for the reason the other seven exist: a
    // `bd dolt push` is a network call bounded at thirty seconds, and running it on the drawing
    // thread froze the screen - keys and all - for as long as the remote took (cb-21g).
    let write_worker = WriteWorker::spawn(paths.clone(), Programs::default(), commands.clone());
    // A TENTH thread for worktree tidies, and not the write worker: a tree removal deletes a build
    // directory and fetches, and would hold the priority keys behind it (cb-10d.3).
    let tidy_worker = TidyWorker::spawn(paths.clone(), commands.clone());
    // An ELEVENTH for the ship sweep, which merges over the network (cb-tbrh).
    let ship_worker = ShipWorker::spawn(paths.clone(), commands.clone());
    // A THIRTEENTH for the evidence pages `o` serves and opens (cb-zeih.6).
    let evidence_servers = app::EvidenceServers::default();
    let evidence_worker = app::EvidenceWorker::spawn(
        paths.clone(),
        Programs::default(),
        commands.clone(),
        evidence_servers.clone(),
    );
    let workers = Workers {
        evidence: evidence_worker,
        evidence_servers: ServedEvidence(evidence_servers),
        tidy: tidy_worker,
        ship: ship_worker,
        fleet: fleet_worker,
        work: work_worker,
        detail: detail_worker,
        plan: plan_worker,
        gh: gh_worker,
        sweep: sweep_worker,
        history: history_worker,
        decisions: decisions_worker,
        health: health_worker,
        write: write_worker,
    };
    // Ownership before the first frame: the lease is taken here, so a window that owns the
    // checkout never draws a `Cerebro — starting` frame it has already left.
    let mut controller = SupervisorController::new(paths.clone(), commands.clone());
    let initial = controller.apply();
    let enabled = initial.may_supervise();
    let mut app = App::with_supervision(initial);
    // Created here and enabled from the mode this frame is drawn with: a logger that defaulted to
    // enabled would have one window - construction to that call - in which a read-only view
    // writes. The root is passed in and never resolved by the logger itself.
    let mut logger = Logger::new(&paths.shared_root);
    logger.set_enabled(enabled);

    // Built BEFORE the terminal guard, so the whole of it is dropped AFTER it: a child killed on
    // the way out must not be killed while the alternate screen is still up, and every
    // `Drop` must run with the terminal already restored. Its field order is its drop order, and
    // it reproduces the order these values had as locals.
    //
    // `told` is what each name was last told about the unranked set, in memory only
    // (cb-kcs.5.2).
    let mut state = LoopState {
        told: lifecycle::TriageLedger::default(),
        swept: lifecycle::SweepLedger::default(),
        host: SessionHost::default(),
        standby: Default::default(),
        logger,
        ledger: StartLedger::default(),
        controller,
        control: None,
        undeclared: None,
    };

    // Raw mode and the alternate screen are entered HERE and nowhere else, under a guard whose
    // `Drop` leaves them. A sequence of cleanup calls after the loop is skipped by `?`, by an
    // early return and by a panic - each of which has left somebody's terminal in raw mode with
    // no echo and no prompt.
    // The project's declarations, read once and here, whether or not this view may act yet: they
    // are facts about the checkout, and a view that takes charge on a later tick needs them as
    // much as one that took it on the first (cb-eguq).
    let (spacing, mut complaints) =
        readers::read_role_spacing(&paths, &SPACED_ROLES, commands.as_ref());
    let (cadences, cadence_complaints) =
        readers::read_role_cadence(&paths, &CADENCE_ROLES, commands.as_ref());
    complaints.extend(cadence_complaints);
    let (ux_multiple, multiple_complaint) = readers::read_ux_multiple(&paths, commands.as_ref());
    // Onto the same vector, so a bad declaration reaches the header by the path the spacing
    // complaint already uses.
    complaints.extend(multiple_complaint);
    let (work_refresh, work_refresh_complaint) =
        readers::read_work_refresh(&paths, commands.as_ref());
    app.set_work_refresh_interval(work_refresh);
    complaints.extend(work_refresh_complaint);
    state.undeclared = Some(complaints);
    declare_if_in_charge(&mut app, &mut state, &paths, commands.as_ref(), Utc::now());

    let config =
        LoopConfig { paths, programs: Programs::default(), commands, spacing, ux_multiple, cadences };

    let mut guard = TerminalGuard::enter(CrosstermTerminal)?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    let mut events = CrosstermEvents;
    let result = run(
        &mut terminal,
        &mut events,
        &mut app,
        &workers,
        &mut state,
        &config,
        Utc::now,
    );
    guard.leave()?;
    // After the alternate screen is gone, so it is readable: the header carries the short
    // sentence, and this is where the detail behind it goes.
    if let Some(diagnostic) = state.controller.diagnostic() {
        eprintln!("cerebro-tui: {diagnostic}");
    }
    result
}

/// One row, projected out of the fleet snapshot so the borrow of `app` ends before the loop acts
/// on it. Every field is what the supervision decision or its record needs, and nothing else.
struct SupervisedRow {
    name: String,
    role: String,
    kind: AgentKind,
    state: RowState,
    bead: Option<String>,
    phase: Option<String>,
    since: Option<DateTime<Utc>>,
    phase_since: Option<DateTime<Utc>>,
    stood: Option<i64>,
    stuck: Option<i64>,
}

/// Act on what `lifecycle::supervise_action` says about each row of the fleet snapshot that was
/// just applied - the three things this view does on its own, from what a hosted agent wrote in
/// its state file.
///
/// After the refresh and not before, and on the snapshot just derived rather than on one read
/// five seconds ago (`cerebro--tick`'s own order, `emacs/cerebro.el:6343-6353`): a row ended on
/// this tick must be restated by the next read, not acted on twice.
///
/// Gated on `mode.may_supervise()`: a view that does not own the checkout ends nothing.
///
/// One agent's failure never stops the others: each row's work is fallible and a failure sets the
/// notice, exactly as an `f` that could not write its flag does.
#[allow(clippy::too_many_arguments)]
fn supervise(
    app: &mut App,
    host: &mut SessionHost,
    ledger: &mut StartLedger,
    logger: &mut Logger,
    paths: &ReaderPaths,
    cadences: &BTreeMap<String, u64>,
    now: DateTime<Utc>,
    at: Instant,
) {
    // Somebody else has the checkout, so every armed name is a promise this view will not keep.
    // Clearing the set turns each row grey on the next fleet read, and a view that later acquires
    // the lease comes back with an empty armed set - the roster's declaration is performed once,
    // the first time this view takes charge - so the navigator presses `s` for the first session
    // of each name.
    //
    // It asks `hands_over` and NOT `may_supervise` (cb-nc8): the modes that mean "I could not find
    // out whose checkout this is" are recoverable on the next five-second poll, and emptying the
    // armed set on one of them is a permanent consequence drawn from a transient condition - which
    // is exactly the incident that bead is named for. Only somebody else having, or taking, the
    // checkout may disarm anything.
    if app.supervision.hands_over() && !app.armed.is_empty() {
        let names: Vec<String> = app.armed.iter().cloned().collect();
        app.armed.clear();
        let reason = match &app.supervision {
            cerebro_tui::supervisor::SupervisionMode::ReadOnly(reason) => reason.word(),
            _ => "-",
        };
        logger.write(
            log::Event::DisarmAll,
            now,
            &[
                ("mode", serde_json::Value::from(app.supervision.word())),
                ("reason", serde_json::Value::from(reason)),
                ("agents", serde_json::json!(names)),
            ],
        );
        app.set_notice(lifecycle::disarm_all_notice(names.len()));
    }
    // THE gate for everything below, and the only one: no row is looked at, no line is typed and
    // no decision is recorded unless this view holds the checkout. It sits after the disarm above
    // because `hands_over` is a different question (cb-nc8) - "somebody else has this checkout"
    // rather than "may I act now" - and only the first may empty the armed set.
    //
    // The stuck and resume branches below therefore ask it again NOWHERE: while a drain
    // existed they had to, because a draining view reached them with `may_supervise()` false, and
    // with the drain gone (cb-abs.2) a second guard would be a dead condition that reads as a live
    // one - the shape that grows a second, wrong gate the day somebody adds a mode.
    if !app.supervision.may_supervise() {
        return;
    }
    let rows: Vec<SupervisedRow> = app
        .fleet
        .content
        .value()
        .map(|rows| {
            rows.iter()
                .map(|row| SupervisedRow {
                    name: row.name.clone(),
                    role: row.role.clone(),
                    kind: row.kind,
                    state: row.state.clone(),
                    bead: row.bead.clone(),
                    phase: row.phase.clone(),
                    since: row.since,
                    phase_since: row.phase_since,
                    stood: row.since.map(|since| (now - since).num_seconds()),
                    stuck: lifecycle::stuck_for(&row.state, row.turn_ended, now),
                })
                .collect()
        })
        .unwrap_or_default();
    for row in rows {
        let SupervisedRow {
            name,
            role,
            kind,
            state,
            bead,
            phase,
            since,
            phase_since,
            stood,
            stuck,
        } = row;
        // The same shape for a stuck row, and it decides nothing: this bead makes a stopped
        // session visible and no more (cb-ykz.2). Gated on `may_supervise` - a
        // view that decides nothing records nothing - where the DRAWING is gated on nothing,
        // because looking at a fleet is not supervising it.
        match stuck {
            None => {
                app.stuck_logged.remove(&name);
            }
            Some(stood_stuck) => {
                if app.stuck_logged.insert(name.clone()) {
                    logger.write(
                        log::Event::Stuck,
                        now,
                        &[
                            ("agent", serde_json::Value::from(name.as_str())),
                            ("role", serde_json::Value::from(role.as_str())),
                            ("state", serde_json::Value::from(state.word())),
                            ("phase", phase.clone().map(serde_json::Value::from)
                                .unwrap_or(serde_json::Value::Null)),
                            ("bead", bead.clone().map(serde_json::Value::from)
                                .unwrap_or(serde_json::Value::Null)),
                            ("stuck_for", serde_json::Value::from(stood_stuck)),
                        ],
                    );
                }
            }
        }
        // The resume memory (cb-ykz.3). It SURVIVES the row being un-stuck - the typed line is
        // itself what un-stuck it - and is dropped only by evidence that the agent did something:
        // its state file moved, or it left `Working` altogether.
        match app.resumed.get(&name) {
            Some(&recorded) if state == RowState::Working && recorded == (since, phase_since) => {}
            Some(_) => {
                app.resumed.remove(&name);
            }
            None => {}
        }
        let resume_stale = app.resumed.contains_key(&name);
        // The other half of the memory, and a different question: `resumed` is "was this name
        // told and has it done nothing since", which survives the row being un-stuck;
        // `resumed_this_stretch` is "has it already been told within THIS stretch", which does
        // not. Without it a row with no `since` - never recorded above - would be told on every
        // tick for ever.
        if stuck.is_none() {
            app.resumed_this_stretch.remove(&name);
        }
        let agent = lifecycle::Supervised {
            kind,
            state: &state,
            ours: host.supervisable(&name),
            stop_flag: lifecycle::stop_flag_set(paths, &name),
            // `cerebro-idle-ends-pass-roles` is empty in this fleet, and this crate has no place
            // to declare one. Do not invent a declaration for it.
            idle_ends_pass: false,
            stood,
            stuck,
            resume_stale,
            question_expiry: triggers::question_expiry(&role, cadences),
        };
        let Some(action) = lifecycle::supervise_action(agent) else { continue };
        // A pass ended because its question expired says so, not "finished its pass" (cb-0n1n).
        let ended_notice = |action| match (state == RowState::Asking, agent.question_expiry) {
            (true, Some(bound)) => lifecycle::unanswered_notice(action, &name, bound),
            _ => lifecycle::supervision_notice(action, &name, stuck.is_some()),
        };
        // A resume the view will not carry out is not a decision, and must not be recorded as
        // one: `decisions.jsonl` keeps months because it holds what was DONE (cb-xhu.2), and a row
        // already told within this stretch would otherwise write a line every five seconds while
        // nothing at all was typed. Decided before the record for that reason, where every other
        // suppression sits after it.
        if action == lifecycle::Supervision::Resume && app.resumed_this_stretch.contains(&name) {
            continue;
        }
        // The record of the decision, before it is carried out and whatever it is: the five
        // fields elisp writes, in its order. `state` is the ROW's own word, so an `Unknown(w)`
        // contributes `w`; `stop_flag` is the string `"set"` or null, never a boolean.
        logger.write(
            match action {
                lifecycle::Supervision::Retire => log::Event::Retire,
                lifecycle::Supervision::End => log::Event::End,
                lifecycle::Supervision::Resume => log::Event::Resume,
            },
            now,
            &[
                ("agent", serde_json::Value::from(name.as_str())),
                ("role", serde_json::Value::from(role.as_str())),
                ("state", serde_json::Value::from(state.word())),
                ("bead", bead.clone().map_or(serde_json::Value::Null, serde_json::Value::from)),
                (
                    "stop_flag",
                    if agent.stop_flag {
                        serde_json::Value::from("set")
                    } else {
                        serde_json::Value::Null
                    },
                ),
            ],
        );
        match action {
            lifecycle::Supervision::Retire => {
                // Retiring disarms, which is what makes a stop flag on a standby implementer mean
                // *disarmed* rather than *retried*. `End` deliberately does NOT: ending a pass is
                // exactly the moment a name should stay armed, since the trigger that starts its
                // next session is what the armed set exists to allow.
                app.armed.remove(&name);
                // The instruction before the record (`emacs/cerebro.el:4537-4540`'s own order):
                // the flag is what the next session under that name would otherwise inherit, and
                // ending is the step that can fail.
                if let Err(error) = lifecycle::clear_stop_flag(paths, &name) {
                    let text = format!("Could not clear the stop flag for {name}: {error}");
                    logger.error(&format!("supervise {name}"), &text, now);
                    app.set_notice(text);
                    continue;
                }
                host.end(paths, &name);
                ledger.note_ended(&name, now);
                app.resumed.remove(&name);
                app.resumed_this_stretch.remove(&name);
                app.set_notice(ended_notice(action));
            }
            lifecycle::Supervision::End => {
                host.end(paths, &name);
                // The authoritative `ended_at`: the moment this view ended the pass, which is
                // what the unchanged-work guard measures a start against.
                ledger.note_ended(&name, now);
                app.resumed.remove(&name);
                app.resumed_this_stretch.remove(&name);
                app.set_notice(ended_notice(action));
            }
            // Gated by `supervise`'s own top-level return, together with the once-per-stretch
            // guard decided above, so that neither writes a line saying it happened.
            //
            // TWO sets, answering two different questions. `resumed_this_stretch` is "have I
            // already told this name within this stretch", and it is what stops a second line;
            // `resumed` is "was it told and has it done nothing since", which is the escalation
            // and which survives the row being un-stuck. The first alone could never escalate;
            // the second alone leaves a row with no `since` - never recorded there - told on
            // every tick for ever.
            lifecycle::Supervision::Resume => {
                app.resumed_this_stretch.insert(name.clone());
                host.type_line(&name, lifecycle::resume_message(kind), at);
                // Recorded only when there is a timestamp to compare against later: a missing
                // one is not evidence that nothing happened.
                if since.is_some() {
                    app.resumed.insert(name.clone(), (since, phase_since));
                }
                app.set_notice(lifecycle::supervision_notice(action, &name, true));
            }
        }
    }
}


/// Type the triage line into an idle orchestrator this view hosts, on the rows just applied.
///
/// After `start_due` and not before - `cerebro--tick`'s own order (`emacs/cerebro.el:6440-6445`):
/// a Cerebro started on this very tick has no session to type into until the next read restates
/// its row.
///
/// Gated on `may_supervise()`: a triage line is a NEW instruction, and a view
/// handing supervision over issues none.
fn triage_tell(
    app: &mut App,
    host: &mut SessionHost,
    told: &mut lifecycle::TriageLedger,
    logger: &mut Logger,
    now: DateTime<Utc>,
    at: Instant,
) {
    if !app.supervision.may_supervise() {
        return;
    }
    // No board, no line - `TriggerFacts`' own rule, said without a sentinel. The ids are OWNED,
    // because `app` is needed mutably below.
    let Some(ids) = app.work.content.value().map(triggers::unranked_ids) else { return };
    let panel_age = app.work_requested_at().map(|asked| (now - asked).num_seconds());
    // Everything this pass will judge, collected BEFORE `app` is touched mutably: `fleet_rows`
    // borrows `app` and `set_notice` needs it mutably, exactly as `supervise` collects its own.
    let rows: Vec<(String, String, AgentKind, RowState, Option<i64>)> = app
        .fleet
        .content
        .value()
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    (
                        row.name.clone(),
                        row.role.clone(),
                        row.kind,
                        row.state.clone(),
                        row.since.map(|since| (now - since).num_seconds()),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if ids.is_empty() {
        // Forgotten the moment the set is empty, so a set that comes back is told as a change and
        // not as a repeat (`cerebro--triage-told`'s own rule).
        for (name, _, _, _, _) in &rows {
            told.forget(name);
        }
        return;
    }
    for (name, role, kind, state, idle_for) in rows {
        let agent = lifecycle::Triaged {
            role: &role,
            kind,
            state: &state,
            ours: host.supervisable(&name),
            ids: &ids,
            told: told.told(&name),
            idle_for,
            panel_age,
            now,
        };
        let Some(action) = lifecycle::triage_action(agent) else { continue };
        // The line FIRST, then the ledger, then the notice and the record. `ours` has already
        // established the session is there to take it, so nothing is recorded for a line that was
        // not sent - a named divergence from `cerebro--triage-tell`, which records and logs even
        // when no buffer took the string (the navigator's choice, round three).
        host.type_line(&name, &lifecycle::triage_message(&ids), at);
        told.note_told(&name, &ids, now);
        app.set_notice(lifecycle::triage_notice(&name, ids.len()));
        logger.write(
            log::Event::Triage,
            now,
            &[
                ("agent", serde_json::Value::from(name.as_str())),
                ("role", serde_json::Value::from(role.as_str())),
                ("ids", serde_json::Value::from(ids.clone())),
                (
                    "repeat",
                    serde_json::Value::from(action == lifecycle::Triage::Repeat),
                ),
            ],
        );
    }
}


/// Type the sweep line into an idle orchestrator this view hosts, on the rows just applied.
///
/// After `start_due` and not before - `triage_tell`'s own reason: a Cerebro started on this very
/// tick has no session to type into until the next read restates its row.
///
/// Gated on `may_supervise()`, like the triage line: typing a line is session lifecycle, and a
/// view that does not hold the checkout issues no instruction.
///
/// It reads no board at all - no `WorkBuckets`, no `panel_age` - so unlike `triage_tell` it has
/// no "no board, no line" guard.
///
/// A mark FREEZES across a read-only spell rather than advancing, because a view that may not
/// supervise never reaches this function at all - so a view that takes the lease after a long
/// read-only spell finds the mark already past and types at once. That is deliberate: nobody swept
/// while nobody held the checkout, so a sweep is exactly what is owed.
fn sweep_tell(
    app: &mut App,
    host: &mut SessionHost,
    swept: &mut lifecycle::SweepLedger,
    logger: &mut Logger,
    now: DateTime<Utc>,
    at: Instant,
) {
    if !app.supervision.may_supervise() {
        return;
    }
    // Collected BEFORE `app` is touched mutably: `fleet.content.value()` borrows `app` and
    // `set_notice` needs it mutably, exactly as `triage_tell` collects its own.
    let rows: Vec<(String, String, AgentKind, RowState)> = app
        .fleet
        .content
        .value()
        .map(|rows| {
            rows.iter()
                .map(|row| (row.name.clone(), row.role.clone(), row.kind, row.state.clone()))
                .collect()
        })
        .unwrap_or_default();
    for (name, role, kind, state) in rows {
        let queued = swept.pending(&name);
        let agent = lifecycle::Sweeping {
            role: &role,
            kind,
            state: &state,
            ours: host.supervisable(&name),
            since_mark: swept.mark(&name).map(|at| (now - at).num_seconds()),
            pending: queued,
        };
        match lifecycle::sweep_action(agent) {
            None => continue,
            Some(lifecycle::Sweep::Forget) => swept.forget(&name),
            Some(lifecycle::Sweep::Mark) => swept.note_marked(&name, now),
            Some(lifecycle::Sweep::Queue) => swept.note_pending(&name),
            Some(lifecycle::Sweep::Tell) => {
                // The line FIRST, then the ledger, then the notice and the record. `ours` has
                // already established the session is there to take it, so nothing is recorded
                // for a line that was not sent.
                host.type_line(&name, lifecycle::SWEEP_MESSAGE, at);
                swept.note_marked(&name, now);
                app.set_notice(lifecycle::sweep_notice(&name));
                logger.write(
                    log::Event::SweepTell,
                    now,
                    &[
                        ("agent", serde_json::Value::from(name.as_str())),
                        ("role", serde_json::Value::from(role.as_str())),
                        ("queued", serde_json::Value::from(queued)),
                    ],
                );
            }
        }
    }
}

/// Start every standby row whose trigger is true. The port of `cerebro--start-due`, less its
/// retry and give-up branches, which are cb-kcs.4.2's.
///
/// After `supervise` and not before (`cerebro--tick`'s own order): a session ended on this tick
/// must not also be started on it, and a row restated by the next read is what makes that true.
///
/// Gated on `mode.may_supervise()`, which is `Supervising` alone.
///
/// One agent's failure never stops the others: each row's work is fallible, and a failure is
/// reported exactly as an `s` that could not launch is.
#[allow(clippy::too_many_arguments)]
fn start_due(
    app: &mut App,
    host: &mut SessionHost,
    ledger: &mut StartLedger,
    logger: &mut Logger,
    paths: &ReaderPaths,
    spacing: &BTreeMap<String, u64>,
    ux_multiple: usize,
    cadences: &BTreeMap<String, u64>,
    roster: &[RosterEntry],
    now: DateTime<Utc>,
) {
    if !app.supervision.may_supervise() {
        return;
    }
    // No board, no starts. This is `most-positive-fixnum`'s whole job in elisp, said without a
    // sentinel: a `Stale` work pane still carries its last good buckets and is used.
    let Some(buckets) = app.work.content.value() else { return };
    // Every bead a row, a handover or a give-back already holds: no start is given one (cb-10d.1).
    let spoken = app.spoken_for();
    let mut facts = TriggerFacts::derive(
        buckets,
        roster,
        &spoken,
        |name| lifecycle::stop_flag_set(paths, name),
        app.gh_answer(),
        ux_multiple,
    )
    .with_cadences(cadences.clone());
    // The view's own give-backs are not a changed queue (cb-4yj4).
    for (name, bead) in std::mem::take(&mut app.returned) {
        ledger.note_given_back(&name, &bead);
    }
    ledger.settle_given_back(&facts, |name, bead| lifecycle::still_held(buckets, name, bead));

    let standby: Vec<(String, String)> = app
        .fleet_rows()
        .iter()
        .filter(|row| row.state == RowState::Standby)
        .map(|row| (row.name.clone(), row.role.clone()))
        .collect();
    // The cadence roles' cell counts down to a moment, so the label needs the row's own
    // `ended_at` and the clock as well as the fleet's facts (cb-kcs.4.3).
    app.set_standby_labels(
        standby
            .iter()
            .filter_map(|(name, role)| {
                let agent = triggers::AgentFacts {
                    role,
                    ended_at: ledger.ended_at(name),
                    started_at: ledger.started_at(name),
                    last_fingerprint: ledger.fingerprint(name),
                };
                let failures = ledger.failures(name);
                triggers::standby_cell(
                    role,
                    &facts,
                    agent,
                    now,
                    failures,
                    triggers::retry_wait(failures, ledger.started_at(name), now),
                )
                .map(|cell| (name.clone(), cell))
            })
            .collect(),
    );

    for (name, role) in &standby {
        // A name `start_given` launched this tick still reads `Standby` in this tick's rows.
        if app.handed.contains_key(name) {
            continue;
        }
        // A flagged name is never started, whatever its trigger says: that is what `f` means. A
        // deliberate, named divergence from `cerebro--start-due`, which checks no flag at all
        // even though `cerebro--supervise-action`'s own comment says a standby role's flag
        // belongs there. Strictly fewer starts, and it makes `f` mean one thing.
        let flagged = lifecycle::stop_flag_set(paths, name);
        let spacing_value = triggers::spacing_for(role, spacing);
        let peers = triggers::role_peers(name, role, roster);
        let failures = ledger.failures(name);
        // Inside the loop, not before it, because `note_started` writes into the ledger - so the
        // second planner in this very pass already sees the first.
        let decision = triggers::start_decision(
            &facts,
            triggers::StartInputs {
                agent: triggers::AgentFacts {
                    role,
                    ended_at: ledger.ended_at(name),
                    started_at: ledger.started_at(name),
                    last_fingerprint: ledger.fingerprint(name),
                },
                flagged,
                failures,
                peers: &peers,
                started_at: ledger.started_at_map(),
                spacing: spacing_value,
            },
            now,
        );
        let triggers::StartGuards { reason, held_by_guard, spaced_out, backed_off, .. } =
            decision.guards;

        // What the trigger read and what held it, before anything is done about it: the file
        // reads *here is what it saw, then here is what it did*.
        let flag = |set: bool| if set { serde_json::Value::Bool(true) } else { serde_json::Value::Null };
        logger.evaluation(
            now,
            &[
                ("agent", serde_json::Value::from(name.as_str())),
                ("role", serde_json::Value::from(role.as_str())),
                (
                    "reason",
                    reason.clone().map_or(serde_json::Value::Null, serde_json::Value::from),
                ),
                ("planned", serde_json::Value::from(facts.planned)),
                ("implementers", serde_json::Value::from(facts.implementers)),
                (
                    "p0_unplanned",
                    if facts.p0_unplanned.is_empty() {
                        serde_json::Value::Null
                    } else {
                        serde_json::Value::from(facts.p0_unplanned.clone())
                    },
                ),
                ("p4_unranked", serde_json::Value::from(facts.unranked.len())),
                ("merged_unverified", serde_json::Value::from(facts.merged_unverified)),
                ("stale_verdicts", serde_json::Value::from(facts.stale_verdicts)),
                ("held_by_guard", flag(held_by_guard)),
                ("spaced_out", flag(spaced_out)),
                (
                    "spacing",
                    spacing_value.map_or(serde_json::Value::Null, serde_json::Value::from),
                ),
                ("backed_off", flag(backed_off)),
                ("stop_flag", flag(flagged)),
                // Standby when the list was built and not armed now: something disarmed it
                // earlier in this tick.
                ("disarmed", flag(!app.armed.contains(name))),
                ("failed_starts", serde_json::Value::from(failures)),
            ],
        );

        let (reason, bead, failures_before_launch, found) = match decision.action {
            triggers::StartAction::Hold => continue,
            triggers::StartAction::GiveUp { total } => {
                // The counter holds the failures BEFORE this start, and the one that brought us
                // here is what the notice and the row name; left behind, they say different
                // numbers about the same sessions.
                ledger.set_failures(name, total);
                host.note_gave_up(name, total);
                // In this order, or the row is restated from an `exits` map that does not yet know.
                app.set_exits(host.exits());
                app.armed.remove(name);
                app.reapply_standby();
                let text = triggers::give_up_notice(name, total);
                logger.write(
                    log::Event::GiveUp,
                    now,
                    &[
                        ("agent", serde_json::Value::from(name.as_str())),
                        ("role", serde_json::Value::from(role.as_str())),
                        ("failed_starts", serde_json::Value::from(total)),
                    ],
                );
                // And the same sentence the row and the notice carry, in the file the navigator
                // is sent to.
                logger.error(&format!("start {name}"), &text, now);
                app.set_notice(text);
                continue;
            }
            triggers::StartAction::Start { reason, bead, failures, fingerprint } => {
                (reason, bead, failures, fingerprint)
            }
        };

        ledger.set_failures(name, failures_before_launch);
        // `clears_flag` is `false` and can only be: a flagged name is never `Start`ed.
        match lifecycle::start(host, paths, name, false, bead.as_deref()) {
            Ok(_) => {
                if let Some(id) = &bead {
                    // The within-tick rule: the next row in this loop is not handed it again.
                    facts.take(id);
                }
                // `found` was taken by the decision from the facts as this pass FOUND them, so
                // the `take` above cannot reach it (cb-r9ac).
                record_start(
                    app,
                    ledger,
                    logger,
                    Started { name, role, bead: bead.as_deref(), reason: Some(&reason), found, clear_failures: false },
                    now,
                );
                app.set_notice(triggers::start_notice(name, &reason));
            }
            // The red Session pane is the report, which is the rule `s` already follows.
            Err(error) => {
                logger.error(&format!("start {name}"), &error.to_string(), now);
                host.note_refusal(name, &error.to_string(), now);
            }
        }
    }

    // Seen REPORTING, not merely seen: a row up without a word of its own has run no pass, and
    // `note_seen_up` would clear its failed starts (cb-lt16).
    let seen: Vec<String> = app
        .fleet_rows()
        .iter()
        .filter(|row| lifecycle::row_reported(row))
        .map(|row| row.name.clone())
        .collect();
    for name in seen {
        ledger.note_seen_up(&name, now);
    }
}

/// Copy the stop-flagged names onto `App`, so the Fleet pane can draw the marker cb-44b added.
///
/// Read every iteration rather than on the fleet refresh: `f` returns `AppAction::None`, so a set
/// that only moved with the five-second read would leave the marker up to five seconds behind the
/// keystroke that caused it. A `stat` per roster row at 200ms is the same order as the per-name
/// `stop_flag_set` the start path already does each tick.
///
/// Deliberately OUTSIDE any `may_supervise` guard, unlike `set_standby_labels`: a flag is true
/// whoever set it, and a read-only view draws it.
fn refresh_flagged(app: &mut App, paths: &ReaderPaths) {
    // Two steps because `fleet_rows` borrows `app` immutably and `set_flagged` needs it mutably.
    let names: Vec<String> = app.fleet_rows().iter().map(|row| row.name.clone()).collect();
    app.set_flagged(
        names
            .into_iter()
            .filter(|name| lifecycle::stop_flag_set(paths, name))
            .collect(),
    );
}

/// One `exit` line per child reaped since the last frame.
///
/// Its own function rather than eight lines in the frame block, so the rule it encodes -
/// which endings are this view's own doing - is testable without a terminal.
fn log_exits(logger: &mut Logger, host: &mut SessionHost, now: DateTime<Utc>) {
    // An `exit` line only for an ending this view did NOT cause: `end` has already said
    // what happened when it did, and `exit` keeps meaning what it means in Emacs's file.
    // `classify_exit` is the same test the verdict column uses rather than a second one.
    for (name, ended, last_line) in host.take_reaped() {
        if matches!(ended, session::Ended::Signal(_) | session::Ended::ByView) {
            continue;
        }
        let code = match ended {
            session::Ended::Status(status) => status.to_string(),
            // Unreachable: both are skipped above. A word rather than a panic, because a
            // log is not a place to bring the view down.
            _ => "by-view".to_string(),
        };
        logger.write(
            log::Event::Exit,
            now,
            &[
                ("agent", serde_json::Value::from(name.as_str())),
                ("code", serde_json::Value::from(code.as_str())),
                // `true` or null, never `false`: a clean exit is not an abnormal one, and
                // a boolean would quietly change the shape a reader splits on.
                (
                    "abnormal",
                    if lifecycle::classify_exit(ended).is_some() {
                        serde_json::Value::Bool(true)
                    } else {
                        serde_json::Value::Null
                    },
                ),
                // The last line the child painted, taken from its own screen after the
                // reader thread was joined. Null means it painted nothing at all, which is
                // what makes "and printed nothing" below mean something.
                (
                    "last_line",
                    last_line
                        .as_deref()
                        .map_or(serde_json::Value::Null, serde_json::Value::from),
                ),
            ],
        );
        // An abnormal exit the launcher did not explain reaches the file the navigator is told
        // to open. Not one it DID explain - `scripts/launch-refused` has already written that
        // line, and a second is the duplicate. The same carve-out `cerebro.el` makes.
        if lifecycle::classify_exit(ended).is_some() && ended != session::Ended::Status(2) {
            let message = match last_line.as_deref() {
                Some(line) => format!("exited with code {code}: {line}"),
                None => format!("exited with code {code} and printed nothing"),
            };
            logger.error(&format!("session {name}"), &message, now);
        }
    }
}

/// One `disarm` line: the name, its role, and which act disarmed it - `kill` or `standby`.
///
/// `by` because `log_start` already spells "who asked for this" as `by`, and `standby` because
/// that is the word the row itself carries. A retire, a give-up and a handover write their own
/// lines and gain none of these: two lines for one decision makes the file's own counting wrong.
/// Queue a give-back of BEAD from NAME and write its `give-back` decision line - written when the
/// release is QUEUED, the rule `Event::Sweep`'s doc gives (cb-10d.1).
fn queue_give_back(
    app: &mut App,
    logger: &mut Logger,
    name: &str,
    bead: &str,
    cause: lifecycle::GiveBack,
    now: DateTime<Utc>,
) {
    app.queue_release(name, bead, cause);
    logger.write(
        log::Event::GiveBack,
        now,
        &[
            ("agent", serde_json::Value::from(name)),
            ("bead", serde_json::Value::from(bead)),
            ("cause", serde_json::Value::from(cause.word())),
        ],
    );
}

/// Hand every recorded worktree whose owner is no longer running on its bead to
/// `release-bead --worktree` (cb-10d.3). Gated on supervision, and run after `give_back` and before
/// `start_due`, for `give_back`'s reason: a name restarted on this tick must not look like the owner
/// of the tree it just left. Writes no line: the `tidy` line is written on the answer.
///
/// One rule, read off the records every tick, covers a pass that ended, a retire, a crash, a `k`, a
/// refused start and a view that restarted - no hook in `supervise` is needed.
fn tidy_worktrees(app: &mut App, host: &SessionHost, paths: &ReaderPaths, now: DateTime<Utc>) {
    if !app.supervision.may_supervise() {
        return;
    }
    for record in lifecycle::read_worktree_records(paths, std::time::SystemTime::now()) {
        let row = app.fleet_rows().iter().find(|row| row.name == record.owner).cloned();
        let row_alive = row.as_ref().is_some_and(lifecycle::row_is_alive);
        let owner_current = row
            .and_then(|row| row.bead)
            .or_else(|| app.handed.get(&record.owner).cloned());
        let tidying = !app.may_tidy(&record.bead, now);
        if lifecycle::tree_to_tidy(
            host.is_live(&record.owner),
            row_alive,
            owner_current.as_deref(),
            &record.bead,
            tidying,
            record.age_seconds,
        ) {
            app.queue_tidy(&record.owner, &record.bead);
        }
    }
}

/// Settle one tidy answer: a `tidy` decision line for what was done, or an `errors.jsonl` line
/// under `tidy` for a tidy that failed - and, for a failure, the agreed red line at most once in
/// ten minutes per bead (cb-10d.4). A `retry` is recorded and never drawn.
fn settle_tidy(app: &mut App, logger: &mut Logger, answer: &app::TidyAnswer, now: DateTime<Utc>) {
    let key = format!("tidy:{}", answer.bead);
    match &answer.outcome {
        lifecycle::TidyOutcome::Failed { cause } => {
            logger.error(
                "tidy",
                &format!("release-bead --worktree {} {} failed: {cause}", answer.name, answer.bead),
                now,
            );
            app.complain(&key, lifecycle::tidy_failure(&answer.name, &answer.bead, cause), now);
        }
        lifecycle::TidyOutcome::Retry => logger.error(
            "tidy",
            &format!(
                "release-bead --worktree {} {}: the git remote did not answer",
                answer.name, answer.bead
            ),
            now,
        ),
        outcome => {
            app.settle_complaint(&key);
            logger.clear_error("tidy");
            let reason = match outcome {
                lifecycle::TidyOutcome::Kept { reason } => serde_json::Value::from(reason.as_str()),
                _ => serde_json::Value::Null,
            };
            logger.write(
                log::Event::Tidy,
                now,
                &[
                    ("agent", serde_json::Value::from(answer.name.as_str())),
                    ("bead", serde_json::Value::from(answer.bead.as_str())),
                    ("outcome", serde_json::Value::from(outcome.word())),
                    ("reason", reason),
                ],
            );
        }
    }
    app.finish_tidy(answer, now);
}

/// Settle one ship sweep (cb-tbrh): a `ship` decision line per act, and an `errors.jsonl` line
/// under `ship` for each act that failed and for a sweep that would not run. Nothing is drawn: a
/// bead being shipped is read off the board like any other.
fn settle_ship(
    app: &mut App,
    logger: &mut Logger,
    result: Result<Vec<readers::ShipAct>, readers::ReadError>,
    now: DateTime<Utc>,
) {
    app.finish_ship();
    let acts = match result {
        Ok(acts) => acts,
        Err(error) => {
            logger.error("ship", &error.log_message(), now);
            return;
        }
    };
    if acts.iter().all(|act| act.outcome != "failed") {
        logger.clear_error("ship");
    }
    let text = |value: &Option<String>| {
        value.as_deref().map_or(serde_json::Value::Null, serde_json::Value::from)
    };
    for act in acts {
        if act.outcome == "failed" {
            let subject = match (&act.bead, act.pr) {
                (Some(bead), Some(pr)) => format!("{bead} #{pr}: "),
                _ => String::new(),
            };
            let reason = act.reason.as_deref().unwrap_or_default();
            logger.error("ship", &format!("{subject}{reason}"), now);
        }
        logger.write(
            log::Event::Ship,
            now,
            &[
                ("bead", text(&act.bead)),
                ("pr", act.pr.map_or(serde_json::Value::Null, serde_json::Value::from)),
                ("outcome", serde_json::Value::from(act.outcome.as_str())),
                ("reason", text(&act.reason)),
            ],
        );
    }
}

/// Give back every bead this view handed a session that went away without reporting, and every
/// orphaned handover file a previous view left behind (cb-10d.1).
///
/// Gated on supervision exactly as `start_due` is, and run immediately BEFORE it: a crashed name
/// comes straight back on its first failure (`retry_delay(1) == 0`), and a `start_due` that ran
/// first would overwrite `handed[name]` and lose the bead it has to give back.
fn give_back(
    app: &mut App,
    host: &SessionHost,
    logger: &mut Logger,
    paths: &ReaderPaths,
    roster: &[RosterEntry],
    now: DateTime<Utc>,
) {
    if !app.supervision.may_supervise() {
        return;
    }
    for (name, bead) in app.handed.clone() {
        // Words only the agent's own state file produces: the session reported, and the bead is
        // its own word from here on - nothing to give back.
        if app.fleet_rows().iter().any(|row| row.name == name && lifecycle::row_reported(row)) {
            app.handed.remove(&name);
            continue;
        }
        if !host.is_live(&name) {
            app.handed.remove(&name);
            if app.may_release(&name, now) {
                queue_give_back(app, logger, &name, &bead, lifecycle::GiveBack::DidNotStart, now);
            }
        }
    }
    // A give-back whose write failed is retried from its own record once a minute has passed,
    // with the cause it started with - never from a handover file, which may not exist (a claim
    // that failed wrote none) and would name the wrong cause if it did.
    let retries: Vec<(String, cerebro_tui::model::Releasing)> = app
        .releasing
        .iter()
        .filter(|(name, entry)| entry.failed_at.is_some() && app.may_release(name, now))
        .map(|(name, entry)| (name.clone(), entry.clone()))
        .collect();
    for (name, entry) in retries {
        queue_give_back(app, logger, &name, &entry.bead, entry.cause, now);
    }
    let handed_a_bead = |entry: &&RosterEntry| {
        entry.kind == cerebro_tui::model::AgentKind::Implementer
            || cerebro_tui::model::RolePolicy::for_role(&entry.role).is_planning()
    };
    for entry in roster.iter().filter(handed_a_bead) {
        if app.handed.contains_key(&entry.name) || app.releasing.contains_key(&entry.name) {
            continue;
        }
        // A given handover waits for its start and is never an orphan, however old (cb-10d.5).
        if lifecycle::read_given(paths, &entry.name).is_some() {
            continue;
        }
        let Some((bead, age)) =
            lifecycle::read_handover(paths, &entry.name, std::time::SystemTime::now())
        else {
            continue;
        };
        let row_alive = app
            .fleet_rows()
            .iter()
            .find(|row| row.name == entry.name)
            .is_some_and(lifecycle::row_is_alive);
        if lifecycle::orphaned_handover(
            host.is_live(&entry.name),
            row_alive,
            !app.may_release(&entry.name, now),
            age,
        ) {
            queue_give_back(app, logger, &entry.name, &bead, lifecycle::GiveBack::NeverStarted, now);
        }
    }
    // A planning session that has ended still holding its bead (cb-10d.2.2). The reclaim loops
    // the planning skills ran at the top of every pass were the only other thing that freed one.
    // At most one per name per tick: `queue_release` makes `may_release` false for it.
    let ended: Vec<(String, String)> = roster
        .iter()
        .filter(|entry| cerebro_tui::model::RolePolicy::for_role(&entry.role).is_planning())
        .filter(|entry| !app.handed.contains_key(&entry.name))
        .filter_map(|entry| {
            let buckets = app.work.content.value()?;
            let row_alive = app
                .fleet_rows()
                .iter()
                .find(|row| row.name == entry.name)
                .is_some_and(lifecycle::row_is_alive);
            lifecycle::ended_holding(
                &entry.name,
                host.is_live(&entry.name),
                row_alive,
                !app.may_release(&entry.name, now),
                buckets,
            )
            .map(|bead| (entry.name.clone(), bead.to_string()))
        })
        .collect();
    for (name, bead) in ended {
        queue_give_back(app, logger, &name, &bead, lifecycle::GiveBack::Ended, now);
    }
    // A gone implementer still holding a claim (cb-10d.4): closed if its work is on main, kept
    // otherwise. The one job of the retired claims sweep nothing else replaces.
    if let Some(buckets) = app.work.content.value().cloned() {
        app.kept.retain(|(name, bead)| {
            buckets
                .claimed
                .iter()
                .any(|b| &b.id == bead && b.assignee.as_deref() == Some(name.as_str()))
        });
        for entry in roster.iter().filter(|e| e.kind == cerebro_tui::model::AgentKind::Implementer) {
            if app.handed.contains_key(&entry.name) {
                continue;
            }
            let row = app.fleet_rows().iter().find(|row| row.name == entry.name);
            let alive = host.is_live(&entry.name) || row.is_some_and(lifecycle::row_is_alive);
            let current = row.and_then(|row| row.bead.clone());
            let handover = lifecycle::read_handover(paths, &entry.name, std::time::SystemTime::now())
                .map(|(bead, _)| bead);
            let releasing = !app.may_release(&entry.name, now) || app.releasing.contains_key(&entry.name);
            if let Some(bead) = lifecycle::ended_claim(
                &entry.name,
                alive,
                current.as_deref(),
                handover.as_deref(),
                releasing,
                &app.kept,
                &buckets,
            ) {
                let bead = bead.to_string();
                queue_give_back(app, logger, &entry.name, &bead, lifecycle::GiveBack::Ended, now);
            }
        }
    }
}

/// Start every agent a bead was given to by hand (a handover marked `given`, cb-10d.5) whose
/// session is not running: `launch <Name> --bead <id>`, recorded through `record_start` exactly as
/// every other start is. A start that fails is given back at once with `GiveBack::DidNotStart`.
///
/// No backoff, give-up counter, role spacing or armed check decides THIS start: the navigator's own
/// act is newer than any of them, and a start that fails is given back once, not retried. Once
/// made, it is noted in the ledger like any start (cb-wklg), so later decisions do count it: a
/// same-role trigger start on this tick is spaced out, and this name's next failed start backs off.
fn start_given(
    app: &mut App,
    host: &mut SessionHost,
    ledger: &mut StartLedger,
    logger: &mut Logger,
    paths: &ReaderPaths,
    roster: &[RosterEntry],
    now: DateTime<Utc>,
) {
    if !app.supervision.may_supervise() {
        return;
    }
    for entry in roster.iter().filter(|e| cerebro_tui::give::stage_of(&e.role).is_some()) {
        let name = entry.name.as_str();
        let row_alive = app
            .fleet_rows()
            .iter()
            .find(|row| row.name == name)
            .is_some_and(lifecycle::row_is_alive);
        if app.handed.contains_key(name)
            || app.releasing.contains_key(name)
            || host.is_live(name)
            || row_alive
        {
            continue;
        }
        let Some(bead) = lifecycle::read_given(paths, name) else { continue };
        match lifecycle::start(host, paths, name, false, Some(&bead)) {
            Ok(_) => {
                record_start(
                    app,
                    ledger,
                    logger,
                    Started { name, role: &entry.role, bead: Some(&bead), reason: None, found: None, clear_failures: false },
                    now,
                );
                app.given.remove(name);
                app.reapply_standby();
            }
            Err(error) => {
                logger.error(&format!("start {name}"), &error.to_string(), now);
                host.note_refusal(name, &error.to_string(), now);
                queue_give_back(app, logger, name, &bead, lifecycle::GiveBack::DidNotStart, now);
            }
        }
    }
}

/// The bead a start made by hand or by declaration is given: for an implementer the first of the
/// work pane's `assignable` not spoken for (cb-10d.1), for a planning role its first ranked
/// candidate not spoken for (`triggers::first_candidate`, the trigger's own rule, so `s` and the
/// trigger cannot disagree about a P4 - cb-10d.2.2), or `None` - which launches with no bead, and
/// the agent says there is nothing and ends its pass.
fn bead_for_start(app: &App, role: &str) -> Option<String> {
    if !triggers::hands_a_bead(role) {
        return None;
    }
    let buckets = app.work.content.value()?;
    let spoken = app.spoken_for();
    if role == "producer" {
        return buckets.assignable.iter().find(|b| !spoken.contains(&b.id)).map(|b| b.id.clone());
    }
    if role == "bugfixer" {
        return buckets.bugfixable.iter().find(|b| !spoken.contains(&b.id)).map(|b| b.id.clone());
    }
    let free: Vec<cerebro_tui::model::Candidate> = buckets
        .candidates
        .get(role)?
        .iter()
        .filter(|candidate| !spoken.contains(&candidate.id))
        .cloned()
        .collect();
    triggers::first_candidate(&free).map(|candidate| candidate.id.clone())
}

fn log_disarm(logger: &mut Logger, app: &App, name: &str, by: &str, now: DateTime<Utc>) {
    logger.write(
        log::Event::Disarm,
        now,
        &[
            ("agent", serde_json::Value::from(name)),
            ("role", serde_json::Value::from(role_of(app, name))),
            ("by", serde_json::Value::from(by)),
        ],
    );
}

/// One `start` line. `by` is `"trigger"` when a trigger's reason produced it and `"navigator"`
/// otherwise - `s` and the roster's own `autostart` alike. Two words and only two.
fn log_start(
    logger: &mut Logger,
    name: &str,
    role: &str,
    reason: Option<&str>,
    bead: Option<&str>,
    now: DateTime<Utc>,
) {
    logger.write(
        log::Event::Start,
        now,
        &[
            ("agent", serde_json::Value::from(name)),
            ("role", serde_json::Value::from(role)),
            ("reason", reason.map_or(serde_json::Value::Null, serde_json::Value::from)),
            // The bead this view handed the start, `null` when none (cb-10d.1).
            ("bead", bead.map_or(serde_json::Value::Null, serde_json::Value::from)),
            ("by", serde_json::Value::from(if reason.is_some() { "trigger" } else { "navigator" })),
        ],
    );
}

/// What one successful launch records, whoever asked for it. Every start path builds one and
/// hands it to `record_start`, so no path can start a session without arming it or without
/// telling the ledger (cb-wklg; cb-op0 was a copy that did not arm, and the `a` key's copy never
/// called `note_started`).
struct Started<'a> {
    name: &'a str,
    role: &'a str,
    bead: Option<&'a str>,
    /// `Some` only for a trigger's start: it is what makes the line's `by` "trigger".
    reason: Option<&'a str>,
    /// The unchanged-work fingerprint the trigger's decision took from the facts as the pass
    /// found them; `None` drops an older pass's.
    found: Option<triggers::Fingerprint>,
    /// The navigator's own act or a declaration says the failures behind the start do not count.
    clear_failures: bool,
}

/// Record a launch `lifecycle::start` has just answered `Ok` for: the name is armed - starting an
/// agent is what arms it, whoever asked (cb-op0) - handed its bead, its start noted in the ledger
/// and its `start` line written. What is a caller's own (the within-tick `take`, the notice, the
/// handover's `given`) stays with the caller.
fn record_start(app: &mut App, ledger: &mut StartLedger, logger: &mut Logger, started: Started, now: DateTime<Utc>) {
    let Started { name, role, bead, reason, found, clear_failures } = started;
    app.armed.insert(name.to_string());
    if let Some(id) = bead {
        app.handed.insert(name.to_string(), id.to_string());
    }
    ledger.note_started(name, now, found);
    if clear_failures {
        ledger.clear_failures(name);
    }
    log_start(logger, name, role, reason, bead, now);
}

/// NAME's role as the last fleet read saw it, or the empty string.
///
/// For `s` alone, which has a selected row and therefore a fleet read behind it. `arm_and_autostart`
/// runs BEFORE the fleet worker has been polled even once and must never use this: it reads the
/// roster, which is where a name's role comes from at that moment.
fn role_of(app: &App, name: &str) -> String {
    app.fleet_rows()
        .iter()
        .find(|row| row.name == name)
        .map(|row| row.role.clone())
        .unwrap_or_default()
}

/// Perform the roster's declaration if it is still to be performed and this view may act.
///
/// Once per view: the first call that finds the view supervising performs it, and every later
/// call is a no-op. A view whose first try at the lease failed for a reason the next poll cures
/// must not lose the declaration with it (cb-eguq). A view that has seen somebody else hold the
/// checkout (`hands_over`, cb-nc8) forfeits it instead: the declaration was that owner's to
/// perform, and a window that takes over from it comes up with an empty armed set until it is
/// restarted, as `docs/ui/cb-op0-arming.html` and the disarm in `supervise` already say.
fn declare_if_in_charge(
    app: &mut App,
    state: &mut LoopState,
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
    now: DateTime<Utc>,
) {
    if app.supervision.hands_over() {
        state.undeclared = None;
        return;
    }
    if !app.supervision.may_supervise() {
        return;
    }
    let Some(complaints) = state.undeclared.take() else {
        return;
    };
    if let Some(notice) = arm_and_autostart(
        app,
        &mut state.host,
        &mut state.ledger,
        &mut state.logger,
        paths,
        commands,
        &complaints,
        now,
    ) {
        app.set_notice(notice);
    }
}

/// Perform the roster's `autostart` declaration and arm its `standby` one, once, the first time
/// the view takes charge (`declare_if_in_charge`): as it comes up, or on a later retry. The port of `cerebro--autostart`, less its vterm check, which has no counterpart.
///
/// Returns the startup notice, or `None` when the roster declared neither.
#[allow(clippy::too_many_arguments)]
fn arm_and_autostart(
    app: &mut App,
    host: &mut SessionHost,
    ledger: &mut StartLedger,
    logger: &mut Logger,
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
    complaints: &[String],
    now: DateTime<Utc>,
) -> Option<String> {
    // A declaration this view cannot read is treated as an empty list AND said out loud: a fleet
    // where nothing is armed and nothing is started must not be indistinguishable from a roster
    // that declared neither.
    let mut complaints = complaints.to_vec();
    let mut names = |flag: &str, read: Result<Vec<String>, ReadError>| match read {
        Ok(names) => names,
        Err(error) => {
            complaints.push(format!("roster {flag} could not be read: {error}"));
            Vec::new()
        }
    };
    let autostart = names("--autostart", readers::read_autostart_names(paths, commands));
    let standby = names("--standby", readers::read_standby_names(paths, commands));
    // The roles, from the same declaration the names came from. The fleet pane may NOT have been
    // read yet - at startup this runs before the first poll - so `role_of` would answer the empty
    // string for every name here, and both views write into one file.
    //
    // This is a THIRD read of the roster and fails on its own: the two complaints above are about
    // `--autostart` and `--standby`, so a bare `roster` that refuses or parses badly is silent
    // here and costs one empty `role` field. That is the right price - a startup that refused to
    // arm anything because a log field could not be filled would be a fleet that cannot start.
    let roles: BTreeMap<String, String> = readers::read_roster(paths, commands)
        .map(|entries| entries.into_iter().map(|e| (e.name, e.role)).collect())
        .unwrap_or_default();
    drop(names);
    let role_of_name = |name: &String| roles.get(name).cloned().unwrap_or_default();
    let mut started = Vec::new();
    for name in &autostart {
        if host.is_live(name) {
            continue;
        }
        // For EVERY kind here, not implementers only, which is `cerebro--autostart-action`'s own
        // widening: a name declared `autostart` under a stale flag would otherwise come up and be
        // retired at once.
        let clears_flag = lifecycle::stop_flag_set(paths, name);
        // At startup this is before the first work read, so it is `None` and an autostarted
        // implementer launches with no bead - deliberately; the trigger brings it back on one
        // (cb-10d.1). On a later take-over (cb-eguq) the work pane may have been read, and the
        // name is given what `s` would give it: the first bead nobody has spoken for.
        let bead = bead_for_start(app, &role_of_name(name));
        match lifecycle::start(host, paths, name, clears_flag, bead.as_deref()) {
            Ok(_) => {
                // A declaration, not a trigger: it starts whatever the countdown said, and says
                // the failures behind it do not count. It is the navigator's own act, which is
                // what `by` says: two words and only two, byte-parity with the file Emacs has
                // written since May.
                record_start(
                    app,
                    ledger,
                    logger,
                    Started {
                        name,
                        role: &role_of_name(name),
                        bead: bead.as_deref(),
                        reason: None,
                        found: None,
                        clear_failures: true,
                    },
                    now,
                );
                started.push(name.clone());
            }
            // A start that fails is reported and does not stop the others.
            Err(error) => {
                logger.error(&format!("start {name}"), &error.to_string(), now);
                host.note_refusal(name, &error.to_string(), now);
            }
        }
    }
    for name in &standby {
        app.armed.insert(name.clone());
        ledger.note_armed(name, now);
        // Only for the STANDBY half of the declaration: an autostarted name gets its `start` line
        // instead, exactly as elisp writes it.
        logger.write(
            log::Event::Arm,
            now,
            &[
                ("agent", serde_json::Value::from(name.as_str())),
                ("role", serde_json::Value::from(role_of_name(name))),
                ("by", serde_json::Value::from("roster")),
            ],
        );
    }
    startup_notice(&started, &standby, &complaints)
}

/// The roles a cadence is asked about, once, at startup: the four with a built-in one
/// (`triggers::cadence`), since a declaration for any other is never used (cb-kmxs).
const CADENCE_ROLES: [&str; 4] = ["user-feedback", "reviewer", "architect", "qa"];

/// The roles a spacing is asked about, once, at startup.
const SPACED_ROLES: [&str; 5] =
    ["producer", "bugfixer", "verifier", "orchestrator", "ux"];

/// The startup line, naming both halves of the roster's declaration - because the declaration did
/// both and only one of them is otherwise audible. An empty half drops its clause along with the
/// `; `. Each unparseable spacing is appended as its own sentence, `cerebro--project-spacing`'s
/// own wording.
fn startup_notice(started: &[String], standby: &[String], complaints: &[String]) -> Option<String> {
    let mut clauses = Vec::new();
    if !started.is_empty() {
        clauses.push(format!("Started {}", lifecycle::join_names(started)));
    }
    if !standby.is_empty() {
        clauses.push(format!(
            "{} {} on standby",
            lifecycle::join_names(standby),
            if standby.len() == 1 { "is" } else { "are" }
        ));
    }
    let mut notice = if clauses.is_empty() {
        if complaints.is_empty() {
            return None;
        }
        String::new()
    } else {
        format!("{}.", clauses.join("; "))
    };
    for complaint in complaints {
        if !notice.is_empty() {
            notice.push(' ');
        }
        notice.push_str(complaint);
    }
    Some(notice)
}

/// Everything the loop MUTATES that is not `App` and is not the terminal.
///
/// The field order reproduces the drop order these values have as locals in `start` today
/// (told, then host, then the logger, then the ledger, then the controller -
/// the reverse of the order they were declared in): struct fields drop in declaration
/// order, and reproducing the existing order is cheaper than proving that none of these
/// `Drop`s interact.
struct LoopState {
    told: lifecycle::TriageLedger,
    swept: lifecycle::SweepLedger,
    host: SessionHost,
    standby: cerebro_tui::StandbyPublisher,
    logger: Logger,
    ledger: StartLedger,
    controller: SupervisorController,
    /// The web console's way to start, finish and kill, open only while this view supervises.
    control: Option<cerebro_tui::control::Control>,
    /// The roster's `autostart` and `standby` declaration while it is still to be performed, with
    /// the complaints its notice carries; `None` once performed. Performed by the first moment
    /// this view supervises, at startup or on a later retry of the lease (cb-eguq).
    undeclared: Option<Vec<String>>,
}

/// What the loop READS and never changes.
struct LoopConfig {
    paths: ReaderPaths,
    programs: Programs,
    /// The one runner this process uses, for the reads the loop makes itself.
    commands: Commands,
    spacing: BTreeMap<String, u64>,
    /// The project's declared planner buffer multiple, read once at startup (cb-3in).
    ux_multiple: usize,
    /// The project's `role_cadence_<role>` declarations, read once at startup (cb-kmxs).
    cadences: BTreeMap<String, u64>,
}

/// Every worker the loop polls or asks. One value, so a tenth is a field rather than a
/// parameter added to `run`, to `dispatch` and to sixteen cases (cb-agg).
struct Workers {
    fleet: FleetWorker,
    work: WorkWorker,
    detail: DetailWorker,
    /// The open plan review page's `bd show` (cb-zeih.7), its own so a pinned bead's read and a
    /// plan's never answer for each other.
    plan: DetailWorker,
    gh: GhWorker,
    sweep: SweepWorker,
    history: HistoryWorker,
    decisions: app::DecisionsWorker,
    health: HealthWorker,
    write: WriteWorker,
    tidy: TidyWorker,
    ship: ShipWorker,
    evidence: app::EvidenceWorker,
    #[allow(dead_code)] // held for its `Drop` alone
    evidence_servers: ServedEvidence,
}

/// The evidence pages `o` started, killed when the view's workers are dropped on the way out.
struct ServedEvidence(app::EvidenceServers);

impl Drop for ServedEvidence {
    fn drop(&mut self) {
        if let Ok(mut held) = self.0.lock() {
            held.clear();
        }
    }
}

/// The whole loop, generic over its terminal and its event source so the cases below can drive it
/// without taking over the developer's own terminal.
fn run<B: Backend, E: Events>(
    terminal: &mut Terminal<B>,
    events: &mut E,
    app: &mut App,
    workers: &Workers,
    state: &mut LoopState,
    config: &LoopConfig,
    clock: impl Fn() -> DateTime<Utc>,
) -> Result<(), Fatal>
where
    B::Error: std::error::Error + 'static,
{
    while !app.quit {
        let now = clock();
        // The child's screen is materialised BEFORE the frame, from the geometry the last
        // `metrics` gave the Session pane - which is what keeps `ui::draw` pure while a reader
        // thread writes into a parser continuously, and what sizes the child to the pane it is
        // drawn in.
        {
            let size = terminal.size()?;
            let area = Rect::new(0, 0, size.width, size.height);
            let session = ui::metrics(app, now, area).session;
            let nudge = app.session.take_nudge();
            if let (Some(name), true) = (app.selected.as_deref(), nudge != 0) {
                state.host.scroll(name, nudge);
            }
            let view = state.host.sync(
                app.selected.as_deref(),
                session.viewport_lines as u16,
                session.inner_width as u16,
                now,
            );
            app.set_session_view(view);
            state.host.publish(
                &config.paths.shared_root.join(".cerebro/state/sessions"),
                Instant::now(),
                now,
            );
            state.host.flush_returns(Instant::now());
            app.set_exits(state.host.exits());
            let standby = config.paths.shared_root.join(".cerebro/state/standby.json");
            if app.supervision.may_supervise() {
                if state.control.is_none() {
                    match cerebro_tui::control::Control::open() {
                        Ok(control) => state.control = Some(control),
                        Err(error) => state.logger.error("control", &error.to_string(), now),
                    }
                }
                let control = state.control.as_ref().map(|control| control.path().display().to_string());
                let publication = cerebro_tui::PublishedStandby {
                    names: app.standby_names(),
                    control,
                    handed: app.starting_beads(),
                    hosted: state.host.live_names(&[]).into_iter().collect(),
                    updated_at: clock(),
                };
                state.standby.publish(&standby, publication, Instant::now());
            } else {
                state.control = None;
                state.standby.withdraw();
            }
            let asked = state.control.as_ref().map(|control| control.take()).unwrap_or_default();
            for asked in asked {
                let (action, reply) = web_request(&asked.request, app, state, config, now);
                asked.answer(reply);
                dispatch(action, app, workers, &clock);
            }
            // After `host.sync` has reaped, so a name whose child is gone has already left the
            // set. The give-up path's own `set_exits` gets no companion call: nothing is closing
            // there (cb-m0c).
            app.set_closing(state.host.ending_names());
            log_exits(&mut state.logger, &mut state.host, now);
            refresh_flagged(app, &config.paths);
        }
        terminal.draw(|frame| ui::draw(frame, app, now))?;

        let size = terminal.size()?;
        let area = Rect::new(0, 0, size.width, size.height);
        let metrics = ui::metrics(app, now, area);
        // Kept for the refresh that moves the selected row with nothing pressed - the only place
        // `App` learns any geometry, and always from a frame that was actually drawn.
        app.note_metrics(metrics);
        // Two statements rather than one: `layout_facts` borrows `app` immutably and
        // `note_layout` mutably. Outside the `too_small` guard below, so a frame with no layout
        // records `usable: false` rather than leaving a stale one for a chord to act on.
        let facts = ui::layout_facts(app, now, area);
        app.note_layout(facts);
        // A page is a page of the FOCUSED pane's own viewport, not the other pane's and not the
        // whole terminal: `App::focused_viewport` is the one place the at-least-one floor lives.
        let viewport_lines = app.focused_viewport(metrics);
        if let Some((content, viewport)) = ui::plan_review_metrics(app, area) {
            if let Some(review) = app.plan_review.as_mut() {
                review.note_geometry(content, viewport);
            }
        }
        // The one place a give list follows the fleet and the board with nothing pressed
        // (cb-10d.5). Not supervision-gated: the list is the navigator's own hand.
        app.revalidate_give(viewport_lines, now);
        // Clamped from the frame that was just drawn, never before it, and each pane against its
        // own geometry alone: a refresh that returns the same rows must leave the navigator
        // looking at the same line in whichever pane they were reading. A too-small frame is
        // skipped entirely rather than clamped against its own borrowed-zero metrics: neither
        // pane is actually shorter just because the terminal briefly dipped below the floor, and
        // clamping there would silently reset whichever offset a navigator had scrolled to the
        // moment they resized back.
        if !ui::too_small(area) {
            app.fleet.clamp_scroll(metrics.fleet.content_lines, metrics.fleet.viewport_lines);
            app.work.clamp_scroll(metrics.work.content_lines, metrics.work.viewport_lines);
            app.session.clamp_scroll(metrics.session.content_lines, metrics.session.viewport_lines);
        }

        // Each answer updates only its own pane. Neither poll blocks.
        if let Some(result) = workers.fleet.poll() {
            let succeeded = result.is_ok();
            match &result {
                // One successful fleet read proves both halves ran, so it clears both contexts.
                Ok(_) => {
                    state.logger.clear_error("fleet");
                    state.logger.clear_error("roster");
                }
                Err(error) => {
                    state.logger.error(&log::reader_context("fleet", error), &error.log_message(), clock())
                }
            }
            app.finish_refresh(result, clock());
            // On the snapshot just applied, and only when the read succeeded: a failed read says
            // nothing about any agent, and acting on the last good one would end a session on
            // evidence five seconds stale.
            if succeeded {
                let now = clock();
                supervise(app, &mut state.host, &mut state.ledger, &mut state.logger, &config.paths, &config.cadences, now, Instant::now());
                // After `supervise` and not before: a session ended on this tick must not also be
                // started on it, and a row restated by the next read is what makes that true.
                let roster: Vec<RosterEntry> = app
                    .fleet_rows()
                    .iter()
                    .map(|row| RosterEntry {
                        name: row.name.clone(),
                        role: row.role.clone(),
                        kind: row.kind,
                    })
                    .collect();
                // Before `start_due`, never after: see `give_back` (cb-10d.1).
                give_back(app, &state.host, &mut state.logger, &config.paths, &roster, now);
                tidy_worktrees(app, &state.host, &config.paths, now);
                // Between the two: a given handover is not an orphan, and a name it starts must
                // not also be started by a trigger this tick (cb-10d.5).
                start_given(app, &mut state.host, &mut state.ledger, &mut state.logger, &config.paths, &roster, now);
                start_due(app, &mut state.host, &mut state.ledger, &mut state.logger, &config.paths, &config.spacing, config.ux_multiple, &config.cadences, &roster, now);
                // And a line into an idle Cerebro, on the same freshly derived rows (cb-kcs.5.2).
                // After `start_due` for its own reason: a Cerebro started on this very tick has
                // no session to type into until the next read restates its row.
                triage_tell(app, &mut state.host, &mut state.told, &mut state.logger, now, Instant::now());
                sweep_tell(app, &mut state.host, &mut state.swept, &mut state.logger, now, Instant::now());
            }
        }
        if let Some(result) = workers.work.poll() {
            match &result {
                Ok(_) => state.logger.clear_error("work"),
                Err(error) => {
                    state.logger.error(&log::reader_context("work", error), &error.log_message(), clock())
                }
            }
            app.finish_work_refresh(result, clock());
        }
        // The pinned bead fails apart from every pane: a `bd show` nobody could run says nothing
        // about the fleet or the board, and its only sign on screen is the red line in its own
        // pane. A late answer names its own bead, which is what lets `App` drop one for a bead
        // the navigator has since unpinned.
        // The answer names its own bead whether it succeeded or failed, so a queued read that
        // fails can never report about the bead pinned by the time it answers.
        if let Some(Ok((id, answer))) = workers.detail.poll() {
            match &answer {
                Ok(_) => state.logger.clear_error("bead"),
                Err(error) => {
                    state.logger.error(&log::reader_context("bead", error), &error.log_message(), clock())
                }
            }
            app.finish_bead_read(&id, answer);
        }
        if let Some(Ok((id, answer))) = workers.plan.poll() {
            if let Err(error) = &answer {
                state.logger.error(&log::reader_context("plan", error), &error.log_message(), clock());
            }
            app.finish_plan_read(&id, answer);
        }
        // The `gh` answer draws nothing; it is polled for the same reason it is read at all, so
        // that the two cadence triggers see a current one.
        if let Some(result) = workers.gh.poll() {
            app.finish_gh_refresh(result, clock());
        }
        // The sweeps fail apart from the two panes, exactly as `gh` does: six scripts nobody
        // could run says nothing about the fleet or the board. The underlying cause is written
        // where it is still in hand - `ReadError::Sweep`'s Display is one word by the navigator's
        // own choice - so the log keeps what the header cannot say.
        if let Some(result) = workers.sweep.poll() {
            match &result {
                Ok(_) => state.logger.clear_error("sweep"),
                // The CAUSE, not the Display: the header shows one word by the navigator's own
                // choice, and this is the only place the non-zero exit, the timeout or the parse
                // error is written down.
                // `log_message` answers the cause for `Sweep` and the argv for every other
                // variant, so this stays what it was and gains what cb-xhu.3 added.
                Err(error) => state.logger.error("sweep", &error.log_message(), clock()),
            }
            app.finish_sweep_refresh(result, clock());
        }
        // The eighth worker: a board write's answer, which is what now carries the header
        // sentence the keystroke used to carry itself (cb-21g). A refused write is written to
        // `errors.jsonl` as well, under the context `write`: the header is painted over by the
        // next frame, and `clear_error` on a successful one is what stops `Logger::error`'s
        // one-per-fault dedupe from swallowing an identical failure minutes later.
        // The board writes the loop itself decided on - give-backs, from `give_back` and a
        // confirmed `k` on a starting row (cb-10d.1) - dispatched once per iteration.
        for request in app.take_outbox() {
            app.begin_write(&request, &config.programs.bd);
            dispatch(AppAction::Write(request), app, workers, &clock);
        }
        // Worktree tidies (cb-10d.3), on their own worker: nothing about them is drawn.
        for request in app.take_tidy_outbox() {
            if !workers.tidy.request_with(request.clone()) {
                let answer = app::TidyAnswer {
                    name: request.name,
                    bead: request.bead,
                    outcome: lifecycle::TidyOutcome::Failed { cause: "the tidy worker has stopped".into() },
                };
                settle_tidy(app, &mut state.logger, &answer, clock());
            }
        }
        if let Some(Ok(answer)) = workers.tidy.poll() {
            settle_tidy(app, &mut state.logger, &answer, clock());
        }
        if let Some(Ok(answer)) = workers.write.poll() {
            log_write(&mut state.logger, &answer, clock());
            settle_release(app, &mut state.logger, &answer, clock());
            let action = app.finish_write(answer);
            // Neither of the two `dispatch` calls off the keystroke path may carry a `Write`:
            // `App::finish_write` and `App::on_tick` return refresh actions and `None` alone, and
            // a third producer would make this one re-entrant (review finding 4).
            debug_assert!(!matches!(action, AppAction::Write(_)));
            dispatch(action, app, workers, &clock);
        }
        // A request that was ACCEPTED and whose answer will never come: the other half of the
        // refusal in `dispatch`'s write branch. Without it one dead thread leaves the dim line up
        // for ever, the newest-write rule permanently false and an overlay entry outliving the
        // session.
        if workers.write.is_dead() {
            app.abandon_outstanding_writes();
        }
        if let Some(result) = workers.ship.poll() {
            settle_ship(app, &mut state.logger, result, clock());
        }
        if let Some(Ok(answer)) = workers.evidence.poll() {
            if !answer.opened {
                state.logger.error("evidence", &format!("evidence-page {} did not open", answer.id), clock());
                app.evidence_failed(answer.id);
            }
        }
        // History fails apart from the two panes as well: a script that would not run says
        // nothing about the fleet or the board, and its only sign on screen is the red word
        // beside its own header. The `Display` already carries the cause, so this is `work`'s
        // shape rather than the sweeps'.
        if let Some(result) = workers.history.poll() {
            match &result {
                Ok(_) => state.logger.clear_error("history"),
                Err(error) => state.logger.error(
                    &log::reader_context("history", error),
                    &error.log_message(),
                    clock(),
                ),
            }
            app.finish_history_refresh(result, clock());
        }
        // Team decisions fails apart too: `Stale` keeps the last saved list, which is what its
        // refresh-failed state draws (cb-zeih.1).
        if let Some(result) = workers.decisions.poll() {
            match &result {
                Ok(_) => state.logger.clear_error("decisions"),
                Err(error) => state.logger.error(
                    &log::reader_context("decisions", error),
                    &error.log_message(),
                    clock(),
                ),
            }
            app.finish_decisions_refresh(result, clock());
        }
        // Health fails apart from every other pane, for History's reason: `fleet-health` not
        // running says nothing about the fleet or the board, and a failure that has rows to keep
        // shows only as the red word beside its own header (cb-xhu.4.2).
        if let Some(result) = workers.health.poll() {
            match &result {
                Ok(_) => state.logger.clear_error("health"),
                Err(error) => state.logger.error(
                    &log::reader_context("health", error),
                    &error.log_message(),
                    clock(),
                ),
            }
            app.finish_health_refresh(result, clock());
        }
        // Ownership, reconciled inline on its own five-second clock. It had a worker of its own
        // while it meant a bounded subprocess; what is left is a `TcpListener::bind`, which cannot
        // block a drawing thread, and a worker that computes nothing is a thread and a channel to
        // read past (cb-abs.2).
        if state.controller.due(Instant::now()) {
            reconcile_ownership(app, state, config, clock());
        }
        let ticked = app.on_tick(Instant::now());
        debug_assert!(!matches!(ticked, AppAction::Write(_)));
        dispatch(ticked, app, workers, &clock);

        if events.poll(POLL_INTERVAL)? {
            match events.read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let action =
                        route_key(key, app, state, config, viewport_lines, clock());
                    if action == AppAction::Quit {
                        break;
                    }
                    // `g` retries ownership as well as data (the navigator's choice): a second
                    // window stays open as a read-only observer and takes the checkout with `g`
                    // once the owner closes.
                    if action == AppAction::RefreshAll {
                        reconcile_ownership(app, state, config, clock());
                    }
                    dispatch(action, app, workers, &clock);
                }
                // Forwarded as a PASTE (Q3), so an agent composer that treats a bare newline as
                // submit receives four pasted lines as one block rather than submitting the
                // first of them. With no live focused session there is nobody to give it to.
                Event::Paste(text) => {
                    if let Some(editor) = app.review_editor.as_mut() {
                        editor.paste(&text);
                    } else if let Some(review) = app.plan_review.as_mut() {
                        review.paste(&text);
                    } else {
                        app.decisions.paste(&text);
                        if let Some(name) = app.selected.clone() {
                            if app.session_has_keyboard() {
                                state.host.scroll(&name, isize::MIN);
                                state.host.send(&name, &session::paste_bytes(&text));
                            }
                        }
                    }
                }
                // Mouse events are NEVER forwarded to a hosted child: `session::key_bytes` has
                // no mouse path and must not grow one. An agent in the Session pane sees no mouse
                // at all, which is why this arm sits outside `route_key` and its live-session
                // branch entirely.
                Event::Mouse(mouse) => {
                    let event_now = clock();
                    let snapshot = ui::copy_snapshot_for_event(app, event_now, area, mouse);
                    let action = app.on_mouse(mouse, metrics, snapshot, event_now);
                    match action {
                        AppAction::Copy(text) => write_copy(&mut io::stdout(), &text)?,
                        action => dispatch(action, app, workers, &clock),
                    }
                }
                // A resize needs nothing but the redraw at the top of the loop.
                _ => {}
            }
        }
    }
    Ok(())
}

fn write_copy(writer: &mut impl Write, text: &str) -> io::Result<()> {
    writer.execute(CopyToClipboard::to_clipboard_from(text.to_string()))?;
    writer.flush()
}

/// The keystroke path, in this order, each branch returning:
///
/// 1. the quit-refusal pane owns the screen: ANY key clears it and does nothing else (Q8);
/// 2. a kill confirmation owns the keyboard: `y` kills, anything else cancels silently (Q10), and
///    the cancelling keystroke is consumed - `q` at the prompt does not also quit. Before the
///    session branch because a confirmation can only exist if `k` was pressed, which requires the
///    Session pane NOT to hold the keyboard;
/// 3. a live session that holds the keyboard gets the bytes, as cb-kcs.2.2 left it;
/// 4. `s`, `f` and `k`, unmodified, are the lifecycle;
/// 5. everything else is `App::on_key` - and a `Quit` from it over a live session is refused.
///
/// One priority write: the log line, the `bd`, the notice and the undo entry.
///
/// The `priority` line is written BEFORE the command runs, the rule `Event::Sweep` follows: a
/// decision this view made is worth keeping whether or not the write then succeeded. On a
/// read-only view the logger is disabled and no line is written, exactly as none is for `x`.
#[allow(clippy::too_many_arguments)]
fn write_priority(
    app: &mut App,
    logger: &mut Logger,
    programs: &Programs,
    now: DateTime<Utc>,
    id: &str,
    from: Option<u8>,
    to: u8,
    undo: bool,
) -> AppAction {
    logger.write(
        log::Event::Priority,
        now,
        &[
            ("bead", serde_json::Value::from(id)),
            ("from", from.map(serde_json::Value::from).unwrap_or(serde_json::Value::Null)),
            ("to", serde_json::Value::from(to)),
        ],
    );
    let request = app::WriteRequest::Priority {
        id: id.to_string(),
        from,
        to,
        undo,
    };
    // The dim line, the counter, the overlay entry and the optimistic undo entry - and then off
    // the drawing thread, which is the whole of cb-21g.
    app.begin_write(&request, &programs.bd);
    AppAction::Write(request)
}

/// In branch 3, `F1`-`F3` and the five `Shift` resize keys are held back and handed to
/// `App::on_key`, which jumps to the named pane or moves a divider; `Tab` and `Shift-Tab` reach
/// the child since cb-lmk, which narrowed cb-3v5 once `F1`-`F3` existed as the way out.
/// Everything else goes to
/// `session::key_bytes`, and a `None` is dropped without a word (Q1), because the pane is a window
/// onto the child rather than a commentary on it. So `q`, `Esc`, `Ctrl-C` and `g` do NOT quit or
/// refresh while a live session is focused - they are the child's, which is exactly what the
/// replaced header line says.
fn route_key(
    key: KeyEvent,
    app: &mut App,
    state: &mut LoopState,
    // `config.programs` is injectable for the reason every other program in this crate is: the
    // two board writes name `bd`, and a case that used the default would act on the developer's
    // own board.
    config: &LoopConfig,
    viewport_lines: usize,
    now: DateTime<Utc>,
) -> AppAction {
    // A notice is transient by design: whatever the navigator presses is what clears it, and that
    // has to be true of the keys these two panes consume as well - or a gold line outlives the
    // keystroke that should have cleared it and reappears when the pane closes.
    if app.quit_refusal.is_some() {
        app.clear_notice();
        app.quit_refusal = None;
        return AppAction::None;
    }
    // The send-back comment owns the keyboard while it is open (cb-zeih.6): `F2` sends only
    // here, and Enter is a new line rather than anything the Work pane would do with it.
    if app.review_editor.is_some() {
        let action = app.on_editor_key(key).unwrap_or(AppAction::None);
        return begin_review(action, app, state, config, now);
    }
    if let Some(prompt) = app.confirm.take() {
        app.notice = None;
        let confirmed = key.code == KeyCode::Char('y') && key.modifiers.is_empty();
        // Anything other than `y` cancels silently and does nothing else.
        if !confirmed {
            return AppAction::None;
        }
        return carry_out(prompt, app, state, config, now);
    }
    // The give list owns the keyboard while it is open, as a prompt does (cb-10d.5). It can only
    // be open under Work focus.
    if app.give.is_some() {
        return match (key.code, key.modifiers.is_empty()) {
            (KeyCode::Up, true) => {
                app.step_give(-1, viewport_lines, now);
                AppAction::None
            }
            (KeyCode::Down, true) => {
                app.step_give(1, viewport_lines, now);
                AppAction::None
            }
            (KeyCode::Enter, true) => {
                let action = app.choose_give(&config.programs.bd, viewport_lines, now);
                if let AppAction::Write(app::WriteRequest::Give { name, bead }) = &action {
                    // Written BEFORE the command runs, the rule `write_priority` follows.
                    state.logger.write(
                        log::Event::Give,
                        now,
                        &[
                            ("agent", serde_json::Value::from(name.as_str())),
                            ("bead", serde_json::Value::from(bead.as_str())),
                        ],
                    );
                }
                action
            }
            // Esc and every other key close it and are used up: `q` does not quit.
            _ => {
                app.close_give();
                AppAction::None
            }
        };
    }
    // The plan review page owns the keyboard while it is open (cb-zeih.7): its A, M and R are
    // never an agent's, and typing into an amendment is never a fleet key.
    if app.plan_review.is_some() {
        return app.on_plan_review_key(key);
    }
    // Team decisions owns the keyboard while it is open, as the give list does (cb-zeih.1).
    if app.decisions.open {
        return match app.on_decisions_key(key) {
            AppAction::RecordDecision { fingerprint, verdict } => {
                let record = cerebro_tui::team_decisions::DecisionRecord {
                    at: now,
                    fingerprint,
                    verdict: verdict.clone(),
                };
                let result = readers::append_rule_decision(&config.paths, &record);
                if let Err(error) = &result {
                    state.logger.error("decision write", error, now);
                }
                app.decisions.recorded(&verdict, result);
                AppAction::RefreshDecisions
            }
            other => other,
        };
    }
    // Both tabs reach the agent (cb-lmk): some providers bind `Shift-Tab` themselves, and since
    // cb-5kk `F1`, `F2` and `F3` are the way out of a session, so cb-3v5's reason for holding the
    // tabs back is served by other keys. Those three are held back with no escape hatch, and since
    // cb-zeih.1 `F4` too, which opens Team decisions; `F5` and every later function key still reach
    // the agent.
    // Since cb-bch.1 the five resize keys join them, at the same accepted cost: `Shift-←/→/↑/↓`
    // and `Shift-Home` move a divider rather than reaching the agent, so the navigator can resize
    // the pane they are reading an agent in. `app::is_view_key` is the one place that whole set
    // is named.
    // The page keys scroll the view back through what the child printed, as the web console
    // does, rather than reach it: an agent redrawing its own viewport for them would redraw
    // every other reader's copy too.
    if app.session_has_keyboard()
        && key.kind != crossterm::event::KeyEventKind::Release
        && key.modifiers.is_empty()
        && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
    {
        if let Some(name) = app.selected.as_deref() {
            let page = viewport_lines.max(1) as isize;
            state.host.scroll(name, if key.code == KeyCode::PageUp { page } else { -page });
        }
        return AppAction::None;
    }
    if app.session_has_keyboard() && !cerebro_tui::app::is_view_key(key) {
        if let (Some(name), Some(bytes)) = (app.selected.clone(), session::key_bytes(key)) {
            // Typing is at the bottom, as in any terminal.
            state.host.scroll(&name, isize::MIN);
            state.host.send(&name, &bytes);
        }
        return AppAction::None;
    }
    // AFTER the live-session branch, so a session holding the keyboard still gets the byte, and
    // from ANY focus, exactly as `s`/`f`/`k` are. With no finding under the cursor it does
    // nothing and says nothing: the cursor rule puts one there whenever any exist, so the empty
    // case is unreachable from the keyboard and a refusal sentence for it would be a string
    // nobody can produce.
    if key.modifiers.is_empty() && key.code == KeyCode::Char('x') {
        app.notice = None;
        if let Some(judged) = app.selected_finding() {
            let finding = judged.finding.clone();
            let text = cerebro_tui::sweeps::prompt(&finding, &config.programs.bd);
            app.confirm = Some(app::Prompt::Sweep { finding, text });
        }
        return AppAction::None;
    }
    // The priority keys, and the one key set in this view that is NOT "from any focus": a digit
    // is far more ordinary than `x`, and from Fleet focus `3` would silently rerank a bead in a
    // pane nobody was looking at (the navigator's choice, round one). AFTER the live-session
    // branch above, so a focused session still gets the byte.
    //
    // Like `x`, these are board writes and are deliberately outside the supervision lease: a view
    // that may start nothing may still rank a bead.
    // SHIFT is not disqualifying here, unlike everywhere else in this function: `+` is shift-`=`
    // on a US layout, and crossterm reports `SHIFT` alongside `Char('+')` under the kitty
    // keyboard protocol and on some Windows paths. A gate on `is_empty()` alone would leave `+`
    // silently dead while `-` worked, which is the most confusing failure this key pair has.
    if key.modifiers.difference(crossterm::event::KeyModifiers::SHIFT).is_empty()
        && app.focus == app::PaneFocus::Work
    {
        // `o`, `v` and `r` on a review row (cb-zeih.6); on any other row they fall through.
        if key.modifiers.is_empty() && app.selected_review().is_some() {
            if matches!(key.code, KeyCode::Char('o' | 'v' | 'r')) {
                app.clear_notice();
            }
            if let Some(action) = app.on_review_key(key) {
                return action;
            }
        }
        // cb-10d.5: unmodified `a` only, checked explicitly under this SHIFT-tolerant block.
        if key.modifiers.is_empty() && key.code == KeyCode::Char('a') {
            app.clear_notice();
            app.open_give(viewport_lines, now);
            return AppAction::None;
        }
        let requested = match key.code {
            KeyCode::Char(c @ '0'..='4') => {
                Some(lifecycle::Requested::Exactly(c as u8 - b'0'))
            }
            // `+` is more urgent, which LOWERS the number (`cerebro-beads-raise`).
            KeyCode::Char('+') => Some(lifecycle::Requested::Nudge(-1)),
            KeyCode::Char('-') => Some(lifecycle::Requested::Nudge(1)),
            _ => None,
        };
        if let Some(requested) = requested {
            app.clear_notice();
            let Some(bead) = app.selected_bead(now) else {
                return AppAction::None;
            };
            let (id, from) = (bead.id.clone(), bead.priority);
            return match lifecycle::priority_action(&id, from, requested) {
                lifecycle::PriorityAction::Nothing => AppAction::None,
                lifecycle::PriorityAction::AlreadyThere { text } => {
                    app.set_notice(text);
                    AppAction::None
                }
                lifecycle::PriorityAction::Write { to } => {
                    write_priority(app, &mut state.logger, &config.programs, now, &id, from, to, false)
                }
            };
        }
        if key.code == KeyCode::Char('u') {
            app.clear_notice();
            // Spent by USING it, and by nothing else: one step back rather than a stack, so a
            // second `u` has nothing to do rather than quietly redoing the change.
            // READ, never taken: an entry is spent by an undo that actually wrote, not by one
            // `bd` refused. A rescue that a failed write throws away is not there when it is
            // reached for a second time, which is the whole case `u` exists for.
            let Some((id, previous)) = app.last_priority_change.clone() else {
                app.set_error_notice("nothing to undo".to_string());
                return AppAction::None;
            };
            let Some(previous) = previous else {
                // A bead that carried no priority has nothing to be put back to. Unreachable in
                // practice - the board always sets one - and the entry is left where it is
                // rather than destroyed by a keystroke that did nothing.
                return AppAction::None;
            };
            // The entry is spent when the undo ANSWERS, in `App::finish_write`: an undo `bd`
            // refuses must leave the rescue in place to be reached for a second time.
            return write_priority(app, &mut state.logger, &config.programs, now, &id, None, previous, true);
        }
    }
    if key.modifiers.is_empty() {
        if let KeyCode::Char(c @ ('s' | 'f' | 'k')) = key.code {
            // A notice is transient exactly as it is under `on_key`: the keystroke that reads it
            // is the one that clears it, and this key may then write its own.
            app.clear_notice();
            return lifecycle_key(c, app, &mut state.host, &mut state.ledger, &mut state.logger, &config.paths, now);
        }
    }
    let action = app.on_key(key, viewport_lines, now);
    if action == AppAction::Quit {
        let live = state.host.live_names(&app.roster_order());
        if !live.is_empty() {
            app.refuse_quit(live);
            return AppAction::None;
        }
    }
    action
}

/// Do what a confirmed prompt asked: `y` on the header's question, or a kill the web console
/// already confirmed.
fn carry_out(
    prompt: app::Prompt,
    app: &mut App,
    state: &mut LoopState,
    config: &LoopConfig,
    now: DateTime<Utc>,
) -> AppAction {
    match prompt {
        app::Prompt::Kill { name, .. } => {
            // `k` means stay gone at every state, not only on a standby row: a name still
            // armed is started again by its own trigger within five seconds, on the bead the
            // kill just stranded (cb-op0). The stop flag is left alone - `k` is not a retire.
            let disarmed = app.armed.remove(&name);
            // Only when the name actually left the set: `k` on a session started outside
            // this view, or a second `k` on the same row, disarmed nothing, and a line
            // saying it did is a false positive in the file read to answer "why did this
            // row stop".
            if disarmed {
                log_disarm(&mut state.logger, app, &name, "kill", now);
            }
            // A killed session that never reported keeps its claim - the prompt promised the
            // bead stays claimed - so the view's record goes, and `give_back` has nothing to
            // undo (cb-10d.1).
            app.handed.remove(&name);
            // And its handover file, or the orphan path would give the bead back a minute
            // later under a session the navigator killed on purpose.
            let _ = std::fs::remove_file(lifecycle::handover_path(&config.paths, &name));
            state.host.kill(&config.paths, &name);
            // A killed agent must not wait up to five seconds to disappear from the fleet.
            AppAction::RefreshFleet
        }
        app::Prompt::Stop { name, .. } => {
            // `k` on a starting row: stop the start, disarm the name, give the bead back.
            if app.armed.remove(&name) {
                log_disarm(&mut state.logger, app, &name, "kill", now);
            }
            let bead = app.handed.remove(&name);
            state.host.kill(&config.paths, &name);
            if let Some(bead) = bead {
                queue_give_back(app, &mut state.logger, &name, &bead, lifecycle::GiveBack::Stopped, now);
            }
            AppAction::RefreshFleet
        }
        app::Prompt::Disarm { name, .. } => {
            if app.armed.remove(&name) {
                log_disarm(&mut state.logger, app, &name, "standby", now);
            }
            app.set_notice(lifecycle::disarm_notice(&name));
            // So the row goes grey at once rather than up to five seconds later.
            AppAction::RefreshFleet
        }
        // The one prompt that writes to the shared board rather than to this checkout's
        // sessions. The `sweep` line is written BEFORE the command runs, exactly as
        // `cerebro-sweep-act` writes it: a decision the view made is worth keeping whether or
        // not the write then succeeded.
        app::Prompt::Sweep { finding, .. } => {
            state.logger.write(
                log::Event::Sweep,
                now,
                &[(
                    "command",
                    serde_json::Value::from(
                        cerebro_tui::sweeps::finding_command(&finding, &config.programs.bd)
                            .join(" "),
                    ),
                )],
            );
            let request = app::WriteRequest::Finding { finding };
            app.begin_write(&request, &config.programs.bd);
            AppAction::Write(request)
        }
        app::Prompt::Approve { id, head, .. } => {
            let action = app.confirm_approval(id, head);
            begin_review(action, app, state, config, now)
        }
    }
}

/// A review decision on its way to the write worker: the `review` line, written before the
/// command runs as `priority`'s is, then the dim `Saving decision for <id>...` line. Any other
/// action passes through untouched.
fn begin_review(
    action: AppAction,
    app: &mut App,
    state: &mut LoopState,
    config: &LoopConfig,
    now: DateTime<Utc>,
) -> AppAction {
    if let AppAction::Write(request @ app::WriteRequest::Review { id, head, decision }) = &action {
        let decision = match decision {
            cerebro_tui::review::ReviewDecision::Approve => "approve",
            cerebro_tui::review::ReviewDecision::SendBack { .. } => "send-back",
        };
        state.logger.write(
            log::Event::Review,
            now,
            &[
                ("bead", serde_json::Value::from(id.as_str())),
                ("head", serde_json::Value::from(head.as_str())),
                ("decision", serde_json::Value::from(decision)),
            ],
        );
        app.begin_write(request, &config.programs.bd);
    }
    action
}

/// Build the `Situation`, ask `lifecycle`, and carry out what it said.
///
/// Each of the three sets at most one notice, and each ends with `RefreshFleet` when it changed
/// something - a started or killed agent must not wait up to five seconds to appear.
#[allow(clippy::too_many_arguments)]
fn lifecycle_key(
    key: char,
    app: &mut App,
    host: &mut SessionHost,
    ledger: &mut StartLedger,
    logger: &mut Logger,
    paths: &ReaderPaths,
    now: DateTime<Utc>,
) -> AppAction {
    let Some(name) = app.selected.clone() else { return AppAction::None };
    if key == 's' {
        // Whatever the outcome: the pane is the agent's again, which is the rule the
        // navigator chose. `f` and `k` leave a pinned bead alone.
        app.drop_pin();
    }
    match lifecycle_act(key, &name, app, host, ledger, logger, paths, now) {
        Acted::Done { text, refresh } => {
            app.set_notice(text);
            if refresh { AppAction::RefreshFleet } else { AppAction::None }
        }
        Acted::Refused(text) => {
            app.set_notice(text);
            AppAction::None
        }
        // The red Session pane is the report; a gold line saying the same thing twice is not.
        Acted::Failed(_) => AppAction::RefreshFleet,
        Acted::Ask(prompt) => {
            app.confirm = Some(prompt);
            AppAction::None
        }
        Acted::Nothing => AppAction::None,
    }
}

/// What a lifecycle key did about one agent, before anybody says so: the header for a key, the
/// reply for the web console.
#[derive(Debug)]
enum Acted {
    /// It acted: TEXT is what to say, REFRESH whether the fleet changed.
    Done { text: String, refresh: bool },
    /// The key was refused, or its write failed: TEXT says why.
    Refused(String),
    /// A start was attempted and failed; already logged and shown in the Session pane.
    Failed(String),
    /// `k`: the question to confirm first.
    Ask(app::Prompt),
    Nothing,
}

/// `s`, `f` or `k` on NAME, by `lifecycle`'s rules.
#[allow(clippy::too_many_arguments)]
fn lifecycle_act(
    key: char,
    name: &str,
    app: &mut App,
    host: &mut SessionHost,
    ledger: &mut StartLedger,
    logger: &mut Logger,
    paths: &ReaderPaths,
    now: DateTime<Utc>,
) -> Acted {
    let name = name.to_string();
    let row = app.fleet_rows().iter().find(|row| row.name == name).cloned();
    let situation = lifecycle::Situation {
        mode: &app.supervision,
        row: row.as_ref(),
        hosted: host.is_live(&name),
        stop_flag: lifecycle::stop_flag_set(paths, &name),
    };
    match key {
        's' => match lifecycle::start_outcome(situation) {
            lifecycle::StartOutcome::Launch { clears_flag } => {
                let bead = bead_for_start(app, &role_of(app, &name));
                match lifecycle::start(host, paths, &name, clears_flag, bead.as_deref()) {
                    Ok(line) => {
                        // Arming here is what keeps a name disarmed by a retire, a `k` or a
                        // give-up from coming back for exactly one pass and then going grey for
                        // good (cb-op0). The navigator asking for a session is what says the last
                        // failures do not count - and without the start being recorded at all,
                        // the row would count down against a start that never happened.
                        let role = role_of(app, &name);
                        record_start(
                            app,
                            ledger,
                            logger,
                            Started {
                                name: &name,
                                role: &role,
                                bead: bead.as_deref(),
                                reason: None,
                                found: None,
                                clear_failures: true,
                            },
                            now,
                        );
                        Acted::Done { text: line, refresh: true }
                    }
                    // A refusal of the KEY is not an error and writes nothing; a launch that was
                    // attempted and failed is one.
                    Err(error) => {
                        logger.error(&format!("start {name}"), &error.to_string(), now);
                        host.note_refusal(&name, &error.to_string(), now);
                        Acted::Failed(error.to_string())
                    }
                }
            }
            lifecycle::StartOutcome::Refuse(text) => Acted::Refused(text),
            lifecycle::StartOutcome::Ignore => Acted::Nothing,
        },
        'f' => {
            let (result, line) = match lifecycle::finish_outcome(situation) {
                lifecycle::FinishOutcome::Write => (
                    lifecycle::write_stop_flag(paths, &name),
                    format!("{name} will finish after this pass."),
                ),
                lifecycle::FinishOutcome::Clear => (
                    lifecycle::clear_stop_flag(paths, &name),
                    format!("{name} will keep going."),
                ),
                lifecycle::FinishOutcome::Refuse(text) => return Acted::Refused(text),
                lifecycle::FinishOutcome::Ignore => return Acted::Nothing,
            };
            match result {
                // A key that reported success over a file it did not write is the one failure `f`
                // can have, so the io error is the notice.
                Err(error) => Acted::Refused(error.to_string()),
                Ok(()) => Acted::Done { text: line, refresh: false },
            }
        }
        'k' => match lifecycle::kill_outcome(situation) {
            // `k` asks two different questions: a live session is killed, a standby row is
            // disarmed. WHICH is `lifecycle`'s answer, beside the sentence it wrote, so the
            // prompt and the action it confirms cannot part company.
            lifecycle::KillOutcome::Confirm { prompt, disarm } => Acted::Ask(if disarm {
                app::Prompt::Disarm { name, text: prompt }
            } else {
                app::Prompt::Kill { name, text: prompt }
            }),
            lifecycle::KillOutcome::ConfirmStop { prompt } => {
                Acted::Ask(app::Prompt::Stop { name, text: prompt })
            }
            lifecycle::KillOutcome::Refuse(text) => Acted::Refused(text),
            lifecycle::KillOutcome::Ignore => Acted::Nothing,
        },
        _ => Acted::Nothing,
    }
}

/// What the web console asked through the control socket, done as the key would do it - with
/// `k` already confirmed there, and `f` said as which way it should go rather than as a toggle,
/// so a second click cannot undo the first.
fn web_request(
    request: &cerebro_tui::control::Request,
    app: &mut App,
    state: &mut LoopState,
    config: &LoopConfig,
    now: DateTime<Utc>,
) -> (AppAction, cerebro_tui::control::Reply) {
    use cerebro_tui::control::{Action, Reply};
    let name = request.name.as_str();
    if !app.fleet_rows().iter().any(|row| row.name == name) {
        return (AppAction::None, Reply::refused(format!("There is no agent called {name} in this fleet.")));
    }
    let flagged = lifecycle::stop_flag_set(&config.paths, name);
    let key = match request.action {
        Action::Start => 's',
        Action::Finish if flagged && app.supervision.may_supervise() => {
            return (AppAction::None, Reply::done(format!("{name} will finish after this pass.")));
        }
        Action::Resume if !flagged && app.supervision.may_supervise() => {
            return (AppAction::None, Reply::done(format!("{name} will keep going.")));
        }
        Action::Finish | Action::Resume => 'f',
        Action::Kill | Action::Disarm | Action::Stop => 'k',
    };
    let acted = lifecycle_act(key, name, app, &mut state.host, &mut state.ledger, &mut state.logger, &config.paths, now);
    match acted {
        Acted::Done { text, refresh } => (if refresh { AppAction::RefreshFleet } else { AppAction::None }, Reply::done(text)),
        Acted::Refused(text) => (AppAction::None, Reply::refused(text)),
        Acted::Failed(text) => (AppAction::RefreshFleet, Reply::refused(text)),
        Acted::Nothing => (AppAction::None, Reply::refused(format!("There is nothing to do about {name}."))),
        Acted::Ask(prompt) => {
            // Only what was confirmed: the row may have moved on since the page asked, and a
            // disarm confirmed on a standby row must not kill the session started since.
            let text = match (&prompt, request.action) {
                (app::Prompt::Kill { .. }, Action::Kill) => format!("{name} was killed."),
                (app::Prompt::Stop { .. }, Action::Stop) => format!("{name}'s start was stopped."),
                (app::Prompt::Disarm { .. }, Action::Disarm) => lifecycle::disarm_notice(name),
                _ => {
                    return (
                        AppAction::None,
                        Reply::refused(format!("{name} changed before this arrived, so nothing was done. Ask again.")),
                    )
                }
            };
            (carry_out(prompt, app, state, config, now), Reply::done(text))
        }
    }
}

/// A board write's answer, in `errors.jsonl` (the navigator's choice, cb-21g round one): the
/// header is painted over by the next frame, and a refused board write is worth a line that
/// survives it.
///
/// `clear_error` on a successful write is what stops `Logger::error`'s own one-per-fault dedupe
/// from swallowing the second occurrence of an identical failure minutes later. A FAILED PUSH is
/// not a failure by `WriteAnswer::failed`'s test - the write happened - so it writes no line.
///
/// Its own function, and not inlined into the poll, so a case can exercise it: `run`'s loop is
/// not somewhere a test reaches (found in review).
/// A take-back the board refused (cb-10d.4): retried in a minute, and said in red at most once in
/// ten minutes for the same name and bead. Its own function because `dispatch`, which has no
/// logger, answers an undeliverable one too.
fn release_refused(app: &mut App, name: &str, bead: &str, text: &str, now: DateTime<Utc>) {
    app.note_release_failed(name, now);
    app.complain(&format!("release:{name}:{bead}"), text.to_string(), now);
}

/// Settle what a take-back came to, before `finish_write` (cb-10d.4): stamp a retry, say a refusal
/// in red at most once in ten minutes, record a close or a keep, and forget a settled complaint.
fn settle_release(app: &mut App, logger: &mut Logger, answer: &app::WriteAnswer, now: DateTime<Utc>) {
    let app::WriteAnswer::Release { name, bead, outcome, .. } = answer else {
        return;
    };
    let key = format!("release:{name}:{bead}");
    let record = |logger: &mut Logger, outcome: &str, reason: serde_json::Value| {
        logger.write(
            log::Event::Release,
            now,
            &[
                ("agent", serde_json::Value::from(name.as_str())),
                ("bead", serde_json::Value::from(bead.as_str())),
                ("outcome", serde_json::Value::from(outcome)),
                ("reason", reason),
            ],
        );
    };
    match outcome {
        lifecycle::ReleaseOutcome::Failed { text } => release_refused(app, name, bead, text, now),
        // Still on it by the script's test: nothing to record, but not asked again for a minute.
        lifecycle::ReleaseOutcome::Running => app.note_release_failed(name, now),
        lifecycle::ReleaseOutcome::Retry => {
            app.note_release_failed(name, now);
            logger.error(
                "write",
                &format!("release-bead --ended {name} {bead}: the git remote did not answer"),
                now,
            );
        }
        lifecycle::ReleaseOutcome::Closed => {
            app.settle_complaint(&key);
            record(logger, "closed", serde_json::Value::Null);
        }
        lifecycle::ReleaseOutcome::Kept { reason } => {
            app.settle_complaint(&key);
            record(logger, "kept", serde_json::Value::from(reason.as_str()));
        }
        _ => app.settle_complaint(&key),
    }
}

fn log_write(logger: &mut Logger, answer: &app::WriteAnswer, now: DateTime<Utc>) {
    if answer.failed() {
        logger.error("write", answer.text(), now);
    } else {
        logger.clear_error("write");
    }
}

/// Turn one `AppAction` into requests.
///
/// `RefreshAll` asks each pane in turn and never as a set:
/// a fleet read already in flight must not swallow the work retry the navigator pressed `g` for.
fn dispatch(
    action: AppAction,
    app: &mut App,
    workers: &Workers,
    clock: &impl Fn() -> DateTime<Utc>,
) {
    // FIRST, and before any refresh is asked for: the order the two calls had while this was its
    // own `dispatch_write` (cb-21g), which sent the board write off the drawing thread before
    // `dispatch` ran at all.
    if let AppAction::Write(request) = &action {
        if !workers.write.request_with(request.clone()) {
            // A write that could never be sent is reported rather than lost.
            let answer = app::WriteAnswer::undeliverable(request);
            if let app::WriteAnswer::Release {
                name,
                bead,
                outcome: lifecycle::ReleaseOutcome::Failed { text },
                ..
            } = &answer
            {
                release_refused(app, name, bead, text, clock());
            }
            let answered = app.finish_write(answer);
            // The two `dispatch` calls off the keystroke path can never carry a `Write`:
            // `App::on_tick` and `App::finish_write` return refresh actions and `None` alone, and
            // `AppAction::Write` is produced by `route_key` and by the outbox drain in `run`
            // (cb-10d.1), and neither is `on_tick` or `finish_write`. This is what would catch a
            // third producer.
            debug_assert_eq!(answered, AppAction::None);
        }
    }
    if let AppAction::OpenEvidence { id, head, since } = &action {
        let request = app::EvidenceRequest { id: id.clone(), head: head.clone(), since: since.clone() };
        if !workers.evidence.request_with(request) {
            app.evidence_failed(id.clone());
        }
    }
    let now = Instant::now();
    // The open plan: read when the page opens or R asks, and re-read on its own clock so a plan
    // changed elsewhere pauses the decision instead of being approved unseen.
    if matches!(action, AppAction::ReadPlan) || app.plan_recheck_due(now) {
        if let Some(id) = app.begin_plan_read(now) {
            if !workers.plan.request_with(id.clone()) {
                app.finish_plan_read(&id, Err(worker_gone("plan reader")));
            }
        }
    }
    if matches!(action, AppAction::RefreshFleet | AppAction::RefreshAll)
        && app.begin_refresh(now)
        && !workers.fleet.request()
    {
        app.finish_refresh(Err(worker_gone("fleet reader")), clock());
    }
    // The pinned bead, when there is one: `ReadBead` is what `Enter` asked for, and `g` re-reads
    // it from the top. `g` with nothing pinned spawns nothing at all.
    if matches!(action, AppAction::ReadBead | AppAction::RefreshAll) {
        let id = if matches!(action, AppAction::RefreshAll) {
            app.restart_bead_read()
        } else {
            app.bead_detail().map(|detail| detail.bead.id.clone())
        };
        if let Some(id) = id {
            if !workers.detail.request_with(id.clone()) {
                app.finish_bead_read(&id, Err(worker_gone("bead reader")));
            }
        }
    }
    if matches!(action, AppAction::RefreshWork | AppAction::RefreshAll)
        && app.begin_work_refresh(now, clock())
        && !workers.work.request_with(app.planning_roles())
    {
        app.finish_work_refresh(Err(worker_gone("work reader")), clock());
    }
    // `g` re-asks `gh` as well as the two panes, so a navigator who fixes their network sees the
    // `gh?` suffix clear at once instead of waiting out the ten-minute clock. `begin_gh_refresh`
    // is what stops a held-down `g` from asking more than once: a request in flight is not
    // stacked, exactly as the two panes behave.
    if (matches!(action, AppAction::RefreshAll) || app.gh_due(now))
        && app.begin_gh_refresh(now)
        && !workers.gh.request()
    {
        app.finish_gh_refresh(Err(worker_gone("gh reader")), clock());
    }
    // `g` re-runs the sweeps as well, and so does `x` once its command has run - waiting ten
    // minutes to watch a finding you have just acted on disappear is the moment a navigator
    // presses `g` anyway. Otherwise it is the ten-minute clock alone.
    if (matches!(action, AppAction::RefreshAll | AppAction::RefreshSweeps) || app.sweep_due(now))
        && app.begin_sweep_refresh(now)
        && !workers.sweep.request()
    {
        app.finish_sweep_refresh(Err(worker_gone("sweep reader")), clock());
    }
    // The ship sweep runs on its own clock alone, and only while this view supervises: `g` asks
    // for reads, and this one merges (cb-tbrh).
    if app.ship_due(now) {
        app.begin_ship(now);
        if !workers.ship.request() {
            // A dead worker answers nothing; the slot is freed so the next tick says so again.
            app.finish_ship();
        }
    }
    // `g` re-asks History too, the `gh` line's shape exactly: nothing forces one out of band, so
    // there is no `AppAction` of its own.
    if (matches!(action, AppAction::RefreshAll) || app.history_due(now))
        && app.begin_history_refresh(now)
        && !workers.history.request()
    {
        app.finish_history_refresh(Err(worker_gone("history reader")), clock());
    }
    if (matches!(action, AppAction::RefreshAll | AppAction::RefreshDecisions)
        || app.decisions_due(now))
        && app.begin_decisions_refresh(now)
        && !workers.decisions.request()
    {
        app.finish_decisions_refresh(Err(worker_gone("decisions reader")), clock());
    }
    // `g` re-asks Health too, by the same rule - which is also how the pinned report is
    // refreshed, since `h` starts no read of its own (cb-xhu.4.2).
    if (matches!(action, AppAction::RefreshAll) || app.health_due(now))
        && app.begin_health_refresh(now)
        && !workers.health.request()
    {
        app.finish_health_refresh(Err(worker_gone("health reader")), clock());
    }
}

/// A worker that has stopped answering is a failed refresh on screen rather than a silent
/// `refreshing...` forever.
fn worker_gone(source: &str) -> ReadError {
    ReadError::Spawn {
        source: source.to_string().into(),
        message: "the reader thread has stopped".into(),
    }
}

/// Where keystrokes come from, injectable so a case can hand the loop a failure.
trait Events {
    fn poll(&mut self, timeout: Duration) -> io::Result<bool>;
    fn read(&mut self) -> io::Result<Event>;
}

struct CrosstermEvents;

impl Events for CrosstermEvents {
    fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
        crossterm::event::poll(timeout)
    }
    fn read(&mut self) -> io::Result<Event> {
        crossterm::event::read()
    }
}

/// The terminal modes this process turns on, and turns off again. A trait so the guard's contract
/// can be proved without a real terminal - the guarantee being tested is "whatever happens, leave
/// runs exactly once", which has nothing to do with which escape codes it writes.
trait TerminalModes {
    fn enter(&mut self) -> io::Result<()>;
    fn leave(&mut self) -> io::Result<()>;
}

struct CrosstermTerminal;

impl TerminalModes for CrosstermTerminal {
    fn enter(&mut self) -> io::Result<()> {
        enable_raw_mode()?;
        let mut out: Stdout = io::stdout();
        execute!(
            out,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture,
            crossterm::cursor::Hide
        )?;
        out.flush()
    }

    fn leave(&mut self) -> io::Result<()> {
        // Every step is attempted even when an earlier one failed: a terminal left in raw mode is
        // worse than a terminal left on the alternate screen, and the first failure must not skip
        // the rest.
        let mut out: Stdout = io::stdout();
        let cursor = out.execute(crossterm::cursor::Show).err();
        // Alongside the other input modes and before the screen is left: a terminal left
        // reporting mouse events has lost its own selection and wheel for good.
        let mouse = out.execute(DisableMouseCapture).err();
        let paste = out.execute(DisableBracketedPaste).err();
        let screen = out.execute(LeaveAlternateScreen).err();
        let raw = disable_raw_mode().err();
        let _ = out.flush();
        first_error([cursor, mouse, paste, screen, raw])
    }
}

/// The five undo steps' outcomes folded into one result: the first failure, or `Ok`.
///
/// A free function so the rule the comment above states - every step is attempted, and a failure
/// in one does not shadow the rest - is assertable. `Recorder` substitutes for
/// `CrosstermTerminal` entirely and so can never see its crossterm commands; this is the half of
/// `leave` that can be tested without a real terminal, and it is the half that grew a fourth
/// step when bracketed paste arrived.
fn first_error(steps: [Option<io::Error>; 5]) -> io::Result<()> {
    match steps.into_iter().flatten().next() {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Raw mode and the alternate screen, entered on construction and left in `Drop`.
///
/// RAII rather than a cleanup call at the end of the loop: `?`, an early return and a panic all
/// skip the call and none of them skips the drop.
struct TerminalGuard<M: TerminalModes> {
    modes: M,
    entered: bool,
}

impl<M: TerminalModes> TerminalGuard<M> {
    fn enter(modes: M) -> io::Result<Self> {
        let mut guard = Self {
            modes,
            entered: true,
        };
        if let Err(error) = guard.modes.enter() {
            let _ = guard.leave();
            return Err(error);
        }
        Ok(guard)
    }

    /// Leave now, and report a failure to do so. `Drop` still runs and does nothing, because
    /// leaving twice would disable raw mode the shell may have re-enabled by then.
    fn leave(&mut self) -> io::Result<()> {
        if !self.entered {
            return Ok(());
        }
        self.entered = false;
        self.modes.leave()
    }
}

impl<M: TerminalModes> Drop for TerminalGuard<M> {
    fn drop(&mut self) {
        // Silent: this runs while something has already gone wrong, and a panic in a drop during
        // unwinding aborts the process.
        let _ = self.leave();
    }
}

#[cfg(test)]
mod main_tests {
    use super::*;

    #[test]
    fn copy_writer_emits_one_osc52_clipboard_sequence() {
        let mut output = Vec::new();
        write_copy(&mut output, "alpha\nbeta").expect("clipboard command serializes");
        let output = String::from_utf8(output).expect("clipboard sequence is UTF-8");
        assert_eq!(output.matches("\u{1b}]52;c;").count(), 1);
        assert!(output.contains("YWxwaGEKYmV0YQ=="), "payload is base64 encoded: {output:?}");
    }

    /// Every board-backed role is asked what spacing the project declares for it, or the two
    /// cb-lz5 roles silently fall back to no spacing at all while their peers have one.
    #[test]
    fn spaced_roles_covers_every_board_backed_role() {
        for role in ["producer", "bugfixer", "verifier", "orchestrator", "ux"] {
            assert!(SPACED_ROLES.contains(&role), "{role} is asked about spacing");
        }
    }
    use cerebro_tui::probe;
    use std::cell::RefCell;
    use std::rc::Rc;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Cell;
    use ratatui::layout::{Position, Size};

    #[derive(Default)]
    struct Recorder {
        events: Rc<RefCell<Vec<&'static str>>>,
        fail_on_leave: bool,
    }

    impl TerminalModes for Recorder {
        fn enter(&mut self) -> io::Result<()> {
            self.events.borrow_mut().push("enter");
            Ok(())
        }
        fn leave(&mut self) -> io::Result<()> {
            self.events.borrow_mut().push("leave");
            if self.fail_on_leave {
                return Err(io::Error::other("leave failed"));
            }
            Ok(())
        }
    }

    /// A backend that draws nothing and fails, for the one thing `TestBackend` cannot be: a
    /// terminal that stops working mid-frame.
    struct FailingBackend;

    impl Backend for FailingBackend {
        type Error = io::Error;

        fn draw<'a, I>(&mut self, _content: I) -> io::Result<()>
        where
            I: Iterator<Item = (u16, u16, &'a Cell)>,
        {
            Err(io::Error::other("the terminal went away"))
        }
        fn hide_cursor(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn show_cursor(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn get_cursor_position(&mut self) -> io::Result<Position> {
            Ok(Position::new(0, 0))
        }
        fn set_cursor_position<P: Into<Position>>(&mut self, _position: P) -> io::Result<()> {
            Ok(())
        }
        fn clear(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn clear_region(&mut self, _clear_type: ratatui::backend::ClearType) -> io::Result<()> {
            Ok(())
        }
        fn size(&self) -> io::Result<Size> {
            Ok(Size::new(100, 20))
        }
        fn window_size(&mut self) -> io::Result<ratatui::backend::WindowSize> {
            Ok(ratatui::backend::WindowSize {
                columns_rows: Size::new(100, 20),
                pixels: Size::new(0, 0),
            })
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct ScriptedEvents {
        poll_fails: bool,
        read_fails: bool,
    }

    impl Events for ScriptedEvents {
        fn poll(&mut self, _timeout: Duration) -> io::Result<bool> {
            if self.poll_fails {
                return Err(io::Error::other("poll failed"));
            }
            Ok(true)
        }
        fn read(&mut self) -> io::Result<Event> {
            if self.read_fails {
                return Err(io::Error::other("read failed"));
            }
            Ok(Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('q'),
                crossterm::event::KeyModifiers::NONE,
            )))
        }
    }

    /// A fixed list of keystrokes, handed to the loop one per poll. `ScriptedEvents` above says
    /// only "always the same key"; this says what a navigator typed, in order.
    struct QueuedEvents {
        keys: std::collections::VecDeque<crossterm::event::KeyEvent>,
        /// End the loop when the keys run out, rather than spinning until something quits.
        ///
        /// The cases that assert a REFUSED quit have no keystroke that ends `run` - refusing is
        /// the whole point of them - so the event source stops the loop instead, by failing the
        /// poll. `drive` expects that error and asserts on the state the loop left behind.
        stop_when_empty: bool,
    }

    impl QueuedEvents {
        /// Bare key codes, each with no modifier - what almost every case wants.
        fn new(keys: Vec<crossterm::event::KeyCode>) -> Self {
            Self::spinning(
                keys.into_iter()
                    .map(|code| {
                        crossterm::event::KeyEvent::new(
                            code,
                            crossterm::event::KeyModifiers::NONE,
                        )
                    })
                    .collect(),
            )
        }

        /// The original shape: an exhausted queue polls false for ever, and the case's own final
        /// `q` is what ends the loop.
        fn spinning(keys: Vec<crossterm::event::KeyEvent>) -> Self {
            Self { keys: keys.into(), stop_when_empty: false }
        }

        /// Whole key events, for a case that needs `Ctrl-C` or another modifier - and which ends
        /// the loop when its keys run out.
        fn events(keys: Vec<crossterm::event::KeyEvent>) -> Self {
            Self { keys: keys.into(), stop_when_empty: true }
        }

        fn remaining(&self) -> usize {
            self.keys.len()
        }
    }

    impl Events for QueuedEvents {
        fn poll(&mut self, _timeout: Duration) -> io::Result<bool> {
            if self.keys.is_empty() && self.stop_when_empty {
                return Err(io::Error::other("the case's keystrokes are spent"));
            }
            Ok(!self.keys.is_empty())
        }
        fn read(&mut self) -> io::Result<Event> {
            let key = self
                .keys
                .pop_front()
                .ok_or_else(|| io::Error::other("no keystroke left"))?;
            Ok(Event::Key(key))
        }
    }


    /// An event source that replays whole `Event`s, not only bare key codes: these cases need
    /// modifiers and a paste, and neither fits `QueuedEvents`.
    struct ReplayedEvents {
        events: std::collections::VecDeque<Event>,
        stop_when_empty: bool,
    }

    impl ReplayedEvents {
        /// An exhausted queue polls false for ever, and the case's own quit ends the loop.
        fn new(events: Vec<Event>) -> Self {
            Self { events: events.into(), stop_when_empty: false }
        }

        /// An exhausted queue ENDS the loop instead: for a case whose last keystroke is REFUSED
        /// (a quit over a live session, since cb-kcs.2.3), where nothing else would stop it.
        fn stopping(events: Vec<Event>) -> Self {
            Self { events: events.into(), stop_when_empty: true }
        }
    }

    impl Events for ReplayedEvents {
        fn poll(&mut self, _timeout: Duration) -> io::Result<bool> {
            if self.events.is_empty() && self.stop_when_empty {
                return Err(io::Error::other("the case's events are spent"));
            }
            Ok(!self.events.is_empty())
        }
        fn read(&mut self) -> io::Result<Event> {
            self.events.pop_front().ok_or_else(|| io::Error::other("no event left"))
        }
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, crossterm::event::KeyModifiers::NONE))
    }

    fn ctrl(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, crossterm::event::KeyModifiers::CONTROL))
    }

    fn shift(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, crossterm::event::KeyModifiers::SHIFT))
    }

    /// A child that echoes every byte back printably, so a case can read what the navigator's
    /// keystrokes became. `cat -v` renders `ESC` as `^[` and `Ctrl-C` as `^C`, and `stty raw`
    /// stops the line discipline from turning either into a signal.
    fn echoing_session() -> cerebro_tui::session::Session {
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.arg("-c");
        // The greeting comes AFTER `stty`, deliberately: the line discipline echoes what is
        // written to the pty until `-echo` takes effect, so a case that settled on the first
        // bytes could be reading its own input back before `cat` was ever running - and the next
        // keystroke would then reach a shell that still had ISIG on and be killed by its own
        // Ctrl-C.
        command.arg("stty raw -echo; printf 'ready\r\n'; cat -v");
        command.env("TERM", "dumb");
        cerebro_tui::session::Session::spawn_command("Storm", command, 24, 80)
            .expect("the session spawns")
    }

    /// An `App` whose Session pane is focused and holding a live child, with that child's first
    /// bytes already seen - so the very first pass of the loop routes to it rather than to `App`.
    fn hosting(host: &mut SessionHost) -> App {
        use cerebro_tui::model::{AgentKind, RowState};
        let mut app = App::with_supervision(SupervisionMode::Supervising);
        app.finish_refresh(
            Ok(vec![cerebro_tui::model::FleetRow {
                name: "Storm".into(),
                role: "producer".into(),
                kind: AgentKind::Interactive,
                state: RowState::Working,
                phase: None,
                bead: None,
                since: None,
                phase_since: None,
                turn_ended: None,
                pid: None,
                sessions: 0,
                diagnostic: None,
            }]),
            Utc::now(),
        );
        app.focus = cerebro_tui::app::PaneFocus::Session;
        host.insert("Storm", echoing_session());
        // Until the child has said `ready`, `stty` has not run and the view is `Starting`: the
        // keyboard would still be the app's, and a keystroke would reach the wrong process.
        settle_view(host, &mut app);
        app
    }

    /// Poll `sync` until the child's view is `Live` and has announced itself.
    fn settle_view(host: &mut SessionHost, app: &mut App) {
        let settled = probe::wait_until(probe::POLL_BOUND, || {
            let view = host.sync(app.selected.as_deref(), 20, 80, Utc::now());
            let ready = probe::view_text(&view).iter().any(|line| line.contains("ready"));
            app.set_session_view(view);
            ready
        });
        assert!(settled, "the child never announced itself");
    }

    /// What the child has echoed back, as one string.
    fn echoed(host: &mut SessionHost, app: &App, wanted: &str) -> String {
        let mut text = String::new();
        probe::wait_for(probe::POLL_BOUND, || {
            let view = host.sync(app.selected.as_deref(), 20, 80, Utc::now());
            let seen = probe::view_text(&view).join("");
            if !seen.is_empty() {
                text = seen;
            }
            text.contains(wanted).then_some(())
        });
        text
    }

    #[test]
    fn a_focused_live_session_never_receives_a_resize_chord() {
        let mut host = SessionHost::default();
        let mut app = hosting(&mut host);
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        let mut events = ReplayedEvents::stopping(vec![
            shift(KeyCode::Right),
            key(KeyCode::Char('x')),
        ]);
        let workers = test_workers();
        let mut state = LoopState { host, ..test_state() };
        let config = test_config();
        let _ = run(&mut terminal, &mut events, &mut app, &workers, &mut state, &config, Utc::now);

        assert_eq!(
            app.panes.left_column,
            Some(cerebro_tui::ui::LEFT_COLUMN + 1),
            "the chord moved the divider"
        );
        let text = echoed(&mut state.host, &app, "x");
        assert!(text.contains('x'), "the plain char still reached the child: {text:?}");
        // The sequence actually at risk: `session::key_bytes` maps `KeyCode::Right` to `ESC [ C`
        // whatever the modifiers, so a regressed holdback would send the child a PLAIN right
        // arrow rather than a modified one. `cat -v` renders the escape as `^[`.
        assert!(!text.contains("^[[C"), "and the chord did not: {text:?}");
    }

    #[test]
    fn a_focused_live_session_receives_both_tabs() {
        let mut host = SessionHost::default();
        let mut app = hosting(&mut host);
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        let mut events = ReplayedEvents::stopping(vec![
            key(KeyCode::Char('x')),
            key(KeyCode::Esc),
            ctrl(KeyCode::Char('c')),
            key(KeyCode::BackTab),
            key(KeyCode::F(2)),
            // Focus is Work by then, so this key reaches `App::on_key` rather than the child -
            // and since cb-kcs.2.3 the live session it just left is what REFUSES the quit.
            key(KeyCode::Char('q')),
        ]);
        // `Err` is the ordinary ending: the quit is refused, so nothing ends the loop but the
        // event source running out.
        let workers = test_workers();
        let mut state = LoopState { host, ..test_state() };
        let config = test_config();
        let _ = run(&mut terminal, &mut events, &mut app, &workers, &mut state, &config, Utc::now);

        assert!(!app.quit, "the session this case hosts is what refuses the quit");
        assert!(app.quit_refusal.is_some(), "and the refusal pane says so");
        assert_eq!(
            app.focus,
            cerebro_tui::app::PaneFocus::Work,
            "F2 is the way out"
        );
        let text = echoed(&mut state.host, &app, "^[[Z");
        assert!(text.contains("^[[Z"), "Shift-Tab reached the child: {text:?}");
        assert!(text.contains('x'), "the plain char reached the child: {text:?}");
        assert!(text.contains("^["), "and Escape did too: {text:?}");
        assert!(text.contains("^C"), "and so did Ctrl-C: {text:?}");
    }

    #[test]
    fn tabs_stay_in_a_focused_live_session() {
        let mut host = SessionHost::default();
        let mut app = hosting(&mut host);
        assert!(app.session_has_keyboard(), "the fixture hands the keyboard to the child");
        let tab = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Tab,
            crossterm::event::KeyModifiers::NONE,
        );
        drive(&mut app, &mut host, &nowhere().0, vec![tab]);
        assert_eq!(app.focus, cerebro_tui::app::PaneFocus::Session, "Tab is the agent's");
        assert!(app.session_has_keyboard(), "and the child keeps the keyboard");
        assert!(app.notice.is_none(), "and nothing is said");

        // And `Shift-Tab` is the agent's too (cb-lmk).
        let mut host = SessionHost::default();
        let mut app = hosting(&mut host);
        let back = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::BackTab,
            crossterm::event::KeyModifiers::NONE,
        );
        drive(&mut app, &mut host, &nowhere().0, vec![back]);
        assert_eq!(app.focus, cerebro_tui::app::PaneFocus::Session, "Shift-Tab is the agent's");
        assert!(app.session_has_keyboard());
        assert!(app.notice.is_none());
    }

    /// cb-lor: with a bead pinned the child never has the keyboard, so `Tab` reaches `App` and
    /// arrives at Fleet - which drops the bead. The routing gate and `App` have to agree.
    #[test]
    fn tab_out_of_a_pinned_bead_reaches_fleet_and_drops_it() {
        let mut host = SessionHost::default();
        let mut app = hosting(&mut host);
        app.pin = Some(cerebro_tui::app::SessionPin::Bead(cerebro_tui::app::BeadDetail {
            bead: cerebro_tui::model::Bead {
                id: "cb-41r".into(),
                title: "Enter on a bead opens it".into(),
                status: "open".into(),
                issue_type: "feature".into(),
                labels: Vec::new(),
                priority: Some(2),
                updated_at: None,
                assignee: None,
                metadata: serde_json::Value::Null,
                external_ref: None,
            },
            body: cerebro_tui::app::DetailBody::Reading,
        }));
        assert!(!app.session_has_keyboard(), "a pinned bead keeps the child out of the keyboard");

        let tab = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Tab,
            crossterm::event::KeyModifiers::NONE,
        );
        drive(&mut app, &mut host, &nowhere().0, vec![tab]);
        assert_eq!(app.focus, cerebro_tui::app::PaneFocus::Fleet);
        assert_eq!(app.pin, None, "arriving at Fleet drops the bead");
        assert!(app.notice.is_none(), "a focus key says nothing");
    }

    /// cb-5kk: the three pane keys escape a hosted agent exactly as the tabs do.
    #[test]
    fn f1_f2_f3_leave_a_focused_live_session_and_never_reach_the_child() {
        for (n, expected) in [
            (1, cerebro_tui::app::PaneFocus::Fleet),
            (2, cerebro_tui::app::PaneFocus::Work),
            (3, cerebro_tui::app::PaneFocus::Session),
        ] {
            let mut host = SessionHost::default();
            let mut app = hosting(&mut host);
            assert!(app.session_has_keyboard(), "the fixture hands the keyboard to the child");
            let f = crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::F(n),
                crossterm::event::KeyModifiers::NONE,
            );
            drive(&mut app, &mut host, &nowhere().0, vec![f]);
            assert_eq!(app.focus, expected, "F{n} names its pane");
            assert_eq!(app.selected, Some("Storm".to_string()), "and the selection does not move");
            assert!(app.notice.is_none(), "a focus key says nothing");
        }
    }

    /// PgUp and PgDn scroll the view back through what the child printed, and never reach it:
    /// an agent that redrew itself for them would redraw the web console's copy too.
    #[test]
    fn page_keys_scroll_a_live_session_and_the_next_key_returns_to_it() {
        let mut host = SessionHost::default();
        let mut app = hosting(&mut host);
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.arg("-c");
        command.arg(r#"stty raw -echo; i=1; while [ $i -le 40 ]; do printf "line %s\r\n" $i; i=$((i+1)); done; printf 'ready\r\n'; cat -v"#);
        command.env("TERM", "dumb");
        host.insert("Storm", cerebro_tui::session::Session::spawn_command("Storm", command, 20, 80).unwrap());
        settle_view(&mut host, &mut app);
        let press = |code| KeyEvent::new(code, crossterm::event::KeyModifiers::NONE);
        let back = |host: &mut SessionHost| match host.sync(Some("Storm"), 20, 80, Utc::now()) {
            cerebro_tui::session::SessionView::Live { back, .. } => back,
            other => panic!("not live: {other:?}"),
        };

        drive(&mut app, &mut host, &nowhere().0, vec![press(KeyCode::PageUp), press(KeyCode::PageUp)]);
        assert_eq!(back(&mut host), 20, "two pages of ten");
        drive(&mut app, &mut host, &nowhere().0, vec![press(KeyCode::PageDown)]);
        assert_eq!(back(&mut host), 10);

        drive(&mut app, &mut host, &nowhere().0, vec![press(KeyCode::Char('x'))]);
        let text = echoed(&mut host, &app, "x");
        assert!(!text.contains("^[[5~") && !text.contains("^[[6~"), "the page keys stayed here: {text:?}");
        assert_eq!(back(&mut host), 0, "typing is at the bottom");
    }

    /// cb-zeih.1: `F4` opens Team decisions from a focused live session and never reaches the
    /// agent; while it is open the screen has the keyboard, Esc gives it back to the session, and
    /// `D` is then ordinary input to the agent.
    #[test]
    fn f4_opens_team_decisions_over_a_live_session_and_d_stays_the_agents() {
        let mut host = SessionHost::default();
        let mut app = hosting(&mut host);
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        let mut events = ReplayedEvents::stopping(vec![
            key(KeyCode::F(4)),
            key(KeyCode::Char('q')),
            key(KeyCode::Esc),
            shift(KeyCode::Char('D')),
            key(KeyCode::Char('z')),
        ]);
        let workers = test_workers();
        let mut state = LoopState { host, ..test_state() };
        let config = test_config();
        let _ = run(&mut terminal, &mut events, &mut app, &workers, &mut state, &config, Utc::now);

        assert!(!app.quit, "q went to the open screen");
        assert!(!app.decisions.open, "Esc closed it");
        assert_eq!(app.focus, cerebro_tui::app::PaneFocus::Session);
        let text = echoed(&mut state.host, &app, "Dz");
        assert!(text.contains("Dz"), "D reached the agent once the session had the keyboard: {text:?}");
        assert!(!text.contains("^[OS") && !text.contains('q'), "F4 and q stayed here: {text:?}");
    }

    /// An approval is appended to the shared root's rule-decisions log, and the screen says so.
    #[test]
    fn approving_a_rule_change_writes_the_decision() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config();
        config.paths.shared_root = dir.path().to_path_buf();
        let mut app = App::new();
        assert!(app.begin_decisions_refresh(std::time::Instant::now()));
        let change = cerebro_tui::team_decisions::parse_change(
            r#"{"fingerprint":"fp1","kind":"rules","pr":7,"head":"h","bead":"cb-x","files":[".cerebro/security.md"],"diff":"+x","lines":1,"at":"2026-12-01T10:00:00Z"}"#,
        )
        .unwrap();
        app.finish_decisions_refresh(Ok(cerebro_tui::team_decisions::derive(vec![change], &[])), Utc::now());
        let mut state = test_state();
        let press = |code| KeyEvent::new(code, crossterm::event::KeyModifiers::NONE);
        for code in [KeyCode::F(4), KeyCode::Enter] {
            route_key(press(code), &mut app, &mut state, &config, 10, Utc::now());
        }
        let action = route_key(press(KeyCode::Char('a')), &mut app, &mut state, &config, 10, Utc::now());
        assert_eq!(action, AppAction::RefreshDecisions);
        let log = std::fs::read_to_string(dir.path().join(".cerebro/state/rule-decisions.jsonl")).unwrap();
        let decisions = cerebro_tui::team_decisions::parse_decisions(&log);
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].fingerprint, "fp1");
        assert_eq!(decisions[0].verdict, cerebro_tui::team_decisions::Verdict::Approved);
        assert_eq!(app.decisions.notice, Some(cerebro_tui::team_decisions::Notice::Approved));
    }

    /// The review keys (cb-zeih.6): `v` asks, `n` saves nothing, `y` approves that head; `r` opens
    /// an editor that takes every key - `q` and Enter included - until F2 sends it.
    #[test]
    fn the_review_keys_approve_on_yes_and_send_a_comment_on_f2() {
        let head = "b2c3d4e5f60718293a4b5c6d7e8f901234567890";
        let mut bead: cerebro_tui::model::Bead = serde_json::from_value(serde_json::json!({
            "id": "cb-1", "title": "t", "status": "in_progress", "issue_type": "task",
            "labels": ["shipping", "impl:review"], "priority": 2, "updated_at": null,
            "assignee": "ship",
            "metadata": { "ship_head": head, "impl_evidence": "yes" },
        }))
        .unwrap();
        bead.external_ref = None;
        let config = test_config();
        let mut app = App::new();
        app.finish_work_refresh(
            Ok(cerebro_tui::model::WorkBuckets { reviews: vec![bead], ..Default::default() }),
            Utc::now(),
        );
        app.focus = cerebro_tui::app::PaneFocus::Work;
        app.work_cursor = Some(cerebro_tui::app::WorkCursor::Bead("cb-1".into()));
        let mut state = test_state();
        let mut press = |app: &mut App, code| {
            route_key(KeyEvent::new(code, crossterm::event::KeyModifiers::NONE), app, &mut state, &config, 10, Utc::now())
        };

        press(&mut app, KeyCode::Char('v'));
        assert!(app.confirm.is_some());
        assert_eq!(press(&mut app, KeyCode::Char('n')), AppAction::None);
        assert!(app.confirm.is_none() && app.writes_requested == 0, "n saves nothing");

        press(&mut app, KeyCode::Char('v'));
        let approve = press(&mut app, KeyCode::Char('y'));
        assert!(
            matches!(&approve, AppAction::Write(cerebro_tui::app::WriteRequest::Review {
                head: h, decision: cerebro_tui::review::ReviewDecision::Approve, ..
            }) if h == head),
            "{approve:?}"
        );

        press(&mut app, KeyCode::Char('r'));
        for code in [KeyCode::Char('q'), KeyCode::Enter, KeyCode::Char('b')] {
            assert_eq!(press(&mut app, code), AppAction::None);
        }
        assert!(!app.quit, "q is a letter in the comment");
        let send = press(&mut app, KeyCode::F(2));
        assert!(
            matches!(&send, AppAction::Write(cerebro_tui::app::WriteRequest::Review {
                decision: cerebro_tui::review::ReviewDecision::SendBack { comment }, ..
            }) if comment == "q\nb"),
            "{send:?}"
        );
    }

    /// cb-zeih.7: the plan review page takes every key while open, so typing into an amendment
    /// is never a fleet key and `q` quits nothing.
    #[test]
    fn the_plan_review_page_owns_the_keyboard() {
        let config = test_config();
        let mut app = App::new();
        let mut review = cerebro_tui::plan_review::PlanReview::open("cb-x", "A bead");
        review.on_read(Ok(Some("plan".into())));
        app.plan_review = Some(review);
        let mut state = test_state();
        let press = |code| KeyEvent::new(code, crossterm::event::KeyModifiers::NONE);
        for code in [KeyCode::Char('m'), KeyCode::Char('q'), KeyCode::Char('g')] {
            let action = route_key(press(code), &mut app, &mut state, &config, 10, Utc::now());
            assert_eq!(action, AppAction::None, "{code:?}");
        }
        assert!(!app.quit);
        let editor = app.plan_review.as_ref().and_then(|r| r.editor.as_ref()).expect("editing");
        assert_eq!(editor.text, "qgplan");
        let action = route_key(press(KeyCode::Char('R')), &mut app, &mut state, &config, 10, Utc::now());
        assert_eq!(action, AppAction::None, "R is text while typing, not a reload");
    }

    /// A decision that cannot be written records nothing and keeps the request and its note.
    #[test]
    fn a_request_that_cannot_be_sent_keeps_the_note() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".cerebro"), "a file where the directory goes").unwrap();
        let mut config = test_config();
        config.paths.shared_root = dir.path().to_path_buf();
        let mut app = App::new();
        assert!(app.begin_decisions_refresh(std::time::Instant::now()));
        let change = cerebro_tui::team_decisions::parse_change(
            r#"{"fingerprint":"fp1","kind":"rules","pr":7,"head":"h","bead":"cb-x","files":[".cerebro/security.md"],"diff":"+x","lines":1,"at":"2026-12-01T10:00:00Z"}"#,
        )
        .unwrap();
        app.finish_decisions_refresh(Ok(cerebro_tui::team_decisions::derive(vec![change], &[])), Utc::now());
        let mut state = test_state();
        let press = |code| KeyEvent::new(code, crossterm::event::KeyModifiers::NONE);
        for code in [KeyCode::F(4), KeyCode::Enter, KeyCode::Char('c'), KeyCode::Char('n'), KeyCode::Enter] {
            route_key(press(code), &mut app, &mut state, &config, 10, Utc::now());
        }
        assert_eq!(app.decisions.notice, Some(cerebro_tui::team_decisions::Notice::SendFailed));
        assert_eq!(app.decisions.focus, cerebro_tui::team_decisions::ViewFocus::Request);
        assert_eq!(app.decisions.draft, "n");
    }

    #[test]
    fn q_and_ctrl_c_still_quit_when_no_session_holds_the_keyboard() {
        let mut app = App::new();
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        let mut events = ReplayedEvents::new(vec![ctrl(KeyCode::Char('c'))]);
        let workers = test_workers();
        let mut state = test_state();
        let config = test_config();
        run(&mut terminal, &mut events, &mut app, &workers, &mut state, &config, Utc::now)
            .unwrap();
        assert!(app.quit);
    }

    #[test]
    fn an_ended_session_scrolls_instead_of_typing() {
        let mut host = SessionHost::default();
        let mut app = hosting(&mut host);
        // A child that prints forty lines and exits: the pass ends, and `sync` retains it as a
        // document long enough to have somewhere to scroll.
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.arg("-c");
        command.arg(r#"i=1; while [ $i -le 40 ]; do printf "line %s\r\n" $i; i=$((i+1)); done"#);
        command.env("TERM", "dumb");
        host.insert(
            "Storm",
            cerebro_tui::session::Session::spawn_command("Storm", command, 24, 80).unwrap(),
        );
        probe::wait_until(probe::POLL_BOUND, || {
            let view = host.sync(app.selected.as_deref(), 20, 80, Utc::now());
            let ended = matches!(view, cerebro_tui::session::SessionView::Ended { .. });
            app.set_session_view(view);
            ended
        });
        assert!(
            matches!(app.session.view, cerebro_tui::session::SessionView::Ended { .. }),
            "the pass ended and was retained"
        );

        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        let mut events = ReplayedEvents::new(vec![key(KeyCode::Down), key(KeyCode::Char('q'))]);
        let workers = test_workers();
        let mut state = LoopState { host, ..test_state() };
        let config = test_config();
        run(&mut terminal, &mut events, &mut app, &workers, &mut state, &config, Utc::now).unwrap();

        assert_eq!(app.session.scroll, 1, "Down scrolled the retained pass");
        assert!(app.quit, "and q still quits: a retained pass does not hold the keyboard");
    }

    #[test]
    fn a_paste_reaches_the_child_as_one_block() {
        let mut host = SessionHost::default();
        let mut app = hosting(&mut host);
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        // `stopping`, because the session this case hosts is what refuses the final quit since
        // cb-kcs.2.3: the event source is then the only thing that ends the loop.
        let mut events = ReplayedEvents::stopping(vec![
            Event::Paste("one\ntwo".to_string()),
            key(KeyCode::F(2)),
            key(KeyCode::Char('q')),
        ]);
        let workers = test_workers();
        let mut state = LoopState { host, ..test_state() };
        let config = test_config();
        let _ = run(&mut terminal, &mut events, &mut app, &workers, &mut state, &config, Utc::now);
        let text = echoed(&mut state.host, &app, "^[[201~");
        assert!(text.contains("^[[200~one"), "the paste arrived bracketed: {text:?}");
        assert!(text.contains("^[[201~"), "and closed: {text:?}");

        // With no live focused session there is nobody to give a paste to, and it is dropped.
        let mut app = App::new();
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        let mut events =
            ReplayedEvents::new(vec![Event::Paste("ignored".into()), key(KeyCode::Char('q'))]);
        // Its own worker set, as each `run` had before cb-agg: two loop runs sharing one set
        // would let an answer queued by the first be polled by the second (review finding 1).
        let workers = test_workers();
        let mut state = test_state();
        let config = test_config();
        run(&mut terminal, &mut events, &mut app, &workers, &mut state, &config, Utc::now)
            .unwrap();
        assert!(app.quit);
    }


    /// A logger pointed at a root that does not exist, and never enabled.
    ///
    /// Two independent reasons it writes nothing: `Logger::new` starts disabled, and the root
    /// cannot be created. A test that wants the log asserts over its OWN `tempfile::tempdir()`;
    /// no test in this crate may hand a logger a path it did not create, or it would append
    /// fabricated starts and exits to the live file the navigator reads.
    fn test_logger() -> Logger {
        Logger::new(std::path::Path::new("/nonexistent/cb-kcs.4.4"))
    }

    fn nowhere() -> (ReaderPaths, Programs) {
        // Programs that do not exist: every read fails at once, which is the loop's ordinary
        // failure path and needs no fixture on disk.
        (
            ReaderPaths {
                consumer_root: "/nonexistent".into(),
                shared_root: "/nonexistent".into(),
                scripts_dir: "/nonexistent".into(),
            },
            Programs {
                bd: "/nonexistent/bd".into(),
                ps: "/nonexistent/ps".into(),
                // `gh` too, and not by accident: `dispatch`'s clause fires on the first loop
                // iteration of every case here, so a default `gh` would keep these tests off the
                // network only by the accident of an unspawnable cwd (review finding 1).
                gh: "/nonexistent/gh".into(),
                opener: "/nonexistent/open".into(),
            },
        )
    }

    /// The loop's mutable collaborators, all empty, with a logger that writes nowhere and a
    /// controller pointed at a directory with no `fleet-supervisor` in it - every reader fails,
    /// which is the read-only-with-a-lock-error case these cases already run under.
    fn test_state() -> LoopState {
        LoopState {
            told: lifecycle::TriageLedger::default(),
            swept: lifecycle::SweepLedger::default(),
            host: SessionHost::default(),
            standby: Default::default(),
            ledger: StartLedger::default(),
            logger: test_logger(),
            controller: SupervisorController::new(nowhere().0, Arc::new(RealCommands)),
            control: None,
            undeclared: None,
        }
    }

    /// The paths, programs and spacing the loop reads, all pointed at `nowhere()`.
    fn test_config() -> LoopConfig {
        let (paths, programs) = nowhere();
        LoopConfig {
            paths,
            programs,
            commands: Arc::new(RealCommands),
            spacing: BTreeMap::new(),
            ux_multiple: 1,
            cadences: BTreeMap::new(),
        }
    }

    /// The nine workers, each pointed at `nowhere()`. A case that needs a specific one writes
    /// `Workers { detail, ..test_workers() }`.
    fn test_workers() -> Workers {
        Workers {
            fleet: worker(),
            work: work_worker(),
            detail: detail_worker(),
            plan: detail_worker(),
            gh: gh_worker(),
            sweep: sweep_worker(),
            history: history_worker(),
            decisions: cerebro_tui::app::DecisionsWorker::spawn(nowhere().0),
            health: health_worker(),
            write: write_worker(),
            tidy: tidy_worker(),
            ship: ShipWorker::spawn(nowhere().0, Arc::new(RealCommands)),
            evidence: cerebro_tui::app::EvidenceWorker::spawn(
                nowhere().0,
                nowhere().1,
                Arc::new(RealCommands),
                Default::default(),
            ),
            evidence_servers: ServedEvidence(Default::default()),
        }
    }

    /// The tidy worker, pointed at a directory with no `release-bead` in it.
    fn tidy_worker() -> TidyWorker {
        TidyWorker::spawn(nowhere().0, Arc::new(RealCommands))
    }

    fn worker() -> FleetWorker {
        let (paths, programs) = nowhere();
        FleetWorker::spawn(paths, programs, Arc::new(RealCommands))
    }

    fn work_worker() -> WorkWorker {
        let (paths, programs) = nowhere();
        WorkWorker::spawn(paths, programs, Arc::new(RealCommands))
    }

    fn detail_worker() -> DetailWorker {
        let (paths, programs) = nowhere();
        DetailWorker::spawn(paths, programs, Arc::new(RealCommands))
    }

    fn gh_worker() -> GhWorker {
        let (paths, programs) = nowhere();
        GhWorker::spawn(paths, programs, Arc::new(RealCommands))
    }

    /// The sweeps' worker, pointed at a directory with no sweep scripts in it - so every request
    /// answers `sweep-epics failed` and the section is never drawn.
    fn history_worker() -> cerebro_tui::app::HistoryWorker {
        cerebro_tui::app::HistoryWorker::spawn(nowhere().0, std::sync::Arc::new(RealCommands))
    }

    /// The health reader's worker, pointed at a directory with no `fleet-health` in it - so
    /// every request fails and the Health section is never drawn.
    fn health_worker() -> cerebro_tui::app::HealthWorker {
        cerebro_tui::app::HealthWorker::spawn(nowhere().0, std::sync::Arc::new(RealCommands))
    }

    /// The write worker, pointed at a directory with no `bd` in it: every write fails, which is
    /// what these cases about the terminal and the event source want it to do.
    fn write_worker() -> WriteWorker {
        let (paths, programs) = nowhere();
        WriteWorker::spawn(paths, programs, Arc::new(RealCommands))
    }

    /// A write worker whose thread has already gone: `request_with` cannot deliver.
    fn dead_write_worker() -> WriteWorker {
        WriteWorker::stopped()
    }

    /// The health reader's worker with its thread already gone (cb-xhu.4.2).
    fn dead_health_worker() -> cerebro_tui::app::HealthWorker {
        cerebro_tui::app::HealthWorker::stopped()
    }

    fn sweep_worker() -> SweepWorker {
        let (paths, programs) = nowhere();
        SweepWorker::spawn(paths, programs, Arc::new(RealCommands))
    }

    /// cb-eguq: a view whose first try at the lease fails for a reason the next poll cures, and
    /// whose retry takes it, arms the roster's standby names exactly as a view that took it at
    /// once does. Before the fix the declaration was performed only on the startup answer, so the
    /// retry supervised an empty armed set until the navigator pressed `s`.
    #[test]
    fn a_view_that_takes_charge_on_a_retry_arms_the_roster_declaration() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = scratch(dir.path(), "exit 0");
        let roster = dir.path().join("roster");
        std::fs::write(
            &roster,
            "#!/bin/sh\ncase \"$1\" in --standby) echo Xavier ;; esac\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&roster, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut state = test_state();
        state.controller.identity = Some(dir.path().display().to_string());
        state.controller.record = Some(dir.path().join(".cerebro/state/supervisor.json"));
        // Somebody holds the endpoint and has written no record: the "held, but the record is
        // missing or malformed" lock error a restart can meet while the old view is going.
        let blocker = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        state.controller.endpoint = Some(blocker.local_addr().unwrap());
        let mut app = App::with_supervision(state.controller.apply());
        assert!(
            matches!(app.supervision, SupervisionMode::ReadOnly(ReadOnlyReason::LockError(_))),
            "the setup must actually fail the first try: {:?}",
            app.supervision
        );
        state.undeclared = Some(Vec::new());
        declare_if_in_charge(&mut app, &mut state, &paths, &RealCommands, Utc::now());
        assert!(app.armed.is_empty(), "a read-only view arms nothing");

        drop(blocker);
        let config = LoopConfig { paths: paths.clone(), ..test_config() };
        // The retry: any free port, asked for afresh each attempt (traps.md, a released port).
        let took = probe::wait_until(probe::POLL_BOUND, || {
            state.controller.endpoint = Some(probe::free_endpoint());
            reconcile_ownership(&mut app, &mut state, &config, Utc::now());
            app.supervision == SupervisionMode::Supervising
        });
        assert!(took, "the retry must actually take the lease");
        assert!(
            app.armed.contains("Xavier"),
            "the roster's standby name is armed once the view takes charge on a retry"
        );
    }

    /// cb-eguq, the other half: the declaration is performed ONCE, and a view that has seen
    /// somebody else hold the checkout forfeits it - its later take-over comes up with an empty
    /// armed set, as cb-op0 and cb-nc8 already say.
    #[test]
    fn the_declaration_is_performed_once_and_forfeited_to_another_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = scratch(dir.path(), "exit 0");
        let roster = dir.path().join("roster");
        std::fs::write(
            &roster,
            "#!/bin/sh\ncase \"$1\" in --standby) echo Xavier ;; esac\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&roster, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = LoopConfig { paths: paths.clone(), ..test_config() };
        let identity = dir.path().display().to_string();
        let record = dir.path().join(".cerebro/state/supervisor.json");
        let take = |state: &mut LoopState, app: &mut App| {
            probe::wait_until(probe::POLL_BOUND, || {
                state.controller.endpoint = Some(probe::free_endpoint());
                reconcile_ownership(app, state, &config, Utc::now());
                app.supervision == SupervisionMode::Supervising
            })
        };

        // Once: a view that declared and then lost the name some other way is not re-armed by
        // its next reconcile.
        let mut state = test_state();
        state.controller.identity = Some(identity.clone());
        state.controller.record = Some(record.clone());
        state.undeclared = Some(Vec::new());
        let mut app = App::with_supervision(SupervisionMode::ReadOnly(ReadOnlyReason::LockError(
            "not yet".to_string(),
        )));
        assert!(take(&mut state, &mut app), "the setup must actually take the lease");
        assert!(app.armed.contains("Xavier"), "the first take-over declares");
        app.armed.clear();
        reconcile_ownership(&mut app, &mut state, &config, Utc::now());
        assert!(app.armed.is_empty(), "the declaration is performed once per view");
        drop(state);

        // Forfeited: another view of this checkout holds the lease, then lets it go.
        let mut owner = None;
        assert!(
            probe::wait_until(probe::POLL_BOUND, || {
                owner = SupervisorLease::try_acquire(probe::free_endpoint(), &record, &identity).ok();
                owner.is_some()
            }),
            "the setup must actually have another owner"
        );
        let held = owner.as_ref().unwrap().endpoint().unwrap();
        let mut state = test_state();
        state.controller.identity = Some(identity.clone());
        state.controller.record = Some(record.clone());
        state.controller.endpoint = Some(held);
        state.undeclared = Some(Vec::new());
        let mut app = App::with_supervision(state.controller.apply());
        assert!(app.supervision.hands_over(), "the setup must see an honest owner");
        declare_if_in_charge(&mut app, &mut state, &paths, &RealCommands, Utc::now());
        drop(owner);
        assert!(take(&mut state, &mut app), "the retry must actually take the lease");
        assert!(
            app.armed.is_empty(),
            "a view that took over from another owner comes up with an empty armed set"
        );
    }

    /// A collision that resolved is not the parting line of an hour-long session.
    #[test]
    fn a_resolved_collision_does_not_become_the_parting_line() {
        let (paths, _) = nowhere();
        let mut controller = SupervisorController::new(paths.clone(), Arc::new(RealCommands));

        let dir = tempfile::tempdir().expect("tempdir");
        controller.identity = Some("/repos/x".to_string());
        controller.record = Some(dir.path().join("supervisor.json"));
        controller.note_diagnostic("supervision lease at 127.0.0.1:9: collided".to_string());

        // Whatever port is actually free: between a probe closing and the lease binding, anything
        // on the machine may take it, so a lost race here is setup noise and simply tries again.
        let held = probe::wait_until(probe::POLL_BOUND, || {
            controller.endpoint = Some(probe::free_endpoint());
            controller.apply() == SupervisionMode::Supervising
        });
        assert!(held && controller.lease.is_some(), "the setup must actually hold a lease");
        assert!(
            controller.diagnostic().is_none(),
            "a fault that resolved must not be printed on the way out"
        );
    }

    /// The documented degrade - a consumer with no lease machinery at all - notes NOTHING, so the
    /// new output channel is not loudest where nothing is wrong.
    #[test]
    fn a_consumer_with_no_lease_machinery_degrades_silently() {
        let (paths, _) = nowhere();
        let mut controller = SupervisorController::new(paths.clone(), Arc::new(RealCommands));
        assert!(
            controller.endpoint.is_none()
                && controller.identity.is_none()
                && controller.record.is_none(),
            "the setup must actually have no lease machinery"
        );

        let mode = controller.apply();
        match mode {
            SupervisionMode::ReadOnly(ReadOnlyReason::LockError(ref detail)) => {
                assert_eq!(detail, "cannot locate the supervision lease")
            }
            other => panic!("the degrade path has its own reason: {other:?}"),
        }
        assert!(
            controller.diagnostic().is_none(),
            "the degrade is not a fault and must print nothing on the way out"
        );
    }

    /// cb-pd0f: a lookup that timed out under load is a fault the exit line names, not the
    /// documented degrade - and it is asked again, so the view takes charge on a later tick
    /// instead of staying read-only for life.
    #[test]
    fn a_lookup_that_timed_out_once_supervises_on_a_later_tick() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().expect("tempdir");
        let scripts = dir.path().join("scripts");
        std::fs::create_dir_all(&scripts).expect("scripts");
        std::fs::write(scripts.join("fleet-supervisor"), "").expect("script");
        let paths = ReaderPaths {
            consumer_root: dir.path().to_path_buf(),
            shared_root: dir.path().to_path_buf(),
            scripts_dir: scripts,
        };
        let record = dir.path().join("supervisor.json");
        let timed_out = Arc::new(AtomicBool::new(false));
        let seen = timed_out.clone();
        let commands: Commands = Arc::new(cerebro_tui::readers::testing::FakeCommands::new(
            move |call| {
                let args: Vec<&str> = call.args.iter().map(String::as_str).collect();
                if !seen.swap(true, Ordering::SeqCst) {
                    return Err(ReadError::Timeout {
                        source: cerebro_tui::readers::Invocation::new(&call.program, &args),
                        seconds: 5,
                    });
                }
                Ok(match args[0] {
                    // A fresh address on every ask: a probe's port is not reserved (traps.md).
                    "--endpoint" => format!("{}\n", probe::free_endpoint()).into_bytes(),
                    "--identity" => b"/repos/x\n".to_vec(),
                    "--record" => format!("{}\n", record.display()).into_bytes(),
                    other => panic!("unexpected {other}"),
                })
            },
        ));
        let mut controller = SupervisorController::new(paths, commands);

        match controller.apply() {
            SupervisionMode::ReadOnly(ReadOnlyReason::LockError(_)) => {}
            other => panic!("a failed lookup cannot supervise: {other:?}"),
        }
        let diagnostic = controller.diagnostic().expect("a failed lookup is a named fault");
        assert!(diagnostic.contains("fleet-supervisor --endpoint"), "{diagnostic}");
        assert!(diagnostic.contains("did not answer within 5s"), "{diagnostic}");

        let held = probe::wait_until(probe::POLL_BOUND, || {
            if controller.apply() == SupervisionMode::Supervising {
                return true;
            }
            controller.endpoint = None; // a lost bind race asks again for a new address
            false
        });
        assert!(held && controller.lease.is_some(), "the later tick must take the lease");
        assert!(controller.diagnostic().is_none(), "a resolved lookup is not the parting line");
    }

    #[test]
    fn terminal_is_restored_after_draw_and_event_errors() {
        // 1. A draw that fails: the loop returns the error and the guard has still left the
        //    terminal.
        let events = Rc::new(RefCell::new(Vec::new()));
        {
            let mut guard = TerminalGuard::enter(Recorder {
                events: Rc::clone(&events),
                fail_on_leave: false,
            })
            .unwrap();
            let mut terminal = Terminal::new(FailingBackend).unwrap();
            let mut app = App::new();
            let workers = test_workers();
            let mut state = test_state();
            let config = test_config();
            let error = run(&mut terminal, &mut ScriptedEvents { poll_fails: false, read_fails: false }, &mut app, &workers, &mut state, &config, Utc::now)
            .unwrap_err();
            assert!(error.to_string().contains("the terminal went away"));
            drop(guard.leave());
        }
        assert_eq!(*events.borrow(), vec!["enter", "leave"], "left exactly once");

        // 2. An event source that fails: the same.
        let events = Rc::new(RefCell::new(Vec::new()));
        {
            let _guard = TerminalGuard::enter(Recorder {
                events: Rc::clone(&events),
                fail_on_leave: false,
            })
            .unwrap();
            let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
            let mut app = App::new();
            let workers = test_workers();
            let mut state = test_state();
            let config = test_config();
            let error = run(&mut terminal, &mut ScriptedEvents { poll_fails: true, read_fails: false }, &mut app, &workers, &mut state, &config, Utc::now)
            .unwrap_err();
            assert!(error.to_string().contains("poll failed"));
            // No explicit leave at all: the drop at the end of this block is the whole cleanup,
            // which is the point of the guard.
        }
        assert_eq!(*events.borrow(), vec!["enter", "leave"]);

        // 3. A read that fails after a successful poll.
        let events = Rc::new(RefCell::new(Vec::new()));
        {
            let _guard = TerminalGuard::enter(Recorder {
                events: Rc::clone(&events),
                fail_on_leave: false,
            })
            .unwrap();
            let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
            let mut app = App::new();
            let workers = test_workers();
            let mut state = test_state();
            let config = test_config();
            assert!(run(&mut terminal, &mut ScriptedEvents { poll_fails: false, read_fails: true }, &mut app, &workers, &mut state, &config, Utc::now)
            .is_err());
        }
        assert_eq!(*events.borrow(), vec!["enter", "leave"]);

        // 4. A panic unwinding through the guard restores the terminal too.
        let events = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&events);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = TerminalGuard::enter(Recorder {
                events: recorded,
                fail_on_leave: false,
            })
            .unwrap();
            panic!("something went wrong mid-frame");
        }));
        assert!(panicked.is_err());
        assert_eq!(*events.borrow(), vec!["enter", "leave"]);

        // 5. `q' exits cleanly, and the terminal is restored on the ordinary path as well.
        let events = Rc::new(RefCell::new(Vec::new()));
        {
            let mut guard = TerminalGuard::enter(Recorder {
                events: Rc::clone(&events),
                fail_on_leave: false,
            })
            .unwrap();
            let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
            let mut app = App::new();
            let workers = test_workers();
            let mut state = test_state();
            let config = test_config();
            run(&mut terminal, &mut ScriptedEvents { poll_fails: false, read_fails: false }, &mut app, &workers, &mut state, &config, Utc::now)
            .unwrap();
            assert!(app.quit, "q sets quit");
            guard.leave().unwrap();
        }
        assert_eq!(*events.borrow(), vec!["enter", "leave"], "leaving twice is refused");
    }

    /// A read asked for on the UI thread is answered from another one. `FakeCommands` rather than
    /// real executables (cb-x3u): the claim is about the WORKER. The bound is spent only on
    /// failure, and is generous so a loaded machine cannot spend it.
    #[test]
    fn the_worker_answers_off_the_ui_thread() {
        let read_on = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&read_on);
        let fake = cerebro_tui::readers::testing::FakeCommands::new(move |call| {
            seen.lock().unwrap().push(std::thread::current().id());
            if call.program.ends_with("roster") {
                Ok(b"Xavier\tplanner\tinteractive\n".to_vec())
            } else {
                Ok(Vec::new())
            }
        });
        let worker = FleetWorker::spawn(
            ReaderPaths {
                consumer_root: PathBuf::from("/consumer"),
                shared_root: PathBuf::from("/consumer"),
                scripts_dir: PathBuf::from("/consumer/scripts"),
            },
            Programs::default(),
            Arc::new(fake),
        );
        assert!(worker.poll().is_none(), "nothing was asked for yet");
        assert!(worker.request());

        let rows = probe::wait_for(Duration::from_secs(60), || worker.poll())
            .expect("the worker never answered")
            .expect("the fake answers both reads");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "Xavier");
        let ui = std::thread::current().id();
        assert!(read_on.lock().unwrap().iter().all(|id| *id != ui), "a read ran on the UI thread");
    }

    /// A `bd` that takes a whole second must not stop the screen from drawing or the keyboard
    /// from working for that second. The work read runs on its own thread, so the loop goes on
    /// handling every keystroke while it is still in flight.
    #[test]
    fn work_reader_never_blocks_terminal_events() {
        // Thirty seconds, not one: the window this test needs is "longer than the loop takes",
        // and the loop's duration is the machine's business. Since cb-x3u the slowness is the
        // FAKE's rather than a bash script's - this test is about the loop, and writing an
        // executable to make it wait was scaffolding that broke four separate times.
        let slow = cerebro_tui::readers::testing::FakeCommands::new(|_| {
            std::thread::sleep(Duration::from_secs(30));
            Ok(b"[]".to_vec())
        });

        let work = WorkWorker::spawn(
            ReaderPaths {
                consumer_root: PathBuf::from("/consumer"),
                shared_root: PathBuf::from("/consumer"),
                scripts_dir: PathBuf::from("/consumer/scripts"),
            },
            Programs::default(),
            Arc::new(slow),
        );

        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        let mut app = App::new();
        let mut events = QueuedEvents::new(vec![
            crossterm::event::KeyCode::Down,
            crossterm::event::KeyCode::PageDown,
            crossterm::event::KeyCode::Char('q'),
        ]);

        let workers = Workers { work, ..test_workers() };
        let mut state = test_state();
        let config = test_config();
        run(&mut terminal, &mut events, &mut app, &workers, &mut state, &config, Utc::now).unwrap();

        assert!(events.remaining() == 0, "every keystroke was read while bd was running");
        assert!(app.quit, "and the last of them still quit");
        // THE assertion, and why there is no stopwatch beside it. `refreshing` is true only while
        // the read has neither answered nor timed out, so a loop that waited for the reader
        // arrives here with it false — proved by mutation: making the loop block on the work read
        // fails this line, and the `PaneContent::Fresh` test tried first did NOT fail it, because
        // a blocked loop gets the reader's five-second timeout rather than the fixture's answer.
        //
        // The stopwatch this replaces read `elapsed < 500ms`, and a machine that can add five
        // seconds to a `fork` can add half a second to three keystrokes — it would have failed as
        // an accusation about production code, which is the same defect the rest of this change
        // removes, one crate over and ten times tighter. What is left has the FAKE's sleep as its
        // whole margin: nothing bounds a `FakeCommands`, so the worker sleeps all thirty seconds,
        // against the microseconds three queued keystrokes actually take. (Before cb-x3u the
        // margin was the reader's own five-second timeout, because the slowness was a real
        // child's.)
        assert!(
            app.work.refreshing,
            "the loop waited for the reader: the work read had finished by the time it exited"
        );
    }

    /// Fleet is focused on startup, so `Down` moves only Fleet's own offset. `Tab` toggles focus
    /// without touching either offset. `PageDown` then moves Work - now focused - by Work's own
    /// visible body height, never Fleet's and never the whole terminal: this is what proves
    /// `run` wires `App::focused_viewport` and each pane's own `clamp_scroll` into the loop,
    /// rather than a page size chosen once for the whole frame the way the single-document
    /// screen used to.
    #[test]
    fn keys_use_the_focused_pane_viewport() {
        use cerebro_tui::model::{AgentKind, Bead, FleetRow, RowState, WorkBuckets};

        let mut app = App::new();
        app.finish_refresh(
            Ok((0..30)
                .map(|i| FleetRow {
                    name: format!("A{i:02}"),
                    role: "producer".into(),
                    kind: AgentKind::Interactive,
                    state: RowState::Dead,
                    phase: None,
                    bead: None,
                    since: None,
                    phase_since: None,
                    turn_ended: None,
                    pid: None,
                    sessions: 0,
                    diagnostic: None,
                })
                .collect()),
            Utc::now(),
        );
        app.finish_work_refresh(
            Ok(WorkBuckets {
                unplanned: (1..=20)
                    .map(|n| Bead {
                        id: format!("cb-{n:03}"),
                        title: format!("item {n}"),
                        status: "open".into(),
                        issue_type: "feature".into(),
                        labels: vec![],
                        priority: Some(1),
                        updated_at: None,
                        assignee: None,
                        metadata: serde_json::Value::Null,
                        external_ref: None,
                    })
                    .collect(),
                ..WorkBuckets::default()
            }),
            Utc::now(),
        );

        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        let mut events = QueuedEvents::new(vec![
            crossterm::event::KeyCode::Down,
            crossterm::event::KeyCode::Tab,
            crossterm::event::KeyCode::PageDown,
            crossterm::event::KeyCode::Char('q'),
        ]);

        // The viewport PageDown moves Work by, from the same layout `run` clamps by. Since
        // cb-kcs.5.4 it moves the Work CURSOR that many selectable rows rather than the pane's
        // own offset, and the pane follows it - so a page bigger than this document's nine
        // selectable rows lands on the last of them.
        let area = Rect::new(0, 0, 100, 20);
        let expected_work_page = ui::metrics(&app, Utc::now(), area).work.viewport_lines;
        assert!(expected_work_page > 0, "the fixture must actually be scrollable, or this proves nothing");

        let workers = test_workers();
        let mut state = test_state();
        let config = test_config();
        run(&mut terminal, &mut events, &mut app, &workers, &mut state, &config, Utc::now).unwrap();

        assert!(app.quit, "q still quits once both panes have been exercised");
        assert_eq!(
            app.selected.as_deref(),
            Some("A01"),
            "Down moved the SELECTION in Fleet, which is focused by default"
        );
        assert_eq!(app.focus, cerebro_tui::app::PaneFocus::Work, "Tab moved focus to Work");
        assert_eq!(
            app.work_cursor_index(Utc::now()),
            Some(expected_work_page),
            "PageDown moved the Work cursor by Work's own viewport, from the first row"
        );
        assert!(app.work.scroll > 0, "and the pane scrolled to follow it");
    }

    /// A terminal that dips below the 40x12 floor draws the "too small" replacement screen, whose
    /// own metrics are all zero (`ui::too_small`) - and the loop must not clamp either pane's real
    /// offset against that borrowed zero, or a navigator who briefly shrank the terminal would find
    /// their scroll position silently reset the moment it came back, breaking the plan's promise
    /// that both offsets survive resizing.
    #[test]
    fn a_too_small_terminal_does_not_clamp_either_offset() {
        use cerebro_tui::model::{AgentKind, RowState};

        let mut app = App::new();
        app.finish_refresh(
            Ok((0..30)
                .map(|i| cerebro_tui::model::FleetRow {
                    name: format!("A{i:02}"),
                    role: "producer".into(),
                    kind: AgentKind::Interactive,
                    state: RowState::Dead,
                    phase: None,
                    bead: None,
                    since: None,
                    phase_since: None,
                    turn_ended: None,
                    pid: None,
                    sessions: 0,
                    diagnostic: None,
                })
                .collect()),
            Utc::now(),
        );
        app.fleet.scroll = 20;
        app.work.scroll = 5;
        app.session.scroll = 2;

        // Below the 40x12 floor: every draw this loop makes is the too-small replacement screen.
        let mut terminal = Terminal::new(TestBackend::new(30, 10)).unwrap();
        let mut events = QueuedEvents::new(vec![
            crossterm::event::KeyCode::Char('g'),
            crossterm::event::KeyCode::Char('q'),
        ]);
        let workers = test_workers();
        let mut state = test_state();
        let config = test_config();
        run(&mut terminal, &mut events, &mut app, &workers, &mut state, &config, Utc::now).unwrap();

        assert_eq!(app.fleet.scroll, 20, "a too-small frame must not silently reset Fleet's offset");
        assert_eq!(app.work.scroll, 5, "or Work's");
        assert_eq!(app.session.scroll, 2, "or the Session pane's");
    }

    /// The loop clamps all three offsets from the frame it has just drawn, not two of them.
    #[test]
    fn the_session_offset_is_clamped_like_the_other_two() {
        let mut app = App::with_supervision(cerebro_tui::supervisor::SupervisionMode::Supervising);
        app.finish_refresh(
            Ok(vec![cerebro_tui::model::FleetRow {
                name: "Storm".into(),
                role: "producer".into(),
                kind: cerebro_tui::model::AgentKind::Implementer,
                state: cerebro_tui::model::RowState::Idle,
                phase: None,
                bead: None,
                since: None,
                phase_since: None,
                turn_ended: None,
                pid: None,
                sessions: 0,
                diagnostic: None,
            }]),
            Utc::now(),
        );
        // Far past a four-line body: the clamp must pull it back to what that body reaches.
        app.session.scroll = 500;

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        let mut events = QueuedEvents::new(vec![crossterm::event::KeyCode::Char('q')]);
        let area = Rect::new(0, 0, 120, 30);
        let m = ui::metrics(&app, Utc::now(), area);
        let expected = m.session.content_lines.saturating_sub(m.session.viewport_lines);

        let workers = test_workers();
        let mut state = test_state();
        let config = test_config();
        run(&mut terminal, &mut events, &mut app, &workers, &mut state, &config, Utc::now).unwrap();

        assert_eq!(app.session.scroll, expected, "the session offset is pulled back like the others");
    }

    #[test]
    fn a_failed_leave_is_reported_rather_than_swallowed() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let mut guard = TerminalGuard::enter(Recorder {
            events: Rc::clone(&events),
            fail_on_leave: true,
        })
        .unwrap();
        assert!(guard.leave().is_err(), "a terminal that would not be restored says so");
        // And the drop that follows does not try again.
        drop(guard);
        assert_eq!(*events.borrow(), vec!["enter", "leave"]);
    }

    /// `leave` undoes four modes now that bracketed paste is one of them, and the rule that
    /// every step runs even after one fails lives in this fold. `Recorder` replaces
    /// `CrosstermTerminal` outright, so the crossterm calls themselves are not observable; the
    /// fold is, and it is what the fourth step changed.
    #[test]
    fn a_focused_live_session_never_receives_a_mouse_event() {
        let mut host = SessionHost::default();
        let mut app = hosting(&mut host);
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        let mut events = ReplayedEvents::stopping(vec![
            key(KeyCode::Char('x')),
            // Inside the Fleet pane, with the keyboard on the hosted child.
            Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: 5,
                row: 3,
                modifiers: crossterm::event::KeyModifiers::NONE,
            }),
        ]);
        let workers = test_workers();
        let mut state = LoopState { host, ..test_state() };
        let config = test_config();
        let _ = run(&mut terminal, &mut events, &mut app, &workers, &mut state, &config, Utc::now);

        assert_eq!(
            app.focus,
            cerebro_tui::app::PaneFocus::Fleet,
            "the view consumed the press rather than forwarding it"
        );
        let text = echoed(&mut state.host, &app, "x");
        assert!(text.contains('x'), "the plain char still reached the child: {text:?}");
        assert!(
            !text.contains("[<"),
            "no SGR mouse sequence reached the child: {text:?}"
        );
    }

    #[test]
    fn a_failed_undo_step_neither_hides_the_others_nor_the_first_error() {
        let err = |text: &str| Some(io::Error::other(text.to_string()));

        assert!(first_error([None, None, None, None, None]).is_ok());

        // The first failure is what is reported, whichever step it is - and a later failure
        // never shadows it.
        let reported = first_error([err("cursor"), err("mouse"), err("paste"), None, err("raw")])
            .expect_err("a failed undo is reported");
        assert_eq!(reported.to_string(), "cursor");

        // A failure in the FIRST step must not be the only thing this can report: the caller
        // ran every step regardless, and the fourth one's error still surfaces on its own.
        let reported = first_error([None, None, None, err("screen"), None])
            .expect_err("a failed undo is reported");
        assert_eq!(reported.to_string(), "screen");

        let reported =
            first_error([None, None, err("paste"), None, None]).expect_err("bracketed paste too");
        assert_eq!(reported.to_string(), "paste");

        // Mouse capture is the fifth step (cb-bch.2), and it is attempted like the others.
        let reported = first_error([None, err("mouse"), None, None, None])
            .expect_err("mouse capture too");
        assert_eq!(reported.to_string(), "mouse");
    }

    #[test]
    fn missing_launcher_variables_are_named_in_a_fixed_order() {
        let all = |name: &str| Some(format!("/consumer/{name}"));
        let paths = reader_paths(all).expect("a complete environment is accepted");
        assert_eq!(paths.consumer_root.to_string_lossy(), "/consumer/CEREBRO_CONSUMER_ROOT");
        assert_eq!(
            paths.shared_root.to_string_lossy(),
            "/consumer/CEREBRO_CONSUMER_SHARED_ROOT",
            "the readers use the SHARED root"
        );
        assert_eq!(paths.scripts_dir.to_string_lossy(), "/consumer/CEREBRO_SCRIPTS");

        // The first missing name is the one reported, in the launcher's own order.
        for (missing, expected) in [
            (vec!["CEREBRO_CONSUMER_ROOT"], "CEREBRO_CONSUMER_ROOT"),
            (vec!["CEREBRO_CONSUMER_SHARED_ROOT", "CEREBRO_SCRIPTS"], "CEREBRO_CONSUMER_SHARED_ROOT"),
            (vec!["CEREBRO_CONSUMER_MOUNT"], "CEREBRO_CONSUMER_MOUNT"),
            (vec!["CEREBRO_SCRIPTS"], "CEREBRO_SCRIPTS"),
        ] {
            let missing: Vec<String> = missing.into_iter().map(str::to_string).collect();
            let message = reader_paths(|name| {
                if missing.iter().any(|m| m == name) {
                    None
                } else {
                    Some("/consumer".to_string())
                }
            })
            .unwrap_err();
            assert_eq!(
                message,
                format!(
                    "cerebro-tui: {expected} is missing - start it with .cerebro/cerebro/scripts/cerebro-tui"
                )
            );
        }

        // An empty value is missing: an exported-but-empty root would send `roster' looking in
        // this process's own working directory.
        let message = reader_paths(|name| {
            Some(if name == "CEREBRO_SCRIPTS" { String::new() } else { "/consumer".into() })
        })
        .unwrap_err();
        assert!(message.contains("CEREBRO_SCRIPTS is missing"), "{message}");
    }

    // ---- cb-kcs.2.3: the lifecycle keys -------------------------------------------------

    /// A scratch checkout with a `launch` that is a shell script rather than the real launcher: a
    /// case that started an agent CLI would claim a bead. EXIT is what that script does.
    fn scratch(dir: &std::path::Path, launch_body: &str) -> ReaderPaths {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir.join(".cerebro/state")).unwrap();
        let launch = dir.join("launch");
        std::fs::write(&launch, format!("#!/bin/sh\n{launch_body}\n")).unwrap();
        let mut perms = std::fs::metadata(&launch).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&launch, perms).unwrap();
        ReaderPaths {
            consumer_root: dir.to_path_buf(),
            shared_root: dir.to_path_buf(),
            scripts_dir: dir.to_path_buf(),
        }
    }

    fn fleet_row(name: &str, kind: cerebro_tui::model::AgentKind, state: cerebro_tui::model::RowState) -> cerebro_tui::model::FleetRow {
        cerebro_tui::model::FleetRow {
            name: name.into(),
            role: "producer".into(),
            kind,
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

    /// An app with ROWS, the first selected, in the given supervision mode.
    fn lifecycle_app(
        mode: cerebro_tui::supervisor::SupervisionMode,
        rows: Vec<cerebro_tui::model::FleetRow>,
    ) -> App {
        let mut app = App::with_supervision(mode);
        let first = rows[0].name.clone();
        app.finish_refresh(Ok(rows), Utc::now());
        app.selected = Some(first);
        app
    }

    /// Send KEYS through `route_key`, which is the whole keystroke path this bead adds.
    ///
    /// Deliberately NOT through `run` for the cases that depend on the supervision mode. `run`
    /// polls the ownership worker before it reads a key, and this fixture's worker answers from a
    /// directory with no `fleet-supervisor` in it - so it replaces `Supervising` with a read-only
    /// lock error at a moment decided by how fast a thread ran, and a case asserting what `s` did
    /// while supervising would pass or fail on that race. `route_key` is the same code the loop
    /// calls, with the mode held still.
    fn drive(
        app: &mut App,
        host: &mut SessionHost,
        paths: &ReaderPaths,
        keys: Vec<crossterm::event::KeyEvent>,
    ) {
        let config = LoopConfig { paths: paths.clone(), ..test_config() };
        for key in keys {
            // The host is lent to the `LoopState` for the keystroke and handed straight back, so
            // a caller still asserts over its own (cb-agg).
            let mut state = LoopState { host: std::mem::take(host), ..test_state() };
            route_key(key, app, &mut state, &config, 10, Utc::now());
            *host = std::mem::take(&mut state.host);
        }
    }

    /// The same keys, through the whole loop - for the cases about quitting, which the supervision
    /// mode has no part in.
    fn drive_loop(
        app: &mut App,
        host: &mut SessionHost,
        paths: &ReaderPaths,
        keys: Vec<crossterm::event::KeyEvent>,
    ) {
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        let mut events = QueuedEvents::events(keys);
        // `Err` is the ordinary ending here: the source stops the loop when the keys are spent.
        let workers = test_workers();
        let mut state = LoopState { host: std::mem::take(host), ..test_state() };
        let config = LoopConfig { paths: paths.clone(), ..test_config() };
        let _ = run(&mut terminal, &mut events, app, &workers, &mut state, &config, Utc::now);
        *host = std::mem::take(&mut state.host);
    }


    /// `SessionHost::kill` signals the child and leaves it to be reaped by the next `sync`, so a
    /// killed pass becomes an ordinary retained transcript. Poll until that has happened.
    fn settle_gone(host: &mut SessionHost, name: &str) {
        let reaped = probe::wait_until(probe::POLL_BOUND, || {
            host.sync(Some(name), 24, 80, Utc::now());
            !host.is_live(name)
        });
        assert!(reaped, "{name} was signalled and never reaped");
    }

    // ---- cb-kcs.3: what the view does unattended ----------------------------------------

    /// A fleet row with a state file's `since` STOOD seconds ago.
    fn stood_row(
        name: &str,
        kind: cerebro_tui::model::AgentKind,
        state: cerebro_tui::model::RowState,
        stood: i64,
        now: DateTime<Utc>,
    ) -> cerebro_tui::model::FleetRow {
        cerebro_tui::model::FleetRow {
            since: Some(now - chrono::Duration::seconds(stood)),
            ..fleet_row(name, kind, state)
        }
    }

    /// A hosted session under NAME that stays up until something ends it, and a state file for
    /// it - the two things supervision acts on.
    fn hosted(host: &mut SessionHost, paths: &ReaderPaths, name: &str) {
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.arg("-c");
        command.arg("while :; do sleep 1; done");
        host.insert(
            name,
            cerebro_tui::session::Session::spawn_command(name, command, 24, 80)
                .expect("the session spawns"),
        );
        std::fs::write(cerebro_tui::lifecycle::state_file_path(paths, name), "{}")
            .expect("a state file");
    }

    fn supervising() -> cerebro_tui::supervisor::SupervisionMode {
        cerebro_tui::supervisor::SupervisionMode::Supervising
    }

    #[test]
    fn a_finished_pass_is_ended_after_the_grace_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        hosted(&mut host, &paths, "Cyclops");
        let flag = cerebro_tui::lifecycle::stop_flag_path(&paths, "Cyclops");

        let mut app = lifecycle_app(
            supervising(),
            vec![stood_row("Cyclops", cerebro_tui::model::AgentKind::Implementer,
                cerebro_tui::model::RowState::Waiting, 31, now)],
        );
        supervise(&mut app, &mut host, &mut cerebro_tui::triggers::StartLedger::default(), &mut test_logger(), &paths, &BTreeMap::new(), now, Instant::now());

        assert!(!host.supervisable("Cyclops"), "the session was ended");
        assert!(
            !cerebro_tui::lifecycle::state_file_path(&paths, "Cyclops").exists(),
            "a file naming an ended session names a pid that is gone"
        );
        assert!(!flag.exists(), "an end writes no flag");
        assert_eq!(app.notice.as_deref(), Some("Cyclops finished its pass and was ended."));
        settle_gone(&mut host, "Cyclops");
    }

    /// cb-0n1n: Sage's unanswered question ends its pass after an hour, and says why; any other
    /// interactive role asking for as long is left alone (cb-0q1).
    #[test]
    fn an_unanswered_qa_question_ends_the_pass_and_only_qa() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        hosted(&mut host, &paths, "Sage");
        hosted(&mut host, &paths, "Forge");
        let asking = |name: &str, role: &str| cerebro_tui::model::FleetRow {
            role: role.into(),
            ..stood_row(name, cerebro_tui::model::AgentKind::Interactive,
                cerebro_tui::model::RowState::Asking, 3_600, now)
        };
        let mut app = lifecycle_app(supervising(), vec![asking("Sage", "qa"), asking("Forge", "architect")]);
        supervise(&mut app, &mut host, &mut cerebro_tui::triggers::StartLedger::default(), &mut test_logger(), &paths, &BTreeMap::new(), now, Instant::now());

        assert!(!host.supervisable("Sage"), "Sage's pass was ended");
        assert!(host.supervisable("Forge"), "Forge's question waits until it is answered");
        assert_eq!(
            app.notice.as_deref(),
            Some("Sage's question went unanswered for 60m; its pass was ended.")
        );
        settle_gone(&mut host, "Sage");
        host.kill(&paths, "Forge");
        settle_gone(&mut host, "Forge");
    }

    #[test]
    fn a_stop_flag_reaches_the_fleet_row_without_a_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        cerebro_tui::lifecycle::write_stop_flag(&paths, "Cyclops").unwrap();

        // `f` returns `AppAction::None`, so nothing here asks for a fleet read: the set is filled
        // from the pre-frame block on the very next iteration.
        let mut app = lifecycle_app(
            supervising(),
            vec![
                stood_row("Cyclops", cerebro_tui::model::AgentKind::Implementer,
                    cerebro_tui::model::RowState::Working, 10, now),
                stood_row("Rogue", cerebro_tui::model::AgentKind::Implementer,
                    cerebro_tui::model::RowState::Working, 10, now),
            ],
        );
        refresh_flagged(&mut app, &paths);
        assert!(app.flagged.contains("Cyclops"), "the flagged name is carried to the renderer");
        assert!(!app.flagged.contains("Rogue"), "and only that one");

        // A read-only view draws the marker too: the flag is a fact about the fleet, true
        // whoever set it, and this view merely reads it.
        let mut read_only = lifecycle_app(
            cerebro_tui::supervisor::SupervisionMode::ReadOnly(
                cerebro_tui::supervisor::ReadOnlyReason::NotOwned,
            ),
            vec![stood_row("Cyclops", cerebro_tui::model::AgentKind::Implementer,
                cerebro_tui::model::RowState::Working, 10, now)],
        );
        refresh_flagged(&mut read_only, &paths);
        assert!(read_only.flagged.contains("Cyclops"), "a read-only view reads the flag too");
    }

    #[test]
    fn a_stop_flag_retires_at_once_and_clears_itself() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        hosted(&mut host, &paths, "Storm");
        let flag = cerebro_tui::lifecycle::stop_flag_path(&paths, "Storm");
        std::fs::write(&flag, "").unwrap();

        // Ten seconds old: nothing is in flight, so there is nothing for the grace to protect.
        let mut app = lifecycle_app(
            supervising(),
            vec![stood_row("Storm", cerebro_tui::model::AgentKind::Implementer,
                cerebro_tui::model::RowState::Waiting, 10, now)],
        );
        supervise(&mut app, &mut host, &mut cerebro_tui::triggers::StartLedger::default(), &mut test_logger(), &paths, &BTreeMap::new(), now, Instant::now());

        assert!(!host.supervisable("Storm"));
        assert!(!flag.exists(), "the next session under that name must not inherit the flag");
        assert_eq!(app.notice.as_deref(), Some("Storm was retired; its stop flag is cleared."));
        settle_gone(&mut host, "Storm");
    }

    #[test]
    fn a_session_this_view_does_not_host_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        let state = cerebro_tui::lifecycle::state_file_path(&paths, "Rogue");
        std::fs::write(&state, "{}").unwrap();

        let mut app = lifecycle_app(
            supervising(),
            vec![stood_row("Rogue", cerebro_tui::model::AgentKind::Implementer,
                cerebro_tui::model::RowState::Waiting, 5_000, now)],
        );
        supervise(&mut app, &mut host, &mut cerebro_tui::triggers::StartLedger::default(), &mut test_logger(), &paths, &BTreeMap::new(), now, Instant::now());

        assert!(state.exists(), "somebody else's session is theirs to end");
        assert_eq!(app.notice, None);
    }

    #[test]
    fn a_read_only_view_supervises_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        hosted(&mut host, &paths, "Cyclops");

        let mut app = lifecycle_app(
            cerebro_tui::supervisor::SupervisionMode::ReadOnly(
                cerebro_tui::supervisor::ReadOnlyReason::NotOwned,
            ),
            vec![stood_row("Cyclops", cerebro_tui::model::AgentKind::Implementer,
                cerebro_tui::model::RowState::Waiting, 5_000, now)],
        );
        supervise(&mut app, &mut host, &mut cerebro_tui::triggers::StartLedger::default(), &mut test_logger(), &paths, &BTreeMap::new(), now, Instant::now());

        assert!(host.supervisable("Cyclops"), "a read-only view ends nothing");
        assert!(cerebro_tui::lifecycle::state_file_path(&paths, "Cyclops").exists());
        assert_eq!(app.notice, None);
    }


    // --- the stuck arm's caller (cb-ykz.3) -----------------------------------------------------

    /// A row that is `working`, whose turn ended STOOD seconds ago, and whose state file last
    /// moved at SINCE / PHASE_SINCE.
    fn stuck_row_at(
        name: &str,
        kind: cerebro_tui::model::AgentKind,
        turn_ended_for: Option<i64>,
        since: DateTime<Utc>,
        phase_since: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> cerebro_tui::model::FleetRow {
        cerebro_tui::model::FleetRow {
            since: Some(since),
            phase_since: Some(phase_since),
            turn_ended: turn_ended_for.map(|ago| now - chrono::Duration::seconds(ago)),
            ..fleet_row(name, kind, cerebro_tui::model::RowState::Working)
        }
    }

    fn tick(
        app: &mut App,
        host: &mut SessionHost,
        paths: &ReaderPaths,
        logger: &mut Logger,
        now: DateTime<Utc>,
        at: Instant,
    ) {
        supervise(
            app,
            host,
            &mut cerebro_tui::triggers::StartLedger::default(),
            logger,
            paths,
            &BTreeMap::new(),
            now,
            at,
        );
    }

    /// The whole escalation, in the sequence `docs/ui/cb-ykz.3-supervision.html` §2 draws: one
    /// line typed, the un-stuck tick in between (the typed line is what un-stuck it), and the end
    /// when it goes stuck again with its state file unmoved.
    #[test]
    fn a_stuck_row_is_resumed_once_and_then_ended() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let since = now - chrono::Duration::seconds(9_000);
        let mut host = SessionHost::default();
        hosted_echo(&mut host, "Psylocke");
        let at = Instant::now();

        let mut app = lifecycle_app(
            supervising(),
            vec![stuck_row_at("Psylocke", AgentKind::Interactive, Some(1_800), since, since, now)],
        );
        tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);
        assert!(app.resumed.contains_key("Psylocke"), "the resume is remembered");
        assert_eq!(
            app.notice.as_deref(),
            Some("Psylocke's turn had ended; it was asked to carry on.")
        );
        host.flush_returns(at + cerebro_tui::session::RETURN_DELAY);
        assert!(saw_line(&mut host, "Psylocke", 24, 400, "record where you got to"));

        // The typed line cleared `turn_ended`, so the very next tick is an ordinary working row -
        // and the memory must SURVIVE it.
        app.finish_refresh(
            Ok(vec![stuck_row_at("Psylocke", AgentKind::Interactive, None, since, since, now)]),
            now,
        );
        app.notice = None;
        tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);
        assert!(app.resumed.contains_key("Psylocke"), "the memory survives the row being un-stuck");
        assert!(host.supervisable("Psylocke"), "nothing is ended while it is not stuck");

        // Stuck again, and the state file never moved: the line did not take.
        app.finish_refresh(
            Ok(vec![stuck_row_at("Psylocke", AgentKind::Interactive, Some(1_800), since, since, now)]),
            now,
        );
        tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);
        assert!(!host.supervisable("Psylocke"), "a resume that did not take ends the session");
        assert_eq!(
            app.notice.as_deref(),
            Some("Psylocke was stuck and did not answer; its session was ended.")
        );
        assert!(app.resumed.is_empty(), "the memory goes with the session");
        settle_gone(&mut host, "Psylocke");
    }

    /// The false-positive guard, and the reason the memory holds a timestamp rather than a flag:
    /// a role that woke, worked and stopped again is resumed a second time.
    #[test]
    fn a_row_that_moved_is_resumed_again_rather_than_ended() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let since = now - chrono::Duration::seconds(9_000);
        let mut host = SessionHost::default();
        hosted_echo(&mut host, "Moira");
        let at = Instant::now();

        let mut app = lifecycle_app(
            supervising(),
            vec![stuck_row_at("Moira", AgentKind::Interactive, Some(1_800), since, since, now)],
        );
        tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);
        assert!(app.resumed.contains_key("Moira"));

        // The un-stuck tick the typed line itself produces, then stuck again - but with the
        // state file moved, which is the whole difference from the test above.
        let moved = now - chrono::Duration::seconds(60);
        app.finish_refresh(
            Ok(vec![stuck_row_at("Moira", AgentKind::Interactive, None, moved, moved, now)]),
            now,
        );
        tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);
        app.finish_refresh(
            Ok(vec![stuck_row_at("Moira", AgentKind::Interactive, Some(1_800), moved, moved, now)]),
            now,
        );
        app.notice = None;
        tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);
        assert!(host.supervisable("Moira"), "a row that moved is not ended");
        assert_eq!(
            app.notice.as_deref(),
            Some("Moira's turn had ended; it was asked to carry on.")
        );
    }

    /// `since` moves only on a change of state or bead, so `phase_since` is watched too.
    #[test]
    fn a_phase_change_alone_clears_the_memory() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let since = now - chrono::Duration::seconds(9_000);
        let mut host = SessionHost::default();
        hosted_echo(&mut host, "Forge");
        let at = Instant::now();

        let mut app = lifecycle_app(
            supervising(),
            vec![stuck_row_at("Forge", AgentKind::Interactive, Some(1_800), since, since, now)],
        );
        tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);

        let phase_moved = now - chrono::Duration::seconds(30);
        app.finish_refresh(
            Ok(vec![stuck_row_at(
                "Forge",
                AgentKind::Interactive,
                Some(1_800),
                since,
                phase_moved,
                now,
            )]),
            now,
        );
        tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);
        assert!(host.supervisable("Forge"), "a phase change alone is work, and forgives the row");
    }

    /// Leaving `working` at all is evidence the agent did something.
    #[test]
    fn a_row_that_leaves_working_clears_the_memory() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let since = now - chrono::Duration::seconds(9_000);
        let mut host = SessionHost::default();
        hosted_echo(&mut host, "Cerebro");
        let at = Instant::now();

        let mut app = lifecycle_app(
            supervising(),
            vec![stuck_row_at("Cerebro", AgentKind::Interactive, Some(1_800), since, since, now)],
        );
        tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);
        assert!(app.resumed.contains_key("Cerebro"));

        // `idle` for an interactive role not in `idle_ends_pass` and under no flag: nothing
        // happens to the session, and the memory is dropped.
        app.finish_refresh(
            Ok(vec![stood_row("Cerebro", AgentKind::Interactive, RowState::Idle, 5, now)]),
            now,
        );
        tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);
        assert!(app.resumed.is_empty(), "leaving `working` drops the memory");

        app.finish_refresh(
            Ok(vec![stuck_row_at("Cerebro", AgentKind::Interactive, Some(1_800), since, since, now)]),
            now,
        );
        app.notice = None;
        tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);
        assert!(host.supervisable("Cerebro"), "it is resumed again rather than ended");
        assert_eq!(
            app.notice.as_deref(),
            Some("Cerebro's turn had ended; it was asked to carry on.")
        );
    }

    /// A missing timestamp is not evidence that nothing happened, the rule `stood: None` follows.
    #[test]
    fn a_row_with_no_since_is_never_stale() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        hosted_echo(&mut host, "Psylocke");
        let at = Instant::now();

        let no_since = cerebro_tui::model::FleetRow {
            since: None,
            phase_since: None,
            turn_ended: Some(now - chrono::Duration::seconds(1_800)),
            ..fleet_row("Psylocke", AgentKind::Interactive, RowState::Working)
        };
        let mut app = lifecycle_app(supervising(), vec![no_since.clone()]);
        tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);
        assert!(app.resumed.is_empty(), "nothing to compare against later is nothing recorded");

        // And it is NOT told again while the same stretch runs: nothing records it in `resumed`,
        // so without `resumed_this_stretch` this is a line typed every five seconds for ever - at
        // the row least able to answer one.
        for _ in 0..3 {
            app.finish_refresh(Ok(vec![no_since.clone()]), now);
            app.notice = None;
            tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);
            assert_eq!(app.notice, None, "one line per stuck stretch, not one per tick");
        }
        // The stretch ending is what makes it tellable again.
        app.finish_refresh(
            Ok(vec![cerebro_tui::model::FleetRow {
                since: None,
                phase_since: None,
                turn_ended: None,
                ..fleet_row("Psylocke", AgentKind::Interactive, RowState::Working)
            }]),
            now,
        );
        tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);
        app.finish_refresh(Ok(vec![no_since]), now);
        tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);
        assert!(host.supervisable("Psylocke"), "it is resumed again rather than ended");
        assert_eq!(
            app.notice.as_deref(),
            Some("Psylocke's turn had ended; it was asked to carry on.")
        );
    }

    /// It holds a claim, a worktree and possibly an open pull request; the navigator's `k` ends it,
    /// and `give_back` then releases what it held.
    #[test]
    fn a_stuck_implementer_is_resumed_and_never_ended() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let since = now - chrono::Duration::seconds(9_000);
        let mut host = SessionHost::default();
        hosted_echo(&mut host, "Storm");
        let at = Instant::now();

        let stuck =
            || vec![stuck_row_at("Storm", AgentKind::Implementer, Some(9_000), since, since, now)];
        let mut app = lifecycle_app(supervising(), stuck());
        tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);
        host.flush_returns(at + cerebro_tui::session::RETURN_DELAY);
        assert!(saw_line(&mut host, "Storm", 24, 400, "review sub-agent"));

        for _ in 0..2 {
            app.finish_refresh(Ok(stuck()), now);
            app.notice = None;
            tick(&mut app, &mut host, &paths, &mut test_logger(), now, at);
            assert!(host.supervisable("Storm"), "an implementer is never ended from here");
            assert_eq!(app.notice, None, "and it is not told twice either");
        }
    }


    /// One `resume` line per occurrence, carrying the five fields every supervision decision does.
    #[test]
    fn a_resume_is_logged_once() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let since = now - chrono::Duration::seconds(9_000);
        let mut host = SessionHost::default();
        hosted_echo(&mut host, "Psylocke");
        let at = Instant::now();
        let log_root = dir.path().join("logs");
        std::fs::create_dir_all(&log_root).unwrap();
        let mut logger = logging(&log_root);

        let mut app = lifecycle_app(
            supervising(),
            vec![stuck_row_at("Psylocke", AgentKind::Interactive, Some(1_800), since, since, now)],
        );
        tick(&mut app, &mut host, &paths, &mut logger, now, at);
        // The un-stuck tick writes nothing; the stale one writes an `end`, not a second `resume`.
        app.finish_refresh(
            Ok(vec![stuck_row_at("Psylocke", AgentKind::Interactive, None, since, since, now)]),
            now,
        );
        tick(&mut app, &mut host, &paths, &mut logger, now, at);
        app.finish_refresh(
            Ok(vec![stuck_row_at("Psylocke", AgentKind::Interactive, Some(1_800), since, since, now)]),
            now,
        );
        tick(&mut app, &mut host, &paths, &mut logger, now, at);

        let lines = log_lines(&log_root, "decisions");
        let resumes: Vec<&String> =
            lines.iter().filter(|line| line.contains("\"event\":\"resume\"")).collect();
        assert_eq!(resumes.len(), 1, "one line per occurrence, not one per tick: {lines:?}");
        for field in ["\"agent\":\"Psylocke\"", "\"role\":", "\"state\":\"working\"", "\"bead\":", "\"stop_flag\":"] {
            assert!(resumes[0].contains(field), "{field} missing from {}", resumes[0]);
        }
        settle_gone(&mut host, "Psylocke");
    }

    fn ch(c: char) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char(c),
            crossterm::event::KeyModifiers::NONE,
        )
    }

    use cerebro_tui::model::{AgentKind, RowState};
    use cerebro_tui::supervisor::SupervisionMode;

    #[test]
    fn s_starts_the_selected_agent_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = lifecycle_app(
            SupervisionMode::Supervising,
            vec![fleet_row("Rogue", AgentKind::Interactive, RowState::Dead)],
        );
        let mut host = SessionHost::default();
        drive(&mut app, &mut host, &paths, vec![ch('s')]);

        assert!(host.is_live("Rogue"), "the host holds a session for the selected agent");
        assert_eq!(app.notice.as_deref(), Some("Started Rogue."));
    }

    #[test]
    fn s_arms_the_name_it_starts() {
        // The elisp answers the same rule through `cerebro--launch`, which has always armed on
        // every start; `docs/ui/cb-op0-arming.html` §6 is the table both follow.
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = lifecycle_app(
            SupervisionMode::Supervising,
            vec![fleet_row("Rogue", AgentKind::Interactive, RowState::Dead)],
        );
        let mut host = SessionHost::default();
        drive(&mut app, &mut host, &paths, vec![ch('s')]);

        assert!(app.armed.contains("Rogue"), "a start arms the name, whoever asked for it");

        host.kill(&paths, "Rogue");
        settle_gone(&mut host, "Rogue");
        let rows = vec![fleet_row("Rogue", AgentKind::Interactive, RowState::Dead)];
        let rows = cerebro_tui::model::apply_standby(rows, &app.armed, &app.parked_names());
        assert_eq!(
            rows[0].state,
            RowState::Standby,
            "and the row says so once the pass is over"
        );
    }

    #[test]
    fn k_on_a_live_session_disarms_it_too() {
        // The elisp answers the same rule in
        // `cerebro-test/killing-a-live-interactive-session-disarms-it-too`;
        // `docs/ui/cb-op0-arming.html` §6 is the table both follow.
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = standby_app(
            supervising(),
            vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Working)],
            None,
            Utc::now(),
        );
        // `standby_app` does not select a row; every test that presses a key on it sets this by
        // hand.
        app.selected = Some("Cyclops".to_string());
        let mut host = SessionHost::default();
        host.insert("Cyclops", forever());

        drive(&mut app, &mut host, &paths, vec![ch('k')]);
        assert!(
            matches!(&app.confirm, Some(cerebro_tui::app::Prompt::Kill { name, .. }) if name == "Cyclops"),
            "{:?}",
            app.confirm
        );
        assert!(app.armed.contains("Cyclops"), "asking disarms nothing");

        drive(&mut app, &mut host, &paths, vec![ch('y')]);
        assert!(
            !app.armed.contains("Cyclops"),
            "k means stay gone at every state, not only on standby"
        );
        settle_gone(&mut host, "Cyclops");
    }

    #[test]
    fn s_on_an_implementer_with_a_stale_flag_clears_it_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        cerebro_tui::lifecycle::write_stop_flag(&paths, "Cyclops").unwrap();
        // A state file a previous session left behind: a start deletes it, because one that
        // outlives its session outlives its pid.
        std::fs::write(cerebro_tui::lifecycle::state_file_path(&paths, "Cyclops"), "{}").unwrap();

        let mut app = lifecycle_app(
            SupervisionMode::Supervising,
            vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Dead)],
        );
        let mut host = SessionHost::default();
        drive(&mut app, &mut host, &paths, vec![ch('s')]);

        assert!(!cerebro_tui::lifecycle::stop_flag_set(&paths, "Cyclops"));
        assert!(!cerebro_tui::lifecycle::state_file_path(&paths, "Cyclops").exists());
        assert_eq!(
            app.notice.as_deref(),
            Some("Started Cyclops, and cleared a stale stop flag.")
        );
    }

    /// What the web console asked through the control socket, as the loop answers it.
    fn ask_web(
        app: &mut App,
        host: &mut SessionHost,
        paths: &ReaderPaths,
        name: &str,
        action: cerebro_tui::control::Action,
    ) -> cerebro_tui::control::Reply {
        let config = LoopConfig { paths: paths.clone(), ..test_config() };
        let mut state = LoopState { host: std::mem::take(host), ..test_state() };
        let request = cerebro_tui::control::Request { name: name.to_string(), action };
        let (_, reply) = web_request(&request, app, &mut state, &config, Utc::now());
        *host = std::mem::take(&mut state.host);
        reply
    }

    #[test]
    fn a_kill_from_the_web_is_already_confirmed_and_leaves_the_views_keyboard_alone() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = standby_app(
            supervising(),
            vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Working)],
            None,
            Utc::now(),
        );
        let mut host = SessionHost::default();
        host.insert("Cyclops", forever());

        let reply = ask_web(&mut app, &mut host, &paths, "Cyclops", cerebro_tui::control::Action::Kill);

        assert_eq!(reply, cerebro_tui::control::Reply::done("Cyclops was killed."));
        assert_eq!(app.confirm, None, "nothing waits for a y in the view");
        assert!(!app.armed.contains("Cyclops"), "a kill disarms, as k does");
        settle_gone(&mut host, "Cyclops");
    }

    #[test]
    fn a_kill_from_the_web_on_a_standby_row_disarms_it() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = standby_app(
            supervising(),
            vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)],
            None,
            Utc::now(),
        );
        let mut host = SessionHost::default();

        let reply = ask_web(&mut app, &mut host, &paths, "Xavier", cerebro_tui::control::Action::Disarm);

        assert_eq!(reply, cerebro_tui::control::Reply::done("Xavier is disarmed; the view will not bring it back."));
        assert!(!app.armed.contains("Xavier"));
    }

    #[test]
    fn a_disarm_confirmed_on_a_row_that_has_since_started_kills_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = standby_app(
            supervising(),
            vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Working)],
            None,
            Utc::now(),
        );
        let mut host = SessionHost::default();
        host.insert("Cyclops", forever());

        let reply = ask_web(&mut app, &mut host, &paths, "Cyclops", cerebro_tui::control::Action::Disarm);

        assert!(!reply.done, "{reply:?}");
        assert!(host.is_live("Cyclops"), "the session it was not asked to kill runs on");
        assert!(app.armed.contains("Cyclops"));
        host.kill(&paths, "Cyclops");
        settle_gone(&mut host, "Cyclops");
    }

    #[test]
    fn finish_and_resume_from_the_web_say_which_way_rather_than_toggle() {
        use cerebro_tui::control::Action;
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = lifecycle_app(
            SupervisionMode::Supervising,
            vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Working)],
        );
        let mut host = SessionHost::default();
        host.insert("Cyclops", forever());

        for _ in 0..2 {
            let reply = ask_web(&mut app, &mut host, &paths, "Cyclops", Action::Finish);
            assert_eq!(reply.text, "Cyclops will finish after this pass.");
            assert!(cerebro_tui::lifecycle::stop_flag_set(&paths, "Cyclops"), "a second click keeps the flag");
        }
        for _ in 0..2 {
            let reply = ask_web(&mut app, &mut host, &paths, "Cyclops", Action::Resume);
            assert_eq!(reply.text, "Cyclops will keep going.");
            assert!(!cerebro_tui::lifecycle::stop_flag_set(&paths, "Cyclops"));
        }
        assert_eq!(app.notice, None, "the web hears it; the view's header is left alone");
    }

    #[test]
    fn the_web_starts_the_agent_it_names_not_the_one_the_view_has_selected() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = lifecycle_app(
            SupervisionMode::Supervising,
            vec![
                fleet_row("Cyclops", AgentKind::Implementer, RowState::Dead),
                fleet_row("Storm", AgentKind::Implementer, RowState::Dead),
            ],
        );
        app.selected = Some("Storm".to_string());
        let mut host = SessionHost::default();

        let reply = ask_web(&mut app, &mut host, &paths, "Cyclops", cerebro_tui::control::Action::Start);

        assert!(reply.done && reply.text.starts_with("Started Cyclops"), "{reply:?}");
        assert!(host.is_live("Cyclops") && !host.is_live("Storm"));
        assert_eq!(app.selected.as_deref(), Some("Storm"));
        host.kill(&paths, "Cyclops");
        settle_gone(&mut host, "Cyclops");
    }

    #[test]
    fn a_read_only_view_refuses_the_web_as_it_refuses_the_keys() {
        use cerebro_tui::control::Action;
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let read_only = SupervisionMode::ReadOnly(cerebro_tui::supervisor::ReadOnlyReason::OwnedBy);
        for action in [Action::Start, Action::Finish, Action::Resume, Action::Kill, Action::Disarm, Action::Stop] {
            let mut app = lifecycle_app(
                read_only.clone(),
                vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Dead)],
            );
            let mut host = SessionHost::default();
            let reply = ask_web(&mut app, &mut host, &paths, "Cyclops", action);
            assert_eq!(
                reply,
                cerebro_tui::control::Reply::refused("This view is read-only; it starts and stops nothing"),
                "for {action:?}"
            );
            assert_eq!(host.live_count(), 0);
            assert!(!cerebro_tui::lifecycle::stop_flag_set(&paths, "Cyclops"));
        }
    }

    #[test]
    fn the_web_cannot_name_an_agent_the_fleet_does_not_have() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = lifecycle_app(
            SupervisionMode::Supervising,
            vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Dead)],
        );
        let mut host = SessionHost::default();

        let reply = ask_web(&mut app, &mut host, &paths, "Nobody", cerebro_tui::control::Action::Start);

        assert!(!reply.done);
        assert_eq!(host.live_count(), 0);
    }

    #[test]
    fn f_is_a_toggle() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = lifecycle_app(
            SupervisionMode::Supervising,
            vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Working)],
        );
        let mut host = SessionHost::default();
        host.insert("Cyclops", forever());

        drive(&mut app, &mut host, &paths, vec![ch('f')]);
        assert!(cerebro_tui::lifecycle::stop_flag_set(&paths, "Cyclops"));
        assert_eq!(app.notice.as_deref(), Some("Cyclops will finish after this pass."));

        drive(&mut app, &mut host, &paths, vec![ch('f')]);
        assert!(!cerebro_tui::lifecycle::stop_flag_set(&paths, "Cyclops"));
        assert_eq!(app.notice.as_deref(), Some("Cyclops will keep going."));
    }

    #[test]
    fn k_asks_before_it_kills() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        cerebro_tui::lifecycle::write_stop_flag(&paths, "Cyclops").unwrap();
        std::fs::write(cerebro_tui::lifecycle::state_file_path(&paths, "Cyclops"), "{}").unwrap();

        let mut app = lifecycle_app(
            SupervisionMode::Supervising,
            vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Working)],
        );
        let mut host = SessionHost::default();
        host.insert("Cyclops", forever());

        // `k` alone asks, and kills nothing. `q` at the prompt cancels it rather than quitting,
        // so a second `q` is what ends the loop.
        drive(&mut app, &mut host, &paths, vec![ch('k')]);
        assert!(
            matches!(&app.confirm, Some(cerebro_tui::app::Prompt::Kill { name, .. }) if name == "Cyclops"),
            "{:?}",
            app.confirm
        );
        assert!(host.is_live("Cyclops"), "asking kills nothing");

        drive(&mut app, &mut host, &paths, vec![ch('y')]);
        assert_eq!(app.confirm, None);
        settle_gone(&mut host, "Cyclops");
        assert!(!host.is_live("Cyclops"), "y kills it");
        assert!(
            !cerebro_tui::lifecycle::state_file_path(&paths, "Cyclops").exists(),
            "and the state file goes with the session"
        );
        assert!(
            cerebro_tui::lifecycle::stop_flag_set(&paths, "Cyclops"),
            "the stop flag is left alone: k is not a retire"
        );
    }

    #[test]
    fn any_key_but_y_cancels_a_kill_silently() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = lifecycle_app(
            SupervisionMode::Supervising,
            vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Working)],
        );
        let mut host = SessionHost::default();
        host.insert("Cyclops", forever());

        drive(&mut app, &mut host, &paths, vec![ch('k'), ch('q')]);
        assert!(host.is_live("Cyclops"), "nothing was killed");
        assert_eq!(app.confirm, None, "the confirmation is gone");
        assert_eq!(app.notice, None, "a line for a non-event is not written (Q10)");
        assert!(!app.quit, "q at the prompt cancels the kill and does not also quit");
    }

    #[test]
    fn a_read_only_view_refuses_every_lifecycle_key() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let read_only = SupervisionMode::ReadOnly(
            cerebro_tui::supervisor::ReadOnlyReason::OwnedBy,
        );
        for key in ['s', 'f', 'k'] {
            let mut app = lifecycle_app(
                read_only.clone(),
                vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Dead)],
            );
            let mut host = SessionHost::default();
            drive(&mut app, &mut host, &paths, vec![ch(key)]);
            assert_eq!(host.live_count(), 0, "{key} started nothing");
            assert!(!cerebro_tui::lifecycle::stop_flag_set(&paths, "Cyclops"), "{key} wrote nothing");
            assert_eq!(
                app.notice.as_deref(),
                Some("This view is read-only; it starts and stops nothing"),
                "for {key}"
            );
        }
    }


    #[test]
    fn quitting_over_a_live_agent_is_refused_and_any_key_returns() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = lifecycle_app(
            SupervisionMode::Supervising,
            vec![
                fleet_row("Xavier", AgentKind::Interactive, RowState::Working),
                fleet_row("Cyclops", AgentKind::Implementer, RowState::Working),
            ],
        );
        let mut host = SessionHost::default();
        host.insert("Cyclops", forever());

        drive_loop(&mut app, &mut host, &paths, vec![ch('q')]);
        assert!(!app.quit, "a live agent stops the navigator leaving");
        assert_eq!(app.quit_refusal.as_deref(), Some(&["Cyclops".to_string()][..]));

        // Any key returns from the pane and does nothing else - `k` included, which must not kill.
        drive_loop(&mut app, &mut host, &paths, vec![ch('k')]);
        assert_eq!(app.quit_refusal, None);
        assert_eq!(app.confirm, None, "the dismissing key did not also act");
        assert!(host.is_live("Cyclops"));

        // With no session hosted, `q` exits exactly as it always has.
        let mut empty = SessionHost::default();
        drive_loop(&mut app, &mut empty, &paths, vec![ch('q')]);
        assert!(app.quit);
    }

    /// The one case the quit refusal exists for, and the one this bead first got wrong.
    ///
    /// `roster_order()` is empty until a fleet read has SUCCEEDED, so with a hosted child and a
    /// fleet reader that has never answered - the ordinary state of the first few seconds, and the
    /// permanent state of a broken `scripts/roster` - a refusal built from the roster alone would
    /// name nobody, read as "nothing is live", and let `q` through. `Session::Drop` would then kill
    /// the agents on the way out.
    #[test]
    fn a_quit_is_refused_even_before_the_fleet_has_been_read() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        // No `finish_refresh` at all: the fleet pane has never had a value.
        let mut app = App::with_supervision(SupervisionMode::Supervising);
        assert!(app.roster_order().is_empty(), "the fixture must have no roster, or this proves nothing");

        let mut host = SessionHost::default();
        host.insert("Cyclops", forever());
        drive_loop(&mut app, &mut host, &paths, vec![ch('q')]);

        assert!(!app.quit, "a hosted child the roster does not name still refuses the quit");
        assert_eq!(
            app.quit_refusal.as_deref(),
            Some(&["Cyclops".to_string()][..]),
            "and it is named, because a pane that named nobody would say nothing is live"
        );
    }

    #[test]
    fn ctrl_c_and_esc_are_refused_the_same_way() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let ctrl_c = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        let esc = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        );
        for key in [ctrl_c, esc] {
            let mut app = lifecycle_app(
                SupervisionMode::Supervising,
                vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Working)],
            );
            let mut host = SessionHost::default();
            host.insert("Cyclops", forever());
            drive_loop(&mut app, &mut host, &paths, vec![key]);
            assert!(!app.quit, "{key:?} is refused too");
            assert!(app.quit_refusal.is_some(), "{key:?}");
        }
    }

    /// A child that stays up for the length of a case. `/bin/sh` and nothing else: a case that
    /// started a real agent would claim a bead.
    fn forever() -> cerebro_tui::session::Session {
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.arg("-c");
        command.arg("while :; do sleep 1; done");
        command.env("TERM", "dumb");
        cerebro_tui::session::Session::spawn_command("child", command, 24, 80)
            .expect("the session spawns")
    }

    // ---- cb-kcs.4.1: what the view starts by itself --------------------------------------

    fn ux_row(name: &str, state: cerebro_tui::model::RowState) -> cerebro_tui::model::FleetRow {
        cerebro_tui::model::FleetRow {
            role: "ux".into(),
            ..fleet_row(name, cerebro_tui::model::AgentKind::Interactive, state)
        }
    }

    fn ux_roster(names: &[&str]) -> Vec<cerebro_tui::model::RosterEntry> {
        names
            .iter()
            .map(|name| cerebro_tui::model::RosterEntry {
                name: (*name).to_string(),
                role: "ux".to_string(),
                kind: cerebro_tui::model::AgentKind::Interactive,
            })
            .collect()
    }

    /// A board with one undesigned RANKED (P2) bead and nothing agreed: a short buffer with
    /// something to design, which is the UX role's second arm. It is a P2 rather than a P4 since
    /// cb-zgg: an unranked bead is Cerebro's to rank, and no longer counts as something to design.
    fn short_buffer() -> cerebro_tui::model::WorkBuckets {
        let mut buckets = cerebro_tui::model::partition_beads(vec![cerebro_tui::model::Bead {
            id: "cb-a".into(),
            title: "cb-a".into(),
            status: "open".into(),
            issue_type: "task".into(),
            labels: Vec::new(),
            priority: Some(2),
            updated_at: None,
            assignee: None,
            metadata: serde_json::Value::Null,
            external_ref: None,
        }]);
        // What `stage-candidates ux` lists for that board (cb-10d.2.2).
        buckets.candidates = [("ux".to_string(), vec![cerebro_tui::model::Candidate::new("cb-a", Some(2))])].into_iter().collect();
        buckets
    }

    /// Three agreed, unclaimed beads and one undesigned one to design: a buffer that satisfies a
    /// three-producer fleet at a multiple of 1 and is short at a multiple of 2 (cb-3in).
    fn buffer_of_three() -> cerebro_tui::model::WorkBuckets {
        let bead = |id: &str, labels: Vec<String>| cerebro_tui::model::Bead {
            id: id.into(),
            title: id.into(),
            status: "open".into(),
            issue_type: "task".into(),
            labels,
            priority: Some(2),
            updated_at: None,
            assignee: None,
            metadata: serde_json::Value::Null,
            external_ref: None,
        };
        let mut buckets = cerebro_tui::model::partition_beads(vec![
            bead("cb-p1", vec!["ux:agreed".to_string()]),
            bead("cb-p2", vec!["ux:agreed".to_string()]),
            bead("cb-p3", vec!["ux:agreed".to_string()]),
            bead("cb-u1", Vec::new()),
        ]);
        buckets.candidates = [("ux".to_string(), vec![cerebro_tui::model::Candidate::new("cb-u1", Some(2))])].into_iter().collect();
        // What `assignable-beads` would print for this board (cb-f43t.2): the UX buffer counts it.
        buckets.assignable = ["cb-p1", "cb-p2", "cb-p3"]
            .map(|id| cerebro_tui::model::Candidate::new(id, Some(2)))
            .to_vec();
        buckets
    }

    /// One UX agent and COUNT producers, so `TriggerFacts::implementers` is COUNT.
    fn ux_and_producers(count: usize) -> Vec<cerebro_tui::model::RosterEntry> {
        let mut roster = ux_roster(&["Xavier"]);
        for n in 0..count {
            roster.push(cerebro_tui::model::RosterEntry {
                name: format!("Builder{n}"),
                role: "producer".to_string(),
                kind: cerebro_tui::model::AgentKind::Implementer,
            });
        }
        roster
    }

    #[test]
    fn the_declared_multiple_reaches_the_ux_trigger() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let roster = ux_and_producers(3);

        // A multiple of 1 - today's rule - wants three, and three are planned.
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let mut app = standby_app(
            supervising(),
            vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)],
            Some(buffer_of_three()),
            now,
        );
        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &std::collections::BTreeMap::new(), 1, &std::collections::BTreeMap::new(), &roster, now);
        assert!(!host.is_live("Xavier"), "a satisfied buffer starts nobody");
        assert_eq!(
            app.standby_labels.get("Xavier").map(String::as_str),
            Some("→ agreed 3/3")
        );

        // A multiple of 2 wants six, so the same board is short.
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let mut app = standby_app(
            supervising(),
            vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)],
            Some(buffer_of_three()),
            now,
        );
        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &std::collections::BTreeMap::new(), 2, &std::collections::BTreeMap::new(), &roster, now);
        assert!(host.is_live("Xavier"), "a multiple of 2 makes the same buffer short");
        assert_eq!(app.notice.as_deref(), Some("Started Xavier — UX 3 of 6."));
        assert_eq!(
            app.standby_labels.get("Xavier").map(String::as_str),
            Some("→ agreed 3/6")
        );
        host.kill(&paths, "Xavier");
        settle_gone(&mut host, "Xavier");
    }

    /// An app on standby for NAMES, with the given work snapshot applied.
    fn standby_app(
        mode: cerebro_tui::supervisor::SupervisionMode,
        rows: Vec<cerebro_tui::model::FleetRow>,
        work: Option<cerebro_tui::model::WorkBuckets>,
        now: DateTime<Utc>,
    ) -> App {
        let mut app = App::with_supervision(mode);
        app.armed = rows.iter().map(|row| row.name.clone()).collect();
        app.finish_refresh(Ok(rows), now);
        if let Some(work) = work {
            app.finish_work_refresh(Ok(work), now);
        }
        app
    }

    /// A row whose role is one of the two staged planning roles (cb-lz5).
    fn staged_row(
        name: &str,
        role: &str,
        state: cerebro_tui::model::RowState,
    ) -> cerebro_tui::model::FleetRow {
        cerebro_tui::model::FleetRow {
            role: role.into(),
            ..fleet_row(name, cerebro_tui::model::AgentKind::Interactive, state)
        }
    }

    /// cb-m0c increment 3 — the whole path, from `host.end` to the drawn row.
    ///
    /// Between the pass ending and the child being reaped the state file is already gone, so the
    /// derivation has only a live process and answers `Up` with no bead. The row must still read
    /// its own last word.
    #[test]
    fn a_view_ending_a_pass_never_draws_it_as_up() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        hosted(&mut host, &paths, "Xavier");

        let mut app = App::with_supervision(supervising());
        app.armed.insert("Xavier".to_string());
        app.finish_refresh(
            Ok(vec![cerebro_tui::model::FleetRow {
                since: Some(now - chrono::Duration::seconds(31)),
                bead: Some("cb-m0c".into()),
                ..staged_row("Xavier", "ux", cerebro_tui::model::RowState::Waiting)
            }]),
            now,
        );

        supervise(
            &mut app,
            &mut host,
            &mut cerebro_tui::triggers::StartLedger::default(),
            &mut test_logger(),
            &paths,
            &BTreeMap::new(),
            now,
            Instant::now(),
        );
        app.set_closing(host.ending_names());
        assert!(
            app.closing.contains("Xavier"),
            "the ended session is closing until its child is reaped"
        );

        // The fleet read taken inside that window: a live process, no state file.
        app.finish_refresh(
            Ok(vec![staged_row("Xavier", "ux", cerebro_tui::model::RowState::Up)]),
            now,
        );
        let row = &app.fleet_rows()[0];
        assert_eq!(
            row.state,
            cerebro_tui::model::RowState::Waiting,
            "a closing row keeps its last word rather than flickering green"
        );
        assert_eq!(row.bead.as_deref(), Some("cb-m0c"), "with its bead still beside it");

        settle_gone(&mut host, "Xavier");
    }

    /// cb-m0c increment 1 — a design agent's row comes back to standby.
    ///
    /// Regression cover rather than a fix: `Supervision::End` deliberately does not disarm, so an
    /// armed name whose pass has ended reads `Standby` again on the next fleet read. The promise
    /// is what the bead is named after, and nothing pinned it.
    #[test]
    fn a_finished_ux_pass_leaves_the_row_on_standby() {
        for role in ["ux", "ux"] {
            let dir = tempfile::tempdir().unwrap();
            let paths = scratch(dir.path(), "sleep 5");
            let now = Utc::now();
            let mut host = SessionHost::default();
            hosted(&mut host, &paths, "Xavier");

            let log_root = tempfile::tempdir().unwrap();
            let decisions = log_root.path().join(".cerebro/state/decisions.jsonl");
            let mut logger = Logger::new(log_root.path());
            logger.set_enabled(true);

            let mut app = App::with_supervision(supervising());
            app.armed.insert("Xavier".to_string());
            app.finish_refresh(
                Ok(vec![cerebro_tui::model::FleetRow {
                    since: Some(now - chrono::Duration::seconds(31)),
                    bead: Some("cb-m0c".into()),
                    ..staged_row("Xavier", role, cerebro_tui::model::RowState::Waiting)
                }]),
                now,
            );

            supervise(
                &mut app,
                &mut host,
                &mut cerebro_tui::triggers::StartLedger::default(),
                &mut logger,
                &paths,
                &BTreeMap::new(),
                now,
                Instant::now(),
            );
            assert!(!host.supervisable("Xavier"), "{role}: the finished pass was ended");
            assert!(app.armed.contains("Xavier"), "{role}: ending a pass never disarms");

            // The next fleet read: no state file, no process.
            app.finish_refresh(
                Ok(vec![staged_row("Xavier", role, cerebro_tui::model::RowState::Dead)]),
                now,
            );
            assert_eq!(
                app.fleet_rows()[0].state,
                cerebro_tui::model::RowState::Standby,
                "{role}: an armed name that ended a pass is on standby again"
            );

            let written = std::fs::read_to_string(&decisions).unwrap_or_default();
            assert!(written.contains("\"end\""), "{role}: the end is recorded");
            assert!(!written.contains("\"disarm\""), "{role}: and no disarm beside it");

            settle_gone(&mut host, "Xavier");
        }
    }

    #[test]
    fn a_standby_ux_agent_whose_buffer_is_short_is_started() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let roster = ux_roster(&["Xavier"]);
        let mut app = standby_app(
            supervising(),
            vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)],
            Some(short_buffer()),
            now,
        );
        assert_eq!(app.fleet_rows()[0].state, cerebro_tui::model::RowState::Standby);

        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &std::collections::BTreeMap::new(), 1, &std::collections::BTreeMap::new(), &roster, now);

        assert!(host.is_live("Xavier"), "the standby planner was started");
        assert!(app.armed.contains("Xavier"), "and stays armed");
        assert_eq!(ledger.started_at("Xavier"), Some(now));
        assert!(ledger.fingerprint("Xavier").is_some(), "with what triggered it");
        assert_eq!(app.notice.as_deref(), Some("Started Xavier — UX 0 of 2."));
        assert_eq!(
            app.standby_labels.get("Xavier").map(String::as_str),
            Some("→ agreed 0/2")
        );
        host.kill(&paths, "Xavier");
        settle_gone(&mut host, "Xavier");
    }

    #[test]
    fn a_returned_ux_bead_starts_the_armed_ux_agent() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let previous = now - chrono::Duration::seconds(20);
        let ended = now - chrono::Duration::seconds(10);
        let mut host = SessionHost::default();
        let roster = vec![
            RosterEntry {
                name: "Xavier".into(),
                role: "ux".into(),
                kind: AgentKind::Interactive,
            },
            RosterEntry {
                name: "Cyclops".into(),
                role: "producer".into(),
                kind: AgentKind::Implementer,
            },
        ];
        let mut previous_bead = cerebro_tui::model::Bead {
            id: "cb-u1".into(),
            title: "returned UX work".into(),
            status: "open".into(),
            issue_type: "task".into(),
            labels: Vec::new(),
            priority: Some(2),
            updated_at: Some(previous),
            assignee: None,
            metadata: serde_json::Value::Null,
            external_ref: None,
        };
        let ux_queue = |updated_at| -> BTreeMap<String, Vec<cerebro_tui::model::Candidate>> {
            let row = cerebro_tui::model::Candidate { updated_at: Some(updated_at), ..cerebro_tui::model::Candidate::new("cb-u1", Some(2)) };
            [("ux".to_string(), vec![row])].into_iter().collect()
        };
        let mut previous_work =
            cerebro_tui::model::partition_beads(vec![previous_bead.clone()]);
        previous_work.candidates = ux_queue(previous);
        let previous_facts = TriggerFacts::derive(
            &previous_work,
            &roster,
            &std::collections::BTreeSet::new(),
            |_| false,
            triggers::GhAnswer::Unanswered,
            1,
        );
        let mut ledger = StartLedger::default();
        ledger.note_started(
            "Xavier",
            previous,
            triggers::fingerprint("ux", &previous_facts),
        );
        ledger.note_ended("Xavier", ended);

        previous_bead.updated_at = Some(now);
        let mut returned_work =
            cerebro_tui::model::partition_beads(vec![previous_bead]);
        returned_work.candidates = ux_queue(now);
        let mut app = standby_app(
            supervising(),
            vec![staged_row("Xavier", "ux", RowState::Dead)],
            Some(returned_work),
            now,
        );

        start_due(
            &mut app,
            &mut host,
            &mut ledger,
            &mut test_logger(),
            &paths,
            &BTreeMap::new(),
            1,
            &std::collections::BTreeMap::new(),
            &roster,
            now,
        );

        assert!(host.is_live("Xavier"), "the returned UX bead starts its agent");
        assert_eq!(
            app.notice.as_deref(),
            Some("Started Xavier — UX 0 of 2."),
            "the existing UX start notice is retained"
        );
        host.kill(&paths, "Xavier");
        settle_gone(&mut host, "Xavier");
    }

    /// cb-4yj4: a UX pass that ends with its bead untouched has the bead given back by the view,
    /// which unassigns it and so moves its `updated_at`. That revision is the view's own write,
    /// not a return from a later stage, and must not break the unchanged-work guard: the row is
    /// not started again on the same bead until something real changes.
    ///
    /// The wiring only: a `Returned` release reaches `app.returned`, `start_due` notes and settles
    /// it against `still_held`. Each branch is pinned where it is decided (cb-pkd4):
    /// `app::tests::only_a_returned_give_back_is_noted_as_returned`, `triggers::tests::give_back`
    /// and `lifecycle::tests::still_held_reads_the_holder_from_either_bucket`.
    #[test]
    fn the_views_own_give_back_does_not_restart_the_ux_agent_on_the_same_bead() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let found_at = now - chrono::Duration::seconds(60);
        let started = now - chrono::Duration::seconds(50);
        let ended = now - chrono::Duration::seconds(20);
        let given_back_at = now - chrono::Duration::seconds(10);
        let mut host = SessionHost::default();
        let roster = vec![
            RosterEntry { name: "Xavier".into(), role: "ux".into(), kind: AgentKind::Interactive },
            RosterEntry { name: "Cyclops".into(), role: "producer".into(), kind: AgentKind::Implementer },
        ];
        let ux_bead = |updated_at, assignee: Option<&str>| cerebro_tui::model::Bead {
            id: "cb-ux".into(),
            title: "undesigned work".into(),
            status: "open".into(),
            issue_type: "task".into(),
            labels: Vec::new(),
            priority: Some(2),
            updated_at: Some(updated_at),
            assignee: assignee.map(str::to_string),
            metadata: serde_json::Value::Null,
            external_ref: None,
        };
        let board = |bead: cerebro_tui::model::Bead, listed: bool| {
            let mut work = cerebro_tui::model::partition_beads(vec![bead]);
            // `stage-candidates ux` lists a bead nobody holds, and only that, with its revision.
            let row = work.unplanned.first().map(|bead| cerebro_tui::model::Candidate {
                updated_at: bead.updated_at,
                ..cerebro_tui::model::Candidate::new("cb-ux", Some(2))
            });
            work.candidates = [(
                "ux".to_string(),
                if listed {
                    row.into_iter().collect()
                } else {
                    Vec::new()
                },
            )]
            .into_iter()
            .collect();
            work
        };

        // The pass was started on the queue as it found it: cb-ux, unassigned.
        let found = TriggerFacts::derive(
            &board(ux_bead(found_at, None), true),
            &roster,
            &std::collections::BTreeSet::new(),
            |_| false,
            triggers::GhAnswer::Unanswered,
            1,
        );
        let mut ledger = StartLedger::default();
        ledger.note_started("Xavier", started, triggers::fingerprint("ux", &found));
        ledger.note_ended("Xavier", ended);

        // The pass ended still holding cb-ux, untouched: the view gives it back.
        let mut app = standby_app(
            supervising(),
            vec![staged_row("Xavier", "ux", RowState::Dead)],
            Some(board(ux_bead(started, Some("Xavier")), false)),
            ended,
        );
        give_back(&mut app, &host, &mut test_logger(), &paths, &roster, ended);
        let request = app.take_outbox().pop().expect("the ended pass's bead is given back");
        app.begin_write(&request, std::path::Path::new("bd"));
        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &BTreeMap::new(), 1, &BTreeMap::new(), &roster, ended);
        assert!(!host.is_live("Xavier"), "nothing to start while the give-back is in flight");

        app.finish_write(app::WriteAnswer::Release {
            name: "Xavier".into(),
            bead: "cb-ux".into(),
            cause: lifecycle::GiveBack::Ended,
            outcome: lifecycle::ReleaseOutcome::Returned { text: String::new() },
        });
        // A board read from before the give-back landed still shows cb-ux held: nothing is
        // settled against it.
        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &BTreeMap::new(), 1, &BTreeMap::new(), &roster, ended);
        assert!(!host.is_live("Xavier"), "the old board holds cb-ux still");
        // The board after the give-back: cb-ux is back, unassigned, at the give-back's revision.
        app.finish_work_refresh(Ok(board(ux_bead(given_back_at, None), true)), now);
        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &BTreeMap::new(), 1, &BTreeMap::new(), &roster, now);

        assert!(
            !host.is_live("Xavier"),
            "the view's own give-back is not a changed queue: {:?}",
            app.notice
        );

        // A return from a later stage moves the revision again, and that still starts it.
        app.finish_work_refresh(
            Ok(board(ux_bead(now + chrono::Duration::seconds(5), None), true)),
            now + chrono::Duration::seconds(6),
        );
        start_due(
            &mut app,
            &mut host,
            &mut ledger,
            &mut test_logger(),
            &paths,
            &BTreeMap::new(),
            1,
            &BTreeMap::new(),
            &roster,
            now + chrono::Duration::seconds(6),
        );
        assert!(host.is_live("Xavier"), "a real return still breaks the guard");
        host.kill(&paths, "Xavier");
        settle_gone(&mut host, "Xavier");
    }

    fn implementer_row(name: &str, state: cerebro_tui::model::RowState) -> cerebro_tui::model::FleetRow {
        cerebro_tui::model::FleetRow {
            role: "producer".into(),
            ..fleet_row(name, cerebro_tui::model::AgentKind::Implementer, state)
        }
    }

    fn implementer_roster(names: &[&str]) -> Vec<cerebro_tui::model::RosterEntry> {
        names
            .iter()
            .map(|name| cerebro_tui::model::RosterEntry {
                name: (*name).to_string(),
                role: "producer".to_string(),
                kind: cerebro_tui::model::AgentKind::Implementer,
            })
            .collect()
    }

    /// N planned, unclaimed beads and nothing else.
    /// N planned beads, every one of them also assignable - what `scripts/assignable-beads` would
    /// answer for them (cb-10d.1).
    fn planned_beads(n: usize) -> cerebro_tui::model::WorkBuckets {
        let mut buckets = planned_only(n);
        buckets.assignable =
            (0..n).map(|i| cerebro_tui::model::Candidate::new(format!("cb-p{i}"), Some(2))).collect();
        buckets
    }

    fn planned_only(n: usize) -> cerebro_tui::model::WorkBuckets {
        cerebro_tui::model::partition_beads(
            (0..n)
                .map(|i| cerebro_tui::model::Bead {
                    id: format!("cb-p{i}"),
                    title: format!("cb-p{i}"),
                    status: "open".into(),
                    issue_type: "task".into(),
                    labels: vec!["planned".to_string()],
                    priority: Some(2),
                    updated_at: None,
                    assignee: None,
                    metadata: serde_json::Value::Null,
                    external_ref: None,
                })
                .collect(),
        )
    }

    /// Spacing off, so what these tests measure is the pick and not the peer window.
    fn no_spacing() -> std::collections::BTreeMap<String, u64> {
        [("producer".to_string(), 0u64)].into_iter().collect()
    }

    fn builders_started(beads: usize) -> usize {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let names = ["Storm", "Rogue", "Gambit", "Bishop"];
        let roster = implementer_roster(&names);
        let mut app = standby_app(
            supervising(),
            names
                .iter()
                .map(|name| implementer_row(name, cerebro_tui::model::RowState::Dead))
                .collect(),
            Some(planned_beads(beads)),
            now,
        );

        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &no_spacing(), 1, &std::collections::BTreeMap::new(), &roster, now);

        let live: Vec<&str> = names.iter().copied().filter(|n| host.is_live(n)).collect();
        for name in &live {
            host.kill(&paths, name);
            settle_gone(&mut host, name);
        }
        live.len()
    }

    /// Two unplanned, ranked beads, both on the planner's candidate list: a short buffer with a
    /// bead for each of two planners.
    fn two_candidates() -> cerebro_tui::model::WorkBuckets {
        let mut buckets = cerebro_tui::model::partition_beads(
            ["cb-a", "cb-b"]
                .iter()
                .map(|id| cerebro_tui::model::Bead {
                    id: (*id).into(),
                    title: (*id).into(),
                    status: "open".into(),
                    issue_type: "task".into(),
                    labels: Vec::new(),
                    priority: Some(2),
                    updated_at: None,
                    assignee: None,
                    metadata: serde_json::Value::Null,
                    external_ref: None,
                })
                .collect(),
        );
        buckets.candidates = [("ux".to_string(), vec![cerebro_tui::model::Candidate::new("cb-a", Some(2)), cerebro_tui::model::Candidate::new("cb-b", Some(2))])].into_iter().collect();
        buckets
    }

    /// Start headroom is gone (cb-10d.2.2), and so is the field that named it: the line says
    /// which guard held a row, and headroom no longer holds one.
    #[test]
    fn the_evaluation_line_names_no_headroom() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let roster = ux_roster(&["Xavier", "Beast"]);
        let mut app = standby_app(
            supervising(),
            vec![
                ux_row("Xavier", cerebro_tui::model::RowState::Working),
                ux_row("Beast", cerebro_tui::model::RowState::Dead),
            ],
            Some(short_buffer()),
            now,
        );

        start_due(&mut app, &mut host, &mut ledger, &mut logger, &paths, &no_spacing(), 1, &std::collections::BTreeMap::new(), &roster, now);

        let lines = log_lines(dir.path(), "evaluations");
        assert!(!lines.is_empty(), "the tick evaluated something");
        for line in &lines {
            assert!(!line.contains("no_headroom"), "{line}");
        }
        host.kill(&paths, "Beast");
        settle_gone(&mut host, "Beast");
    }

    /// Two standby uxers and two candidates: each is handed its own bead in one tick,
    /// the second never offered the first's (cb-10d.2.2).
    #[test]
    fn two_ux_agents_are_given_two_different_beads() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let roster: Vec<RosterEntry> = ["Iceman", "Gambit"]
            .iter()
            .map(|name| RosterEntry {
                name: (*name).into(),
                role: "ux".into(),
                kind: AgentKind::Interactive,
            })
            .collect();
        let mut buckets = cerebro_tui::model::WorkBuckets::default();
        buckets.candidates = [(
            "ux".to_string(),
            vec![
                cerebro_tui::model::Candidate::new("cb-a", Some(2)),
                cerebro_tui::model::Candidate::new("cb-b", Some(2)),
            ],
        )]
        .into_iter()
        .collect();
        let mut app = standby_app(
            supervising(),
            vec![
                staged_row("Iceman", "ux", RowState::Dead),
                staged_row("Gambit", "ux", RowState::Dead),
            ],
            Some(buckets),
            now,
        );
        let spacing: BTreeMap<String, u64> = [("ux".to_string(), 0u64)].into_iter().collect();

        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &spacing, 1, &std::collections::BTreeMap::new(), &roster, now);

        assert!(host.is_live("Iceman") && host.is_live("Gambit"), "both were started");
        let handed: std::collections::BTreeSet<&str> = app.handed.values().map(String::as_str).collect();
        assert_eq!(handed, ["cb-a", "cb-b"].into_iter().collect(), "{:?}", app.handed);
        for name in ["Iceman", "Gambit"] {
            host.kill(&paths, name);
            settle_gone(&mut host, name);
        }
    }

    /// A planner whose only candidate is unranked has nothing to be given, so it is not started -
    /// and its line says the trigger had no reason (cb-10d.2.2).
    #[test]
    fn a_ux_agent_with_nothing_to_take_is_not_started() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let roster = ux_roster(&["Xavier"]);
        let mut buckets = short_buffer();
        buckets.candidates = [(
            "ux".to_string(),
            vec![cerebro_tui::model::Candidate::new("cb-a", Some(4))],
        )]
        .into_iter()
        .collect();
        let mut app = standby_app(
            supervising(),
            vec![ux_row("Xavier", RowState::Dead)],
            Some(buckets),
            now,
        );

        start_due(&mut app, &mut host, &mut ledger, &mut logger, &paths, &no_spacing(), 1, &std::collections::BTreeMap::new(), &roster, now);

        assert!(!host.is_live("Xavier"), "nothing to hand, nobody started");
        assert!(app.handed.is_empty());
        let lines = log_lines(dir.path(), "evaluations");
        let xavier = lines
            .iter()
            .find(|line| line.contains(r#""agent":"Xavier""#))
            .unwrap_or_else(|| panic!("no evaluation for Xavier: {lines:#?}"));
        assert!(xavier.contains(r#""reason":null"#), "{xavier}");
    }

    /// The same steady state through the loop: the one bead is already spoken for by a builder
    /// whose state file names it, so nothing starts (cb-10d.1).
    #[test]
    fn a_bead_already_spoken_for_starts_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let roster = implementer_roster(&["Storm", "Rogue"]);
        let mut app = standby_app(
            supervising(),
            vec![
                cerebro_tui::model::FleetRow {
                    bead: Some("cb-p0".into()),
                    ..implementer_row("Storm", cerebro_tui::model::RowState::Working)
                },
                implementer_row("Rogue", cerebro_tui::model::RowState::Dead),
            ],
            Some(planned_beads(1)),
            now,
        );

        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &no_spacing(), 1, &std::collections::BTreeMap::new(), &roster, now);

        assert!(!host.is_live("Rogue"), "the one bead is already spoken for");
    }

    #[test]
    fn four_standby_builders_and_one_bead_start_one() {
        assert_eq!(builders_started(1), 1);
    }

    #[test]
    fn four_standby_builders_and_four_beads_start_four() {
        assert_eq!(builders_started(4), 4);
    }

    // ---- cb-10d.1: the view hands implementers their bead ---------------------------------

    /// Poll FILE until it holds a line, for a launch script that writes its argv as it starts.
    fn args_of(file: &std::path::Path) -> String {
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Ok(text) = std::fs::read_to_string(file) {
                if text.ends_with('\n') {
                    return text.trim().to_string();
                }
            }
            assert!(Instant::now() < deadline, "{} was never written", file.display());
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn a_start_given_a_bead_passes_it_to_the_launcher() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), r#"echo "$@" > "$0.args"; sleep 5"#);
        let mut host = SessionHost::default();
        cerebro_tui::lifecycle::start(&mut host, &paths, "Rogue", false, Some("cb-x")).unwrap();
        assert_eq!(args_of(&dir.path().join("launch.args")), "Rogue --bead cb-x");
        host.kill(&paths, "Rogue");
        settle_gone(&mut host, "Rogue");
    }

    #[test]
    fn four_builders_are_given_four_different_beads() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), r#"echo "$@" > "$0-$1.args"; sleep 5"#);
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let names = ["Storm", "Rogue", "Gambit", "Bishop"];
        let roster = implementer_roster(&names);
        let mut app = standby_app(
            supervising(),
            names
                .iter()
                .map(|name| implementer_row(name, cerebro_tui::model::RowState::Dead))
                .collect(),
            Some(planned_beads(4)),
            now,
        );

        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &no_spacing(), 1, &std::collections::BTreeMap::new(), &roster, now);

        let distinct: std::collections::BTreeSet<&String> = app.handed.values().collect();
        assert_eq!(distinct.len(), 4, "{:?}", app.handed);
        for name in &names {
            let args = args_of(&dir.path().join(format!("launch-{name}.args")));
            assert_eq!(args, format!("{name} --bead {}", app.handed[*name]));
            host.kill(&paths, name);
            settle_gone(&mut host, name);
        }
    }

    #[test]
    fn a_bead_handed_this_tick_is_not_handed_again_next_tick() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let names = ["Storm", "Rogue"];
        let roster = implementer_roster(&names);
        let mut app = standby_app(
            supervising(),
            names
                .iter()
                .map(|name| implementer_row(name, cerebro_tui::model::RowState::Dead))
                .collect(),
            Some(planned_beads(1)),
            now,
        );

        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &no_spacing(), 1, &std::collections::BTreeMap::new(), &roster, now);
        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &no_spacing(), 1, &std::collections::BTreeMap::new(), &roster, now);

        let live: Vec<&str> = names.iter().copied().filter(|n| host.is_live(n)).collect();
        assert_eq!(live.len(), 1, "one bead, one builder: {live:?}");
        assert_eq!(app.handed.len(), 1, "{:?}", app.handed);
        for name in live {
            host.kill(&paths, name);
            settle_gone(&mut host, name);
        }
    }

    #[test]
    fn a_start_that_went_away_unreported_gives_its_bead_back() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "exit 0");
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let host = SessionHost::default();
        let roster = implementer_roster(&["Rogue"]);
        let mut app = standby_app(
            supervising(),
            vec![implementer_row("Rogue", cerebro_tui::model::RowState::Dead)],
            None,
            now,
        );
        app.handed.insert("Rogue".into(), "cb-x".into());

        give_back(&mut app, &host, &mut logger, &paths, &roster, now);

        assert!(app.handed.is_empty());
        let out = app.take_outbox();
        assert!(
            matches!(
                out.as_slice(),
                [cerebro_tui::app::WriteRequest::Release {
                    name,
                    bead,
                    cause: cerebro_tui::lifecycle::GiveBack::DidNotStart,
                }] if name == "Rogue" && bead == "cb-x"
            ),
            "{out:?}"
        );
        let line = one_line(dir.path(), "decisions", "give-back");
        assert!(line.contains(r#""agent":"Rogue","bead":"cb-x","cause":"did-not-start""#), "{line}");
    }

    /// Constraint 8's overlap, at the tick: a state file that names the bead is the agent's own
    /// word, which ends the view's record without a give-back and without touching the row.
    #[test]
    fn a_state_file_naming_a_bead_ends_the_handover_without_giving_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        hosted(&mut host, &paths, "Rogue");
        let roster = implementer_roster(&["Rogue"]);
        let mut app = standby_app(
            supervising(),
            vec![cerebro_tui::model::FleetRow {
                bead: Some("cb-x".into()),
                ..implementer_row("Rogue", cerebro_tui::model::RowState::Working)
            }],
            None,
            now,
        );
        app.handed.insert("Rogue".into(), "cb-x".into());

        give_back(&mut app, &host, &mut test_logger(), &paths, &roster, now);

        assert!(app.handed.is_empty());
        assert!(app.take_outbox().is_empty());
        assert_eq!(app.fleet_rows()[0].bead.as_deref(), Some("cb-x"));
        host.kill(&paths, "Rogue");
        settle_gone(&mut host, "Rogue");
    }

    #[test]
    fn an_orphaned_handover_is_given_back_after_its_grace() {
        for (age, expected) in [(61u64, true), (10, false)] {
            let dir = tempfile::tempdir().unwrap();
            let paths = scratch(dir.path(), "exit 0");
            let now = Utc::now();
            let host = SessionHost::default();
            let roster = implementer_roster(&["Rogue"]);
            let file = dir.path().join(".cerebro/state/Rogue.handover");
            std::fs::write(&file, "cb-x\n").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(age))
                .unwrap();
            let mut app = standby_app(
                supervising(),
                vec![implementer_row("Rogue", cerebro_tui::model::RowState::Dead)],
                None,
                now,
            );

            give_back(&mut app, &host, &mut test_logger(), &paths, &roster, now);

            let out = app.take_outbox();
            if expected {
                assert!(
                    matches!(
                        out.as_slice(),
                        [cerebro_tui::app::WriteRequest::Release {
                            cause: cerebro_tui::lifecycle::GiveBack::NeverStarted,
                            ..
                        }]
                    ),
                    "{out:?}"
                );
            } else {
                assert!(out.is_empty(), "a {age}s handover is still in its grace: {out:?}");
            }
        }
    }

    /// A board holding `cb-x` claimed by `Rogue` (cb-10d.4).
    fn claimed_by_rogue(ids: &[&str]) -> cerebro_tui::model::WorkBuckets {
        cerebro_tui::model::partition_beads(
            ids.iter()
                .map(|id| cerebro_tui::model::Bead {
                    id: (*id).into(),
                    title: (*id).into(),
                    status: "in_progress".into(),
                    issue_type: "task".into(),
                    labels: vec!["planned".into()],
                    priority: Some(2),
                    updated_at: None,
                    assignee: Some("Rogue".into()),
                    metadata: serde_json::Value::Null,
                    external_ref: None,
                })
                .collect(),
        )
    }

    fn ended_release_queued(out: &[cerebro_tui::app::WriteRequest], bead: &str) -> bool {
        matches!(
            out,
            [cerebro_tui::app::WriteRequest::Release {
                name,
                bead: queued,
                cause: cerebro_tui::lifecycle::GiveBack::Ended,
            }] if name == "Rogue" && queued == bead
        )
    }

    /// cb-10d.4: an implementer that is gone while its claim is still on the board has the claim
    /// taken back, once.
    #[test]
    fn a_gone_implementer_with_a_claim_is_asked_to_release_it() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "exit 0");
        let now = Utc::now();
        let roster = implementer_roster(&["Rogue"]);
        let mut app = standby_app(
            supervising(),
            vec![implementer_row("Rogue", RowState::Standby)],
            Some(claimed_by_rogue(&["cb-x"])),
            now,
        );
        give_back(&mut app, &SessionHost::default(), &mut test_logger(), &paths, &roster, now);
        let out = app.take_outbox();
        assert!(ended_release_queued(&out, "cb-x"), "{out:?}");
        give_back(&mut app, &SessionHost::default(), &mut test_logger(), &paths, &roster, now);
        assert!(app.take_outbox().is_empty(), "one take-back per name");
    }

    #[test]
    fn a_restarted_implementer_releases_its_old_claim() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "exit 0");
        let now = Utc::now();
        let roster = implementer_roster(&["Rogue"]);
        let row = cerebro_tui::model::FleetRow {
            bead: Some("cb-y".into()),
            ..implementer_row("Rogue", RowState::Working)
        };
        let mut app = standby_app(supervising(), vec![row], Some(claimed_by_rogue(&["cb-x"])), now);
        give_back(&mut app, &SessionHost::default(), &mut test_logger(), &paths, &roster, now);
        let out = app.take_outbox();
        assert!(ended_release_queued(&out, "cb-x"), "{out:?}");
    }

    #[test]
    fn a_kept_claim_is_not_asked_about_again() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "exit 0");
        let now = Utc::now();
        let roster = implementer_roster(&["Rogue"]);
        let mut app = standby_app(
            supervising(),
            vec![implementer_row("Rogue", RowState::Standby)],
            Some(claimed_by_rogue(&["cb-x"])),
            now,
        );
        app.kept.insert(("Rogue".into(), "cb-x".into()));
        give_back(&mut app, &SessionHost::default(), &mut test_logger(), &paths, &roster, now);
        assert!(app.take_outbox().is_empty(), "already judged");
        assert_eq!(app.kept.len(), 1);
        app.finish_work_refresh(Ok(claimed_by_rogue(&[])), now);
        give_back(&mut app, &SessionHost::default(), &mut test_logger(), &paths, &roster, now);
        assert!(app.kept.is_empty(), "pruned to what the board still shows");
    }

    #[test]
    fn a_read_only_view_takes_nothing_back() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "exit 0");
        let now = Utc::now();
        let roster = implementer_roster(&["Rogue"]);
        let mut app = standby_app(
            cerebro_tui::supervisor::SupervisionMode::ReadOnly(
                cerebro_tui::supervisor::ReadOnlyReason::OwnedBy,
            ),
            vec![implementer_row("Rogue", RowState::Standby)],
            Some(claimed_by_rogue(&["cb-x"])),
            now,
        );
        give_back(&mut app, &SessionHost::default(), &mut test_logger(), &paths, &roster, now);
        assert!(app.take_outbox().is_empty());
    }

    fn release_answer_for(outcome: lifecycle::ReleaseOutcome) -> app::WriteAnswer {
        app::WriteAnswer::Release {
            name: "Rogue".into(),
            bead: "cb-x".into(),
            cause: lifecycle::GiveBack::Ended,
            outcome,
        }
    }

    #[test]
    fn a_refused_release_is_red_once_and_retried_in_a_minute() {
        let dir = tempfile::tempdir().unwrap();
        let mut logger = logging(dir.path());
        let t0 = Utc::now();
        let mut app = App::with_supervision(supervising());
        app.queue_release("Rogue", "cb-x", lifecycle::GiveBack::Ended);
        app.take_outbox();
        let refused = release_answer_for(lifecycle::ReleaseOutcome::Failed {
            text: lifecycle::release_failure("Rogue", "cb-x"),
        });
        settle_release(&mut app, &mut logger, &refused, t0);
        assert_eq!(
            app.notice.as_deref(),
            Some("Could not take cb-x back from Rogue: the task list did not answer.")
        );
        assert_eq!(app.notice_tone, app::NoticeTone::Urgent);
        assert_eq!(app.releasing["Rogue"].failed_at, Some(t0));
        app.notice = None;
        settle_release(&mut app, &mut logger, &refused, t0 + chrono::Duration::seconds(60));
        assert_eq!(app.notice, None, "not again inside ten minutes");
    }

    /// Review finding 1: the script's `running` holds the name back for a minute, so a view whose
    /// liveness test disagrees with the script's does not ask on every tick.
    #[test]
    fn a_running_answer_is_not_asked_again_for_a_minute() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "exit 0");
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let roster = implementer_roster(&["Rogue"]);
        let mut app = standby_app(
            supervising(),
            vec![implementer_row("Rogue", RowState::Standby)],
            Some(claimed_by_rogue(&["cb-x"])),
            now,
        );
        give_back(&mut app, &SessionHost::default(), &mut logger, &paths, &roster, now);
        let request = app.take_outbox().pop().expect("a take-back");
        app.begin_write(&request, std::path::Path::new("bd"));
        let answer = release_answer_for(lifecycle::ReleaseOutcome::Running);
        settle_release(&mut app, &mut logger, &answer, now);
        app.finish_write(answer);
        give_back(&mut app, &SessionHost::default(), &mut logger, &paths, &roster, now + chrono::Duration::seconds(5));
        assert!(app.take_outbox().is_empty(), "not on the next tick");
        assert_eq!(app.notice, None, "and nothing is said");
        give_back(&mut app, &SessionHost::default(), &mut logger, &paths, &roster, now + chrono::Duration::seconds(61));
        assert_eq!(app.take_outbox().len(), 1, "asked again after a minute");
    }

    #[test]
    fn a_kept_release_writes_one_release_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let mut app = App::with_supervision(supervising());
        let kept = release_answer_for(lifecycle::ReleaseOutcome::Kept {
            reason: "its work is not on main".into(),
        });
        settle_release(&mut app, &mut logger, &kept, now);
        let line = one_line(dir.path(), "decisions", "release");
        assert!(line.contains(r#""outcome":"kept""#), "{line}");
        assert!(line.contains(r#""reason":"its work is not on main""#), "{line}");
        settle_release(&mut app, &mut logger, &release_answer_for(lifecycle::ReleaseOutcome::Closed), now);
        let closed: Vec<String> = log_lines(dir.path(), "decisions")
            .into_iter()
            .filter(|l| l.contains(r#""outcome":"closed""#))
            .collect();
        assert_eq!(closed.len(), 1, "{closed:?}");
        assert!(closed[0].contains(r#""reason":null"#), "{}", closed[0]);
        assert_eq!(app.notice, None, "neither is said");
    }

    #[test]
    fn a_ship_sweep_writes_a_ship_line_per_act_and_logs_each_failure() {
        let dir = tempfile::tempdir().unwrap();
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let mut app = App::with_supervision(supervising());
        app.begin_ship(Instant::now());
        let acts = vec![
            readers::ShipAct { outcome: "merged".into(), bead: Some("cb-a".into()), pr: Some(7), reason: None },
            readers::ShipAct {
                outcome: "failed".into(),
                bead: Some("cb-b".into()),
                pr: Some(8),
                reason: Some("merge refused: X".into()),
            },
        ];
        settle_ship(&mut app, &mut logger, Ok(acts), now);
        let lines = log_lines(dir.path(), "decisions");
        assert_eq!(lines.len(), 2, "one per act: {lines:?}");
        let line = &lines[0];
        assert!(line.contains(r#""event":"ship""#), "{line}");
        assert!(line.contains(r#""bead":"cb-a""#), "{line}");
        assert!(line.contains(r#""outcome":"merged""#), "{line}");
        assert!(line.contains(r#""pr":7"#), "{line}");
        let errors = log_lines(dir.path(), "errors");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains(r#""context":"ship""#), "{}", errors[0]);
        assert!(errors[0].contains("cb-b #8: merge refused: X"), "{}", errors[0]);
        assert!(app.ship_due(Instant::now() + app::SHIP_INTERVAL), "the slot is free again");
        assert_eq!(app.notice, None, "nothing is drawn");
    }

    #[test]
    fn a_tick_asks_for_the_ship_sweep_only_while_supervising() {
        let now = Instant::now();
        let mut app = App::with_supervision(supervising());
        dispatch(AppAction::None, &mut app, &test_workers(), &Utc::now);
        assert!(!app.ship_due(now + app::SHIP_INTERVAL), "one is in flight");

        let mut app = App::new();
        dispatch(AppAction::None, &mut app, &test_workers(), &Utc::now);
        app.set_supervision(supervising());
        assert!(app.ship_due(Instant::now()), "a read-only view asked for nothing");
    }

    #[test]
    fn a_ship_sweep_that_would_not_run_is_logged() {
        let dir = tempfile::tempdir().unwrap();
        let mut logger = logging(dir.path());
        let mut app = App::with_supervision(supervising());
        app.begin_ship(Instant::now());
        let error = readers::ReadError::Exit {
            source: "ship --sweep".into(),
            status: Some(1),
            stderr: "ship: the board could not be read".into(),
        };
        settle_ship(&mut app, &mut logger, Err(error), Utc::now());
        let errors = log_lines(dir.path(), "errors");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains(r#""context":"ship""#), "{}", errors[0]);
        assert!(app.ship_due(Instant::now() + app::SHIP_INTERVAL), "the slot is free again");
    }

    #[test]
    fn a_failed_tidy_is_red_with_its_cause() {
        let dir = tempfile::tempdir().unwrap();
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let mut app = App::with_supervision(supervising());
        let answer = |outcome| app::TidyAnswer { name: "Rogue".into(), bead: "cb-x".into(), outcome };
        settle_tidy(&mut app, &mut logger, &answer(lifecycle::TidyOutcome::Failed { cause: "exit status 2".into() }), now);
        assert_eq!(app.notice.as_deref(), Some("Could not remove Rogue's copy for cb-x: exit status 2"));
        assert_eq!(app.notice_tone, app::NoticeTone::Urgent);
        let errors = log_lines(dir.path(), "errors");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains(r#""context":"tidy""#), "{}", errors[0]);

        let mut app = App::with_supervision(supervising());
        settle_tidy(&mut app, &mut logger, &answer(lifecycle::TidyOutcome::Retry), now);
        assert_eq!(app.notice, None, "a retry is never drawn");
    }

    /// cb-10d.2.2: a planning session that is gone - killed, crashed, a closed window - while its
    /// bead is still assigned to it on the board has that bead given back, once, with the cause
    /// `ended`.
    #[test]
    fn a_planning_session_that_ended_holding_its_bead_is_released() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "exit 0");
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let host = SessionHost::default();
        let roster = vec![RosterEntry {
            name: "Iceman".into(),
            role: "ux".into(),
            kind: AgentKind::Interactive,
        }];
        let buckets = cerebro_tui::model::partition_beads(vec![cerebro_tui::model::Bead {
            id: "cb-x".into(),
            title: "cb-x".into(),
            status: "open".into(),
            issue_type: "task".into(),
            labels: vec!["ux:agreed".into()],
            priority: Some(2),
            updated_at: None,
            assignee: Some("Iceman".into()),
            metadata: serde_json::Value::Null,
            external_ref: None,
        }]);
        let mut app = standby_app(
            supervising(),
            vec![staged_row("Iceman", "ux", RowState::Dead)],
            Some(buckets),
            now,
        );

        give_back(&mut app, &host, &mut logger, &paths, &roster, now);
        let out = app.take_outbox();
        assert!(
            matches!(
                out.as_slice(),
                [cerebro_tui::app::WriteRequest::Release {
                    cause: cerebro_tui::lifecycle::GiveBack::Ended,
                    ..
                }]
            ),
            "{out:?}"
        );
        let line = one_line(dir.path(), "decisions", "give-back");
        assert!(line.contains(r#""cause":"ended""#), "{line}");

        // Again on the same tick: the release is still running, so nothing more is queued.
        give_back(&mut app, &host, &mut logger, &paths, &roster, now);
        assert!(app.take_outbox().is_empty(), "one give-back per name");
    }

    /// cb-10d.1's orphaned handover, for a planning role (cb-10d.2.2).
    #[test]
    fn an_orphaned_handover_of_a_planning_role_is_given_back() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "exit 0");
        let now = Utc::now();
        let host = SessionHost::default();
        let roster = vec![RosterEntry {
            name: "Iceman".into(),
            role: "ux".into(),
            kind: AgentKind::Interactive,
        }];
        let file = dir.path().join(".cerebro/state/Iceman.handover");
        std::fs::write(&file, "cb-x\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(120))
            .unwrap();
        let mut app = standby_app(
            supervising(),
            vec![staged_row("Iceman", "ux", RowState::Dead)],
            None,
            now,
        );

        give_back(&mut app, &host, &mut test_logger(), &paths, &roster, now);

        let out = app.take_outbox();
        assert!(
            matches!(
                out.as_slice(),
                [cerebro_tui::app::WriteRequest::Release {
                    cause: cerebro_tui::lifecycle::GiveBack::NeverStarted,
                    ..
                }]
            ),
            "{out:?}"
        );
    }

    #[test]
    fn k_on_a_starting_row_disarms_kills_and_gives_back() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = standby_app(
            supervising(),
            vec![implementer_row("Rogue", RowState::Dead)],
            None,
            Utc::now(),
        );
        app.handed.insert("Rogue".into(), "cb-x".into());
        app.reapply_standby();
        assert_eq!(app.fleet_rows()[0].state, RowState::Starting);
        app.selected = Some("Rogue".to_string());
        let mut host = SessionHost::default();
        host.insert("Rogue", forever());

        drive(&mut app, &mut host, &paths, vec![ch('k')]);
        assert!(
            matches!(&app.confirm, Some(cerebro_tui::app::Prompt::Stop { name, .. }) if name == "Rogue"),
            "{:?}",
            app.confirm
        );
        drive(&mut app, &mut host, &paths, vec![ch('y')]);

        assert!(!app.armed.contains("Rogue"), "the name is disarmed");
        assert!(app.handed.is_empty());
        let out = app.take_outbox();
        assert!(
            matches!(
                out.as_slice(),
                [cerebro_tui::app::WriteRequest::Release {
                    name,
                    bead,
                    cause: cerebro_tui::lifecycle::GiveBack::Stopped,
                }] if name == "Rogue" && bead == "cb-x"
            ),
            "{out:?}"
        );
        settle_gone(&mut host, "Rogue");
    }

    #[test]
    fn a_killed_unreported_session_keeps_its_claim() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = standby_app(
            supervising(),
            vec![implementer_row("Rogue", RowState::Up)],
            None,
            Utc::now(),
        );
        app.handed.insert("Rogue".into(), "cb-x".into());
        app.selected = Some("Rogue".to_string());
        let handover = cerebro_tui::lifecycle::handover_path(&paths, "Rogue");
        std::fs::write(&handover, "cb-x\n").unwrap();
        let mut host = SessionHost::default();
        host.insert("Rogue", forever());

        drive(&mut app, &mut host, &paths, vec![ch('k')]);
        assert!(
            matches!(&app.confirm, Some(cerebro_tui::app::Prompt::Kill { name, .. }) if name == "Rogue"),
            "{:?}",
            app.confirm
        );
        drive(&mut app, &mut host, &paths, vec![ch('y')]);

        assert!(app.handed.is_empty(), "the view's record goes with the session");
        assert!(app.take_outbox().is_empty(), "and the claim stays, as the prompt promised");
        assert!(!handover.exists(), "so no orphan path can give it back later");
        settle_gone(&mut host, "Rogue");
    }

    // ---- cb-10d.3: worktree tidies ---------------------------------------------------------------

    fn record_tree(paths: &ReaderPaths, bead: &str, owner: &str, age: u64) {
        let dir = lifecycle::worktree_records_dir(paths);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(bead), format!("{owner}\n")).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
        std::fs::File::options().write(true).open(dir.join(bead)).unwrap().set_modified(old).unwrap();
    }

    #[test]
    fn an_ended_pass_hands_its_tree_to_release_bead() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "exit 0");
        let now = Utc::now();
        record_tree(&paths, "cb-x", "Rogue", 120);
        let mut app = standby_app(supervising(), vec![implementer_row("Rogue", RowState::Standby)], None, now);
        tidy_worktrees(&mut app, &SessionHost::default(), &paths, now);
        assert_eq!(
            app.take_tidy_outbox(),
            vec![app::TidyRequest { name: "Rogue".into(), bead: "cb-x".into() }]
        );
        assert!(app.tidying.contains_key("cb-x"));
        tidy_worktrees(&mut app, &SessionHost::default(), &paths, now);
        assert!(app.take_tidy_outbox().is_empty(), "never twice");
    }

    #[test]
    fn a_session_still_on_its_bead_keeps_its_tree() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "exit 0");
        let now = Utc::now();
        record_tree(&paths, "cb-x", "Rogue", 120);
        let row = cerebro_tui::model::FleetRow {
            bead: Some("cb-x".into()),
            ..implementer_row("Rogue", RowState::Working)
        };
        let mut app = standby_app(supervising(), vec![row], None, now);
        tidy_worktrees(&mut app, &SessionHost::default(), &paths, now);
        assert!(app.take_tidy_outbox().is_empty());
    }

    #[test]
    fn a_name_restarted_on_another_bead_releases_its_old_tree() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "exit 0");
        let now = Utc::now();
        record_tree(&paths, "cb-x", "Rogue", 120);
        let mut app = standby_app(supervising(), vec![implementer_row("Rogue", RowState::Starting)], None, now);
        app.handed.insert("Rogue".into(), "cb-y".into());
        tidy_worktrees(&mut app, &SessionHost::default(), &paths, now);
        assert_eq!(app.take_tidy_outbox().len(), 1);
    }

    #[test]
    fn a_read_only_view_tidies_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "exit 0");
        let now = Utc::now();
        record_tree(&paths, "cb-x", "Rogue", 120);
        let mut app = App::with_supervision(SupervisionMode::ReadOnly(
            cerebro_tui::supervisor::ReadOnlyReason::OwnedBy,
        ));
        app.finish_refresh(Ok(vec![implementer_row("Rogue", RowState::Dead)]), now);
        tidy_worktrees(&mut app, &SessionHost::default(), &paths, now);
        assert!(app.take_tidy_outbox().is_empty());
    }

    #[test]
    fn a_tidy_answer_writes_one_tidy_line() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "exit 0");
        let now = Utc::now();
        let mut logger = Logger::new(&paths.shared_root);
        logger.set_enabled(true);
        let mut app = App::with_supervision(supervising());
        app.queue_tidy("Rogue", "cb-x");
        let kept = app::TidyAnswer {
            name: "Rogue".into(),
            bead: "cb-x".into(),
            outcome: lifecycle::TidyOutcome::Kept { reason: "it holds work that is not on main yet".into() },
        };
        settle_tidy(&mut app, &mut logger, &kept, now);
        let state = paths.shared_root.join(".cerebro/state");
        let lines: Vec<serde_json::Value> = std::fs::read_to_string(state.join("decisions.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .filter(|v: &serde_json::Value| v["event"] == "tidy")
            .collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["outcome"], "kept");
        assert_eq!(lines[0]["agent"], "Rogue");
        assert_eq!(lines[0]["reason"], "it holds work that is not on main yet");

        app.queue_tidy("Rogue", "cb-y");
        let failed = app::TidyAnswer {
            name: "Rogue".into(),
            bead: "cb-y".into(),
            outcome: lifecycle::TidyOutcome::Failed { cause: "exit status 2".into() },
        };
        settle_tidy(&mut app, &mut logger, &failed, now);
        let decisions = std::fs::read_to_string(state.join("decisions.jsonl")).unwrap_or_default();
        assert_eq!(decisions.lines().filter(|l| l.contains("\"tidy\"")).count(), 1, "a failure is no decision");
        let errors = std::fs::read_to_string(state.join("errors.jsonl")).unwrap_or_default();
        assert_eq!(errors.lines().filter(|l| l.contains("tidy")).count(), 1, "{errors}");
    }

    #[test]
    fn a_failed_give_back_is_retried_from_its_record_with_its_cause() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "exit 0");
        let now = Utc::now();
        let roster = implementer_roster(&["Rogue"]);
        let mut app = standby_app(supervising(), vec![implementer_row("Rogue", RowState::Dead)], None, now);
        // No handover file: the claim itself failed.
        app.queue_release("Rogue", "cb-x", cerebro_tui::lifecycle::GiveBack::Stopped);
        app.take_outbox();
        app.note_release_failed("Rogue", now);

        give_back(&mut app, &SessionHost::default(), &mut test_logger(), &paths, &roster, now + chrono::Duration::seconds(30));
        assert!(app.take_outbox().is_empty(), "not before a minute");

        give_back(&mut app, &SessionHost::default(), &mut test_logger(), &paths, &roster, now + chrono::Duration::seconds(61));
        let out = app.take_outbox();
        assert!(
            matches!(
                out.as_slice(),
                [cerebro_tui::app::WriteRequest::Release {
                    cause: cerebro_tui::lifecycle::GiveBack::Stopped,
                    ..
                }]
            ),
            "{out:?}"
        );
        assert_eq!(app.releasing["Rogue"].failed_at, None, "the retry is running");
    }

    #[test]
    fn a_read_only_view_gives_nothing_back() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "exit 0");
        let now = Utc::now();
        let mut app = App::with_supervision(SupervisionMode::ReadOnly(
            cerebro_tui::supervisor::ReadOnlyReason::OwnedBy,
        ));
        app.finish_refresh(Ok(vec![implementer_row("Rogue", RowState::Dead)]), now);
        app.handed.insert("Rogue".into(), "cb-x".into());
        std::fs::write(dir.path().join(".cerebro/state/Gambit.handover"), "cb-y\n").unwrap();

        give_back(
            &mut app,
            &SessionHost::default(),
            &mut test_logger(),
            &paths,
            &implementer_roster(&["Rogue", "Gambit"]),
            now + chrono::Duration::seconds(3600),
        );

        assert_eq!(app.handed.len(), 1);
        assert!(app.take_outbox().is_empty());
    }

    #[test]
    fn two_ux_agents_are_not_started_in_the_same_breath() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let roster = ux_roster(&["Xavier", "Beast"]);
        let mut app = standby_app(
            supervising(),
            vec![
                ux_row("Xavier", cerebro_tui::model::RowState::Dead),
                ux_row("Beast", cerebro_tui::model::RowState::Dead),
            ],
            Some(short_buffer()),
            now,
        );

        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &std::collections::BTreeMap::new(), 1, &std::collections::BTreeMap::new(), &roster, now);

        // The spacing is read INSIDE the loop, so the second planner already sees the first.
        assert!(host.is_live("Xavier"));
        assert!(!host.is_live("Beast"), "the second is held by role-start spacing");
        assert_eq!(ledger.started_at("Beast"), None);
        host.kill(&paths, "Xavier");
        settle_gone(&mut host, "Xavier");
    }

    #[test]
    fn a_flagged_standby_name_is_never_started() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let roster = ux_roster(&["Xavier"]);
        cerebro_tui::lifecycle::write_stop_flag(&paths, "Xavier").unwrap();
        let mut app = standby_app(
            supervising(),
            vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)],
            Some(short_buffer()),
            now,
        );

        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &std::collections::BTreeMap::new(), 1, &std::collections::BTreeMap::new(), &roster, now);

        assert!(!host.is_live("Xavier"), "a flagged name is never started, whatever its trigger");
        assert!(
            cerebro_tui::lifecycle::stop_flag_path(&paths, "Xavier").exists(),
            "and its flag is left alone"
        );
    }

    #[test]
    fn no_work_snapshot_starts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let roster = ux_roster(&["Xavier"]);
        let mut app = standby_app(
            supervising(),
            vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)],
            None,
            now,
        );

        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &std::collections::BTreeMap::new(), 1, &std::collections::BTreeMap::new(), &roster, now);

        assert!(!host.is_live("Xavier"), "no board, no starts");
    }


    /// A view that could not TAKE the lease keeps every promise it made (cb-nc8).
    ///
    /// One transient failure used to hand over for a single tick and empty the armed set for
    /// good, so every name became permanently ineligible and only `s` brought one back. Only
    /// `OwnedBy` — somebody else genuinely holding it — is a handover; a failure to find out is
    /// an outage.
    #[test]
    fn a_lock_error_leaves_the_armed_set_alone() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mode = cerebro_tui::supervisor::SupervisionMode::ReadOnly(
            cerebro_tui::supervisor::ReadOnlyReason::LockError("bind refused".into()),
        );
        let mut app = standby_app(
            mode,
            vec![
                ux_row("Xavier", cerebro_tui::model::RowState::Dead),
                ux_row("Beast", cerebro_tui::model::RowState::Dead),
            ],
            None,
            now,
        );

        supervise(&mut app, &mut host, &mut cerebro_tui::triggers::StartLedger::default(), &mut test_logger(), &paths, &BTreeMap::new(), now, Instant::now());
        assert!(app.armed.contains("Xavier") && app.armed.contains("Beast"),
                "an outage is not a handover: {:?}", app.armed);
        assert!(app.notice.is_none(), "nothing happened, so nothing is said");
    }



    /// A real handover still disarms, and says how many names it took (cb-nc8, Q3).
    ///
    /// And says it ONCE: a read-only view ticks every five seconds for hours, and a sentence
    /// rewritten on every one of them would paint over every other notice for ever.
    #[test]
    fn a_handover_says_how_many_names_it_disarmed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mode = cerebro_tui::supervisor::SupervisionMode::ReadOnly(
            cerebro_tui::supervisor::ReadOnlyReason::OwnedBy,
        );
        let mut app = standby_app(
            mode,
            vec![
                ux_row("Xavier", cerebro_tui::model::RowState::Dead),
                ux_row("Beast", cerebro_tui::model::RowState::Dead),
            ],
            None,
            now,
        );

        supervise(&mut app, &mut host, &mut cerebro_tui::triggers::StartLedger::default(), &mut test_logger(), &paths, &BTreeMap::new(), now, Instant::now());
        assert!(app.armed.is_empty());
        assert_eq!(
            app.notice.as_deref(),
            Some("Handing supervision over; 2 names disarmed.")
        );

        app.clear_notice();
        supervise(&mut app, &mut host, &mut cerebro_tui::triggers::StartLedger::default(), &mut test_logger(), &paths, &BTreeMap::new(), now, Instant::now());
        assert!(app.notice.is_none(), "an empty armed set says nothing");
    }

    #[test]
    fn a_kill_and_a_standby_disarm_each_write_a_disarm_line() {
        // A `drive` of its own, because the general one uses `test_state()`, whose logger points
        // at `/nonexistent` and writes nothing: a case that reads the file back must build its
        // own `LoopState`, exactly as `a_priority_change_is_written_to_the_decisions_log` does.
        fn press(
            app: &mut App,
            host: &mut SessionHost,
            paths: &ReaderPaths,
            keys: Vec<crossterm::event::KeyEvent>,
        ) {
            let config = LoopConfig { paths: paths.clone(), ..test_config() };
            for key in keys {
                let mut logger = Logger::new(&paths.shared_root);
                logger.set_enabled(true);
                let mut state =
                    LoopState { host: std::mem::take(host), logger, ..test_state() };
                route_key(key, app, &mut state, &config, 10, Utc::now());
                *host = std::mem::take(&mut state.host);
            }
        }

        fn disarm_lines(paths: &ReaderPaths) -> Vec<serde_json::Value> {
            let written =
                std::fs::read_to_string(paths.shared_root.join(".cerebro/state/decisions.jsonl"))
                    .unwrap_or_default();
            written
                .lines()
                .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
                .filter(|v| v["event"] == "disarm")
                .collect()
        }

        // `k` on a live session.
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = standby_app(
            supervising(),
            vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Working)],
            None,
            Utc::now(),
        );
        app.selected = Some("Cyclops".to_string());
        let mut host = SessionHost::default();
        host.insert("Cyclops", forever());
        press(&mut app, &mut host, &paths, vec![ch('k'), ch('y')]);

        assert!(!app.armed.contains("Cyclops"), "the name left the armed set");
        let lines = disarm_lines(&paths);
        assert_eq!(lines.len(), 1, "one line for one disarm: {lines:?}");
        assert_eq!(lines[0]["agent"], "Cyclops");
        assert_eq!(lines[0]["role"], "producer");
        assert_eq!(lines[0]["by"], "kill");

        // The standby disarm beside it.
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = standby_app(
            supervising(),
            vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)],
            None,
            Utc::now(),
        );
        app.selected = Some("Xavier".to_string());
        let mut host = SessionHost::default();
        press(&mut app, &mut host, &paths, vec![ch('k'), ch('y')]);

        assert!(!app.armed.contains("Xavier"), "the name left the armed set");
        let lines = disarm_lines(&paths);
        assert_eq!(lines.len(), 1, "one line for one disarm: {lines:?}");
        assert_eq!(lines[0]["agent"], "Xavier");
        assert_eq!(lines[0]["role"], "ux");
        assert_eq!(lines[0]["by"], "standby");
    }

    #[test]
    fn a_name_that_was_never_armed_writes_no_disarm_line() {
        // A false positive in the file being read to answer "why did this row stop" is worse
        // than the silence cb-yv9 is ending: `k` on a session started outside this view, or a
        // second `k` on the same row, did not disarm anything.
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut app = standby_app(
            supervising(),
            vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Working)],
            None,
            Utc::now(),
        );
        app.selected = Some("Cyclops".to_string());
        app.armed.remove("Cyclops");
        let mut host = SessionHost::default();
        host.insert("Cyclops", forever());

        let config = LoopConfig { paths: paths.clone(), ..test_config() };
        for key in [ch('k'), ch('y')] {
            let mut logger = Logger::new(&paths.shared_root);
            logger.set_enabled(true);
            let mut state = LoopState { host: std::mem::take(&mut host), logger, ..test_state() };
            route_key(key, &mut app, &mut state, &config, 10, Utc::now());
            host = std::mem::take(&mut state.host);
        }

        let written =
            std::fs::read_to_string(paths.shared_root.join(".cerebro/state/decisions.jsonl"))
                .unwrap_or_default();
        assert!(
            !written.contains(r#""event":"disarm""#),
            "nothing left the armed set, so nothing says it did: {written}"
        );
    }

    #[test]
    fn a_confirmed_disarm_greys_the_row_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut host = SessionHost::default();
        let mut app = standby_app(
            supervising(),
            vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)],
            None,
            Utc::now(),
        );
        app.selected = Some("Xavier".to_string());

        drive(&mut app, &mut host, &paths, vec![ch('k')]);
        assert!(
            matches!(&app.confirm, Some(cerebro_tui::app::Prompt::Disarm { name, .. }) if name == "Xavier")
        );
        drive(&mut app, &mut host, &paths, vec![ch('y')]);

        assert!(!app.armed.contains("Xavier"), "the name left the armed set");
        assert_eq!(
            app.notice.as_deref(),
            Some("Xavier is disarmed; the view will not bring it back.")
        );
        // And the row greys on the refresh the key asked for: `apply_standby` has nothing left to
        // restate it from.
        app.finish_refresh(
            Ok(vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)]),
            Utc::now(),
        );
        assert_eq!(app.fleet_rows()[0].state, cerebro_tui::model::RowState::Dead);
    }

    #[test]
    fn k_straight_after_s_on_a_standby_row_kills_the_session_it_started() {
        // cb-o274: `s` returns a RefreshFleet that reads before `scripts/launch` has exec'd the
        // agent, so the row still reads standby while this view already hosts the session. `k`
        // then asked the disarm question, and `y` disarmed the name and left the session running.
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let architect = || cerebro_tui::model::FleetRow {
            role: "architect".into(),
            ..fleet_row("Forge", AgentKind::Interactive, RowState::Dead)
        };
        let mut app = standby_app(supervising(), vec![architect()], None, Utc::now());
        app.selected = Some("Forge".to_string());
        assert_eq!(app.fleet_rows()[0].state, RowState::Standby);
        let mut host = SessionHost::default();

        drive(&mut app, &mut host, &paths, vec![ch('s')]);
        assert!(host.is_live("Forge"), "s started the session");
        // The fleet read the start asked for, too early to see the agent process.
        app.finish_refresh(Ok(vec![architect()]), Utc::now());
        assert_eq!(app.fleet_rows()[0].state, RowState::Standby, "the row still reads standby");

        drive(&mut app, &mut host, &paths, vec![ch('k')]);
        assert!(
            matches!(&app.confirm, Some(cerebro_tui::app::Prompt::Kill { name, .. }) if name == "Forge"),
            "a name this view hosts is asked the kill question: {:?}",
            app.confirm
        );
        drive(&mut app, &mut host, &paths, vec![ch('y')]);

        assert!(!app.armed.contains("Forge"), "the kill disarms the name");
        settle_gone(&mut host, "Forge");
        assert!(!host.is_live("Forge"), "and no live session is left in the pane");
    }

    #[test]
    fn a_cancelled_disarm_leaves_the_name_armed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut host = SessionHost::default();
        let mut app = standby_app(
            supervising(),
            vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)],
            None,
            Utc::now(),
        );
        app.selected = Some("Xavier".to_string());

        drive(&mut app, &mut host, &paths, vec![ch('k'), ch('n')]);
        assert!(app.confirm.is_none(), "anything but y cancels");
        assert!(app.armed.contains("Xavier"));
        assert_eq!(app.notice, None);
    }

    #[test]
    fn retiring_a_standby_implementer_disarms_it() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        cerebro_tui::lifecycle::write_stop_flag(&paths, "Cyclops").unwrap();
        let mut app = standby_app(
            supervising(),
            vec![fleet_row("Cyclops", cerebro_tui::model::AgentKind::Implementer,
                cerebro_tui::model::RowState::Dead)],
            None,
            now,
        );

        supervise(&mut app, &mut host, &mut cerebro_tui::triggers::StartLedger::default(), &mut test_logger(), &paths, &BTreeMap::new(), now, Instant::now());

        assert!(!app.armed.contains("Cyclops"), "a retire disarms");
        assert!(!cerebro_tui::lifecycle::stop_flag_path(&paths, "Cyclops").exists());
    }

    #[test]
    fn a_start_that_could_not_spawn_parks_the_row_rather_than_retrying_for_ever() {
        let dir = tempfile::tempdir().unwrap();
        // No `launch` in this scratch checkout at all: `lifecycle::start` returns Err, which is
        // the one refusal path that never becomes a process and so has no exit status to read.
        std::fs::create_dir_all(dir.path().join(".cerebro/state")).unwrap();
        let paths = ReaderPaths {
            consumer_root: dir.path().to_path_buf(),
            shared_root: dir.path().to_path_buf(),
            scripts_dir: dir.path().to_path_buf(),
        };
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let roster = ux_roster(&["Xavier"]);
        let mut app = standby_app(
            supervising(),
            vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)],
            Some(short_buffer()),
            now,
        );

        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &BTreeMap::new(), 1, &std::collections::BTreeMap::new(), &roster, now);
        assert!(!host.is_live("Xavier"));
        assert!(
            host.exits().contains_key("Xavier"),
            "a spawn that failed is a verdict, or nothing parks the row"
        );

        // The next fleet read parks it: no blue dotted circle, so no second launch on this or any
        // later tick. Without a backoff (cb-kcs.4.2's), that is the whole of Q5.
        app.set_exits(host.exits());
        app.finish_refresh(
            Ok(vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)]),
            now,
        );
        assert_eq!(app.fleet_rows()[0].state, cerebro_tui::model::RowState::Dead);

        // A second tick, a minute later. `is_live` would be false either way in a checkout with
        // no launcher, so what is asserted is that no SECOND attempt was made: a retry would
        // replace the refusal with one stamped `later`.
        let later = now + chrono::Duration::seconds(60);
        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &BTreeMap::new(), 1, &std::collections::BTreeMap::new(), &roster, later);
        match host.sync(Some("Xavier"), 24, 80, later) {
            cerebro_tui::session::SessionView::Refused { at, .. } => {
                assert_eq!(at, now, "the row was not started again");
            }
            other => panic!("expected the refusal to stand, got {other:?}"),
        }
    }

    // --- cb-kcs.4.4: the logs (three of them since cb-xhu.2) ----------------------------------
    //
    // Every case here builds its own root and points the logger at it. NONE of them may reach the
    // repository's own `.cerebro/state`.

    /// An enabled logger over ROOT, which is also the fixture's shared root.
    fn logging(root: &std::path::Path) -> Logger {
        let mut logger = Logger::new(root);
        logger.set_enabled(true);
        logger
    }

    fn log_lines(root: &std::path::Path, base: &str) -> Vec<String> {
        match std::fs::read_to_string(cerebro_tui::log_file(root, base, None)) {
            Ok(text) => text.lines().map(str::to_string).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// The one line whose `"event"` is EVENT, or a panic naming what was there instead.
    fn one_line(root: &std::path::Path, base: &str, event: &str) -> String {
        let wanted = format!(r#"{{"event":"{event}","#);
        let all = log_lines(root, base);
        let mut found: Vec<String> =
            all.iter().filter(|line| line.starts_with(&wanted)).cloned().collect();
        assert_eq!(found.len(), 1, "expected exactly one {event} line, got {all:#?}");
        found.remove(0)
    }

    #[test]
    fn a_start_the_trigger_decided_names_the_trigger_that_fired() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let roster = ux_roster(&["Xavier"]);
        let mut app = standby_app(
            supervising(),
            vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)],
            Some(short_buffer()),
            now,
        );

        start_due(&mut app, &mut host, &mut ledger, &mut logger, &paths, &BTreeMap::new(), 1, &std::collections::BTreeMap::new(), &roster, now);

        assert!(host.is_live("Xavier"));
        let line = one_line(dir.path(), "decisions", "start");
        assert!(line.contains(r#""agent":"Xavier","role":"ux","reason":"UX 0 of 2","bead":"cb-a","by":"trigger""#), "{line}");
        host.kill(&paths, "Xavier");
        settle_gone(&mut host, "Xavier");
    }

    #[test]
    fn a_start_the_navigator_asked_for_says_navigator() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let logger = logging(dir.path());
        let now = Utc::now();
        let host = SessionHost::default();
        let ledger = cerebro_tui::triggers::StartLedger::default();
        let mut app = lifecycle_app(
            supervising(),
            vec![fleet_row("Rogue", cerebro_tui::model::AgentKind::Implementer,
                cerebro_tui::model::RowState::Dead)],
        );

        let mut state = LoopState { host, ledger, logger, ..test_state() };
        let config = LoopConfig { paths: paths.clone(), programs: Programs::default(), ..test_config() };
        route_key(ch('s'), &mut app, &mut state, &config, 10, now);

        assert!(state.host.is_live("Rogue"));
        let line = one_line(dir.path(), "decisions", "start");
        assert!(
            line.contains(r#""agent":"Rogue","role":"producer","reason":null,"bead":null,"by":"navigator""#),
            "{line}"
        );
        state.host.kill(&paths, "Rogue");
        settle_gone(&mut state.host, "Rogue");
    }

    #[test]
    fn the_roster_arms_the_standby_half_and_logs_nothing_for_the_other() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let declaration = declaring_with_table(
            "Cyclops",
            "Xavier\nBeast",
            "Cyclops\tproducer\timplementer\nXavier\tux\tinteractive\nBeast\tux\tinteractive\n",
        );
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let mut app = App::with_supervision(supervising());

        arm_and_autostart(
            &mut app,
            &mut host,
            &mut ledger,
            &mut logger,
            &paths,
            &declaration,
            &[],
            now,
        );

        let arms: Vec<String> = log_lines(dir.path(), "decisions")
            .into_iter()
            .filter(|line| line.starts_with(r#"{"event":"arm","#))
            .collect();
        assert_eq!(arms.len(), 2, "one per standby name, and none for the autostart one: {arms:#?}");
        // The ROLE too, and it is the whole of review finding 1: this runs before the fleet worker
        // has been polled once, so a role taken from the fleet pane is the empty string here
        // ALWAYS rather than rarely - and Emacs writes the real one into the same file.
        assert!(
            arms[0].contains(r#""agent":"Xavier","role":"ux","by":"roster""#),
            "{}", arms[0]
        );
        assert!(arms[1].contains(r#""agent":"Beast","role":"ux","by":"roster""#), "{}", arms[1]);
        // And the autostarted name got a `start` line instead, as the navigator's own act.
        let start = one_line(dir.path(), "decisions", "start");
        assert!(
            start.contains(r#""agent":"Cyclops","role":"producer","reason":null,"bead":null,"by":"navigator""#),
            "{start}"
        );
        host.kill(&paths, "Cyclops");
        settle_gone(&mut host, "Cyclops");
    }

    /// A row whose pass is over and one under a stop flag: both are decisions, and both are
    /// written with the five fields elisp writes.
    #[test]
    fn ending_and_retiring_are_both_written_down() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let mut host = SessionHost::default();
        cerebro_tui::lifecycle::start(&mut host, &paths, "Rogue", false, None).unwrap();
        cerebro_tui::lifecycle::start(&mut host, &paths, "Storm", false, None).unwrap();
        cerebro_tui::lifecycle::write_stop_flag(&paths, "Storm").unwrap();
        let mut waiting = fleet_row("Rogue", cerebro_tui::model::AgentKind::Implementer,
            cerebro_tui::model::RowState::Waiting);
        waiting.since = Some(now - chrono::Duration::seconds(600));
        waiting.bead = Some("cb-kcs.4.4".to_string());
        let mut flagged = fleet_row("Storm", cerebro_tui::model::AgentKind::Implementer,
            cerebro_tui::model::RowState::Idle);
        flagged.since = Some(now);
        let mut app = lifecycle_app(supervising(), vec![waiting, flagged]);

        supervise(&mut app, &mut host, &mut cerebro_tui::triggers::StartLedger::default(),
            &mut logger, &paths, &BTreeMap::new(), now, Instant::now());

        let end = one_line(dir.path(), "decisions", "end");
        assert!(
            end.contains(r#""agent":"Rogue","role":"producer","state":"waiting","bead":"cb-kcs.4.4","stop_flag":null"#),
            "{end}"
        );
        let retire = one_line(dir.path(), "decisions", "retire");
        assert!(
            retire.contains(r#""agent":"Storm","role":"producer","state":"idle","bead":null,"stop_flag":"set""#),
            "{retire}"
        );
    }

    #[test]
    fn an_exit_is_written_for_an_ending_this_view_did_not_cause() {
        let dir = tempfile::tempdir().unwrap();
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let mut host = SessionHost::default();

        // A child that ended on its own, and one this view ended: both are reaped, one is logged.
        let paths = scratch(dir.path(), "exit 3");
        cerebro_tui::lifecycle::start(&mut host, &paths, "Rogue", false, None).unwrap();
        let paths_long = scratch(&dir.path().join("long"), "sleep 5");
        cerebro_tui::lifecycle::start(&mut host, &paths_long, "Storm", false, None).unwrap();
        host.end(&paths_long, "Storm");
        settle_gone(&mut host, "Rogue");
        settle_gone(&mut host, "Storm");

        log_exits(&mut logger, &mut host, now);

        let exit = one_line(dir.path(), "decisions", "exit");
        assert!(
            exit.contains(r#""agent":"Rogue","code":"3","abnormal":true,"last_line":null"#),
            "the child that died on its own, with `abnormal` true and never false: {exit}"
        );
        assert!(!exit.contains("Storm"), "and nothing at all for the one this view ended");

        let error = one_line(dir.path(), "errors", "error");
        assert!(
            error.contains(r#""context":"session Rogue""#)
                && error.contains("exited with code 3 and printed nothing"),
            "a child that painted nothing says so in the file the navigator opens: {error}"
        );
        assert!(!error.contains("Storm"), "and nothing for the one this view ended");
    }

    #[test]
    fn an_abnormal_exit_carries_the_last_line_of_its_own_screen() {
        let dir = tempfile::tempdir().unwrap();
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let mut host = SessionHost::default();

        let paths = scratch(dir.path(), "echo 'thread panicked at src/main.rs'; exit 3");
        cerebro_tui::lifecycle::start(&mut host, &paths, "Rogue", false, None).unwrap();
        settle_gone(&mut host, "Rogue");

        log_exits(&mut logger, &mut host, now);

        let exit = one_line(dir.path(), "decisions", "exit");
        assert!(
            exit.contains(r#""last_line":"thread panicked at src/main.rs""#),
            "the child's own last line is the field: {exit}"
        );
        let error = one_line(dir.path(), "errors", "error");
        assert!(
            error.contains(r#""context":"session Rogue""#)
                && error.contains("exited with code 3: thread panicked at src/main.rs"),
            "and Emacs's own sentence in errors.jsonl: {error}"
        );
    }

    #[test]
    fn a_refusal_writes_no_second_error_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let mut host = SessionHost::default();

        let paths = scratch(dir.path(), "echo 'cerebro: no claude on PATH' >&2; exit 2");
        cerebro_tui::lifecycle::start(&mut host, &paths, "Rogue", false, None).unwrap();
        settle_gone(&mut host, "Rogue");

        log_exits(&mut logger, &mut host, now);

        let exit = one_line(dir.path(), "decisions", "exit");
        assert!(
            exit.contains(r#""last_line":"cerebro: no claude on PATH""#),
            "a refusal fills the field like any other exit: {exit}"
        );
        assert!(
            log_lines(dir.path(), "errors").is_empty(),
            "`scripts/launch-refused` owns that line; a second is the duplicate"
        );
    }

    #[test]
    fn a_name_given_up_on_is_written_to_both_files() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let roster = ux_roster(&["Xavier"]);
        // Four failed starts already, and the last one long enough ago that the backoff has run
        // out: the fifth is the one that gives up.
        // The end is BEFORE the start: a launch that never became a session leaves the previous
        // pass's end behind it, which is exactly what `start_failed` reads.
        ledger.note_ended("Xavier", now - chrono::Duration::seconds(3700));
        ledger.note_started("Xavier", now - chrono::Duration::seconds(3600), None);
        ledger.set_failures("Xavier", 4);
        let mut app = standby_app(
            supervising(),
            vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)],
            Some(short_buffer()),
            now,
        );

        start_due(&mut app, &mut host, &mut ledger, &mut logger, &paths, &BTreeMap::new(), 1, &std::collections::BTreeMap::new(), &roster, now);

        assert!(!host.is_live("Xavier"), "the fifth start is not attempted");
        let gave_up = one_line(dir.path(), "decisions", "give-up");
        assert!(
            gave_up.contains(r#""agent":"Xavier","role":"ux","failed_starts":5"#),
            "the count INCLUDES the start that just failed: {gave_up}"
        );
        let error = one_line(dir.path(), "errors", "error");
        assert!(error.contains(r#""context":"start Xavier""#), "{error}");
        assert!(
            error.contains(&cerebro_tui::triggers::give_up_notice("Xavier", 5)),
            "the same sentence the row and the notice carry: {error}"
        );
    }

    #[test]
    fn an_evaluation_records_what_the_trigger_read() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        // Two planners, so the second is held by role-start spacing while the first starts -
        // and two candidates, so what holds it is the spacing and not an empty queue.
        let roster = ux_roster(&["Xavier", "Beast"]);
        let mut spacing = BTreeMap::new();
        spacing.insert("ux".to_string(), 30);
        let mut app = standby_app(
            supervising(),
            vec![
                ux_row("Xavier", cerebro_tui::model::RowState::Dead),
                ux_row("Beast", cerebro_tui::model::RowState::Dead),
            ],
            Some(two_candidates()),
            now,
        );

        start_due(&mut app, &mut host, &mut ledger, &mut logger, &paths, &spacing, 1, &std::collections::BTreeMap::new(), &roster, now);

        let lines = log_lines(dir.path(), "evaluations");
        let evaluations: Vec<&String> = lines
            .iter()
            .filter(|line| line.starts_with(r#"{"event":"evaluate","#))
            .collect();
        assert_eq!(evaluations.len(), 2, "one per armed row per tick: {lines:#?}");
        // The seventeen fields, in order, with the nulls that are nulls: asserted as raw
        // substrings, because both the ORDER and the null-not-false shape are what is pinned and
        // a parse would prove neither.
        let xavier = evaluations[0];
        assert!(xavier.contains(r#""agent":"Xavier","role":"ux","reason":"UX 0 of 2""#), "{xavier}");
        assert!(xavier.contains(r#""planned":0,"implementers":0,"p0_unplanned":null"#), "{xavier}");
        assert!(xavier.contains(r#""p4_unranked":0,"merged_unverified":0,"stale_verdicts":0"#), "{xavier}");
        assert!(xavier.contains(r#""held_by_guard":null,"spaced_out":null,"spacing":30"#), "{xavier}");
        assert!(xavier.contains(r#""backed_off":null,"stop_flag":null,"disarmed":null,"failed_starts":0}"#), "{xavier}");
        // And the one the spacing held says so, on the same line as the number that did it.
        let beast = evaluations[1];
        assert!(beast.contains(r#""agent":"Beast""#) && beast.contains(r#""spaced_out":true,"spacing":30"#), "{beast}");
        host.kill(&paths, "Xavier");
        settle_gone(&mut host, "Xavier");
    }

    // ---- cb-kcs.5.2: the triage line ---------------------------------------------------------

    /// An idle Cerebro this view hosts, with a shell that echoes what it is typed.
    fn hosted_echo(host: &mut SessionHost, name: &str) {
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.arg("-c");
        command.arg("while read line; do printf 'got:%s\r\n' \"$line\"; done");
        host.insert(
            name,
            cerebro_tui::session::Session::spawn_command(name, command, 24, 400)
                .expect("the session spawns"),
        );
    }

    fn cerebro_row(state: cerebro_tui::model::RowState, idle_for: i64, now: DateTime<Utc>)
        -> cerebro_tui::model::FleetRow {
        cerebro_tui::model::FleetRow {
            role: "orchestrator".into(),
            ..stood_row("Cerebro", cerebro_tui::model::AgentKind::Interactive, state, idle_for, now)
        }
    }

    /// A board with COUNT unplanned P4 beads: exactly what an unranked set is.
    fn unranked_board(count: usize) -> cerebro_tui::model::WorkBuckets {
        cerebro_tui::model::partition_beads(
            (1..=count)
                .map(|n| cerebro_tui::model::Bead {
                    id: format!("cb-{n}"),
                    title: format!("cb-{n}"),
                    status: "open".into(),
                    issue_type: "task".into(),
                    labels: Vec::new(),
                    priority: Some(4),
                    updated_at: None,
                    assignee: None,
                    metadata: serde_json::Value::Null,
                    external_ref: None,
                })
                .collect(),
        )
    }

    /// An app with a hosted idle Cerebro, a board asked for BEFORE it went idle, and rows applied.
    fn triage_app(count: usize, idle_for: i64, now: DateTime<Utc>) -> App {
        let mut app = App::with_supervision(supervising());
        // The board was ASKED ten seconds ago and the row has been idle for `idle_for`, so the
        // figures postdate the transition - the guard the whole decision turns on.
        app.begin_work_refresh(Instant::now(), now - chrono::Duration::seconds(10));
        app.finish_work_refresh(Ok(unranked_board(count)), now);
        app.finish_refresh(Ok(vec![cerebro_row(cerebro_tui::model::RowState::Idle, idle_for, now)]), now);
        app
    }

    fn saw_line(host: &mut SessionHost, name: &str, rows: u16, cols: u16, needle: &str) -> bool {
        let mut last = Vec::new();
        let seen = probe::wait_until(probe::POLL_BOUND, || {
            last = probe::view_text(&host.sync(Some(name), rows, cols, Utc::now()));
            last.iter().any(|line| line.contains(needle))
        });
        assert!(seen, "{needle:?} never reached {name}: {last:?}");
        true
    }

    #[test]
    fn an_idle_cerebro_is_told_once() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let mut logger = Logger::new(dir.path());
        logger.set_enabled(true);
        let mut host = SessionHost::default();
        hosted_echo(&mut host, "Cerebro");
        let mut told = cerebro_tui::lifecycle::TriageLedger::default();
        let mut app = triage_app(2, 1800, now);

        let at = Instant::now();
        triage_tell(&mut app, &mut host, &mut told, &mut logger, now, at);

        assert_eq!(
            app.notice.as_deref(),
            Some("Cerebro was asked to rank 2 unranked beads.")
        );
        assert_ne!(app.notice_tone, app::NoticeTone::Urgent, "a triage line is news, not a fault");
        let line = one_line(dir.path(), "decisions", "triage");
        assert!(line.contains(r#""agent":"Cerebro","role":"orchestrator""#), "{line}");
        assert!(line.contains(r#""ids":["cb-1","cb-2"],"repeat":false"#), "{line}");

        // A second call at the same instant types nothing more and says nothing more.
        app.notice = None;
        triage_tell(&mut app, &mut host, &mut told, &mut logger, now, at);
        assert_eq!(app.notice, None, "one line per change, not one per tick");
        assert_eq!(log_lines(dir.path(), "decisions").len(), 1);

        host.flush_returns(at);
        host.flush_returns(at + cerebro_tui::session::RETURN_DELAY);
        assert!(saw_line(&mut host, "Cerebro", 24, 400, "got:[cerebro] Unranked beads are waiting"));
        host.kill(&cerebro_tui::readers::ReaderPaths {
            consumer_root: dir.path().into(),
            shared_root: dir.path().into(),
            scripts_dir: dir.path().into(),
        }, "Cerebro");
        settle_gone(&mut host, "Cerebro");
    }

    /// A typed line can be lost and Cerebro writes nothing back to say it heard, so the same set
    /// comes back on the clock - and the notice comes with it (the navigator's choice, round one).
    #[test]
    fn the_same_set_is_repeated_after_ten_minutes() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let mut logger = Logger::new(dir.path());
        logger.set_enabled(true);
        let mut host = SessionHost::default();
        hosted_echo(&mut host, "Cerebro");
        let mut told = cerebro_tui::lifecycle::TriageLedger::default();
        let mut app = triage_app(1, 1800, now);
        triage_tell(&mut app, &mut host, &mut told, &mut logger, now, Instant::now());

        let later = now + chrono::Duration::seconds(600);
        let mut app = triage_app(1, 2400, later);
        triage_tell(&mut app, &mut host, &mut told, &mut logger, later, Instant::now());
        assert_eq!(app.notice.as_deref(), Some("Cerebro was asked to rank 1 unranked bead."));
        let lines = log_lines(dir.path(), "decisions");
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains(r#""repeat":true"#), "{}", lines[1]);

        host.kill(&cerebro_tui::readers::ReaderPaths {
            consumer_root: dir.path().into(),
            shared_root: dir.path().into(),
            scripts_dir: dir.path().into(),
        }, "Cerebro");
        settle_gone(&mut host, "Cerebro");
    }

    /// The navigator's round-three decision: nothing is said, nothing is recorded and nothing is
    /// throttled unless the line went into a session this view hosts - so the moment it does host
    /// one, the line is sent rather than held by a throttle for a line that never left.
    #[test]
    fn a_cerebro_this_view_does_not_host_is_told_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let mut logger = Logger::new(dir.path());
        logger.set_enabled(true);
        let mut host = SessionHost::default();
        let mut told = cerebro_tui::lifecycle::TriageLedger::default();
        let mut app = triage_app(2, 1800, now);

        triage_tell(&mut app, &mut host, &mut told, &mut logger, now, Instant::now());

        assert_eq!(app.notice, None);
        assert!(log_lines(dir.path(), "decisions").is_empty(), "nothing was done to record");
        assert!(told.told("Cerebro").is_none(), "and nothing is throttled");
    }


    /// A sweep fixture needs no board at all - `sweep_tell` reads none - so this is `triage_app`
    /// less its two work-refresh calls.
    fn sweep_app(state: cerebro_tui::model::RowState, now: DateTime<Utc>) -> App {
        let mut app = App::with_supervision(supervising());
        app.finish_refresh(Ok(vec![cerebro_row(state, 1800, now)]), now);
        app
    }

    #[test]
    fn a_two_hour_mark_types_the_sweep_line_into_an_idle_cerebro() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let mut logger = Logger::new(dir.path());
        logger.set_enabled(true);
        let mut host = SessionHost::default();
        hosted_echo(&mut host, "Cerebro");
        let mut swept = cerebro_tui::lifecycle::SweepLedger::default();
        let mut app = sweep_app(cerebro_tui::model::RowState::Idle, now);

        // The first tick starts the clock silently: a Cerebro that has just started has just swept.
        let at = Instant::now();
        sweep_tell(&mut app, &mut host, &mut swept, &mut logger, now, at);
        assert_eq!(app.notice, None, "the clock starts without a word");
        assert_eq!(swept.mark("Cerebro"), Some(now));
        assert!(log_lines(dir.path(), "decisions").is_empty());

        let later = now + chrono::Duration::seconds(cerebro_tui::lifecycle::SWEEP_INTERVAL_SECONDS);
        let mut app = sweep_app(cerebro_tui::model::RowState::Idle, later);
        sweep_tell(&mut app, &mut host, &mut swept, &mut logger, later, at);

        assert_eq!(app.notice.as_deref(), Some("Cerebro was asked to sweep."));
        assert_ne!(app.notice_tone, app::NoticeTone::Urgent, "a sweep line is news, not a fault");
        assert_eq!(swept.mark("Cerebro"), Some(later), "the clock resets when the line is typed");
        let line = one_line(dir.path(), "decisions", "sweep-tell");
        assert!(line.contains(r#""agent":"Cerebro","role":"orchestrator""#), "{line}");
        assert!(line.contains(r#""queued":false"#), "{line}");

        // The next tick is inside the window again, so nothing more is typed or said.
        app.notice = None;
        sweep_tell(&mut app, &mut host, &mut swept, &mut logger, later, at);
        assert_eq!(app.notice, None, "one line per window, not one per tick");
        assert_eq!(log_lines(dir.path(), "decisions").len(), 1);

        host.flush_returns(at);
        host.flush_returns(at + cerebro_tui::session::RETURN_DELAY);
        assert!(saw_line(&mut host, "Cerebro", 24, 400, "got:[cerebro] Two hours since your last sweep."));
        host.kill(&cerebro_tui::readers::ReaderPaths {
            consumer_root: dir.path().into(),
            shared_root: dir.path().into(),
            scripts_dir: dir.path().into(),
        }, "Cerebro");
        settle_gone(&mut host, "Cerebro");
    }

    /// The whole reason this is not `triage_tell`: a mark is an EDGE that passes, so one falling
    /// while Cerebro works is queued rather than lost, and typed at the first idle tick after it -
    /// once, however many marks passed meanwhile.
    #[test]
    fn a_mark_that_passes_while_cerebro_is_busy_is_queued_and_typed_when_it_goes_idle() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let mut logger = Logger::new(dir.path());
        logger.set_enabled(true);
        let mut host = SessionHost::default();
        hosted_echo(&mut host, "Cerebro");
        let mut swept = cerebro_tui::lifecycle::SweepLedger::default();
        let at = Instant::now();

        let mut app = sweep_app(cerebro_tui::model::RowState::Working, now);
        sweep_tell(&mut app, &mut host, &mut swept, &mut logger, now, at);
        assert_eq!(swept.mark("Cerebro"), Some(now), "the clock starts whatever the state");

        let busy = now + chrono::Duration::seconds(cerebro_tui::lifecycle::SWEEP_INTERVAL_SECONDS);
        let mut app = sweep_app(cerebro_tui::model::RowState::Working, busy);
        sweep_tell(&mut app, &mut host, &mut swept, &mut logger, busy, at);
        assert_eq!(app.notice, None, "nothing is typed into a working Cerebro");
        assert!(swept.pending("Cerebro"), "and the line is queued");
        assert_eq!(swept.mark("Cerebro"), Some(now), "queueing does not move the mark");
        assert!(log_lines(dir.path(), "decisions").is_empty(), "a queued line is not a typed one");

        // A second mark passing while the flag is set changes nothing: a flag, not a count.
        let busier = busy + chrono::Duration::seconds(cerebro_tui::lifecycle::SWEEP_INTERVAL_SECONDS);
        let mut app = sweep_app(cerebro_tui::model::RowState::Working, busier);
        sweep_tell(&mut app, &mut host, &mut swept, &mut logger, busier, at);
        assert!(log_lines(dir.path(), "decisions").is_empty());

        let free = busier + chrono::Duration::seconds(60);
        let mut app = sweep_app(cerebro_tui::model::RowState::Idle, free);
        sweep_tell(&mut app, &mut host, &mut swept, &mut logger, free, at);
        assert_eq!(app.notice.as_deref(), Some("Cerebro was asked to sweep."));
        assert!(!swept.pending("Cerebro"), "the queued line is spent");
        assert_eq!(swept.mark("Cerebro"), Some(free));
        let lines = log_lines(dir.path(), "decisions");
        assert_eq!(lines.len(), 1, "six hours of work is followed by ONE sweep: {lines:?}");
        assert!(lines[0].contains(r#""queued":true"#), "{}", lines[0]);

        host.kill(&cerebro_tui::readers::ReaderPaths {
            consumer_root: dir.path().into(),
            shared_root: dir.path().into(),
            scripts_dir: dir.path().into(),
        }, "Cerebro");
        settle_gone(&mut host, "Cerebro");
    }

    /// Typing a line is session lifecycle, and is inside the lease.
    #[test]
    fn a_read_only_view_types_no_sweep_line() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let mut logger = Logger::new(dir.path());
        logger.set_enabled(true);
        let mut host = SessionHost::default();
        hosted_echo(&mut host, "Cerebro");
        let mut swept = cerebro_tui::lifecycle::SweepLedger::default();
        let mut app = App::with_supervision(cerebro_tui::supervisor::SupervisionMode::ReadOnly(
            cerebro_tui::supervisor::ReadOnlyReason::OwnedBy,
        ));
        app.finish_refresh(Ok(vec![cerebro_row(cerebro_tui::model::RowState::Idle, 1800, now)]), now);

        sweep_tell(&mut app, &mut host, &mut swept, &mut logger, now, Instant::now());

        assert_eq!(app.notice, None);
        assert!(log_lines(dir.path(), "decisions").is_empty());
        assert_eq!(swept.mark("Cerebro"), None, "a read-only view holds no clock either");

        host.kill(&cerebro_tui::readers::ReaderPaths {
            consumer_root: dir.path().into(),
            shared_root: dir.path().into(),
            scripts_dir: dir.path().into(),
        }, "Cerebro");
        settle_gone(&mut host, "Cerebro");
    }

    /// The navigator's rule, and `triage_tell`'s deliberate divergence from Emacs: nothing is
    /// typed, recorded or clocked unless the line went into a session this view hosts.
    #[test]
    fn a_cerebro_this_view_does_not_host_gets_no_sweep_clock() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let mut logger = Logger::new(dir.path());
        logger.set_enabled(true);
        let mut host = SessionHost::default();
        let mut swept = cerebro_tui::lifecycle::SweepLedger::default();
        swept.note_marked("Cerebro", now - chrono::Duration::seconds(30_000));
        swept.note_pending("Cerebro");
        let mut app = sweep_app(cerebro_tui::model::RowState::Idle, now);

        sweep_tell(&mut app, &mut host, &mut swept, &mut logger, now, Instant::now());

        assert_eq!(app.notice, None);
        assert!(log_lines(dir.path(), "decisions").is_empty());
        assert_eq!(swept.mark("Cerebro"), None, "the mark is dropped with the session");
        assert!(!swept.pending("Cerebro"), "and so is the queued line");
    }

    /// An empty set is forgotten, so the same set coming back is a `tell` and not a `repeat`.
    #[test]
    fn an_empty_board_forgets_what_it_told() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let mut logger = Logger::new(dir.path());
        logger.set_enabled(true);
        let mut host = SessionHost::default();
        hosted_echo(&mut host, "Cerebro");
        let mut told = cerebro_tui::lifecycle::TriageLedger::default();

        let mut app = triage_app(1, 1800, now);
        triage_tell(&mut app, &mut host, &mut told, &mut logger, now, Instant::now());
        assert!(told.told("Cerebro").is_some());

        // The navigator ranks it: nothing unranked is left.
        let mut app = triage_app(0, 1800, now);
        triage_tell(&mut app, &mut host, &mut told, &mut logger, now, Instant::now());
        assert!(told.told("Cerebro").is_none(), "an empty set is forgotten");

        // And it comes back a minute later - well inside the repeat clock.
        let later = now + chrono::Duration::seconds(60);
        let mut app = triage_app(1, 1860, later);
        triage_tell(&mut app, &mut host, &mut told, &mut logger, later, Instant::now());
        let lines = log_lines(dir.path(), "decisions");
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains(r#""repeat":false"#), "a change, not a repeat: {}", lines[1]);

        host.kill(&cerebro_tui::readers::ReaderPaths {
            consumer_root: dir.path().into(),
            shared_root: dir.path().into(),
            scripts_dir: dir.path().into(),
        }, "Cerebro");
        settle_gone(&mut host, "Cerebro");
    }

    /// A read-only view decides nothing, so it records nothing - not even a reader failure.
    #[test]
    fn a_read_only_view_writes_no_log() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        // The production wiring: `Logger::new` starts disabled; `may_supervise()` enables it.
        let mut logger = Logger::new(dir.path());
        let read_only = cerebro_tui::supervisor::SupervisionMode::ReadOnly(
            cerebro_tui::supervisor::ReadOnlyReason::OwnedBy,
        );
        logger.set_enabled(read_only.may_supervise());
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let roster = ux_roster(&["Xavier"]);
        let mut app = standby_app(
            read_only,
            vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)],
            Some(short_buffer()),
            now,
        );

        supervise(&mut app, &mut host, &mut cerebro_tui::triggers::StartLedger::default(),
            &mut logger, &paths, &BTreeMap::new(), now, Instant::now());
        start_due(&mut app, &mut host, &mut ledger, &mut logger, &paths, &BTreeMap::new(), 1, &std::collections::BTreeMap::new(), &roster, now);
        logger.error("work", "bd: database is locked", now);

        assert!(log_lines(dir.path(), "decisions").is_empty(), "not a decision");
        assert!(log_lines(dir.path(), "errors").is_empty(), "and not an error either");
    }

    #[test]
    fn a_roster_that_cannot_be_read_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        // A `roster` that cannot be read: nothing is armed, nothing is started, and the
        // navigator is told why rather than shown a fleet indistinguishable from one that
        // declared neither.
        let unreadable = cerebro_tui::readers::testing::FakeCommands::failing(|| ReadError::Spawn {
            source: "roster".into(),
            message: "No such file or directory".into(),
        });
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let mut app = App::with_supervision(supervising());

        let notice = arm_and_autostart(
            &mut app,
            &mut host,
            &mut ledger,
            &mut test_logger(),
            &paths,
            &unreadable,
            &[],
            Utc::now(),
        )
            .expect("a read that failed is reported");

        assert!(notice.contains("--autostart could not be read"), "{notice}");
        assert!(notice.contains("--standby could not be read"), "{notice}");
        assert!(app.armed.is_empty());
    }

    #[test]
    fn a_refused_launch_is_never_standby_even_for_one_frame() {
        let now = Utc::now();
        let mut app = App::with_supervision(supervising());
        app.armed = ["Rogue"].into_iter().map(String::from).collect();
        app.set_exits(
            [("Rogue".to_string(), cerebro_tui::lifecycle::LastExit::Refused)]
                .into_iter()
                .collect(),
        );
        app.finish_refresh(
            Ok(vec![fleet_row("Rogue", cerebro_tui::model::AgentKind::Implementer,
                cerebro_tui::model::RowState::Dead)]),
            now,
        );
        assert_eq!(app.fleet_rows()[0].state, cerebro_tui::model::RowState::Dead);
    }

    #[test]
    fn the_roster_declaration_starts_one_half_and_arms_the_other() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        // The declaration answers from a fake; the SESSION it starts is still a real child of
        // `scratch`'s `launch`, which is what this case is about.
        let declaration = declaring("Cyclops", "Xavier\nBeast");
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let mut app = App::with_supervision(supervising());

        let notice = arm_and_autostart(
            &mut app,
            &mut host,
            &mut ledger,
            &mut test_logger(),
            &paths,
            &declaration,
            &[],
            now,
        );

        assert!(host.is_live("Cyclops"), "the autostart half is started");
        assert!(app.armed.contains("Cyclops"), "and armed by the start");
        assert!(app.armed.contains("Xavier") && app.armed.contains("Beast"));
        assert!(!host.is_live("Xavier"), "the standby half is armed without being started");
        assert_eq!(ledger.started_at("Xavier"), None);
        assert_eq!(ledger.ended_at("Xavier"), Some(now), "with a moment to count from");
        assert_eq!(
            notice.as_deref(),
            Some("Started Cyclops; Xavier and Beast are on standby.")
        );
        host.kill(&paths, "Cyclops");
        settle_gone(&mut host, "Cyclops");
    }

    #[test]
    fn the_startup_line_names_both_halves() {
        assert_eq!(
            startup_notice(
                &["Cyclops".to_string(), "Rogue".to_string()],
                &["Xavier".to_string(), "Beast".to_string(), "Psylocke".to_string(),
                  "Cerebro".to_string()],
                &[],
            )
            .as_deref(),
            Some("Started Cyclops and Rogue; Xavier, Beast, Psylocke and Cerebro are on standby.")
        );
        // One half empty drops its clause along with the `; `.
        assert_eq!(
            startup_notice(&["Cyclops".to_string()], &[], &[]).as_deref(),
            Some("Started Cyclops.")
        );
        assert_eq!(
            startup_notice(&[], &["Xavier".to_string()], &[]).as_deref(),
            Some("Xavier is on standby.")
        );
        // The roster declared neither.
        assert_eq!(startup_notice(&[], &[], &[]), None);
        // A spacing that could not be parsed is its own sentence.
        assert_eq!(
            startup_notice(
                &[],
                &["Xavier".to_string()],
                &["project.conf: role_start_spacing_planner is not a whole number of seconds (\"30s\"); using 30.".to_string()],
            )
            .as_deref(),
            Some("Xavier is on standby. project.conf: role_start_spacing_planner is not a whole number of seconds (\"30s\"); using 30.")
        );
    }

    /// A runner answering the roster's two declaration flags, and nothing else.
    fn declaring(autostart: &str, standby: &str) -> cerebro_tui::readers::testing::FakeCommands {
        declaring_with_table(autostart, standby, "")
    }

    /// The same, plus what a BARE `roster` answers - `NAME<TAB>ROLE<TAB>KIND` per line, which is
    /// what `read_roster` parses. `arm_and_autostart` reads it for the roles it logs, so a case
    /// about those lines has to declare one.
    fn declaring_with_table(
        autostart: &str,
        standby: &str,
        table: &str,
    ) -> cerebro_tui::readers::testing::FakeCommands {
        let autostart = format!("{autostart}\n");
        let standby = format!("{standby}\n");
        let table = table.to_string();
        cerebro_tui::readers::testing::FakeCommands::new(move |call| {
            match call.args.first().map(String::as_str) {
                Some("--autostart") => Ok(autostart.clone().into_bytes()),
                Some("--standby") => Ok(standby.clone().into_bytes()),
                _ => Ok(table.clone().into_bytes()),
            }
        })
    }

    // --- cb-kcs.4.3: the roles whose work arrives from outside the fleet -----------------------

    fn outside_row(name: &str, role: &str) -> cerebro_tui::model::FleetRow {
        cerebro_tui::model::FleetRow {
            role: role.into(),
            ..fleet_row(name, cerebro_tui::model::AgentKind::Interactive, cerebro_tui::model::RowState::Dead)
        }
    }

    fn outside_roster(name: &str, role: &str) -> Vec<cerebro_tui::model::RosterEntry> {
        vec![cerebro_tui::model::RosterEntry {
            name: name.to_string(),
            role: role.to_string(),
            kind: cerebro_tui::model::AgentKind::Interactive,
        }]
    }

    #[test]
    fn a_standby_moira_whose_issue_moved_is_started() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let mut app = standby_app(
            supervising(),
            vec![outside_row("Moira", "user-feedback")],
            Some(cerebro_tui::model::WorkBuckets::default()),
            now,
        );
        // Her pass ended half an hour ago, and the issue moved a minute later.
        ledger.note_ended("Moira", now - chrono::Duration::minutes(30));
        app.finish_gh_refresh(
            Ok(cerebro_tui::model::GhSnapshot {
                issues: vec![cerebro_tui::model::GhIssue {
                    number: 212,
                    updated_at: Some(now - chrono::Duration::minutes(29)),
                }],
                prs: Vec::new(),
                me: Some("navigator".into()),
            }),
            now,
        );

        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &std::collections::BTreeMap::new(), 1,
                  &std::collections::BTreeMap::new(),
                  &outside_roster("Moira", "user-feedback"), now);

        assert!(host.is_live("Moira"), "the standby row was started");
        assert_eq!(app.notice.as_deref(), Some("Started Moira — issue #212 moved."));
        host.kill(&paths, "Moira");
        settle_gone(&mut host, "Moira");
    }

    #[test]
    fn forge_starts_on_its_floor_alone() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let mut app = standby_app(
            supervising(),
            vec![outside_row("Forge", "architect")],
            Some(cerebro_tui::model::WorkBuckets::default()),
            now,
        );
        // No `gh` answer at all, and nothing on the board: the clock is its whole trigger.
        ledger.note_ended("Forge", now - chrono::Duration::minutes(60));

        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &std::collections::BTreeMap::new(), 1,
                  &std::collections::BTreeMap::new(),
                  &outside_roster("Forge", "architect"), now);

        assert!(host.is_live("Forge"));
        assert_eq!(app.notice.as_deref(), Some("Started Forge — 60m since its last sweep."));
        host.kill(&paths, "Forge");
        settle_gone(&mut host, "Forge");
    }

    /// cb-kmxs: a declared `role_cadence_architect` is the floor Forge starts on, and the built-in
    /// hour still holds a row nothing was declared for.
    #[test]
    fn forge_starts_on_a_declared_cadence() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let mut app = standby_app(
            supervising(),
            vec![outside_row("Forge", "architect"), outside_row("Moira", "user-feedback")],
            Some(cerebro_tui::model::WorkBuckets::default()),
            now,
        );
        ledger.note_ended("Forge", now - chrono::Duration::seconds(60));
        ledger.note_ended("Moira", now - chrono::Duration::seconds(60));
        app.finish_gh_refresh(Err(worker_gone("gh reader")), now);
        let mut roster = outside_roster("Forge", "architect");
        roster.extend(outside_roster("Moira", "user-feedback"));

        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &std::collections::BTreeMap::new(), 1,
                  &std::collections::BTreeMap::new(), &roster, now);
        assert!(!host.is_live("Forge"), "the built-in hour is not up after a minute");
        // The edge's part of the cell: it counts from the ledger's end, and a failed `gh` read
        // reaches it.
        assert_eq!(app.standby_labels.get("Forge").map(String::as_str), Some("→ 59m"));
        assert_eq!(app.standby_labels.get("Moira").map(String::as_str), Some("→ 59m gh?"));

        let declared: std::collections::BTreeMap<String, u64> =
            [("architect".to_string(), 60)].into_iter().collect();
        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &std::collections::BTreeMap::new(), 1,
                  &declared, &roster, now);
        assert!(host.is_live("Forge"));
        assert_eq!(app.notice.as_deref(), Some("Started Forge — 1m since its last sweep."));
        host.kill(&paths, "Forge");
        settle_gone(&mut host, "Forge");
    }

    // --- the backoff and the give-up (cb-kcs.4.2) ---------------------------------------------

    /// A standby planner primed with FAILURES consecutive failed starts, the last of them AGO
    /// seconds before NOW.
    fn backing_off(
        failures: u32,
        ago: i64,
        work: cerebro_tui::model::WorkBuckets,
        now: DateTime<Utc>,
    ) -> (App, cerebro_tui::triggers::StartLedger) {
        let app = standby_app(
            supervising(),
            vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)],
            Some(work),
            now,
        );
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        // No fingerprint: a start whose trigger is not compared against anything, so the
        // unchanged-work guard cannot be what holds the retry.
        ledger.note_started("Xavier", now - chrono::Duration::seconds(ago), None);
        ledger.set_failures("Xavier", failures);
        (app, ledger)
    }

    /// The one wiring test of the start guard: `start_due` carries out what `start_decision`
    /// decides. Which branch is taken when is held by the `start_decision_*` cases in
    /// triggers.rs; this pins only what the edge does with each answer - a held row's countdown
    /// is the ledger's own count and wait, and a start writes the decision's count before the
    /// launch.
    #[test]
    fn start_due_carries_out_the_start_decision() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let roster = ux_roster(&["Xavier"]);
        let mut host = SessionHost::default();
        // Two failed starts behind it, the last ten seconds ago: the decision holds it.
        let (mut app, mut ledger) = backing_off(2, 10, short_buffer(), now);
        let started = ledger.started_at("Xavier");

        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &BTreeMap::new(), 1, &BTreeMap::new(), &roster, now);
        assert!(!host.is_live("Xavier"), "a held row is not started");
        assert_eq!(ledger.failures("Xavier"), 2, "and a hold writes no count");
        let left = cerebro_tui::triggers::retry_wait(2, started, now);
        assert!(left > 0, "the fixture is inside its wait");
        assert_eq!(
            app.standby_labels.get("Xavier"),
            Some(&cerebro_tui::triggers::retry_label(2, left)),
            "the countdown is the ledger's count and wait"
        );

        // The wait spent, the decision starts it.
        let later = now + chrono::Duration::seconds(left);
        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &BTreeMap::new(), 1, &BTreeMap::new(), &roster, later);
        assert!(host.is_live("Xavier"), "a start is launched: {:?}", app.notice);
        assert_eq!(ledger.failures("Xavier"), 3, "the decision's count, written before the launch");
        assert_eq!(ledger.started_at("Xavier"), Some(later), "and the start is recorded");
        assert_eq!(app.handed.get("Xavier").map(String::as_str), Some("cb-a"), "with its bead");
        // The reason is the ux trigger's phrase, which triggers.rs holds; the edge's part is that
        // the notice is `start_notice`'s, so its shape is taken from there rather than spelled.
        let empty = cerebro_tui::triggers::start_notice("Xavier", "");
        let (head, tail) = empty.split_at(empty.len() - 1);
        assert!(
            app.notice
                .as_deref()
                .is_some_and(|notice| notice.starts_with(head) && notice.ends_with(tail) && notice.len() > empty.len()),
            "{:?}",
            app.notice
        );
        host.kill(&paths, "Xavier");
        settle_gone(&mut host, "Xavier");
    }

    /// A session seen up on a fleet read WITHOUT having reported - `Starting` while `launch` runs
    /// its preflight and makes the tree, or `Up` with no state file - has not run a pass, so it
    /// neither clears the count nor gives the name an end later than its start (cb-lt16). Before
    /// the fix a launch slower than one fleet read wiped the count every time, and a producer that
    /// died on its bead was restarted every ten seconds for ever with `0 failed`.
    ///
    /// The edge's own filter, not a branch of `start_decision`: which rows `start_due` hands to
    /// `note_seen_up`. No row here is standby, so nothing is launched.
    #[test]
    fn a_session_seen_up_without_reporting_is_still_a_failed_start() {
        use cerebro_tui::model::RowState;
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "true");
        let roster = ux_roster(&["Xavier"]);
        let now = Utc::now();
        for unreported in [RowState::Starting, RowState::Up] {
            let mut host = SessionHost::default();
            let (mut app, mut ledger) = backing_off(2, 5, short_buffer(), now);
            app.finish_refresh(Ok(vec![ux_row("Xavier", unreported.clone())]), now);

            start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &BTreeMap::new(), 1, &BTreeMap::new(), &roster, now);

            assert_eq!(ledger.failures("Xavier"), 2, "{unreported:?} is not a pass that ran");
            assert_eq!(ledger.ended_at("Xavier"), None, "nor an end after the start, {unreported:?}");
        }

        // A row that has reported has run a pass: the same tick forgets the failures behind it.
        let mut host = SessionHost::default();
        let (mut app, mut ledger) = backing_off(2, 5, short_buffer(), now);
        app.finish_refresh(Ok(vec![ux_row("Xavier", RowState::Working)]), now);
        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &BTreeMap::new(), 1, &BTreeMap::new(), &roster, now);
        assert_eq!(ledger.failures("Xavier"), 0);
        assert_eq!(ledger.ended_at("Xavier"), Some(now));
    }

    #[test]
    fn g_re_asks_gh_and_a_held_key_asks_once() {
        let mut app = App::default();
        let clock = Utc::now;
        let (fleet, work, gh, sweeps) = (worker(), work_worker(), gh_worker(), sweep_worker());

        let workers = Workers { fleet, work, gh, sweep: sweeps, ..test_workers() };
        dispatch(AppAction::RefreshAll, &mut app, &workers, &clock);
        // The slot is claimed, so the second press is not stacked: whatever the reader answers,
        // only one request is in flight.
        assert!(!app.begin_gh_refresh(Instant::now()), "a request is already in flight");
        dispatch(AppAction::RefreshAll, &mut app, &workers, &clock);

        // A fleet-only refresh does not ask `gh` while its own ten-minute clock is unspent.
        app.finish_gh_refresh(Ok(cerebro_tui::model::GhSnapshot::default()), clock());
        dispatch(AppAction::RefreshFleet, &mut app, &workers, &clock);
        assert!(
            app.begin_gh_refresh(Instant::now()),
            "the slot is free, so RefreshFleet asked nothing of gh"
        );
    }

    #[test]
    fn the_view_stops_after_five_starts_that_produced_no_pass() {
        // What the edge does with `GiveUp`. That the fifth failed start is where it stops is
        // `start_decision_gives_up_on_the_fifth_failed_start`'s, in triggers.rs.
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let roster = ux_roster(&["Xavier"]);
        let mut host = SessionHost::default();
        // Four failures behind it and the fourth's ten minutes counted out.
        let (mut app, mut ledger) = backing_off(4, 700, short_buffer(), now);
        assert_eq!(app.fleet_rows()[0].state, cerebro_tui::model::RowState::Standby);

        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &BTreeMap::new(), 1, &std::collections::BTreeMap::new(), &roster, now);

        assert!(!host.is_live("Xavier"), "no sixth start is attempted");
        assert!(!app.armed.contains("Xavier"), "the name left the armed set");
        // No fleet read in between: a row promising a retry the view has just decided against is
        // the one thing this must never leave on the screen.
        assert_eq!(app.fleet_rows()[0].state, cerebro_tui::model::RowState::Dead);
        assert_eq!(ledger.failures("Xavier"), 5, "brought up to what the notice says");
        assert_eq!(
            host.last_exit("Xavier"),
            Some(cerebro_tui::lifecycle::LastExit::GaveUp { failures: 5 })
        );
        assert_eq!(
            app.exits.get("Xavier"),
            Some(&cerebro_tui::lifecycle::LastExit::GaveUp { failures: 5 }),
            "and the renderer is told in the same frame"
        );
        assert_eq!(
            app.notice.as_deref(),
            Some("Xavier: 5 starts produced no pass; the view has stopped trying.")
        );

        // And it stays given up: a later tick starts nothing, the row being disarmed.
        let later = now + chrono::Duration::seconds(600);
        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &BTreeMap::new(), 1, &std::collections::BTreeMap::new(), &roster, later);
        assert!(!host.is_live("Xavier"));
    }

    #[test]
    fn pressing_s_clears_the_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let host = SessionHost::default();
        let mut ledger = cerebro_tui::triggers::StartLedger::default();
        let mut app = standby_app(
            supervising(),
            vec![ux_row("Xavier", cerebro_tui::model::RowState::Dead)],
            None,
            now,
        );
        ledger.note_started("Xavier", now - chrono::Duration::seconds(10), None);
        ledger.set_failures("Xavier", 3);
        app.selected = Some("Xavier".to_string());

        let mut state = LoopState { host, ledger, ..test_state() };
        let config = LoopConfig { paths: paths.clone(), programs: Programs::default(), ..test_config() };
        route_key(crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('s')), &mut app, &mut state, &config, 10, now);

        assert!(state.host.is_live("Xavier"), "the navigator's start is never held: {:?}", app.notice);
        assert_eq!(state.ledger.failures("Xavier"), 0, "and the last three do not count");
        assert_eq!(state.ledger.started_at("Xavier"), Some(now), "the start is recorded");
        state.host.kill(&paths, "Xavier");
        settle_gone(&mut state.host, "Xavier");
    }
    // --- x: the first board write (cb-kcs.5.1) -----------------------------------------------

    /// What ran, as the argv the tracked recorder used to append to a file. The `x` path is the
    /// one `bd` in this crate that WRITES, so no case here may reach the real one - and none
    /// starts a process at all now (cb-i1w).
    fn argv(fake: &cerebro_tui::readers::testing::FakeCommands) -> Vec<String> {
        fake.calls().iter().map(|c| c.args.join(" ")).collect()
    }

    fn app_with_finding(mode: SupervisionMode) -> App {
        let mut app = lifecycle_app(
            mode,
            vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Working)],
        );
        app.finish_sweep_refresh(
            Ok(vec![cerebro_tui::readers::Judged {
                finding: cerebro_tui::sweeps::Finding::EpicClose { id: "cb-a".into() },
                label: "close cb-a — all children closed 30m ago".into(),
            }]),
            Utc::now(),
        );
        app
    }

    /// The keystrokes alone. It takes no `CommandRunner` because `route_key` no longer runs one:
    /// a board write is asked for and dispatched to the write worker (cb-21g).
    fn drive_with(
        app: &mut App,
        host: &mut SessionHost,
        paths: &ReaderPaths,
        programs: &Programs,
        keys: Vec<crossterm::event::KeyEvent>,
    ) -> AppAction {
        let mut action = AppAction::None;
        let config =
            LoopConfig { paths: paths.clone(), programs: programs.clone(), ..test_config() };
        for key in keys {
            let mut state = LoopState { host: std::mem::take(host), ..test_state() };
            action = route_key(key, app, &mut state, &config, 10, Utc::now());
            *host = std::mem::take(&mut state.host);
        }
        action
    }

    /// `x` asks, and nothing is written until `y`. The confirmation names the exact command.
    #[test]
    fn x_asks_before_it_writes() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        let fake = cerebro_tui::readers::testing::FakeCommands::always("");
        let mut app = app_with_finding(SupervisionMode::Supervising);
        let mut host = SessionHost::default();

        drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('x')]);
        assert!(fake.calls().is_empty(), "nothing ran on the question alone");
        assert!(matches!(
            &app.confirm,
            Some(cerebro_tui::app::Prompt::Sweep { text, .. })
                if text.ends_with("close cb-a ?  y / n")
        ), "{:?}", app.confirm);

        let action = drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('y')]);
        assert_eq!(argv(&fake), vec!["close cb-a", "dolt push"]);
        assert_eq!(app.notice.as_deref().map(|n| n.contains("close cb-a")), Some(true));
        // And the section is re-run at once rather than in up to ten minutes.
        assert_eq!(action, AppAction::RefreshSweeps);
    }

    /// Anything else cancels silently - including `q`, which must not also quit (Q10, now for
    /// three prompts).
    #[test]
    fn any_other_key_cancels_a_sweep_and_is_consumed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        let fake = cerebro_tui::readers::testing::FakeCommands::always("");
        let mut app = app_with_finding(SupervisionMode::Supervising);
        let mut host = SessionHost::default();

        drive_with(&mut app, &mut host, &paths, &programs, vec![ch('x'), ch('q')]);
        assert!(fake.calls().is_empty(), "nothing ran");
        assert!(app.confirm.is_none(), "and the question is gone");
        assert!(!app.quit, "the cancel is not also a quit");
    }

    /// `x` acts on the Work cursor from ANY focus, exactly as `s`/`f`/`k` do.
    #[test]
    fn x_from_fleet_focus_acts_on_the_work_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        let fake = cerebro_tui::readers::testing::FakeCommands::always("");
        let mut app = app_with_finding(SupervisionMode::Supervising);
        assert_eq!(app.focus, cerebro_tui::app::PaneFocus::Fleet);
        let mut host = SessionHost::default();
        drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('x'), ch('y')]);
        assert_eq!(argv(&fake), vec!["close cb-a", "dolt push"]);
    }

    /// And a read-only view acts too: the board writes are deliberately outside the supervision
    /// lease, so a view that may start nothing may still close a delivered bead.
    #[test]
    fn a_read_only_view_still_acts_on_a_finding() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        let fake = cerebro_tui::readers::testing::FakeCommands::always("");
        let mut app = app_with_finding(SupervisionMode::ReadOnly(
            cerebro_tui::supervisor::ReadOnlyReason::OwnedBy,
        ));
        let mut host = SessionHost::default();
        drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('x'), ch('y')]);
        assert_eq!(argv(&fake), vec!["close cb-a", "dolt push"]);
    }

    /// With no finding under the cursor `x` does nothing and says nothing - and it is consumed,
    /// so it can never reach a pane's scroll.
    #[test]
    fn x_with_no_finding_does_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        let fake = cerebro_tui::readers::testing::FakeCommands::always("");
        let mut app = lifecycle_app(
            SupervisionMode::Supervising,
            vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Working)],
        );
        let mut host = SessionHost::default();
        drive_with(&mut app, &mut host, &paths, &programs, vec![ch('x')]);
        assert!(app.confirm.is_none());
        assert_eq!(app.notice, None);
        assert!(fake.calls().is_empty());
    }

    /// A live session holding the keyboard still gets the byte: the `x` branch is after it.
    #[test]
    fn a_live_session_still_gets_the_x() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        let mut app = app_with_finding(SupervisionMode::Supervising);
        app.focus = cerebro_tui::app::PaneFocus::Session;
        let mut host = SessionHost::default();
        host.insert("Cyclops", forever());
        app.selected = Some("Cyclops".into());
        app.set_session_view(cerebro_tui::session::SessionView::Live { lines: Vec::new(), cursor: (0, 0), back: 0 });

        drive_with(&mut app, &mut host, &paths, &programs, vec![ch('x')]);
        assert!(app.confirm.is_none(), "the child took the key, not the prompt");
        let text = echoed(&mut host, &app, "x");
        assert!(text.contains('x'), "the byte reached the child: {text:?}");
    }

    /// `g` re-runs the sweeps as well as the two panes: after closing a bead by hand, waiting ten
    /// minutes to watch a finding disappear is the moment the navigator presses `g` anyway.
    #[test]
    fn g_re_runs_the_sweeps_and_a_held_key_asks_once() {
        let mut app = App::default();
        let clock = Utc::now;
        let (fleet, work, gh, sweeps) = (worker(), work_worker(), gh_worker(), sweep_worker());

        let workers = Workers { fleet, work, gh, sweep: sweeps, ..test_workers() };
        dispatch(AppAction::RefreshAll, &mut app, &workers, &clock);
        assert!(!app.begin_sweep_refresh(Instant::now()), "a request is already in flight");
        app.finish_sweep_refresh(Ok(Vec::new()), clock());

        // The ten-minute clock is unspent, so a fleet-only refresh does not re-run six scripts.
        dispatch(AppAction::RefreshFleet, &mut app, &workers, &clock);
        assert!(!app.sweeps.refreshing, "the sweeps keep their own cadence");

        // And `x` asks for them alone, so a finding acted on leaves the section at once.
        dispatch(AppAction::RefreshSweeps, &mut app, &workers, &clock);
        assert!(app.sweeps.refreshing, "RefreshSweeps asks for the sweeps");
    }


    // --- the priority keys and their undo (cb-kcs.5.4) ----------------------------------------

    fn priority_bead(id: &str, priority: Option<u8>) -> cerebro_tui::model::Bead {
        cerebro_tui::model::Bead {
            id: id.into(),
            title: format!("title of {id}"),
            status: "open".into(),
            issue_type: "task".into(),
            labels: Vec::new(),
            priority,
            updated_at: None,
            assignee: None,
            metadata: serde_json::Value::Null,
            external_ref: None,
        }
    }

    /// One claimed bead, the Work pane focused, and the cursor on it.
    fn app_with_bead(mode: SupervisionMode, priority: Option<u8>) -> App {
        let mut app = lifecycle_app(
            mode,
            vec![fleet_row("Cyclops", AgentKind::Implementer, RowState::Working)],
        );
        app.finish_work_refresh(
            Ok(cerebro_tui::model::WorkBuckets {
                claimed: vec![priority_bead("cb-x", priority)],
                ..cerebro_tui::model::WorkBuckets::default()
            }),
            Utc::now(),
        );
        app.focus = cerebro_tui::app::PaneFocus::Work;
        app
    }

    /// The keystrokes, and then the write they asked for: what the navigator sees a moment after
    /// pressing the key, with the worker's own body run in place of a thread.
    fn drive_and_settle(
        app: &mut App,
        host: &mut SessionHost,
        paths: &ReaderPaths,
        programs: &Programs,
        commands: &dyn CommandRunner,
        keys: Vec<crossterm::event::KeyEvent>,
    ) -> AppAction {
        let action = drive_with(app, host, paths, programs, keys);
        settle(app, paths, programs, commands, action)
    }

    /// Run what the write worker would run, and land its answer - so a case keeps its argv and
    /// its sentence without a thread, and without the UI thread ever spawning.
    fn settle(
        app: &mut App,
        paths: &ReaderPaths,
        programs: &Programs,
        commands: &dyn CommandRunner,
        action: AppAction,
    ) -> AppAction {
        match action {
            AppAction::Write(request) => {
                let answer = cerebro_tui::app::run_write(paths, programs, commands, request);
                app.finish_write(answer)
            }
            other => other,
        }
    }

    /// Q4: a refused board write survives the next frame, under the context `write`. A failed
    /// PUSH does not - the write happened, and its own sentence already says so.
    #[test]
    fn a_refused_write_is_written_to_the_error_log_under_write() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let mut logger = Logger::new(&paths.shared_root);
        logger.set_enabled(true);
        let errors = paths.shared_root.join(".cerebro/state/errors.jsonl");

        let refused = cerebro_tui::app::WriteAnswer::Priority {
            id: "cb-x".into(),
            from: Some(1),
            to: 0,
            undo: false,
            outcome: lifecycle::PriorityOutcome::Failed {
                text: "bd would not set cb-x to P0".into(),
            },
        };
        log_write(&mut logger, &refused, Utc::now());
        let written = std::fs::read_to_string(&errors).unwrap();
        let line: serde_json::Value =
            serde_json::from_str(written.lines().next().expect("one line")).unwrap();
        assert_eq!(line["context"], "write");
        assert_eq!(line["message"], "bd would not set cb-x to P0");

        // A push that failed is not a failure by this test, and clears the context - so an
        // identical refusal minutes later is not swallowed by the one-per-fault dedupe.
        let pushed = cerebro_tui::app::WriteAnswer::Priority {
            id: "cb-x".into(),
            from: Some(1),
            to: 0,
            undo: false,
            outcome: lifecycle::PriorityOutcome::Pushed { text: "cb-x: P1 → P0, but…".into() },
        };
        log_write(&mut logger, &pushed, Utc::now());
        assert_eq!(
            std::fs::read_to_string(&errors).unwrap().lines().count(),
            1,
            "a failed push writes no error line"
        );
        log_write(&mut logger, &refused, Utc::now());
        assert_eq!(
            std::fs::read_to_string(&errors).unwrap().lines().count(),
            2,
            "and the same refusal again is written, because the success cleared the context"
        );
    }

    /// THE REGRESSION TEST FOR THE FREEZE (cb-21g): the keystroke ASKS for the write and returns,
    /// leaving the dim line behind it.
    ///
    /// That it starts no process is guaranteed by `route_key`'s signature rather than asserted
    /// here - it takes no `CommandRunner` at all, so a command on this path is a compile error,
    /// which is stronger than any case. A `FakeCommands` here would be unreachable from the code
    /// under test and could not fail for any implementation (found in review).
    #[test]
    fn a_priority_keystroke_runs_no_command_and_asks_for_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        let mut app = app_with_bead(SupervisionMode::Supervising, Some(2));
        let mut host = SessionHost::default();

        let action = drive_with(&mut app, &mut host, &paths, &programs, vec![ch('0')]);
        assert_eq!(
            action,
            AppAction::Write(cerebro_tui::app::WriteRequest::Priority {
                id: "cb-x".into(),
                from: Some(2),
                to: 0,
                undo: false,
            })
        );
        assert_eq!(app.notice.as_deref(), Some("cb-x: P2 → P0…"));
        assert_eq!(app.notice_tone, app::NoticeTone::Pending);
    }

    /// The same for `x`, and the same guarantee: `route_key` cannot run a command.
    #[test]
    fn x_on_a_finding_asks_for_a_write_rather_than_running_one() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        let mut app = app_with_finding(SupervisionMode::Supervising);
        let mut host = SessionHost::default();

        let action =
            drive_with(&mut app, &mut host, &paths, &programs, vec![ch('x'), ch('y')]);
        assert!(
            matches!(action, AppAction::Write(cerebro_tui::app::WriteRequest::Finding { .. })),
            "x asks for a write rather than running one: {action:?}"
        );
        assert_eq!(app.notice_tone, app::NoticeTone::Pending);
    }

    /// One `dispatch`, not two: a `Write` action reaches the write worker through the same
    /// function every other action goes through, and one that could never be sent is reported
    /// rather than lost (cb-agg).
    #[test]
    fn dispatch_sends_a_write_and_reports_an_undeliverable_one() {
        let mut app = app_with_bead(SupervisionMode::Supervising, Some(2));
        let request = cerebro_tui::app::WriteRequest::Priority {
            id: "cb-x".into(),
            from: Some(2),
            to: 0,
            undo: false,
        };
        app.begin_write(&request, &Programs::default().bd);
        // A worker whose thread is gone: its receiver has been dropped.
        let workers = Workers { write: dead_write_worker(), ..test_workers() };
        dispatch(AppAction::Write(request), &mut app, &workers, &Utc::now);
        assert_eq!(
            app.notice.as_deref(),
            Some("the write worker has stopped — nothing was written")
        );
        assert_eq!(app.notice_tone, app::NoticeTone::Urgent);
    }

    #[test]
    fn a_digit_writes_the_priority_and_pushes() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        let fake = cerebro_tui::readers::testing::FakeCommands::always("");
        let mut app = app_with_bead(SupervisionMode::Supervising, Some(1));
        let mut host = SessionHost::default();

        let action = drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('0')]);
        // No confirmation: the write and the push ride the one keystroke.
        assert_eq!(
            argv(&fake),
            vec!["update cb-x --priority 0", "dolt push"],
            "the two argvs, in order"
        );
        assert_eq!(app.notice.as_deref(), Some("cb-x: P1 → P0"));
        assert_ne!(app.notice_tone, app::NoticeTone::Urgent);
        // So the row's P1 becomes P0 at once rather than up to thirty seconds later.
        assert_eq!(action, AppAction::RefreshWork);
    }

    /// `+` is more urgent and `-` is less: the priority NUMBER goes down as urgency goes up.
    #[test]
    fn the_two_nudges_move_in_the_directions_emacs_moves_them() {
        for (key, want, sentence) in [
            ('+', "update cb-x --priority 1", "cb-x: P2 → P1"),
            ('-', "update cb-x --priority 3", "cb-x: P2 → P3"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let paths = scratch(dir.path(), "sleep 5");
            let programs = Programs::default();
            let fake = cerebro_tui::readers::testing::FakeCommands::always("");
            let mut app = app_with_bead(SupervisionMode::Supervising, Some(2));
            let mut host = SessionHost::default();
            drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch(key)]);
            assert_eq!(argv(&fake), vec![want.to_string(), "dolt push".to_string()]);
            assert_eq!(app.notice.as_deref(), Some(sentence));
        }
    }

    /// A keystroke that does nothing must not leave an undo entry claiming it did.
    #[test]
    fn a_digit_on_a_bead_already_there_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        let fake = cerebro_tui::readers::testing::FakeCommands::always("");
        let mut app = app_with_bead(SupervisionMode::Supervising, Some(0));
        let mut host = SessionHost::default();

        drive_with(&mut app, &mut host, &paths, &programs, vec![ch('0')]);
        assert!(fake.calls().is_empty(), "nothing ran");
        assert_eq!(app.notice.as_deref(), Some("cb-x is already P0"));
        assert_eq!(app.last_priority_change, None);
    }

    #[test]
    fn a_failed_push_says_the_other_machines_cannot_see_it() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        // A `bd` whose write succeeds and whose push does not.
        let fake = cerebro_tui::readers::testing::FakeCommands::new(|call| {
            if call.args.first().map(String::as_str) == Some("dolt") {
                Err(cerebro_tui::readers::ReadError::Exit {
                    source: "bd".into(),
                    status: Some(1),
                    stderr: "no remote".into(),
                })
            } else {
                Ok(Vec::new())
            }
        });
        let mut app = app_with_bead(SupervisionMode::Supervising, Some(1));
        let mut host = SessionHost::default();

        drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('0')]);
        assert_eq!(
            app.notice.as_deref(),
            Some("cb-x: P1 → P0, but bd dolt push failed — other machines will not see this yet")
        );
        // The write happened, so it is still undoable.
        assert_eq!(app.last_priority_change, Some(("cb-x".to_string(), Some(1))));
    }

    #[test]
    fn a_refused_bd_says_so_and_leaves_nothing_to_undo() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        // A `bd` that refuses everything.
        let fake = cerebro_tui::readers::testing::FakeCommands::failing(|| {
            cerebro_tui::readers::ReadError::Exit {
                source: "bd".into(),
                status: Some(1),
                stderr: "refused".into(),
            }
        });
        let mut app = app_with_bead(SupervisionMode::Supervising, Some(1));
        let mut host = SessionHost::default();

        let action = drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('0')]);
        assert_eq!(argv(&fake), vec!["update cb-x --priority 0"], "and no push");
        assert_eq!(app.notice.as_deref(), Some("bd would not set cb-x to P0"));
        assert_eq!(app.notice_tone, app::NoticeTone::Urgent, "a refusal is red");
        assert_eq!(app.last_priority_change, None);
        assert_eq!(action, AppAction::None);
    }

    /// Work focus only - the one key set in this view that is not "from any focus".
    #[test]
    fn a_digit_outside_work_focus_does_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        let fake = cerebro_tui::readers::testing::FakeCommands::always("");
        let mut app = app_with_bead(SupervisionMode::Supervising, Some(1));
        app.focus = cerebro_tui::app::PaneFocus::Fleet;
        let mut host = SessionHost::default();

        drive_with(&mut app, &mut host, &paths, &programs, vec![ch('0')]);
        assert!(fake.calls().is_empty(), "nothing ran");
        assert_eq!(app.notice, None);
    }

    /// And a read-only view ranks a bead: the board writes are outside the supervision lease.
    #[test]
    fn a_read_only_view_still_ranks_a_bead() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        let fake = cerebro_tui::readers::testing::FakeCommands::always("");
        let mut app = app_with_bead(
            SupervisionMode::ReadOnly(cerebro_tui::supervisor::ReadOnlyReason::OwnedBy),
            Some(1),
        );
        let mut host = SessionHost::default();
        drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('0')]);
        assert_eq!(argv(&fake), vec!["update cb-x --priority 0", "dolt push"]);
    }

    #[test]
    fn u_puts_the_last_priority_back_once() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        let fake = cerebro_tui::readers::testing::FakeCommands::always("");
        let mut app = app_with_bead(SupervisionMode::Supervising, Some(1));
        let mut host = SessionHost::default();

        drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('0')]);
        // A work refresh between the two does not spend the entry.
        app.finish_work_refresh(
            Ok(cerebro_tui::model::WorkBuckets {
                claimed: vec![priority_bead("cb-x", Some(0))],
                ..cerebro_tui::model::WorkBuckets::default()
            }),
            Utc::now(),
        );
        drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('u')]);
        assert_eq!(
            argv(&fake),
            vec![
                "update cb-x --priority 0",
                "dolt push",
                "update cb-x --priority 1",
                "dolt push",
            ]
        );
        assert_eq!(app.notice.as_deref(), Some("cb-x: back to P1"));

        // Spent: a second `u` has nothing to do rather than quietly redoing the change.
        drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('u')]);
        assert_eq!(fake.calls().len(), 4, "no fifth call");
        assert_eq!(app.notice.as_deref(), Some("nothing to undo"));
    }

    /// A second digit overwrites the entry, so `u` always undoes the LAST change.
    #[test]
    fn a_second_change_overwrites_the_undo_entry() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        let fake = cerebro_tui::readers::testing::FakeCommands::always("");
        let mut app = app_with_bead(SupervisionMode::Supervising, Some(1));
        let mut host = SessionHost::default();

        drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('0')]);
        app.finish_work_refresh(
            Ok(cerebro_tui::model::WorkBuckets {
                claimed: vec![priority_bead("cb-x", Some(0))],
                ..cerebro_tui::model::WorkBuckets::default()
            }),
            Utc::now(),
        );
        drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('3')]);
        assert_eq!(app.last_priority_change, Some(("cb-x".to_string(), Some(0))));
        drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('u')]);
        assert_eq!(app.notice.as_deref(), Some("cb-x: back to P0"));
    }

    /// The decision this view made, kept whether or not the write then succeeded - and written
    /// BEFORE the request reaches the write worker, exactly as the `sweep` line is.
    #[test]
    fn a_priority_change_is_written_to_the_decisions_log() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        let mut app = app_with_bead(SupervisionMode::Supervising, Some(1));
        let host = SessionHost::default();

        let mut logger = Logger::new(&paths.shared_root);
        logger.set_enabled(true);
        let mut state = LoopState { host, ledger: StartLedger::default(), logger, ..test_state() };
        let config = LoopConfig { paths: paths.clone(), programs, ..test_config() };
        route_key(ch('0'), &mut app, &mut state, &config, 10, Utc::now());

        let written = std::fs::read_to_string(
            paths.shared_root.join(".cerebro/state/decisions.jsonl"),
        )
        .unwrap();
        let line: serde_json::Value = written
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .find(|v| v["event"] == "priority")
            .expect("one priority line, written before the write is even sent");
        assert_eq!(line["bead"], "cb-x");
        assert_eq!(line["from"], 1);
        assert_eq!(line["to"], 0);
    }

    /// `+` is shift-`=` on a US layout, so a terminal that reports SHIFT with it must not leave
    /// the key silently dead while `-` works.
    #[test]
    fn a_shifted_plus_still_raises_the_priority() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        let fake = cerebro_tui::readers::testing::FakeCommands::always("");
        let mut app = app_with_bead(SupervisionMode::Supervising, Some(2));
        let mut host = SessionHost::default();

        let shifted = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('+'),
            crossterm::event::KeyModifiers::SHIFT,
        );
        drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![shifted]);
        assert_eq!(argv(&fake), vec!["update cb-x --priority 1", "dolt push"]);
    }

    /// An entry is spent by an undo that WROTE, not by one `bd` refused: a rescue a failed write
    /// throws away is not there when it is reached for a second time.
    #[test]
    fn a_refused_undo_can_be_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let programs = Programs::default();
        // A `bd` that refuses the first undo and takes the second: the flag is flipped by the
        // test between the two keystrokes, which is what a navigator's transient failure looks
        // like from here.
        let refusing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = refusing.clone();
        let fake = cerebro_tui::readers::testing::FakeCommands::new(move |_| {
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                Err(cerebro_tui::readers::ReadError::Exit {
                    source: "bd".into(),
                    status: Some(1),
                    stderr: "refused".into(),
                })
            } else {
                Ok(Vec::new())
            }
        });
        let mut app = app_with_bead(SupervisionMode::Supervising, Some(1));
        let mut host = SessionHost::default();

        drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('0')]);
        // Now `bd` refuses everything.
        refusing.store(true, std::sync::atomic::Ordering::SeqCst);
        drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('u')]);
        assert_eq!(app.notice.as_deref(), Some("bd would not set cb-x to P1"));
        assert_eq!(
            app.last_priority_change,
            Some(("cb-x".to_string(), Some(1))),
            "the entry survives a refusal"
        );

        // And it works once `bd` does.
        refusing.store(false, std::sync::atomic::Ordering::SeqCst);
        drive_and_settle(&mut app, &mut host, &paths, &programs, &fake, vec![ch('u')]);
        assert_eq!(app.notice.as_deref(), Some("cb-x: back to P1"));
        assert_eq!(app.last_priority_change, None, "and is spent by the one that wrote");
    }

    // --- the cutover: a declaration file that moves the lease (cb-kcs.5.3) -------------------
    //
    // Everything above proves the pure rule against invented inputs, or the lease against a
    // hand-bound listener. Neither proves the thing the cutover actually rests on: that a
    // `.cerebro/project.conf` CHANGING ON DISK moves supervision from one implementation to the
    // other. These two run the real `scripts/fleet-supervisor` over a real throwaway consumer.

    /// A throwaway consumer declaring `declaration` (or nothing), with the real scripts in it.
    ///
    /// Returns the tempdir (which must outlive the test) and the `ReaderPaths` that address it.
    /// The derived lease port is a function of THIS root, so every test gets a port of its own
    /// and none of them contends with the navigator's live fleet view (cb-kcs.6, cb-m7u).
    ///
    /// Three things it must do, each a real constraint rather than a style choice:
    ///
    ///   1. `git init` and one commit - `consumer-root --shared` answers from git, and a plain
    ///      directory is not a working tree at all (`emacs/cerebro-test.el:8524-8531`).
    ///   2. `tests/lib/place-scripts --copy`, which places every library each script sources,
    ///      transitively (cb-u70), so no fixture writes a library name down. `--copy` and not
    ///      `--link`: `consumer-root`'s validated `../../..` climb is `pwd -P` arithmetic that
    ///      must resolve to the fixture rather than to this checkout.
    ///   3. The standard mount, `<root>/.cerebro/cerebro/scripts`.
    ///
    /// Starting processes from a unit test is fine here and does not breach cb-x3u's rule: that
    /// one is about a fixture executable the test WRITES and then runs (the `ETXTBSY` race), and
    /// these are tracked scripts and a system `emacs`. `supervisor.rs`'s own `mod tests` spawns
    /// Emacs for the same reason.
    fn supervisor_consumer() -> (tempfile::TempDir, ReaderPaths) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let scripts = root.join(".cerebro/cerebro/scripts");
        std::fs::create_dir_all(&scripts).expect("scripts dir");
        std::fs::create_dir_all(root.join(".cerebro")).expect("declaration dir");

        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .current_dir(&root)
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed in the fixture");
        };
        git(&["init", "-q"]);
        git(&[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "fixture",
        ]);

        let place = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/lib/place-scripts");
        let status = std::process::Command::new("bash")
            .arg(&place)
            .arg("--copy")
            .arg(&scripts)
            .args(["fleet-supervisor", "project-conf", "consumer-root"])
            .status()
            .expect("run place-scripts");
        assert!(status.success(), "place-scripts failed for the fixture");

        let paths = ReaderPaths {
            consumer_root: root.clone(),
            shared_root: root,
            scripts_dir: scripts,
        };
        (dir, paths)
    }

    /// `apply`, retried on a short sleep until it answers `want`.
    ///
    /// A released listener is not instantly rebindable: anything on the machine sitting between
    /// `fork` and `exec` holds a copy of every descriptor until its own exec
    /// (`acquire_once_free`'s own doc comment in `supervisor.rs`), which is why it exists. Named
    /// rather than cited by line: this reference had already gone stale once. Asserting on one
    /// attempt is a flake by construction.
    fn apply_until(
        controller: &mut SupervisorController,
        want: &SupervisionMode,
    ) -> SupervisionMode {
        let mut mode = SupervisionMode::ReadOnly(ReadOnlyReason::NotOwned);
        // `probe::POLL_BOUND`, NOT a count x interval: that identity holds only when an attempt
        // is free, and each attempt here binds a socket. This is the case cb-kcs.5.3 spent 25
        // minutes diagnosing for being one attempt short; shrinking its budget is the opposite of
        // what this bead is for. Only `AddrInUse` is retried - `apply` answers `LockError` for
        // anything else, which `want` will never match, so the bound is spent and the case fails
        // with the mode it actually got.
        probe::wait_for(probe::POLL_BOUND, || {
            mode = controller.apply();
            (&mode == want).then_some(())
        });
        mode
    }

    /// The record path as the SCRIPT reports it, never one the test assembles.
    ///
    /// On macOS a tempdir is reached through `/var` and lives at `/private/var`, and
    /// `fleet-supervisor` answers `pwd -P`; a hand-built path never matches
    /// (`emacs/cerebro-test.el:8585-8589`, cb-os4).
    fn reported_record(controller: &SupervisorController) -> PathBuf {
        controller.record.clone().expect("the script reported a record path")
    }

    /// A lease this controller releases is genuinely released, not merely reported released.
    ///
    /// A real endpoint, a real bound listener and a real record, through the script that reports
    /// all three. Nothing else in the crate proves the release end to end — and with one window
    /// the release that matters is the one a process makes by exiting, which is what a successor
    /// binding the same endpoint is evidence of.
    #[test]
    fn a_released_lease_is_bindable_by_a_successor() {
        let (_dir, paths) = supervisor_consumer();
        let mut controller = SupervisorController::new(paths.clone(), Arc::new(RealCommands));

        assert_eq!(
            apply_until(&mut controller, &SupervisionMode::Supervising),
            SupervisionMode::Supervising
        );
        // Known only once a lease attempt has looked it up (cb-pd0f).
        let record = reported_record(&controller);
        let written = std::fs::read_to_string(&record).expect("the record exists once supervising");
        assert!(
            written.contains(&format!("\"pid\":{}", std::process::id())),
            "the record names this process, not {written}"
        );

        // `SupervisorLease`'s Drop takes the record with it - a record whose identity is its own.
        drop(controller);
        assert!(!record.exists(), "dropping the lease removes the record it wrote");

        // A SECOND, independent controller takes it.
        let mut successor = SupervisorController::new(paths.clone(), Arc::new(RealCommands));
        assert_eq!(
            apply_until(&mut successor, &SupervisionMode::Supervising),
            SupervisionMode::Supervising,
            "the released endpoint is bindable by another process"
        );
    }

    // --- the pinned bead, in the running program (cb-41r) --------------------------------------

    /// A `bd` that answers both the list and one bead's `show`.
    fn bd_answering_a_bead() -> cerebro_tui::readers::testing::FakeCommands {
        cerebro_tui::readers::testing::FakeCommands::new(|call| {
            if call.args.iter().any(|arg| arg == "show") {
                Ok(br#"[{"id":"cb-41r","description":"the description","design":"the design"}]"#
                    .to_vec())
            } else {
                Ok(br#"[{"id":"cb-41r","title":"Enter on a bead opens it","status":"in_progress","issue_type":"feature","priority":2,"assignee":"Rogue"}]"#.to_vec())
            }
        })
    }

    fn app_with_a_bead_under_the_cursor() -> App {
        let mut app = App::new();
        let commands: Commands = Arc::new(bd_answering_a_bead());
        let beads = cerebro_tui::readers::read_work(
            &nowhere().0,
            &Programs::default(),
            commands.as_ref(),
            &std::collections::BTreeSet::new(),
        );
        app.finish_work_refresh(beads, Utc::now());
        app.selected = Some("Rogue".to_string());
        app
    }

    #[test]
    fn a_pinned_bead_reaches_the_screen() {
        let mut app = app_with_a_bead_under_the_cursor();
        let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
        let host = SessionHost::default();
        let mut events = QueuedEvents::events(vec![
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Tab,
                crossterm::event::KeyModifiers::NONE,
            ),
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            ),
        ]);
        let detail = DetailWorker::spawn(
            nowhere().0,
            Programs::default(),
            Arc::new(bd_answering_a_bead()),
        );
        let workers = Workers { detail, ..test_workers() };
        let mut state = LoopState { host, ..test_state() };
        let config = test_config();
        let _ = run(&mut terminal, &mut events, &mut app, &workers, &mut state, &config, Utc::now);

        assert!(app.bead_detail().is_some(), "Enter pinned the bead");
        let screen: String = {
            let buffer = terminal.backend().buffer().clone();
            let area = buffer.area;
            (0..area.height)
                .map(|y| {
                    (0..area.width)
                        .map(|x| buffer.cell((x, y)).map(|c| c.symbol()).unwrap_or(" ").to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(screen.contains("cb-41r — P2 feature"), "{screen}");
        assert!(screen.contains("Enter on a bead opens it"), "{screen}");
    }

    #[test]
    fn pressing_s_drops_the_pinned_bead() {
        let mut app = app_with_a_bead_under_the_cursor();
        app.pin = Some(cerebro_tui::app::SessionPin::Bead(cerebro_tui::app::BeadDetail {
            bead: cerebro_tui::model::Bead {
                id: "cb-41r".into(),
                title: "Enter on a bead opens it".into(),
                status: "open".into(),
                issue_type: "feature".into(),
                labels: Vec::new(),
                priority: Some(2),
                updated_at: None,
                assignee: None,
                metadata: serde_json::Value::Null,
                external_ref: None,
            },
            body: cerebro_tui::app::DetailBody::Reading,
        }));
        let mut host = SessionHost::default();
        drive(
            &mut app,
            &mut host,
            &nowhere().0,
            vec![crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('s'),
                crossterm::event::KeyModifiers::NONE,
            )],
        );
        assert_eq!(app.pin, None, "s hands the pane back to the agent");
    }

    /// And `s` drops a pinned health REPORT too, not only a pinned bead (cb-xhu.4.2): `pin` holds
    /// one tenant, and "the pane is the agent's again" is the rule the navigator chose for this
    /// key. `f` and `k` leave either alone, and so do `F2` and `F3`.
    #[test]
    fn pressing_s_drops_the_pinned_health_report() {
        let mut app = app_with_a_bead_under_the_cursor();
        app.pin = Some(cerebro_tui::app::SessionPin::Health);
        let mut host = SessionHost::default();
        drive(
            &mut app,
            &mut host,
            &nowhere().0,
            vec![crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('s'),
                crossterm::event::KeyModifiers::NONE,
            )],
        );
        assert_eq!(app.pin, None, "s hands the pane back to the agent");
        assert!(!app.health_pinned());
    }

    /// `g` re-reads the pinned bead, and asks nothing at all when none is pinned.
    #[test]
    fn refresh_all_re_reads_only_a_pinned_bead() {
        let fake = Arc::new(bd_answering_a_bead());
        let detail = DetailWorker::spawn(nowhere().0, Programs::default(), fake.clone());
        let mut app = App::new();

        let workers = Workers { detail, ..test_workers() };
        dispatch(AppAction::RefreshAll, &mut app, &workers, &Utc::now);
        assert!(
            !fake.calls().iter().any(|call| call.args.iter().any(|a| a == "show")),
            "g with nothing pinned spawns no bd show"
        );

        app.pin = Some(cerebro_tui::app::SessionPin::Bead(cerebro_tui::app::BeadDetail {
            bead: cerebro_tui::model::Bead {
                id: "cb-41r".into(),
                title: "t".into(),
                status: "open".into(),
                issue_type: "feature".into(),
                labels: Vec::new(),
                priority: Some(2),
                updated_at: None,
                assignee: None,
                metadata: serde_json::Value::Null,
                external_ref: None,
            },
            body: cerebro_tui::app::DetailBody::Ready(Default::default()),
        }));
        dispatch(AppAction::RefreshAll, &mut app, &workers, &Utc::now);
        assert_eq!(
            app.bead_detail().unwrap().body,
            cerebro_tui::app::DetailBody::Reading,
            "and the pane says it is working"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if fake.calls().iter().any(|call| call.args.iter().any(|a| a == "show")) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("g never asked for the pinned bead");
    }

    /// A queued read that fails must report about ITS bead, never the one pinned by the time it
    /// answers: `request_with` is an unbounded channel, so two `Enter`s queue two reads.
    #[test]
    fn a_failed_read_names_its_own_bead() {
        let mut app = App::new();
        app.pin = Some(cerebro_tui::app::SessionPin::Bead(cerebro_tui::app::BeadDetail {
            bead: cerebro_tui::model::Bead {
                id: "cb-b".into(),
                title: "the second bead".into(),
                status: "open".into(),
                issue_type: "feature".into(),
                labels: Vec::new(),
                priority: Some(2),
                updated_at: None,
                assignee: None,
                metadata: serde_json::Value::Null,
                external_ref: None,
            },
            body: cerebro_tui::app::DetailBody::Reading,
        }));
        // cb-a's read failing after cb-b was pinned leaves cb-b's pane alone.
        app.finish_bead_read(
            "cb-a",
            Err(ReadError::Invalid { source: "bd".into(), message: "boom".into() }),
        );
        assert_eq!(
            app.bead_detail().unwrap().body,
            cerebro_tui::app::DetailBody::Reading,
            "the failure belonged to a bead nobody is reading"
        );
    }

    // ---- cb-ykz.2: one `stuck` line per occurrence -------------------------------------

    /// A `working` row whose turn ended STOOD seconds ago.
    fn stuck_fleet_row(name: &str, stood: i64, now: DateTime<Utc>) -> cerebro_tui::model::FleetRow {
        cerebro_tui::model::FleetRow {
            phase: Some("ci".into()),
            bead: Some("cb-ykz.2".into()),
            turn_ended: Some(now - chrono::Duration::seconds(stood)),
            ..stood_row(name, cerebro_tui::model::AgentKind::Implementer,
                        cerebro_tui::model::RowState::Working, stood, now)
        }
    }

    #[test]
    fn a_stuck_row_is_logged_once() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();

        let log_root = tempfile::tempdir().unwrap();
        let decisions = log_root.path().join(".cerebro/state/decisions.jsonl");
        let mut logger = Logger::new(log_root.path());
        logger.set_enabled(true);

        let mut app = lifecycle_app(supervising(), vec![stuck_fleet_row("Storm", 8 * 3600, now)]);
        for _ in 0..3 {
            supervise(&mut app, &mut host, &mut cerebro_tui::triggers::StartLedger::default(),
                      &mut logger, &paths, &BTreeMap::new(), now, Instant::now());
        }

        let written = std::fs::read_to_string(&decisions).unwrap_or_default();
        let lines: Vec<&str> = written.lines().filter(|l| l.contains("\"event\":\"stuck\"")).collect();
        assert_eq!(lines.len(), 1, "once per occurrence, not per tick: {written}");
        let line = lines[0];
        for field in ["\"agent\":\"Storm\"", "\"role\":", "\"state\":\"working\"",
                      "\"phase\":\"ci\"", "\"bead\":\"cb-ykz.2\"", "\"stuck_for\":28800"] {
            assert!(line.contains(field), "{field} missing from {line}");
        }
    }

    #[test]
    fn a_row_that_stops_being_stuck_can_be_logged_again() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();

        let log_root = tempfile::tempdir().unwrap();
        let decisions = log_root.path().join(".cerebro/state/decisions.jsonl");
        let mut logger = Logger::new(log_root.path());
        logger.set_enabled(true);

        let mut app = lifecycle_app(supervising(), vec![stuck_fleet_row("Storm", 8 * 3600, now)]);
        let mut tick = |app: &mut App, host: &mut SessionHost, logger: &mut Logger| {
            supervise(app, host, &mut cerebro_tui::triggers::StartLedger::default(),
                      logger, &paths, &BTreeMap::new(), now, Instant::now());
        };
        tick(&mut app, &mut host, &mut logger);

        // Recovered: a turn is running again.
        app.finish_refresh(
            Ok(vec![stood_row("Storm", cerebro_tui::model::AgentKind::Implementer,
                              cerebro_tui::model::RowState::Working, 60, now)]),
            now,
        );
        tick(&mut app, &mut host, &mut logger);

        // And stopped again.
        app.finish_refresh(Ok(vec![stuck_fleet_row("Storm", 8 * 3600, now)]), now);
        tick(&mut app, &mut host, &mut logger);

        let written = std::fs::read_to_string(&decisions).unwrap_or_default();
        let count = written.lines().filter(|l| l.contains("\"event\":\"stuck\"")).count();
        assert_eq!(count, 2, "a set never cleared logs a recovered session only once: {written}");
    }


    #[test]
    fn a_read_only_view_logs_no_stuck_line() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();

        let log_root = tempfile::tempdir().unwrap();
        let decisions = log_root.path().join(".cerebro/state/decisions.jsonl");
        let mut logger = Logger::new(log_root.path());
        logger.set_enabled(true);

        let read_only = cerebro_tui::supervisor::SupervisionMode::ReadOnly(
            cerebro_tui::supervisor::ReadOnlyReason::OwnedBy,
        );
        let mut app = lifecycle_app(read_only, vec![stuck_fleet_row("Storm", 8 * 3600, now)]);
        supervise(&mut app, &mut host, &mut cerebro_tui::triggers::StartLedger::default(),
                  &mut logger, &paths, &BTreeMap::new(), now, Instant::now());

        let written = std::fs::read_to_string(&decisions).unwrap_or_default();
        assert!(!written.contains("\"event\":\"stuck\""), "a view that decides nothing: {written}");
    }

    // --- the health reader's wiring (cb-xhu.4.2) -------------------------------------------------

    /// `g` re-asks the health reader out of band, the History line's shape exactly: nothing
    /// forces one otherwise, so there is no `AppAction` of its own — and it is also how the
    /// pinned report is refreshed, since `h` starts no read.
    #[test]
    fn g_asks_the_health_reader() {
        let mut app = App::new();
        let workers = test_workers();
        // Its first request goes out on the first dispatch, whatever the action.
        dispatch(AppAction::None, &mut app, &workers, &Utc::now);
        assert!(!app.health_due(std::time::Instant::now()), "the cadence was stamped");
        let first = settle_health(&workers, &mut app);

        // Well inside the five minutes: nothing asks on its own...
        dispatch(AppAction::None, &mut app, &workers, &Utc::now);
        assert!(workers.health.poll().is_none(), "no second request was made");

        // ...and `g` asks anyway.
        dispatch(AppAction::RefreshAll, &mut app, &workers, &Utc::now);
        let second = settle_health(&workers, &mut app);
        assert!(!first && !second, "pointed at nowhere, both requests fail");
    }

    /// Wait for the health worker's answer and land it, returning what it said.
    fn settle_health(workers: &Workers, app: &mut App) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(result) = workers.health.poll() {
                let ok = result.is_ok();
                app.finish_health_refresh(result, Utc::now());
                return ok;
            }
            assert!(std::time::Instant::now() < deadline, "the health worker never answered");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// A reader thread that has stopped is a failed refresh on screen rather than a silent
    /// `refreshing...` forever.
    #[test]
    fn a_dead_health_worker_lands_as_a_failed_refresh() {
        let mut app = App::new();
        let workers = Workers { health: dead_health_worker(), ..test_workers() };
        dispatch(AppAction::RefreshAll, &mut app, &workers, &Utc::now);
        match &app.health.content {
            cerebro_tui::app::PaneContent::Unavailable { error, .. } => {
                assert!(error.contains("health reader"), "{error}");
            }
            other => panic!("{other:?}"),
        }
    }

    // ---- cb-10d.5: the give key ------------------------------------------------------------

    fn given_handover(dir: &std::path::Path, name: &str, text: &str, age_secs: u64) {
        let file = dir.join(format!(".cerebro/state/{name}.handover"));
        std::fs::write(&file, text).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs))
            .unwrap();
    }

    #[test]
    fn a_given_handover_starts_its_agent_on_that_bead() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), r#"echo "$@" > "$0.args"; sleep 5"#);
        let mut logger = logging(dir.path());
        let now = Utc::now();
        let mut host = SessionHost::default();
        given_handover(dir.path(), "Rogue", "cb-x\ngiven\n", 0);
        let mut app = standby_app(
            supervising(),
            vec![implementer_row("Rogue", RowState::Dead)],
            None,
            now,
        );
        app.armed.clear();
        start_given(&mut app, &mut host, &mut StartLedger::default(), &mut logger, &paths, &implementer_roster(&["Rogue"]), now);
        assert_eq!(args_of(&dir.path().join("launch.args")), "Rogue --bead cb-x");
        assert_eq!(app.handed.get("Rogue").map(String::as_str), Some("cb-x"));
        assert!(app.armed.contains("Rogue"));
        let line = one_line(dir.path(), "decisions", "start");
        assert!(line.contains(r#""bead":"cb-x""#), "{line}");
        assert!(line.contains(r#""by":"navigator""#), "{line}");
        host.kill(&paths, "Rogue");
        settle_gone(&mut host, "Rogue");
    }

    /// The fingerprint of a producer pass that found BEAD alone on its queue.
    fn producer_print(bead: &str) -> Option<cerebro_tui::triggers::Fingerprint> {
        let mut work = cerebro_tui::model::partition_beads(Vec::new());
        work.assignable = vec![cerebro_tui::model::Candidate::new(bead, Some(2))];
        let facts = TriggerFacts::derive(&work, &[], &Default::default(), |_| false, triggers::GhAnswer::Unanswered, 1);
        triggers::fingerprint("producer", &facts)
    }

    /// Every start path records through `record_start`, so every shape a caller builds arms the
    /// name, notes the start in the ledger and writes one `start` line (cb-wklg; cb-op0 was a copy
    /// that did not arm). The table is the four callers' own argument shapes.
    #[test]
    fn record_start_records_every_start_shape() {
        let fingerprint = || producer_print("cb-a");
        // (caller, role, bead, reason, found, clear_failures)
        let shapes: [(&str, &str, Option<&str>, Option<&str>, bool, bool); 5] = [
            ("start_due", "producer", Some("cb-a"), Some("work is waiting"), true, false),
            ("start_due", "architect", None, Some("the hour is up"), false, false),
            ("start_given", "producer", Some("cb-a"), None, false, false),
            ("arm_and_autostart", "orchestrator", None, None, false, true),
            ("s", "producer", Some("cb-a"), None, false, true),
        ];
        for (caller, role, bead, reason, found, clear) in shapes {
            let dir = tempfile::tempdir().unwrap();
            let mut logger = logging(dir.path());
            let now = Utc::now();
            let mut app = App::with_supervision(supervising());
            let mut ledger = StartLedger::default();
            ledger.set_failures("Rogue", 2);
            // An older pass's fingerprint, which a start without one must drop.
            ledger.note_started("Rogue", now - chrono::Duration::seconds(3600), fingerprint());

            record_start(
                &mut app,
                &mut ledger,
                &mut logger,
                Started {
                    name: "Rogue",
                    role,
                    bead,
                    reason,
                    found: if found { fingerprint() } else { None },
                    clear_failures: clear,
                },
                now,
            );

            assert!(app.armed.contains("Rogue"), "{caller}: a start arms");
            assert_eq!(app.handed.get("Rogue").map(String::as_str), bead, "{caller}: handed iff a bead");
            assert_eq!(ledger.started_at("Rogue"), Some(now), "{caller}: the start is noted");
            assert_eq!(ledger.fingerprint("Rogue").is_some(), found, "{caller}: the fingerprint it was given");
            assert_eq!(ledger.failures("Rogue"), if clear { 0 } else { 2 }, "{caller}: failures cleared iff asked");
            let line = one_line(dir.path(), "decisions", "start");
            assert!(line.contains(&format!(r#""role":"{role}""#)), "{caller}: {line}");
            let by = if reason.is_some() { "trigger" } else { "navigator" };
            assert!(line.contains(&format!(r#""by":"{by}""#)), "{caller}: {line}");
            let logged_bead = bead.map_or("null".to_string(), |id| format!(r#""{id}""#));
            assert!(line.contains(&format!(r#""bead":{logged_bead}"#)), "{caller}: {line}");
        }
    }

    /// A start from a hand-given bead is a start like any other: the ledger records it, so the
    /// backoff counts from it and the unchanged-work fingerprint of an older pass is dropped
    /// (cb-wklg - the `a` key's copy of the start was the one that never called `note_started`).
    #[test]
    fn a_given_start_notes_its_start_in_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        given_handover(dir.path(), "Rogue", "cb-x\ngiven\n", 0);
        let mut app = standby_app(
            supervising(),
            vec![implementer_row("Rogue", RowState::Dead)],
            None,
            now,
        );
        let mut ledger = StartLedger::default();
        let earlier = now - chrono::Duration::seconds(3600);
        ledger.note_started(
            "Rogue",
            earlier,
            producer_print("cb-old"),
        );
        start_given(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &implementer_roster(&["Rogue"]), now);
        assert!(host.is_live("Rogue"), "the given bead was started");
        assert_eq!(ledger.started_at("Rogue"), Some(now), "the start is in the ledger");
        assert_eq!(ledger.fingerprint("Rogue"), None, "and the older pass's fingerprint is gone");
        host.kill(&paths, "Rogue");
        settle_gone(&mut host, "Rogue");
    }

    #[test]
    fn a_given_handover_waits_for_a_running_agent() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), r#"echo "$@" > "$0.args"; sleep 5"#);
        let now = Utc::now();
        let mut host = SessionHost::default();
        hosted(&mut host, &paths, "Rogue");
        given_handover(dir.path(), "Rogue", "cb-x\ngiven\n", 0);
        let mut app = standby_app(
            supervising(),
            vec![implementer_row("Rogue", RowState::Dead)],
            None,
            now,
        );
        start_given(&mut app, &mut host, &mut StartLedger::default(), &mut test_logger(), &paths, &implementer_roster(&["Rogue"]), now);
        assert!(!dir.path().join("launch.args").exists(), "nothing was launched");
        assert!(app.handed.is_empty());
        assert!(dir.path().join(".cerebro/state/Rogue.handover").exists(), "the handover is kept");
    }

    #[test]
    fn a_given_handover_is_never_an_orphan() {
        for (text, orphan) in [("cb-x\ngiven\n", false), ("cb-x\n", true)] {
            let dir = tempfile::tempdir().unwrap();
            let paths = scratch(dir.path(), "exit 0");
            let now = Utc::now();
            given_handover(dir.path(), "Rogue", text, 600);
            let mut app = standby_app(
                supervising(),
                vec![implementer_row("Rogue", RowState::Dead)],
                None,
                now,
            );
            give_back(&mut app, &SessionHost::default(), &mut test_logger(), &paths, &implementer_roster(&["Rogue"]), now);
            let out = app.take_outbox();
            if orphan {
                assert!(
                    matches!(
                        out.as_slice(),
                        [cerebro_tui::app::WriteRequest::Release {
                            cause: cerebro_tui::lifecycle::GiveBack::NeverStarted,
                            ..
                        }]
                    ),
                    "{out:?}"
                );
            } else {
                assert!(out.is_empty(), "a given handover is never given back: {out:?}");
            }
        }
    }

    #[test]
    fn a_given_start_that_fails_is_given_back() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "exit 2");
        // No launcher at all, so the start itself is refused.
        std::fs::remove_file(dir.path().join("launch")).unwrap();
        let now = Utc::now();
        let mut host = SessionHost::default();
        given_handover(dir.path(), "Rogue", "cb-x\ngiven\n", 0);
        let mut app = standby_app(
            supervising(),
            vec![implementer_row("Rogue", RowState::Dead)],
            None,
            now,
        );
        start_given(&mut app, &mut host, &mut StartLedger::default(), &mut test_logger(), &paths, &implementer_roster(&["Rogue"]), now);
        let out = app.take_outbox();
        assert!(
            matches!(
                out.as_slice(),
                [cerebro_tui::app::WriteRequest::Release {
                    cause: cerebro_tui::lifecycle::GiveBack::DidNotStart,
                    ..
                }]
            ),
            "{out:?}"
        );
        assert!(app.handed.is_empty());
    }

    #[test]
    fn start_due_does_not_restart_a_name_started_this_tick() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        let mut ledger = StartLedger::default();
        let mut app = standby_app(
            supervising(),
            vec![implementer_row("Rogue", RowState::Dead)],
            Some(planned_beads(2)),
            now,
        );
        assert_eq!(app.fleet_rows()[0].state, RowState::Standby);
        // Recorded without restating the rows: this tick's rows still read `Standby`.
        app.handed.insert("Rogue".into(), "cb-given".into());
        start_due(&mut app, &mut host, &mut ledger, &mut test_logger(), &paths, &no_spacing(), 1, &std::collections::BTreeMap::new(), &implementer_roster(&["Rogue"]), now);
        assert!(!host.is_live("Rogue"), "nobody was launched");
    }

    #[test]
    fn a_read_only_view_starts_no_given_agent() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scratch(dir.path(), "sleep 5");
        let now = Utc::now();
        let mut host = SessionHost::default();
        given_handover(dir.path(), "Rogue", "cb-x\ngiven\n", 0);
        let mut app = standby_app(
            SupervisionMode::ReadOnly(cerebro_tui::supervisor::ReadOnlyReason::OwnedBy),
            vec![implementer_row("Rogue", RowState::Dead)],
            None,
            now,
        );
        start_given(&mut app, &mut host, &mut StartLedger::default(), &mut test_logger(), &paths, &implementer_roster(&["Rogue"]), now);
        assert!(!host.is_live("Rogue"), "nobody was launched");
        assert!(app.handed.is_empty());
    }

    fn give_key_app(now: DateTime<Utc>) -> App {
        let bead = cerebro_tui::model::Bead {
            id: "cb-44b".into(),
            title: "work".into(),
            status: "open".into(),
            issue_type: "task".into(),
            labels: vec!["planned".into()],
            priority: Some(1),
            updated_at: None,
            assignee: None,
            metadata: serde_json::Value::Null,
            external_ref: None,
        };
        let mut app = standby_app(
            SupervisionMode::ReadOnly(cerebro_tui::supervisor::ReadOnlyReason::OwnedBy),
            vec![implementer_row("Rogue", RowState::Dead)],
            Some(cerebro_tui::model::WorkBuckets { planned: vec![bead], ..Default::default() }),
            now,
        );
        app.armed.insert("Rogue".into());
        app.reapply_standby();
        app.focus = cerebro_tui::app::PaneFocus::Work;
        app.work_cursor = Some(cerebro_tui::app::WorkCursor::Bead("cb-44b".into()));
        app
    }

    fn press(c: char) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(KeyCode::Char(c), crossterm::event::KeyModifiers::NONE)
    }

    #[test]
    fn a_in_the_work_pane_opens_and_q_closes_without_quitting() {
        let now = Utc::now();
        let mut app = give_key_app(now);
        let mut state = test_state();
        let config = test_config();
        assert_eq!(route_key(press('a'), &mut app, &mut state, &config, 10, now), AppAction::None);
        assert!(app.give.is_some(), "a opened the list");
        assert_eq!(route_key(press('q'), &mut app, &mut state, &config, 10, now), AppAction::None);
        assert!(app.give.is_none());
        assert!(!app.quit, "q closed the list and did not quit");
    }

    #[test]
    fn enter_in_the_list_logs_the_give_and_sends_the_write() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let mut app = give_key_app(now);
        let mut state = LoopState { logger: logging(dir.path()), ..test_state() };
        let config = test_config();
        route_key(press('a'), &mut app, &mut state, &config, 10, now);
        let enter = crossterm::event::KeyEvent::new(KeyCode::Enter, crossterm::event::KeyModifiers::NONE);
        let action = route_key(enter, &mut app, &mut state, &config, 10, now);
        assert_eq!(
            action,
            AppAction::Write(cerebro_tui::app::WriteRequest::Give {
                name: "Rogue".into(),
                bead: "cb-44b".into()
            })
        );
        let line = one_line(dir.path(), "decisions", "give");
        assert!(line.contains(r#""agent":"Rogue""#) && line.contains(r#""bead":"cb-44b""#), "{line}");
    }

    #[test]
    fn a_outside_the_work_pane_does_nothing() {
        let now = Utc::now();
        let mut app = give_key_app(now);
        app.focus = cerebro_tui::app::PaneFocus::Fleet;
        app.notice = None;
        route_key(press('a'), &mut app, &mut test_state(), &test_config(), 10, now);
        assert!(app.give.is_none());
        assert!(app.notice.is_none());
    }
}
