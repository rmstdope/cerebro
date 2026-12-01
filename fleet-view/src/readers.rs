//! Filesystem and subprocess I/O, kept apart from `crate::model`'s pure parsing/derivation.
//!
//! Read-only by construction: every function here reads a file or runs a read-only external
//! program (`scripts/roster`, `ps`, `bd --readonly`, `gh`) and returns data for `crate::model` to
//! parse. Nothing here writes a file, launches, stops, triggers, supervises, or cleans up state.
//!
//! That sentence is still true of THIS file, and `crate::lifecycle` exists so that it stays so:
//! since cb-kcs.2.3 the crate does write to the fleet's contracts - a stop flag, and the deletion
//! of a state file, which cb-kcs.3 made unattended - and every one of those writes lives there.
//! The one thing this module shares with it is the state-file path, which it asks
//! `lifecycle::state_file_path` for rather than spelling a second time. Since cb-kcs.5.1 the
//! same division holds for the sweeps: `read_sweeps` below runs the six read-only scripts and
//! takes the fleet snapshot they are judged against, `crate::sweeps` judges, and the one `bd`
//! that WRITES - the command behind a confirmed finding - is `lifecycle::run_finding`, which
//! spawns through this module's `CommandRunner` like every other command (cb-i1w), so this file
//! remains the only place a command is spawned.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use wait_timeout::ChildExt;

use chrono::{DateTime, Utc};

use crate::sweeps::{self, Candidate, Finding, LiveSession, Snapshot, Sweep};
use crate::model::{
    self, Bead, BeadDetailFields, BeadRecord, FleetRow, GhIssue, GhPull, GhSnapshot, ProcessRow, RosterEntry, StateInputs,
    StateObservation, StateRecord, WorkBuckets,
};

/// How long a reader's child may run before it is killed and reported as a failure.
///
/// A `roster` that blocks on a lock, or a `ps` that never returns, would otherwise leave the
/// screen saying `refreshing...` forever: the request is in flight, so no later tick can replace
/// it, and nothing on screen says anything is wrong. Five seconds is far longer than either
/// program has ever taken and short enough that the next five-second tick is the recovery.
/// The wall-clock bound every reader puts on its child.
///
/// Five seconds, and deliberately kept there: it is measurably thin on a loaded developer
/// machine — a two-line bash script has exceeded it beside three concurrent `cargo test` runs —
/// so a fleet building in its worktrees will show `Unavailable`/`Stale` panes while it does. That is the designed recovery — the next tick retries — and a longer bound
/// would trade a visible, self-healing pane for a screen that sits on `refreshing...` instead.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

/// How long either `bd` child may run. Thirty seconds, not `COMMAND_TIMEOUT`'s five: this is a
/// local database read, but it is a read of a *shared* Dolt board, and every agent in the fleet
/// runs `bd dolt pull` and `bd dolt push` on every pass while this view's own write worker pushes
/// on `x` and on every priority key. Measured on this board: a median of about half a second
/// quiet, and a p95 of six and a p100 of nine seconds while one `bd dolt pull` runs beside it. Five
/// seconds cut into that tail about ten times a day, and each cut was a Work pane silently a cycle
/// out of date. It is the same number `lifecycle::WRITE_TIMEOUT` gives the two `bd` writes, and it
/// is far under the 120s `cerebro-subprocess-timeout-seconds` the Emacs view gives the identical
/// query (`emacs/cerebro.el:1285`), which has never timed out on it.
const BD_TIMEOUT: Duration = Duration::from_secs(30);

/// Roots this crate reads from, supplied by the launcher (`cb-vyp.2`); this child does not
/// rediscover them itself.
#[derive(Clone, Debug)]
pub struct ReaderPaths {
    /// The enclosing working tree (a bead worktree's own checkout, or the main one).
    pub consumer_root: PathBuf,
    /// The checkout every worktree shares - where state files and `bd`'s database live
    /// (`scripts/work-beads:25-29`: a worktree-local `bd` query can silently read the wrong
    /// database, so this is mandatory rather than derived from `consumer_root`).
    pub shared_root: PathBuf,
    /// Where `scripts/roster` (and its siblings) live.
    pub scripts_dir: PathBuf,
}

/// The external programs this crate runs, injectable so tests never depend on - or mutate - the
/// developer's own `bd` database or process table.
#[derive(Clone, Debug)]
pub struct Programs {
    pub bd: PathBuf,
    pub ps: PathBuf,
    /// Injectable like the other two, and that is not decoration: it is the only thing that keeps
    /// this crate's tests off the network. A test that used the default would assert about the
    /// developer's own GitHub account, pass on their machine, and fail in CI - where `gh` is
    /// present and authenticated as somebody else entirely.
    pub gh: PathBuf,
    /// What opens a URL in the navigator's browser: `open` on macOS, `xdg-open` elsewhere.
    /// Injectable so a test never opens a browser on the developer's desktop.
    pub opener: PathBuf,
}

impl Default for Programs {
    fn default() -> Self {
        Self {
            bd: PathBuf::from("bd"),
            ps: PathBuf::from("ps"),
            gh: PathBuf::from("gh"),
            opener: PathBuf::from(if cfg!(target_os = "macos") { "open" } else { "xdg-open" }),
        }
    }
}

/// A `scripts/evidence-page` serving one bead's evidence (cb-zeih.6), killed and reaped when it is
/// dropped. It serves until then, so the page stays readable while the navigator reads it.
#[derive(Debug)]
pub struct EvidenceServer {
    child: std::process::Child,
}

impl EvidenceServer {
    /// Start PROGRAM in CWD and wait up to BOUND for the URL it prints as its first line. A child
    /// that exits, prints nothing, or says nothing in time is killed and the start is an error.
    pub fn start(
        program: &Path,
        args: &[&str],
        cwd: &Path,
        bound: Duration,
    ) -> Result<(Self, String), ReadError> {
        let source = || Invocation::new(program, args);
        let mut child = Command::new(program)
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| ReadError::Spawn { source: source(), message: error.to_string() })?;
        let stdout = child.stdout.take().expect("stdout was piped");
        let (first, url) = std::sync::mpsc::channel();
        // The first line goes back; the rest is drained so a chatty server never blocks on a
        // full pipe, and the thread ends when the child does.
        std::thread::spawn(move || {
            use std::io::BufRead;
            let mut reader = std::io::BufReader::new(stdout);
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let _ = first.send(line);
            let _ = std::io::copy(&mut reader, &mut std::io::sink());
        });
        let server = Self { child };
        match url.recv_timeout(bound) {
            Ok(line) if line.trim().starts_with("http") => Ok((server, line.trim().to_string())),
            Ok(_) => Err(ReadError::Invalid {
                source: source(),
                message: "it printed no URL".to_string(),
            }),
            Err(_) => Err(ReadError::Timeout { source: source(), seconds: bound.as_secs() }),
        }
    }
}

impl Drop for EvidenceServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The exact child a reader ran, in the words a person would type into a shell.
///
/// `ReadError` used to carry the program alone, so a line reading `bd did not answer within 30s`
/// could have come from any of four readers with four different argument lists. The screen still
/// shows the program alone (`Display` on `ReadError` is unchanged); this is what the LOG says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    program: String,
    args: Vec<String>,
}

impl Invocation {
    /// The program and the exact argument slice a reader passed to `CommandRunner::run`.
    pub fn new(program: &Path, args: &[&str]) -> Self {
        Self {
            program: program.display().to_string(),
            args: args.iter().map(|a| (*a).to_string()).collect(),
        }
    }

    /// The program alone - the discriminator `log::reader_context` matches the roster on, and
    /// what `ReadError`'s `Display` shows.
    pub fn program(&self) -> &str {
        &self.program
    }
}

/// `program`, then every argument, single-space separated. An argument that is empty or contains
/// whitespace is wrapped in single quotes; nothing else is quoted or escaped - this is a
/// diagnostic string, not a shell serialiser.
impl std::fmt::Display for Invocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.program)?;
        for arg in &self.args {
            if arg.is_empty() || arg.chars().any(char::is_whitespace) {
                write!(f, " '{arg}'")?;
            } else {
                write!(f, " {arg}")?;
            }
        }
        Ok(())
    }
}

/// A source that is not a program with arguments - `format!("the stop flag for {name}")` in
/// `lifecycle.rs`, and every test that writes `source: "bd".into()`. No arguments, so `Display`
/// is the string itself.
impl From<&str> for Invocation {
    fn from(source: &str) -> Self {
        Self { program: source.to_string(), args: Vec::new() }
    }
}

impl From<String> for Invocation {
    fn from(source: String) -> Self {
        Self { program: source, args: Vec::new() }
    }
}

/// One impure read gone wrong. Each variant keeps enough to diagnose it: which program or path,
/// and what it said.
#[derive(Debug)]
pub enum ReadError {
    Spawn { source: Invocation, message: String },
    Exit {
        source: Invocation,
        status: Option<i32>,
        stderr: String,
    },
    Invalid { source: Invocation, message: String },
    Timeout { source: Invocation, seconds: u64 },
    /// A sweep script that did not answer, in the words the header shows: `sweep-epics failed`.
    ///
    /// Its `Display` is deliberately shorter than every other variant's. The navigator chose one
    /// word for all three causes - a non-zero exit, the timeout, and output that is not the JSON
    /// array it promised - because the next move is the same for all three. The cause is not lost
    /// with it: `cause` carries the underlying failure's own words, and `main` writes THAT to
    /// `errors.jsonl` while the header shows the one word.
    Sweep { script: String, cause: String },
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn { source, message } => {
                write!(f, "could not run {}: {message}", source.program())
            }
            Self::Exit { source, status, stderr, .. } =>
                write!(f, "{} exited with status {status:?}: {stderr}", source.program()),
            Self::Invalid { source, message } =>
                write!(f, "{} produced invalid output: {message}", source.program()),
            Self::Timeout { source, seconds } =>
                write!(f, "{} did not answer within {seconds}s", source.program()),
            Self::Sweep { script, .. } => write!(f, "{script} failed"),
        }
    }
}

impl ReadError {
    /// The underlying failure's own words, for the log - the one thing `Display` does not say.
    ///
    /// `None` for every variant but `Sweep`, whose `Display` is one word by the navigator's own
    /// choice: everywhere else the message the header shows IS the cause.
    pub fn cause(&self) -> Option<&str> {
        match self {
            Self::Sweep { cause, .. } => Some(cause),
            _ => None,
        }
    }

    /// What goes in `errors.jsonl` - the one place the argv is said (cb-xhu.3).
    ///
    /// `Sweep` answers with its `cause`, which is what `main`'s sweep branch already writes; every
    /// other variant answers with its `Display` followed by `, running: <invocation>` when the
    /// invocation has arguments, and with the `Display` alone when it has none.
    pub fn log_message(&self) -> String {
        let source = match self {
            Self::Sweep { .. } => return self.cause().unwrap_or_default().to_string(),
            Self::Spawn { source, .. }
            | Self::Exit { source, .. }
            | Self::Invalid { source, .. }
            | Self::Timeout { source, .. } => source,
        };
        if source.args.is_empty() {
            self.to_string()
        } else {
            format!("{self}, running: {source}")
        }
    }
}

impl std::error::Error for ReadError {}

/// What a reader asks of the outside world: run this program, with these arguments, in this
/// directory, bounded by this wall clock, and give me its stdout - or the failure as itself.
///
/// The seam exists so that a test about PARSING never starts a process. Four separate patches in
/// this module - `c25701f`, `4e70768`, `dd3066d`, `fa52613` - were each a new wrapper around a
/// fixture spawn (a widened timeout, an `ETXTBSY` retry, a zombie poll) rather than a way of not
/// spawning at all, and every new reader test widened the window for the next one.
///
/// `RealCommands` is the only implementation production ever uses; `testing::FakeCommands`
/// answers from a table and records the argv, and `tests/command_runner.rs` proves the real one
/// against tracked fixture scripts, in its own process.
pub trait CommandRunner: Send + Sync {
    fn run(
        &self,
        program: &Path,
        args: &[&str],
        cwd: Option<&Path>,
        timeout: Duration,
    ) -> Result<Vec<u8>, ReadError>;
}

/// The runner that actually spawns - the only one that does.
///
/// Both pipes are drained on their own threads *before* anything waits: a child that fills a pipe
/// blocks writing while the parent blocks waiting, which is a deadlock no timeout can see, since
/// the child is not idle - it is running, waiting on us. A timed-out child is killed and then
/// waited for, so no zombie is left behind.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealCommands;

/// What a worker moves onto its own thread: a runner it does not own exclusively.
pub type Commands = std::sync::Arc<dyn CommandRunner>;

impl CommandRunner for RealCommands {
    fn run(
        &self,
        program: &Path,
        args: &[&str],
        cwd: Option<&Path>,
        timeout: Duration,
    ) -> Result<Vec<u8>, ReadError> {
    let invocation = Invocation::new(program, args);
    let spawn_failed = |e: std::io::Error| ReadError::Spawn {
        source: invocation.clone(),
        message: e.to_string(),
    };

    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    let mut child = command.spawn().map_err(spawn_failed)?;

    let mut stdout_pipe = child.stdout.take().expect("stdout was piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr was piped");
    let stdout_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buffer);
        buffer
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buffer);
        buffer
    });

    let waited = child.wait_timeout(timeout).map_err(spawn_failed)?;
    let status = match waited {
        Some(status) => status,
        None => {
            // Kill, then wait: killing alone leaves a zombie, and this process outlives every
            // refresh it makes.
            let _ = child.kill();
            let _ = child.wait();
            // A descendant may still hold either pipe open. Dropping the join handles lets the
            // worker return at the timeout boundary instead of waiting for that unrelated process.
            return Err(ReadError::Timeout {
                source: invocation,
                seconds: timeout.as_secs(),
            });
        }
    };

    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    if !status.success() {
        return Err(ReadError::Exit {
            source: invocation,
            status: status.code(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        });
    }
    Ok(stdout)
    }
}

/// The roster, via `<scripts_dir>/roster` - the one place the fleet is declared
/// (`emacs/cerebro.el:117-129`).
pub fn read_roster(
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
) -> Result<Vec<RosterEntry>, ReadError> {
    let program = paths.scripts_dir.join("roster");
    let args: &[&str] = &[];
    let stdout = commands.run(&program, args, Some(&paths.consumer_root), COMMAND_TIMEOUT)?;
    let text = String::from_utf8(stdout).map_err(|e| ReadError::Invalid {
        source: Invocation::new(&program, args),
        message: e.to_string(),
    })?;
    model::parse_roster(&text).map_err(|e| ReadError::Invalid {
        source: Invocation::new(&program, args),
        message: e.to_string(),
    })
}

/// The names `scripts/roster --autostart` lists, in file order - the agents this project wants
/// started as the view comes up.
pub fn read_autostart_names(
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
) -> Result<Vec<String>, ReadError> {
    read_roster_names(paths, "--autostart", commands)
}

/// The names `scripts/roster --standby` lists, in file order - ARMED without being started
/// (cb-98u). The other half of the same declaration.
pub fn read_standby_names(
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
) -> Result<Vec<String>, ReadError> {
    read_roster_names(paths, "--standby", commands)
}

/// One name per line, blank lines dropped. A read that fails is an error the caller reports and
/// treats as an empty list: a roster this view cannot read is a fleet it must not start guesses
/// from.
fn read_roster_names(
    paths: &ReaderPaths,
    flag: &str,
    commands: &dyn CommandRunner,
) -> Result<Vec<String>, ReadError> {
    let program = paths.scripts_dir.join("roster");
    let args = [flag];
    let stdout = commands.run(&program, &args, Some(&paths.consumer_root), COMMAND_TIMEOUT)?;
    let text = String::from_utf8(stdout).map_err(|e| ReadError::Invalid {
        source: Invocation::new(&program, &args),
        message: e.to_string(),
    })?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

/// What `scripts/project-conf` says about KEY: `Some` declared, `None` not declared, or the read
/// that failed. **Stdout only**, because `project-conf` prints which branch it took to stderr on
/// every call. It exits 0 for an absent key, so a non-zero exit is a failed read like a timeout.
fn read_declaration(
    paths: &ReaderPaths,
    key: &str,
    commands: &dyn CommandRunner,
) -> Result<Option<String>, ReadError> {
    let program = paths.scripts_dir.join("project-conf");
    let stdout = commands.run(&program, &[key], Some(&paths.consumer_root), COMMAND_TIMEOUT)?;
    let value = String::from_utf8_lossy(&stdout).trim().to_string();
    Ok((!value.is_empty()).then_some(value))
}

/// The complaint about a KEY that could not be read. The script is named without its directory:
/// the header is one line, and the full path would push the reason off it.
fn unreadable(paths: &ReaderPaths, key: &str, fallback: &str, error: &ReadError) -> String {
    let directory = format!("{}/", paths.scripts_dir.display());
    let error = error.to_string().replace(&directory, "");
    let error = error.lines().collect::<Vec<_>>().join(" ");
    format!("project.conf: {key} could not be read, using {fallback}: {error}")
}

/// The `role_start_spacing_<role>` each of ROLES declares, one `scripts/project-conf` call per
/// distinct role (`cerebro--project-spacing`).
///
/// A read that failed, and a value that is not a whole number of seconds, each leave the role on
/// its fallback and are returned beside the map, so the caller can say so out loud once.
///
/// Runs once, at startup - not per tick and not per row.
pub fn read_role_spacing(
    paths: &ReaderPaths,
    roles: &[&str],
    commands: &dyn CommandRunner,
) -> (BTreeMap<String, u64>, Vec<String>) {
    read_role_seconds(paths, "role_start_spacing_", roles, commands, |role| {
        match crate::triggers::default_spacing(role) {
            Some(seconds) => format!("{seconds}"),
            None => "no spacing".to_string(),
        }
    })
}

/// The `role_cadence_<role>` each of ROLES declares (cb-kmxs), by `read_role_spacing`'s
/// rules. ROLES are the cadence roles; a declaration's fallback is the built-in hour.
///
/// Runs once, at startup, beside `read_role_spacing`.
pub fn read_role_cadence(
    paths: &ReaderPaths,
    roles: &[&str],
    commands: &dyn CommandRunner,
) -> (BTreeMap<String, u64>, Vec<String>) {
    read_role_seconds(paths, "role_cadence_", roles, commands, |role| {
        match crate::triggers::cadence(role) {
            Some(seconds) => format!("{seconds}"),
            None => "no cadence".to_string(),
        }
    })
}

/// `<PREFIX><role>` for each distinct role of ROLES, as whole seconds, and the complaints about
/// the ones that could not be read or are not that; FALLBACK names what a role uses instead.
fn read_role_seconds(
    paths: &ReaderPaths,
    prefix: &str,
    roles: &[&str],
    commands: &dyn CommandRunner,
    fallback: impl Fn(&str) -> String,
) -> (BTreeMap<String, u64>, Vec<String>) {
    let mut declared = BTreeMap::new();
    let mut complaints = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for role in roles {
        if !seen.insert(role) {
            continue;
        }
        let key = format!("{prefix}{role}");
        let raw = match read_declaration(paths, &key, commands) {
            Ok(Some(raw)) => raw,
            Ok(None) => continue,
            Err(error) => {
                complaints.push(unreadable(paths, &key, &fallback(role), &error));
                continue;
            }
        };
        match crate::triggers::parse_spacing(&raw) {
            Ok(Some(seconds)) => {
                declared.insert((*role).to_string(), seconds);
            }
            Ok(None) => {}
            Err(bad) => complaints.push(format!(
                "project.conf: {key} is not a whole number of seconds (\"{bad}\"); using {}.",
                fallback(role)
            )),
        }
    }
    (declared, complaints)
}

/// The `planner_buffer_multiple` this project declares, and a complaint if it declared something
/// unusable. 1 when it declares none, which is today's rule (cb-3in).
///
/// By `read_role_spacing`'s rules: a failed read, and a value that is not a whole number above
/// zero, return a complaint beside the 1.
///
/// Runs once, at startup, beside `read_role_spacing` - not per tick and not per row.
pub fn read_ux_multiple(
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
) -> (usize, Option<String>) {
    let key = crate::triggers::UX_MULTIPLE_KEY;
    let raw = match read_declaration(paths, key, commands) {
        Ok(Some(raw)) => raw,
        Ok(None) => return (1, None),
        Err(error) => return (1, Some(unreadable(paths, key, "1", &error))),
    };
    match crate::triggers::parse_ux_multiple(&raw) {
        Ok(Some(multiple)) => (multiple, None),
        Ok(None) => (1, None),
        Err(bad) => (
            1,
            Some(format!(
                "project.conf: {key} is not a whole number above zero (\"{bad}\"); using 1."
            )),
        ),
    }
}

/// The project.conf key that sets the work pane's cadence in whole seconds (cb-u71s). ABSENT
/// means `app::WORK_REFRESH_INTERVAL`. It exists so a system suite can watch the pane refresh on
/// its own without sitting out half a minute; a consumer has no reason to declare it.
pub const WORK_REFRESH_KEY: &str = "work_refresh_seconds";

/// The `work_refresh_seconds` this project declares, and a complaint if it declared something
/// unusable, by `read_ux_multiple`'s rules. Zero is refused, not taken at face value: it
/// would run a whole `bd list` on every tick.
///
/// Runs once, at startup, beside `read_ux_multiple`.
pub fn read_work_refresh(
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
) -> (Duration, Option<String>) {
    let default = crate::app::WORK_REFRESH_INTERVAL;
    let raw = match read_declaration(paths, WORK_REFRESH_KEY, commands) {
        Ok(Some(raw)) => raw,
        Ok(None) => return (default, None),
        Err(error) => {
            let fallback = default.as_secs().to_string();
            return (default, Some(unreadable(paths, WORK_REFRESH_KEY, &fallback, &error)));
        }
    };
    match crate::triggers::parse_spacing(&raw) {
        Ok(Some(seconds)) if seconds > 0 => (Duration::from_secs(seconds), None),
        Ok(None) => (default, None),
        _ => (
            default,
            Some(format!(
                "project.conf: {WORK_REFRESH_KEY} is not a whole number above zero (\"{raw}\"); using {}.",
                default.as_secs()
            )),
        ),
    }
}

/// Where this checkout's supervision lease lives: the three answers `fleet-supervisor` gives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupervisorLocation {
    pub endpoint: SocketAddr,
    pub identity: String,
    pub record: PathBuf,
}

/// The lease's endpoint, identity and record, or `Ok(None)` when this checkout has no
/// `fleet-supervisor` at all (cb-pd0f).
///
/// The two are kept apart because they mean different things. A consumer whose submodule predates
/// the script has no lease for anybody to hold: that is the documented degrade, an answer. A
/// script that is there and did not answer - above all one that timed out under load - is a
/// failed read, and a failed read is never an empty answer: the error names the call that failed.
/// The three calls stop at the first failure, so a failing lookup costs one bound and not three.
pub fn read_supervisor_location(
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
) -> Result<Option<SupervisorLocation>, ReadError> {
    let program = paths.scripts_dir.join("fleet-supervisor");
    // `try_exists`, not `exists`: a metadata call that failed (EACCES) is a failed read, never
    // the silent degrade.
    match program.try_exists() {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(e) => {
            return Err(ReadError::Spawn {
                source: Invocation::new(&program, &[]),
                message: format!("cannot tell whether it exists: {e}"),
            })
        }
    }
    Ok(Some(SupervisorLocation {
        endpoint: read_supervisor_endpoint(paths, commands)?,
        identity: read_supervisor_identity(paths, commands)?,
        record: read_supervisor_record(paths, commands)?,
    }))
}

/// The loopback address this checkout's supervision lease lives at.
pub fn read_supervisor_endpoint(
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
) -> Result<SocketAddr, ReadError> {
    let program = paths.scripts_dir.join("fleet-supervisor");
    let args = ["--endpoint"];
    let stdout = commands.run(&program, &args, Some(&paths.consumer_root), COMMAND_TIMEOUT)?;
    let text = String::from_utf8_lossy(&stdout).trim().to_string();
    text.parse().map_err(|e: std::net::AddrParseError| ReadError::Invalid {
        source: Invocation::new(&program, &args),
        message: format!("{text:?} is not an address: {e}"),
    })
}

/// The canonical shared root this checkout supervises - the identity the record round-trips.
pub fn read_supervisor_identity(
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
) -> Result<String, ReadError> {
    let program = paths.scripts_dir.join("fleet-supervisor");
    let stdout = commands.run(&program, &["--identity"], Some(&paths.consumer_root), COMMAND_TIMEOUT)?;
    Ok(String::from_utf8_lossy(&stdout).trim().to_string())
}

/// Where the diagnostic record goes. Reading this creates nothing.
pub fn read_supervisor_record(
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
) -> Result<PathBuf, ReadError> {
    let program = paths.scripts_dir.join("fleet-supervisor");
    let stdout = commands.run(&program, &["--record"], Some(&paths.consumer_root), COMMAND_TIMEOUT)?;
    Ok(PathBuf::from(String::from_utf8_lossy(&stdout).trim().to_string()))
}

/// One `.cerebro/state/<name>.state.json` per ROSTER entry, under `paths.shared_root` - the
/// checkout every worktree shares (`agent-state`'s own `--shared` resolution).
///
/// `NotFound` is `Missing`; any other read failure or a parse failure is `Invalid` with the path
/// and the underlying error, so one bad file produces one explicit invalid row rather than
/// discarding it silently or, worse, treating it as healthy.
pub fn read_states(paths: &ReaderPaths, roster: &[RosterEntry]) -> StateInputs {
    let mut states = StateInputs::new();
    for entry in roster {
        // The path is spelled once, in `lifecycle`, which is also where it is deleted: two
        // spellings of one contract path is drift this repository has already paid for.
        let path = crate::lifecycle::state_file_path(paths, &entry.name);
        let observation = match std::fs::read_to_string(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => StateObservation::Missing,
            Err(e) => StateObservation::Invalid(format!("{}: {e}", path.display())),
            Ok(text) => match serde_json::from_str::<StateRecord>(&text) {
                Ok(record) => StateObservation::Parsed(record),
                Err(e) => StateObservation::Invalid(format!("{}: {e}", path.display())),
            },
        };
        states.insert(entry.name.clone(), observation);
    }
    states
}

/// Every system process, via `ps -axo pid=,ppid=,args=` - matching `cerebro--system-processes`'s
/// contract (`emacs/cerebro.el:3255-3271`), fed to the pure `model::parse_processes`.
pub fn read_processes(
    programs: &Programs,
    commands: &dyn CommandRunner,
) -> Result<Vec<ProcessRow>, ReadError> {
    let args = ["-axo", "pid=,ppid=,args="];
    let stdout = commands.run(&programs.ps, &args, None, COMMAND_TIMEOUT)?;
    let text = String::from_utf8(stdout).map_err(|e| ReadError::Invalid {
        source: Invocation::new(&programs.ps, &args),
        message: e.to_string(),
    })?;
    model::parse_processes(&text).map_err(|e| ReadError::Invalid {
        source: Invocation::new(&programs.ps, &args),
        message: e.to_string(),
    })
}

/// Every bead the panel partitions, via `bd --readonly -C <shared_root> list --status
/// open,in_progress,blocked,deferred,closed --json --brief` - matching `cerebro--bd-list-argv`
/// (`emacs/cerebro.el:4564-4571`). `--readonly` and the explicit `-C` are mandatory: `bd` answers
/// about whatever repository it runs in and defaults to open beads only
/// (`scripts/work-beads:17-29`).
pub fn read_beads(
    paths: &ReaderPaths,
    programs: &Programs,
    commands: &dyn CommandRunner,
) -> Result<Vec<Bead>, ReadError> {
    let root = paths.shared_root.to_string_lossy().into_owned();
    let args = [
        "--readonly",
        "-C",
        &root,
        "list",
        "--status",
        "open,in_progress,blocked,deferred,closed",
        "--json",
        "--brief",
    ];
    let stdout = commands.run(&programs.bd, &args, None, BD_TIMEOUT)?;
    serde_json::from_slice(&stdout).map_err(|e| ReadError::Invalid {
        source: Invocation::new(&programs.bd, &args),
        message: e.to_string(),
    })
}

/// One bead's long fields, via `bd --readonly -C <shared_root> show <id> --json`.
///
/// `--readonly` and the explicit `-C` are mandatory for `read_beads`' reason: `bd` answers about
/// whatever repository it runs in. It takes `BD_TIMEOUT` rather than `COMMAND_TIMEOUT`: the database
/// is local but shared, so this child waits behind whatever Dolt work the fleet is doing.
///
/// The reader does not carry the id back - its worker does, by pairing the id it was handed with
/// what this returned.
pub fn read_bead_detail(
    paths: &ReaderPaths,
    programs: &Programs,
    commands: &dyn CommandRunner,
    id: &str,
) -> Result<BeadDetailFields, ReadError> {
    let root = paths.shared_root.to_string_lossy().into_owned();
    let args = ["--readonly", "-C", &root, "show", id, "--json"];
    let stdout = commands.run(&programs.bd, &args, None, BD_TIMEOUT)?;
    model::parse_bead_detail(&stdout).map_err(|message| ReadError::Invalid {
        source: Invocation::new(&programs.bd, &args),
        message,
    })
}

/// Everything `bd show <id> --json` says about one bead, field for field, for a reader that shows
/// the whole of it (the web console's bead dialog). Same invocation as `read_bead_detail`; an
/// empty answer, or one that is not an object, is an error.
pub fn read_bead_record(
    paths: &ReaderPaths,
    programs: &Programs,
    commands: &dyn CommandRunner,
    id: &str,
) -> Result<BeadRecord, ReadError> {
    let root = paths.shared_root.to_string_lossy().into_owned();
    let args = ["--readonly", "-C", &root, "show", id, "--json"];
    let stdout = commands.run(&programs.bd, &args, None, BD_TIMEOUT)?;
    let invalid = |message: String| ReadError::Invalid {
        source: Invocation::new(&programs.bd, &args),
        message,
    };
    model::parse_bead_record(&stdout).map_err(|message| invalid(message))
}

/// The whole bead panel in one read: one `bd` answer, partitioned by `model::partition_beads`.
///
/// The only aggregate Work read there is, and the counterpart of `read_fleet` above. A failure of
/// any kind - a non-zero `bd`, a timed-out one, output that is not the JSON list it promised - is
/// returned as itself. `Ok(WorkBuckets::default())` would render as a pane of empty queues, which is a
/// fleet with nothing to do rather than a board nobody could read.
pub fn read_work(
    paths: &ReaderPaths,
    programs: &Programs,
    commands: &dyn CommandRunner,
    planning_roles: &BTreeSet<String>,
) -> Result<WorkBuckets, ReadError> {
    let mut buckets = model::partition_beads(read_beads(paths, programs, commands)?);
    buckets.assignable = read_assignable(paths, commands)?;
    buckets.bugfixable = read_bugfixable(paths, commands)?;
    buckets.second_look = read_second_look(paths, commands)?;
    model::apply_second_look(&mut buckets);
    // Sequential, on this one thread, in `BTreeSet` order: a pool would reorder which error is
    // reported. A failure fails the whole read, this module's standing rule (cb-10d.2.2).
    for role in planning_roles {
        buckets.candidates.insert(role.clone(), read_candidates(paths, commands, role)?);
    }
    Ok(buckets)
}

/// ROLE's candidates, via its script (`model::candidate_command`) in `scripts_dir`, on
/// `BD_TIMEOUT`. A non-planning role is `ReadError::Invalid` and runs nothing; a failed or
/// unparsable run is returned as itself - never an empty list, which would say there is nothing to
/// plan (cb-10d.2.2).
pub fn read_candidates(
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
    role: &str,
) -> Result<Vec<model::Candidate>, ReadError> {
    let Some((script, args)) = model::candidate_command(role) else {
        return Err(ReadError::Invalid {
            source: Invocation::new(&paths.scripts_dir, &[role]),
            message: format!("{role} is not a planning role"),
        });
    };
    let program = paths.scripts_dir.join(script);
    let stdout = commands.run(&program, args, None, BD_TIMEOUT)?;
    serde_json::from_slice(&stdout).map_err(|e| ReadError::Invalid {
        source: Invocation::new(&program, args),
        message: e.to_string(),
    })
}

/// The beads a builder ROLE may be handed, via `<scripts_dir>/assignable-beads` - the one place
/// that rule lives (cb-10d.1). Each bead's id and priority, in the script's order. A failure is
/// returned as itself: an empty list would say there is nothing to build.
pub fn read_assignable(
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
) -> Result<Vec<model::Candidate>, ReadError> {
    read_queue(paths, commands, "assignable-beads")
}

/// One queue script's `[{id, priority}]` answer, in its order, on `BD_TIMEOUT`. A failed or
/// unparsable run is returned as itself.
fn read_queue(
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
    script: &str,
) -> Result<Vec<model::Candidate>, ReadError> {
    let program = paths.scripts_dir.join(script);
    let args: [&str; 0] = [];
    let stdout = commands.run(&program, &args, None, BD_TIMEOUT)?;
    serde_json::from_slice(&stdout).map_err(|e| ReadError::Invalid {
        source: Invocation::new(&program, &args),
        message: e.to_string(),
    })
}

/// The beads a bugfixer may be handed, via `<scripts_dir>/bugfix-candidates`.
/// Each bead's id and priority, in the script's order. A failure is returned as itself: an empty
/// list would say there is no bug to fix.
pub fn read_bugfixable(
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
) -> Result<Vec<model::Candidate>, ReadError> {
    read_queue(paths, commands, "bugfix-candidates")
}

/// The open beads that need Psylocke's second look, via `<scripts_dir>/second-look-beads`.
/// Ids in the script's order, one id per line.
pub fn read_second_look(
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
) -> Result<Vec<String>, ReadError> {
    let program = paths.scripts_dir.join("second-look-beads");
    let args: [&str; 0] = [];
    let stdout = commands.run(&program, &args, None, BD_TIMEOUT)?;
    Ok(String::from_utf8_lossy(&stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

/// How long each `gh` child may run. Thirty seconds, not `COMMAND_TIMEOUT`'s five: these are
/// network calls, and a slow answer read as a failure would put `gh?` on two rows and drop both
/// roles to their hourly floor for something that was merely slow. Three children at thirty
/// seconds is ninety in the worst case, comfortably inside the ten-minute cadence, and the pane's
/// own in-flight slot is what stops a slow read from stacking. `M-x cerebro` allows 120s for the
/// same calls (`cerebro-subprocess-timeout-seconds`); this is shorter because it runs on a thread
/// the navigator is not waiting on and the next request is ten minutes away either way.
const GH_TIMEOUT: Duration = Duration::from_secs(30);

const GH_ISSUES_ARGV: [&str; 8] = [
    "issue", "list", "--state", "open", "--json", "number,updatedAt", "--limit", "100",
];
const GH_PRS_ARGV: [&str; 8] = [
    "pr", "list", "--state", "open", "--json", "number,author,isDraft,updatedAt", "--limit", "100",
];
const GH_ME_ARGV: [&str; 4] = ["api", "user", "-q", ".login"];

/// What is open on GitHub, and who the navigator is - one snapshot from three `gh` calls
/// (`emacs/cerebro.el:5749-5761`).
///
/// ME is the login this reader has already learnt, and it is an in/out parameter for one reason:
/// `gh api user` answers the same thing for the life of the process, so it is asked for until it
/// answers and then never again (`emacs/cerebro.el:5825-5834`). A failure of THAT call is not a
/// failure of the read - the two lists are what the triggers are made of - so it leaves ME where
/// it was and the snapshot carries whatever is known. Folding it in would turn "we do not know who
/// you are" into `gh?` on both rows when the issue half of Moira's trigger is perfectly
/// answerable without it. A failure of either LIST is returned as itself:
/// `Ok(GhSnapshot::default())` would say every issue is closed and nothing has moved, which is a
/// lie a trigger would act on.
///
/// `cwd` is `paths.consumer_root`, matching `cerebro--refresh-gh-when-due`'s `(cerebro--repo-root)`:
/// `gh` answers about the repository it is run in, and a worktree has the same remote as its main
/// checkout.
pub fn read_gh(
    paths: &ReaderPaths,
    programs: &Programs,
    me: &mut Option<String>,
    commands: &dyn CommandRunner,
) -> Result<GhSnapshot, ReadError> {
    let cwd = Some(paths.consumer_root.as_path());
    // One closure per argv, not one shared by two calls with different arguments: a log line that
    // confidently names the wrong call is worse than one that names neither (cb-xhu.3).
    let invalid = |argv: &'static [&'static str]| {
        move |e: serde_json::Error| ReadError::Invalid {
            source: Invocation::new(&programs.gh, argv),
            message: e.to_string(),
        }
    };
    let issues: Vec<GhIssue> =
        serde_json::from_slice(&commands.run(&programs.gh, &GH_ISSUES_ARGV, cwd, GH_TIMEOUT)?)
            .map_err(invalid(&GH_ISSUES_ARGV))?;
    let prs: Vec<GhPull> =
        serde_json::from_slice(&commands.run(&programs.gh, &GH_PRS_ARGV, cwd, GH_TIMEOUT)?)
            .map_err(invalid(&GH_PRS_ARGV))?;
    if me.is_none() {
        if let Ok(stdout) = commands.run(&programs.gh, &GH_ME_ARGV, cwd, GH_TIMEOUT) {
            let login = String::from_utf8_lossy(&stdout).trim().to_string();
            if !login.is_empty() {
                *me = Some(login);
            }
        }
    }
    Ok(GhSnapshot { issues, prs, me: me.clone() })
}

/// The whole fleet in one read: roster, every state file, the process table - fed to
/// `model::derive_fleet` against the SHARED root, which is both where the state files live and
/// what `scripts/launch` roots every session's marker sentence at (`scripts/agent-alive:61-107`).
///
/// One call rather than three, because a screen showing rows read at three different moments is a
/// screen that can show a bead in a row whose process scan predates the claim. A failure in
/// either subprocess is returned as itself: a fleet that could not be read is never an empty
/// fleet, which would read as "every agent is dead".
pub fn read_fleet(
    paths: &ReaderPaths,
    programs: &Programs,
    commands: &dyn CommandRunner,
) -> Result<Vec<FleetRow>, ReadError> {
    let roster = read_roster(paths, commands)?;
    let states = read_states(paths, &roster);
    let processes = read_processes(programs, commands)?;
    Ok(model::derive_fleet(
        &roster,
        &states,
        &processes,
        &paths.shared_root,
    ))
}

/// How long a sweep script may run. Twenty times `COMMAND_TIMEOUT`, and the same number
/// `cerebro-subprocess-timeout-seconds` (`emacs/cerebro.el:1285-1288`) uses: three of the six
/// `git fetch` from origin, so the thing being bounded here is a hang, not a slow answer. The
/// five-second bound would fail every sweep on a slow network, which reads as a broken script.
const SWEEP_TIMEOUT: Duration = Duration::from_secs(120);

/// A finding and the line the Sweeps section shows for it.
///
/// It carries the already-formatted label rather than the candidate it was judged from: the
/// candidate is needed for nothing else, and keeping it would put one in `App`'s state for the
/// lifetime of a pane. The label is computed on the worker thread, where the snapshot is.
#[derive(Clone, Debug, PartialEq)]
pub struct Judged {
    pub finding: Finding,
    pub label: String,
}

/// How long `scripts/fleet-history` may take. Thirty seconds: it reads two local JSONL files and
/// answers in well under a second on a real log, so this is a bound on a hang rather than a
/// budget - but it is not the five seconds the `bd` and `ps` reads get, because the log grows
/// without limit and `jq` walks all of it.
const HISTORY_TIMEOUT: Duration = Duration::from_secs(30);

/// `scripts/fleet-history --summary` - one row per (agent, state) over the default seven-day
/// window, exactly the call `cerebro--request-history` makes (`emacs/cerebro.el:1447-1449`): no
/// `--since` and no `--agent`.
///
/// Run from `paths.consumer_root`, like the sweep scripts: the script asks
/// `consumer-root --shared` for itself, and giving it the enclosing tree is what every other
/// script in this crate is given.
///
/// **A failure is never an empty answer.** `Ok(vec![])` is a fleet in which nothing is running,
/// which is an ordinary and reassuring screen; the script failing must not draw it. That includes
/// the ordinary failure on a machine that has never run the fleet, where the transitions log does
/// not exist and the script exits 1 with a message on stderr.
///
/// No `ReadError::Sweep`: its one-word `Display` is a sweep's, and the header's own red word for
/// this reader is written in `ui.rs`.
pub fn read_history(
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
) -> Result<Vec<model::HistoryRow>, ReadError> {
    let program = paths.scripts_dir.join("fleet-history");
    let args = ["--summary"];
    let stdout = commands.run(
        &program,
        &args,
        Some(&paths.consumer_root),
        HISTORY_TIMEOUT,
    )?;
    serde_json::from_slice(&stdout).map_err(|error| ReadError::Invalid {
        source: Invocation::new(&program, &args),
        message: error.to_string(),
    })
}

/// How long `scripts/fleet-health` may take. Thirty seconds, `HISTORY_TIMEOUT`'s own value and
/// for its reason: a `jq` walk over logs that grow without limit, and not a network call.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(30);

/// How long one `scripts/ship --sweep` may take. Five minutes: it makes a few `gh` calls per bead
/// being shipped and waits on nothing, and a sweep killed here is resumed by the next one.
const SHIP_TIMEOUT: Duration = Duration::from_secs(300);

/// One act of the ship sweep, as its line says it: `<outcome> <bead> #<pr> [<reason>]`, or
/// `failed board push: <reason>` for the one failure that is no bead's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShipAct {
    pub outcome: String,
    pub bead: Option<String>,
    pub pr: Option<u64>,
    pub reason: Option<String>,
}

impl ShipAct {
    fn parse(line: &str) -> Self {
        let (outcome, rest) = line.split_once(' ').unwrap_or((line, ""));
        let mut words = rest.splitn(3, ' ');
        let bead = words.next().unwrap_or("");
        let pr = words.next().and_then(|word| word.strip_prefix('#')).and_then(|n| n.parse().ok());
        // A line naming no pull request is not about a bead: all of it is the reason.
        let (bead, reason) = match pr {
            Some(_) => (Some(bead), words.next().unwrap_or("")),
            None => (None, rest),
        };
        Self {
            outcome: outcome.to_string(),
            bead: bead.map(str::to_string),
            pr,
            reason: (!reason.is_empty()).then(|| reason.to_string()),
        }
    }
}

/// `scripts/ship --sweep`: every bead handed to it taken one step (cb-tbrh). It writes the board
/// and GitHub, so only a supervising view asks for it. Run in the shared root.
///
/// A failure is an error, never no acts: an empty answer says nothing needed doing.
pub fn read_ship(paths: &ReaderPaths, commands: &dyn CommandRunner) -> Result<Vec<ShipAct>, ReadError> {
    let program = paths.scripts_dir.join("ship");
    let stdout = commands.run(&program, &["--sweep"], Some(&paths.shared_root), SHIP_TIMEOUT)?;
    Ok(String::from_utf8_lossy(&stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(ShipAct::parse)
        .collect())
}

/// `scripts/fleet-health --json` - the whole four-section report over its own default window
/// (cb-xhu.4.2). No `--since`: the view always runs the script's default.
///
/// Run from `paths.consumer_root`, like `read_history`: the script asks `consumer-root --shared`
/// for itself, and giving it the enclosing tree is what every other script in this crate is
/// given.
///
/// **A failure is never an empty answer.** `Ok(FleetHealth::default())` would draw a fleet in
/// perfect health that nobody could look at. That includes the ordinary failure on a machine that
/// has never run the fleet, where the logs do not exist and the script exits non-zero.
pub fn read_health(
    paths: &ReaderPaths,
    commands: &dyn CommandRunner,
) -> Result<model::FleetHealth, ReadError> {
    let program = paths.scripts_dir.join("fleet-health");
    let args = ["--json"];
    let stdout = commands.run(&program, &args, Some(&paths.consumer_root), HEALTH_TIMEOUT)?;
    serde_json::from_slice(&stdout).map_err(|error| ReadError::Invalid {
        source: Invocation::new(&program, &args),
        message: error.to_string(),
    })
}

/// The six sweeps, run in `Sweep::ALL` order, and the findings they justify.
///
/// The chain stops at the first script that does not answer and no later script is started -
/// `cerebro--request-sweeps-1`'s own rule (`emacs/cerebro.el:1419-1437`) - so at most one script
/// name is ever knowable, which is what lets the header name exactly one.
///
/// "Does not answer" is three things and they are one outcome: a non-zero exit, the timeout, and
/// output that is not the JSON array it promised. An empty `[]` is a real answer and not a
/// failure - `serde_json` tells the two apart for free, provided this never "helpfully" falls
/// back to an empty vector on a parse error.
///
/// The snapshot is taken AFTER the last script answers, never before the first: the fleet moves
/// while six scripts run, and a candidate judged against a fleet six scripts old is a finding
/// about a session that has since started.
pub fn read_sweeps(
    paths: &ReaderPaths,
    programs: &Programs,
    commands: &dyn CommandRunner,
) -> Result<Vec<Judged>, ReadError> {
    let mut outputs: Vec<(Sweep, Vec<Candidate>)> = Vec::new();
    for sweep in Sweep::ALL {
        let program = paths.scripts_dir.join(sweep.script());
        let failed = |cause: String| ReadError::Sweep { script: sweep.key().to_string(), cause };
        let args = ["--json"];
        let stdout = commands
            .run(&program, &args, Some(&paths.consumer_root), SWEEP_TIMEOUT)
            // `log_message`, not `Display`: a sweep script that timed out or exited non-zero names
            // its argv in the log like every other reader (cb-xhu.3).
            .map_err(|error| failed(error.log_message()))?;
        let candidates: Vec<Candidate> = serde_json::from_slice(&stdout).map_err(|error| {
            failed(format!("{invocation}: {error}", invocation = Invocation::new(&program, &args)))
        })?;
        outputs.push((sweep, candidates));
    }
    let snapshot = read_sweep_snapshot(paths, programs, commands, Utc::now())?;
    // The candidate comes back WITH the finding rather than being looked up by id afterwards:
    // two sweeps can list the same bead - an assigned bead with a stale verdict - so a lookup
    // across the four could answer the wrong sweep's candidate, and the evidence the labels print
    // would then come out `nil`.
    Ok(sweeps::findings_from(&outputs, &snapshot)
        .into_iter()
        .map(|(finding, candidate)| {
            let label = sweeps::label(&finding, candidate, &snapshot);
            Judged { finding, label }
        })
        .collect())
}

/// The fleet as `sweeps::Snapshot` wants it: every roster IMPLEMENTER whose state file parses and
/// whose pid is that agent's own session, plus the implementer names and the clock.
///
/// Liveness is `model::session_liveness` through `derive_fleet`, never a bare pid check - a
/// recycled pid would suppress a real finding here, which is the failure the marker sentence
/// exists to prevent.
///
/// It re-reads the roster and the process table the fleet pane read seconds ago, and that is
/// deliberate rather than an oversight: the snapshot must be taken AFTER the last script answers,
/// because the fleet moves while six scripts run and a candidate judged against a fleet six
/// scripts old is a finding about a session that has since started. Once per ten minutes, against
/// six subprocesses that ran first.
///
/// The names are the roster's IMPLEMENTERS alone, which is what `cerebro--roster` returns:
/// widening it to every agent would make `unassign` refuse to fire on any bead assigned to an
/// interactive agent's name - a silent nil, indistinguishable from a clean board.
fn read_sweep_snapshot(
    paths: &ReaderPaths,
    programs: &Programs,
    commands: &dyn CommandRunner,
    now: DateTime<Utc>,
) -> Result<Snapshot, ReadError> {
    let roster = read_roster(paths, commands)?;
    let states = read_states(paths, &roster);
    let processes = read_processes(programs, commands)?;
    let rows = model::derive_fleet(&roster, &states, &processes, &paths.shared_root);
    let implementers: Vec<String> = roster
        .iter()
        .filter(|entry| entry.kind == model::AgentKind::Implementer)
        .map(|entry| entry.name.clone())
        .collect();
    let live = rows
        .iter()
        .filter(|row| row.kind == model::AgentKind::Implementer)
        .filter_map(|row| {
            // A pid on the row means the state file parsed AND that pid is this agent's own
            // session - `cerebro--live-sessions`' rule, whatever the file then says.
            if row.pid.is_some() {
                return Some(LiveSession {
                    name: row.name.clone(),
                    state: Some(row.state.word().to_string()),
                    bead: row.bead.clone(),
                });
            }
            // A file that did not parse leaves `derive_fleet` no pid to report, and a running
            // session behind it. It is LIVE with no state, which is what the stalled sweep's
            // membership test needs: a half-written file must never become a finding against a
            // working implementer.
            model::any_live(&row.name, &paths.shared_root, &processes).then(|| LiveSession {
                name: row.name.clone(),
                state: None,
                bead: None,
            })
        })
        .collect();
    Ok(Snapshot { live, implementers, now })
}

/// Fixtures for this crate's own tests AND for the binary's: `main.rs` is a separate crate, so a
/// `#[cfg(test)]` item here would be invisible to it.
///
/// Nothing in here starts a process. That is the point of cb-x3u: a test about PARSING answers
/// from a table, and the real runner is proved once, in `tests/command_runner.rs`.
pub mod testing {
    use super::{CommandRunner, ReadError};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::Duration;

    /// One call a reader made - what it ran, with what, where, and under which bound.
    ///
    /// The timeout is recorded rather than ignored: `GH_TIMEOUT`'s thirty seconds used to be
    /// asserted by nothing at all, because a bash fixture cannot see the bound it was run under.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Call {
        pub program: PathBuf,
        pub args: Vec<String>,
        pub cwd: Option<PathBuf>,
        pub timeout: Duration,
    }

    /// A `CommandRunner` that runs nothing: it answers from a function the test supplied, and
    /// records every call, so the argv assertions that used to live inside a bash fixture's
    /// `want=`/`got=` comparison are made directly in Rust.
    ///
    /// `Mutex`, not `RefCell`: `CommandRunner` is `Send + Sync` because a worker moves it to
    /// another thread.
    pub struct FakeCommands {
        answer: Box<dyn Fn(&Call) -> Result<Vec<u8>, ReadError> + Send + Sync>,
        calls: Mutex<Vec<Call>>,
    }

    impl FakeCommands {
        /// Answer every call with this function, which sees the whole `Call` and so can dispatch
        /// on the program or the argv the way a fixture script's `case` used to.
        pub fn new(
            answer: impl Fn(&Call) -> Result<Vec<u8>, ReadError> + Send + Sync + 'static,
        ) -> Self {
            Self { answer: Box::new(answer), calls: Mutex::new(Vec::new()) }
        }

        /// Answer every call with the same stdout - the common case.
        pub fn always(stdout: impl Into<Vec<u8>>) -> Self {
            let stdout = stdout.into();
            Self::new(move |_| Ok(stdout.clone()))
        }

        /// Fail every call the same way.
        pub fn failing(error: impl Fn() -> ReadError + Send + Sync + 'static) -> Self {
            Self::new(move |_| Err(error()))
        }

        /// What was run, in order.
        pub fn calls(&self) -> Vec<Call> {
            self.calls.lock().expect("no test panics while holding this").clone()
        }
    }

    impl CommandRunner for FakeCommands {
        fn run(
            &self,
            program: &Path,
            args: &[&str],
            cwd: Option<&Path>,
            timeout: Duration,
        ) -> Result<Vec<u8>, ReadError> {
            let call = Call {
                program: program.to_path_buf(),
                args: args.iter().map(|a| (*a).to_string()).collect(),
                cwd: cwd.map(Path::to_path_buf),
                timeout,
            };
            self.calls.lock().expect("no test panics while holding this").push(call.clone());
            (self.answer)(&call)
        }
    }
}

/// Team decisions' two files under the shared root's `.cerebro/state` (cb-zeih.1): every change
/// `scripts/rules-gate` recorded in `rule-changes/`, and the decisions in `rule-decisions.jsonl`.
///
/// Neither existing is an empty queue - nothing has ever changed a rule document. Anything else
/// that cannot be read, a change record that is not JSON included, is an error, never fewer
/// changes: a change missing from the screen is one the navigator cannot decide, and `ship` waits
/// on it.
pub fn read_rule_queue(paths: &ReaderPaths) -> Result<crate::team_decisions::RuleQueue, ReadError> {
    use crate::team_decisions::{derive, parse_change, parse_decisions};
    let state = paths.shared_root.join(".cerebro/state");
    let invalid = |path: &Path, message: String| ReadError::Invalid {
        source: Invocation::new(path, &[]),
        message,
    };
    let dir = state.join("rule-changes");
    let mut changes = Vec::new();
    match std::fs::read_dir(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(invalid(&dir, e.to_string())),
        Ok(entries) => {
            for entry in entries {
                let path = entry.map_err(|e| invalid(&dir, e.to_string()))?.path();
                if path.extension().and_then(|x| x.to_str()) != Some("json") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).map_err(|e| invalid(&path, e.to_string()))?;
                changes.push(parse_change(&text).map_err(|e| invalid(&path, e))?);
            }
        }
    }
    let log = state.join(RULE_DECISIONS);
    let decisions = match std::fs::read_to_string(&log) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(invalid(&log, e.to_string())),
        Ok(text) => parse_decisions(&text),
    };
    Ok(derive(changes, &decisions))
}

/// The navigator's decisions, which `scripts/rules-gate` reads. Not `log.rs`'s `decisions.jsonl`.
const RULE_DECISIONS: &str = "rule-decisions.jsonl";

/// Append one decision to `rule-decisions.jsonl`, in one write. The navigator's own act, so it is
/// made whether or not this view supervises, like the board writes.
pub fn append_rule_decision(
    paths: &ReaderPaths,
    record: &crate::team_decisions::DecisionRecord,
) -> Result<(), String> {
    use std::io::Write;
    let state = paths.shared_root.join(".cerebro/state");
    std::fs::create_dir_all(&state).map_err(|e| format!("{}: {e}", state.display()))?;
    let log = state.join(RULE_DECISIONS);
    let line = crate::team_decisions::decision_line(record) + "\n";
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .and_then(|mut file| file.write_all(line.as_bytes()))
        .map_err(|e| format!("{}: {e}", log.display()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_evidence_server_answers_its_url_and_dies_with_its_handle() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let script = dir.path().join("serve");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho $$ > '{}'\nprintf 'http://127.0.0.1:4242\\n'\nexec sleep 30\n",
                pid_file.display()
            ),
        )
        .unwrap();
        let silent = dir.path().join("silent");
        std::fs::write(&silent, "#!/bin/sh\nexit 0\n").unwrap();
        for file in [&script, &silent] {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let (server, url) =
            super::EvidenceServer::start(&script, &["cb-1"], dir.path(), std::time::Duration::from_secs(10))
                .expect("the server prints its URL");
        assert_eq!(url, "http://127.0.0.1:4242");
        let pid = std::fs::read_to_string(&pid_file).unwrap().trim().to_string();
        let alive = |pid: &str| {
            std::process::Command::new("kill").args(["-0", pid]).status().unwrap().success()
        };
        assert!(alive(&pid), "it serves while its handle is held");
        drop(server);
        assert!(!alive(&pid), "dropping the handle ends it");

        assert!(
            super::EvidenceServer::start(&silent, &[], dir.path(), std::time::Duration::from_secs(10)).is_err(),
            "a child that ends without a URL is an error"
        );
    }

    fn rule_paths(dir: &Path) -> ReaderPaths {
        ReaderPaths {
            consumer_root: dir.to_path_buf(),
            shared_root: dir.to_path_buf(),
            scripts_dir: dir.to_path_buf(),
        }
    }

    #[test]
    fn rule_queue_reads_the_changes_and_the_decisions_written_beside_them() {
        use crate::team_decisions::{DecisionRecord, Verdict};
        let dir = tempfile::tempdir().unwrap();
        let paths = rule_paths(dir.path());
        assert_eq!(read_rule_queue(&paths).unwrap().count(), 0);
        let changes = dir.path().join(".cerebro/state/rule-changes");
        std::fs::create_dir_all(&changes).unwrap();
        for fp in ["a", "b"] {
            std::fs::write(
                changes.join(format!("{fp}.json")),
                format!(r#"{{"fingerprint":"{fp}","kind":"rules","pr":1{},"head":"h","bead":"cb-x","files":[".cerebro/security.md"],"diff":"+x","lines":1,"at":"2026-12-01T10:00:00Z"}}"#, if fp == "a" { "1" } else { "2" }),
            )
            .unwrap();
        }
        std::fs::write(changes.join("c.json.tmp.1"), "half").unwrap();
        let record = DecisionRecord {
            at: "2026-12-01T10:05:00Z".parse().unwrap(),
            fingerprint: "a".into(),
            verdict: Verdict::Approved,
        };
        append_rule_decision(&paths, &record).unwrap();
        let queue = read_rule_queue(&paths).unwrap();
        assert_eq!(queue.rules.iter().map(|c| c.fingerprint.as_str()).collect::<Vec<_>>(), ["b"]);
        assert_eq!(queue.decided[0].record, record);
    }

    #[test]
    fn a_rule_change_that_cannot_be_read_is_an_error_not_a_shorter_queue() {
        let dir = tempfile::tempdir().unwrap();
        let changes = dir.path().join(".cerebro/state/rule-changes");
        std::fs::create_dir_all(&changes).unwrap();
        std::fs::write(changes.join("bad.json"), "{ not json").unwrap();
        let error = read_rule_queue(&rule_paths(dir.path())).unwrap_err();
        assert!(error.to_string().contains("bad.json"), "{error}");
    }

    #[test]
    fn a_decision_that_cannot_be_written_says_why() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".cerebro"), "a file where the directory goes").unwrap();
        let record = crate::team_decisions::DecisionRecord {
            at: "2026-12-01T10:05:00Z".parse().unwrap(),
            fingerprint: "a".into(),
            verdict: crate::team_decisions::Verdict::Seen,
        };
        assert!(append_rule_decision(&rule_paths(dir.path()), &record).is_err());
    }

    use super::testing::{Call, FakeCommands};
    use super::*;
    use crate::partition_beads;

    /// Nothing in this module starts a process any more (cb-x3u). Every case below answers from
    /// a `FakeCommands`, which is why there is no `TEST_TIMEOUT`, no `retry_if_text_busy` and no
    /// `write_executable` here: those three were the accumulated cost of testing PARSING by
    /// spawning. The real runner is proved in `tests/command_runner.rs`, and the one case that
    /// must run this checkout's own `scripts/roster` is in `tests/reader_contracts.rs`.

    fn paths_at(root: &Path) -> ReaderPaths {
        ReaderPaths {
            consumer_root: root.to_path_buf(),
            shared_root: root.join("shared"),
            scripts_dir: root.join("scripts"),
        }
    }

    #[test]
    fn read_ship_runs_the_sweep_in_the_shared_root_and_reads_each_act() {
        let paths = paths_at(Path::new("/repo"));
        let fake = FakeCommands::always(
            "merged cb-a #7\nreturned cb-b #8 red after a re-run: Bash suites\nfailed board push: bd dolt push failed\n\n",
        );
        let acts = read_ship(&paths, &fake).unwrap();
        assert_eq!(
            acts,
            vec![
                ShipAct { outcome: "merged".into(), bead: Some("cb-a".into()), pr: Some(7), reason: None },
                ShipAct {
                    outcome: "returned".into(),
                    bead: Some("cb-b".into()),
                    pr: Some(8),
                    reason: Some("red after a re-run: Bash suites".into()),
                },
                ShipAct {
                    outcome: "failed".into(),
                    bead: None,
                    pr: None,
                    reason: Some("board push: bd dolt push failed".into()),
                },
            ]
        );
        let calls = fake.calls();
        assert_eq!(calls[0].program, Path::new("/repo/scripts/ship"));
        assert_eq!(calls[0].args, ["--sweep"]);
        assert_eq!(calls[0].cwd.as_deref(), Some(Path::new("/repo/shared")));
        assert_eq!(calls[0].timeout, SHIP_TIMEOUT);
    }

    #[test]
    fn a_ship_sweep_that_fails_is_never_an_empty_answer() {
        let fake = FakeCommands::failing(|| exit(1, "ship: the board could not be read"));
        assert!(read_ship(&paths_at(Path::new("/repo")), &fake).is_err());
    }

    fn exit(status: i32, stderr: &str) -> ReadError {
        ReadError::Exit {
            source: "fake".into(),
            status: Some(status),
            stderr: stderr.into(),
        }
    }

    /// `Invocation` renders the exact command line a reader ran, in the words a person could
    /// paste into a shell. The screen never shows it (cb-xhu.3); `errors.jsonl` does.
    #[test]
    fn invocation_renders_the_command_line() {
        assert_eq!(
            Invocation::new(Path::new("bd"), &["list", "--json"]).to_string(),
            "bd list --json"
        );
        assert_eq!(Invocation::new(Path::new("/x/roster"), &[]).to_string(), "/x/roster");
        assert_eq!(
            Invocation::new(Path::new("bd"), &["-C", "/a b/c"]).to_string(),
            "bd -C '/a b/c'"
        );
        assert_eq!(Invocation::new(Path::new("bd"), &[""]).to_string(), "bd ''");
        assert_eq!(Invocation::from("bd").program(), "bd");
        assert_eq!(Invocation::from("bd").to_string(), "bd");
        assert_eq!(Invocation::new(Path::new("bd"), &["list"]).program(), "bd");
    }

    /// The argv goes in the LOG and never on the screen (cb-xhu.3). `Display` is what a 40-column
    /// pane shows; `log_message` is what `errors.jsonl` gets.
    #[test]
    fn a_failed_read_names_its_argv_in_the_log_and_not_on_screen() {
        let timeout = ReadError::Timeout {
            source: Invocation::new(
                Path::new("bd"),
                &["--readonly", "-C", "/repo", "list", "--json"],
            ),
            seconds: 30,
        };
        assert_eq!(timeout.to_string(), "bd did not answer within 30s");
        assert_eq!(
            timeout.log_message(),
            "bd did not answer within 30s, running: bd --readonly -C /repo list --json"
        );

        let flag = ReadError::Spawn {
            source: "the stop flag for Rogue".into(),
            message: "denied".into(),
        };
        assert_eq!(flag.log_message(), flag.to_string());

        let sweep = ReadError::Sweep {
            script: "sweep-epics".into(),
            cause: "bd exited 1".into(),
        };
        assert_eq!(sweep.log_message(), "bd exited 1");
    }

    /// The argv in the log came from the READER, not from the runner: each error below is built by
    /// the reader's own parse arm, over a `FakeCommands` that answered successfully (cb-xhu.3).
    #[test]
    fn each_reader_names_its_own_arguments() {
        let paths = paths_at(Path::new("/consumer"));
        let programs = Programs::default();
        let garbage = FakeCommands::always("not json");

        let beads = read_beads(&paths, &programs, &garbage).unwrap_err().log_message();
        assert!(beads.contains("--status open,in_progress,blocked,deferred,closed"), "{beads}");
        assert!(beads.contains("--readonly"), "{beads}");

        let detail =
            read_bead_detail(&paths, &programs, &garbage, "cb-1").unwrap_err().log_message();
        assert!(detail.contains("show cb-1 --json"), "{detail}");

        let history = read_history(&paths, &garbage).unwrap_err().log_message();
        assert!(history.contains("--summary"), "{history}");

        let mut me = Some("nav".to_string());
        let gh = read_gh(&paths, &programs, &mut me, &garbage).unwrap_err().log_message();
        assert!(gh.contains(GH_ISSUES_ARGV[0]), "{gh}");
        assert!(
            !gh.contains(GH_PRS_ARGV[5]),
            "the issues call must not be named as the pull request call: {gh}"
        );

        // `parse_processes` refuses this, so the error is `read_processes`' own.
        let ps_broken = FakeCommands::always("not a process table at all");
        let ps = read_processes(&programs, &ps_broken).unwrap_err().log_message();
        assert!(ps.contains("-axo"), "{ps}");
        assert!(ps.contains("pid=,ppid=,args="), "{ps}");

        let endpoint = read_supervisor_endpoint(&paths, &garbage).unwrap_err().log_message();
        assert!(endpoint.contains("--endpoint"), "{endpoint}");

        let standby = read_standby_names(&paths, &FakeCommands::always(vec![0xff]))
            .unwrap_err()
            .log_message();
        assert!(standby.contains("--standby"), "{standby}");

        // A sweep's `Display` is one word by the navigator's choice, so its argv reaches the log
        // through `cause` rather than through the `, running:` half.
        let sweep = read_sweeps(&paths, &programs, &garbage).unwrap_err().log_message();
        assert!(sweep.contains("--json"), "{sweep}");

        // The roster takes no arguments, so its log line has no `running:` half at all.
        let roster_broken = FakeCommands::always("Rogue implementer extra fourth word");
        let roster = read_roster(&paths, &roster_broken).unwrap_err();
        assert_eq!(roster.log_message(), roster.to_string());
    }

    fn ids(beads: &[Bead]) -> Vec<&str> {
        beads.iter().map(|b| b.id.as_str()).collect()
    }

    /// The seam itself: a reader runs the program it is meant to, with the argv it is meant to,
    /// in the directory it is meant to, under the bound it is meant to - and parses what came
    /// back. Everything the bash fixtures used to check with `want=`/`got=`, checked in Rust.
    #[test]
    fn readers_run_through_the_injected_runner() {
        let fake = FakeCommands::always("Xavier\tplanner\tinteractive\n");
        let paths = paths_at(Path::new("/consumer"));

        let roster = read_roster(&paths, &fake).unwrap();
        assert_eq!(roster.len(), 1);
        assert_eq!(roster[0].name, "Xavier");

        let calls = fake.calls();
        assert_eq!(calls.len(), 1, "one program, run once");
        assert!(calls[0].program.ends_with("roster"), "{:?}", calls[0].program);
        assert!(calls[0].args.is_empty());
        assert_eq!(calls[0].cwd.as_deref(), Some(paths.consumer_root.as_path()));
        assert_eq!(calls[0].timeout, Duration::from_secs(5));
    }


    #[test]
    fn state_files_surface_missing_invalid_and_parsed_rows() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join(".cerebro/state");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(
            state_dir.join("Parsed.state.json"),
            r#"{"state":"working","phase":"build","bead":"cb-1","since":"2026-01-01T00:00:00Z","phase_since":null,"pid":42,"turn_ended":"2026-01-01T00:05:00Z"}"#,
        )
        .unwrap();
        std::fs::write(state_dir.join("Invalid.state.json"), "{ not json").unwrap();
        // "Missing" gets no file at all.

        let paths = ReaderPaths {
            consumer_root: dir.path().to_path_buf(),
            shared_root: dir.path().to_path_buf(),
            scripts_dir: dir.path().to_path_buf(),
        };
        let roster = vec![
            RosterEntry { name: "Parsed".into(), role: "r".into(), kind: model::AgentKind::Interactive },
            RosterEntry { name: "Invalid".into(), role: "r".into(), kind: model::AgentKind::Interactive },
            RosterEntry { name: "Missing".into(), role: "r".into(), kind: model::AgentKind::Interactive },
        ];
        let states = read_states(&paths, &roster);

        match states.get("Parsed").unwrap() {
            StateObservation::Parsed(record) => {
                assert_eq!(record.state, "working");
                assert_eq!(record.pid, 42);
                // The reader's own contract case for cb-ykz.1's field, against a real file.
                assert_eq!(
                    record.turn_ended,
                    Some("2026-01-01T00:05:00Z".parse::<DateTime<Utc>>().unwrap())
                );
            }
            other => panic!("expected Parsed, got {other:?}"),
        }
        match states.get("Invalid").unwrap() {
            StateObservation::Invalid(message) => assert!(message.contains("Invalid.state.json")),
            other => panic!("expected Invalid, got {other:?}"),
        }
        assert_eq!(states.get("Missing"), Some(&StateObservation::Missing));
    }

    #[test]
    fn padded_ps_output_feeds_process_derivation() {
        let fake = FakeCommands::always(
            "    1     0 /sbin/launchd\n  123     1 some prog --flag a  b\n",
        );
        let rows = read_processes(&Programs::default(), &fake).unwrap();
        assert_eq!(
            rows,
            vec![
                ProcessRow { pid: 1, ppid: Some(0), args: "/sbin/launchd".into() },
                ProcessRow { pid: 123, ppid: Some(1), args: "some prog --flag a  b".into() },
            ]
        );

        // `cerebro--system-processes`'s own argv, and no working directory: `ps` answers about
        // the machine, not about a checkout.
        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].args, vec!["-axo", "pid=,ppid=,args="]);
        assert_eq!(calls[0].cwd, None);
    }

    #[test]
    fn ps_exit_failure_preserves_stderr() {
        let fake = FakeCommands::failing(|| exit(3, "ps: boom"));
        let err = read_processes(&Programs::default(), &fake).unwrap_err();
        match err {
            ReadError::Exit { status, stderr, .. } => {
                assert_eq!(status, Some(3));
                assert!(stderr.contains("boom"));
            }
            other => panic!("expected Exit, got {other:?}"),
        }
    }

    /// A spawn failure passes through as itself; invalid UTF-8 becomes the READER's own
    /// `Invalid`, because decoding is the reader's job and not the runner's.
    #[test]
    fn readers_report_spawn_and_decode_failures() {
        let spawn_failed = FakeCommands::failing(|| ReadError::Spawn {
            source: "/does/not/exist/ps".into(),
            message: "No such file or directory".into(),
        });
        assert!(matches!(
            read_processes(&Programs::default(), &spawn_failed),
            Err(ReadError::Spawn { .. })
        ));

        let not_utf8 = FakeCommands::always(vec![0xff]);
        assert!(matches!(
            read_processes(&Programs::default(), &not_utf8),
            Err(ReadError::Invalid { .. })
        ));
    }



    /// cb-pd0f: a checkout with no `fleet-supervisor` at all is the documented degrade - an
    /// answer, not a failure - and nothing is run to find that out.
    #[test]
    fn supervisor_location_is_absent_without_the_script() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths_at(dir.path());
        let commands = FakeCommands::always("127.0.0.1:20001\n");
        assert!(matches!(read_supervisor_location(&paths, &commands), Ok(None)));
        assert!(commands.calls().is_empty(), "absence is a file test, not a spawn");
    }

    fn with_supervisor_script(root: &Path) -> ReaderPaths {
        let paths = paths_at(root);
        std::fs::create_dir_all(&paths.scripts_dir).expect("scripts dir");
        std::fs::write(paths.scripts_dir.join("fleet-supervisor"), "").expect("script");
        paths
    }

    /// All three answers, from the three calls the existing readers make.
    #[test]
    fn supervisor_location_answers_all_three() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = with_supervisor_script(dir.path());
        let commands = FakeCommands::new(|call| {
            Ok(match call.args[0].as_str() {
                "--endpoint" => b"127.0.0.1:20001\n".to_vec(),
                "--identity" => b"/repos/x\n".to_vec(),
                "--record" => b"/repos/x/.cerebro/state/supervisor.json\n".to_vec(),
                other => panic!("unexpected {other}"),
            })
        });
        let found = read_supervisor_location(&paths, &commands).expect("ok").expect("present");
        assert_eq!(found.endpoint, "127.0.0.1:20001".parse().unwrap());
        assert_eq!(found.identity, "/repos/x");
        assert_eq!(found.record, PathBuf::from("/repos/x/.cerebro/state/supervisor.json"));
    }

    /// A present script that did not answer is an ERROR naming the call, never the degrade, and
    /// the lookup stops at the first failure so a failing tick costs one bound, not three.
    #[test]
    fn supervisor_location_failure_names_the_call() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = with_supervisor_script(dir.path());
        let commands = FakeCommands::new(|call| {
            let args: Vec<&str> = call.args.iter().map(String::as_str).collect();
            Err(ReadError::Timeout { source: Invocation::new(&call.program, &args), seconds: 5 })
        });
        let error = read_supervisor_location(&paths, &commands).unwrap_err();
        let message = error.log_message();
        assert!(message.contains("fleet-supervisor --endpoint"), "{message}");
        assert!(message.contains("did not answer within 5s"), "{message}");
        assert_eq!(commands.calls().len(), 1, "the lookup stops at its first failure");
    }

    /// A reader that cannot run at all is an error, never a guess. Fail-open here is the one
    /// failure cb-kcs.1 exists to refuse.
    #[test]
    fn a_missing_supervisor_script_is_an_error_not_a_default() {
        let paths = paths_at(Path::new("/consumer"));
        let missing = FakeCommands::failing(|| ReadError::Spawn {
            source: "fleet-supervisor".into(),
            message: "No such file or directory".into(),
        });
        assert!(read_supervisor_endpoint(&paths, &missing).is_err());
    }

    /// The panel's whole `bd` argv, which `--readonly` and the explicit `-C <shared root>` are
    /// mandatory parts of: `bd` answers about whatever repository it runs in and defaults to open
    /// beads only (`scripts/work-beads:17-29`).
    fn bd_argv(shared: &Path) -> Vec<String> {
        [
            "--readonly",
            "-C",
            shared.to_string_lossy().as_ref(),
            "list",
            "--status",
            "open,in_progress,blocked,deferred,closed",
            "--json",
            "--brief",
        ]
        .iter()
        .map(|a| (*a).to_string())
        .collect()
    }

    #[test]
    fn bd_reader_uses_shared_root_all_statuses_and_readonly() {
        let fake = FakeCommands::always(
            r#"[{"id":"cb-1","title":"t","status":"open","issue_type":"feature","labels":[],"priority":1,"updated_at":null,"assignee":null}]"#,
        );
        let paths = paths_at(Path::new("/consumer"));
        let beads = read_beads(&paths, &Programs::default(), &fake).unwrap();
        assert_eq!(beads.len(), 1);
        assert_eq!(beads[0].id, "cb-1");
        assert_eq!(partition_beads(beads).unplanned.len(), 1);

        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].args, bd_argv(&paths.shared_root));
        assert_eq!(calls[0].timeout, BD_TIMEOUT);
    }

    /// Thirty seconds, not `COMMAND_TIMEOUT`'s five. The board is shared, so this child waits behind
    /// every `bd dolt pull` and `bd dolt push` the fleet makes: measured on this board, a median near
    /// half a second and a p100 near nine while one pull runs beside it. Five cut into that tail about
    /// ten times a day, and each cut was a Work pane silently a cycle out of date - which the pane
    /// cannot show, since a `Stale` snapshot is drawn exactly like a fresh one.
    #[test]
    fn the_bd_reads_are_bounded_for_a_contended_board_not_a_quiet_one() {
        assert_eq!(BD_TIMEOUT, Duration::from_secs(30));
        assert_ne!(
            BD_TIMEOUT, COMMAND_TIMEOUT,
            "the general bound is not this child's bound"
        );
    }

    #[test]
    fn bd_reader_reports_invalid_json() {
        let paths = paths_at(Path::new("/consumer"));
        assert!(matches!(
            read_beads(&paths, &Programs::default(), &FakeCommands::always("")),
            Err(ReadError::Invalid { .. })
        ));
    }

    /// A non-zero `bd` is preserved as itself. That the argv it refuses on is the panel's own is
    /// `bd_reader_uses_shared_root_all_statuses_and_readonly`'s claim, and since cb-x3u it is
    /// made against `fake.calls()` rather than inside a fixture's `want=`/`got=`.
    #[test]
    fn bd_reader_preserves_a_non_zero_exit() {
        let paths = paths_at(Path::new("/consumer"));
        let fake = FakeCommands::failing(|| exit(2, "bd: refusing"));
        let err = read_beads(&paths, &Programs::default(), &fake).unwrap_err();
        match err {
            ReadError::Exit { status, stderr, .. } => {
                assert_eq!(status, Some(2));
                assert!(stderr.contains("refusing"));
            }
            other => panic!("expected Exit, got {other:?}"),
        }
    }

    // --- cb-vyp.2: the aggregate fleet read ------------------------------------------------------

    /// A roster, a REAL state file and a `ps` table that agree, read in one call: the row for a
    /// state file whose pid carries this consumer's marker is the state file's own, and the row
    /// for an agent with neither is dead.
    ///
    /// The state file stays a real file in a `TempDir`: `read_states` reads files and starts no
    /// process, so no fake covers it and it was never part of the defect cb-x3u removed. The
    /// marker is built by `model::marker_sentence`, never typed - which is also why this case
    /// stays a UNIT test: that function is `pub(crate)`, and this crate spells the sentence in
    /// one file, which `scripts/marker-readers` holds it to.
    #[test]
    fn fleet_reader_composes_roster_states_and_processes() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        std::fs::create_dir_all(shared.join(".cerebro/state")).unwrap();
        std::fs::write(
            shared.join(".cerebro/state/Xavier.state.json"),
            r#"{"state":"working","phase":"plan","bead":"cb-kcs","since":"2026-01-01T00:00:00Z","phase_since":"2026-01-01T00:10:00Z","pid":4242}"#,
        )
        .unwrap();

        let marker = format!("claude {}", model::marker_sentence("Xavier", &shared));
        let ps_table = format!(" 4242     1 {marker}\n");
        let fake = FakeCommands::new(move |call: &Call| {
            if call.program.ends_with("roster") {
                Ok(b"Xavier\tplanner\tinteractive\nStorm\timplementer\timplementer\n".to_vec())
            } else {
                Ok(ps_table.clone().into_bytes())
            }
        });

        let paths = ReaderPaths {
            consumer_root: dir.path().to_path_buf(),
            shared_root: shared,
            scripts_dir: dir.path().join("scripts"),
        };
        let rows = read_fleet(&paths, &Programs::default(), &fake).unwrap();

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "Xavier");
        assert_eq!(rows[0].state, model::RowState::Working);
        assert_eq!(rows[0].phase.as_deref(), Some("plan"));
        assert_eq!(rows[0].bead.as_deref(), Some("cb-kcs"));
        assert_eq!(rows[0].sessions, 1);
        assert_eq!(rows[1].name, "Storm");
        assert_eq!(rows[1].state, model::RowState::Dead);
    }

    /// Every way the aggregate read can fail comes back as a failure. `Ok(vec![])` would render
    /// as a fleet in which every agent is dead - the most alarming screen this view can draw, and
    /// a lie.
    #[test]
    fn fleet_reader_failure_is_not_an_empty_snapshot() {
        let paths = paths_at(Path::new("/consumer"));

        // `ps` fails: the roster read succeeded, and the fleet is still unavailable rather than a
        // roster's worth of dead rows.
        let ps_broken = FakeCommands::new(|call: &Call| {
            if call.program.ends_with("roster") {
                Ok(b"Xavier\tplanner\tinteractive\n".to_vec())
            } else {
                Err(ReadError::Exit {
                    source: "ps".into(),
                    status: Some(3),
                    stderr: "ps: boom".into(),
                })
            }
        });
        match read_fleet(&paths, &Programs::default(), &ps_broken) {
            Err(ReadError::Exit { status, stderr, .. }) => {
                assert_eq!(status, Some(3));
                assert!(stderr.contains("boom"));
            }
            other => panic!("expected the ps failure, got {other:?}"),
        }

        // The roster fails: the same, and the error still names the roster.
        let roster_broken = FakeCommands::new(|call: &Call| {
            if call.program.ends_with("roster") {
                Err(ReadError::Exit {
                    source: Invocation::new(&call.program, &[]),
                    status: Some(2),
                    stderr: "roster: refusing".into(),
                })
            } else {
                Ok(Vec::new())
            }
        });
        match read_fleet(&paths, &Programs::default(), &roster_broken) {
            Err(ReadError::Exit { status, source, .. }) => {
                assert_eq!(status, Some(2));
                assert!(source.program().ends_with("roster"), "expected the roster to be named: {source}");
            }
            other => panic!("expected the roster failure, got {other:?}"),
        }
    }

    // --- cb-vyp.3: the aggregate work read -------------------------------------------------------

    /// One bead per bucket, from the one answer the panel gets.
    const BUCKETED_BEADS: &str = r#"[
      {"id":"cb-claimed","title":"being built","status":"in_progress","issue_type":"feature","labels":[],"priority":1,"updated_at":null,"assignee":"Cyclops"},
      {"id":"cb-planned","title":"ready","status":"open","issue_type":"feature","labels":["planned"],"priority":2,"updated_at":null,"assignee":null},
      {"id":"cb-held","title":"mid-plan","status":"open","issue_type":"feature","labels":[],"priority":2,"updated_at":null,"assignee":"Xavier"},
      {"id":"cb-new","title":"filed","status":"open","issue_type":"bug","labels":[],"priority":4,"updated_at":null,"assignee":null},
      {"id":"cb-human","title":"parked","status":"open","issue_type":"feature","labels":["human"],"priority":2,"updated_at":null,"assignee":null},
      {"id":"cb-merged","title":"landed","status":"closed","issue_type":"feature","labels":[],"priority":1,"updated_at":"2026-01-01T00:00:00Z","assignee":null},
      {"id":"cb-epic","title":"a family","status":"open","issue_type":"epic","labels":[],"priority":1,"updated_at":null,"assignee":null},
      {"id":"cb-epic.1","title":"a child, so the epic above is bookkeeping","status":"in_progress","issue_type":"feature","labels":[],"priority":1,"updated_at":null,"assignee":"Rogue"}]"#;

    #[test]
    fn work_reader_returns_the_partitioned_single_bd_answer() {
        let fake = FakeCommands::always(BUCKETED_BEADS);
        let paths = paths_at(Path::new("/consumer"));

        let work = read_work(&paths, &Programs::default(), &fake, &BTreeSet::new()).unwrap();
        assert_eq!(ids(&work.claimed), ["cb-claimed", "cb-epic.1"]);
        assert_eq!(ids(&work.planned), ["cb-planned"]);
        assert_eq!(ids(&work.being_planned), ["cb-held"]);
        assert_eq!(ids(&work.unplanned), ["cb-new"]);
        assert_eq!(ids(&work.paused), ["cb-human"]);
        assert_eq!(ids(&work.merged), ["cb-merged"]);

        // Exactly one `bd` run, with the panel's whole argv - the shared root, every status,
        // `--readonly` and `--brief`.
        // Exactly one `bd list`, one assignable-beads queue, bugfix-candidates and
        // second-look-beads scripts.
        let calls = fake.calls();
        assert_eq!(
            calls.len(),
            4,
            "one `bd` answer, one assignable queue, one bugfix-candidates read, and one second-look read"
        );
        assert_eq!(calls[0].args, bd_argv(&paths.shared_root));
    }

    #[test]
    fn read_work_carries_the_assignable_beads_in_the_scripts_order() {
        let paths = paths_at(Path::new("/consumer"));
        let script = paths.scripts_dir.join("assignable-beads");
        let bugfix_script = paths.scripts_dir.join("bugfix-candidates");
        let second_look_script = paths.scripts_dir.join("second-look-beads");
        let answers = script.clone();
        let bugfix = bugfix_script.clone();
        let second_look = second_look_script.clone();
        let fake = FakeCommands::new(move |call: &Call| {
            if call.program == answers {
                Ok(br#"[{"id":"cb-b","priority":0},{"id":"cb-a","priority":1}]"#.to_vec())
            } else if call.program == bugfix {
                Ok(b"[]".to_vec())
            } else if call.program == second_look {
                Ok(b"".to_vec())
            } else {
                Ok(BUCKETED_BEADS.as_bytes().to_vec())
            }
        });

        let work = read_work(&paths, &Programs::default(), &fake, &BTreeSet::new()).unwrap();
        assert_eq!(
            work.assignable,
            [model::Candidate::new("cb-b", Some(0)), model::Candidate::new("cb-a", Some(1))]
        );
        let calls = fake.calls();
        let args: Vec<Vec<String>> = calls
            .iter()
            .filter(|c| c.program == script)
            .map(|c| c.args.clone())
            .collect();
        assert_eq!(args, vec![Vec::<String>::new()]);
    }

    #[test]
    fn read_work_carries_second_look_ids_in_the_scripts_order() {
        let paths = paths_at(Path::new("/consumer"));
        let assignable_script = paths.scripts_dir.join("assignable-beads");
        let bugfix_script = paths.scripts_dir.join("bugfix-candidates");
        let second_look_script = paths.scripts_dir.join("second-look-beads");
        let second_look = second_look_script.clone();
        let fake = FakeCommands::new(move |call: &Call| {
            if call.program == assignable_script || call.program == bugfix_script {
                Ok(b"[]".to_vec())
            } else if call.program == second_look {
                Ok(b"cb-jny\ncb-ak9\n".to_vec())
            } else {
                Ok(BUCKETED_BEADS.as_bytes().to_vec())
            }
        });

        let work = read_work(&paths, &Programs::default(), &fake, &BTreeSet::new()).unwrap();
        assert_eq!(work.second_look, ["cb-jny", "cb-ak9"]);
    }

    /// cb-10d.2.2: the work read runs each asked planning role's candidate script, and only those.
    #[test]
    fn read_work_lists_each_asked_planning_roles_candidates() {
        let paths = paths_at(Path::new("/consumer"));
        let plan = paths.scripts_dir.join("plan-candidates");
        let stage = paths.scripts_dir.join("stage-candidates");
        let assignable = paths.scripts_dir.join("assignable-beads");
        let bugfix = paths.scripts_dir.join("bugfix-candidates");
        let second_look = paths.scripts_dir.join("second-look-beads");
        let (plan_c, stage_c) = (plan.clone(), stage.clone());
        let fake = FakeCommands::new(move |call: &Call| {
            if call.program == assignable {
                Ok(b"[]".to_vec())
            } else if call.program == bugfix {
                Ok(b"[]".to_vec())
            } else if call.program == second_look {
                Ok(b"".to_vec())
            } else if call.program == plan_c {
                Ok(br#"[{"id":"cb-p","priority":1}]"#.to_vec())
            } else if call.program == stage_c && call.args == ["ux"] {
                Ok(br#"[{"id":"cb-u","priority":0},{"id":"cb-v","priority":null}]"#.to_vec())
            } else {
                Ok(BUCKETED_BEADS.as_bytes().to_vec())
            }
        });
        let roles: BTreeSet<String> = ["ux"].iter().map(|r| r.to_string()).collect();

        let work = read_work(&paths, &Programs::default(), &fake, &roles).unwrap();
        assert_eq!(
            work.candidates.get("ux"),
            Some(&vec![
                model::Candidate::new("cb-u", Some(0)),
                model::Candidate::new("cb-v", None),
            ])
        );
        assert!(!work.candidates.contains_key("planner"), "a role not asked for is absent");
        let calls = fake.calls();
        assert!(calls.iter().all(|c| c.program != plan), "plan-candidates was not asked for");
        let stage_args: Vec<Vec<String>> =
            calls.iter().filter(|c| c.program == stage).map(|c| c.args.clone()).collect();
        assert_eq!(stage_args, vec![vec!["ux".to_string()]]);
    }

    #[test]
    fn a_failed_candidate_read_fails_the_work_read() {
        let paths = paths_at(Path::new("/consumer"));
        let stage = paths.scripts_dir.join("stage-candidates");
        let assignable = paths.scripts_dir.join("assignable-beads");
        let bugfix = paths.scripts_dir.join("bugfix-candidates");
        let second_look = paths.scripts_dir.join("second-look-beads");
        let fake = FakeCommands::new(move |call: &Call| {
            if call.program == stage {
                Err(exit(1, "stage-candidates: work-beads failed"))
            } else if call.program == assignable {
                Ok(b"[]".to_vec())
            } else if call.program == bugfix {
                Ok(b"[]".to_vec())
            } else if call.program == second_look {
                Ok(b"".to_vec())
            } else {
                Ok(BUCKETED_BEADS.as_bytes().to_vec())
            }
        });
        let roles: BTreeSet<String> = ["ux".to_string()].into_iter().collect();
        assert!(read_work(&paths, &Programs::default(), &fake, &roles).is_err());
    }

    #[test]
    fn no_planning_roles_runs_no_candidate_script() {
        let paths = paths_at(Path::new("/consumer"));
        let fake = FakeCommands::new(|call: &Call| {
            if call.program.ends_with("assignable-beads")
                || call.program.ends_with("bugfix-candidates")
                || call.program.ends_with("second-look-beads")
            {
                Ok(b"[]".to_vec())
            } else {
                Ok(BUCKETED_BEADS.as_bytes().to_vec())
            }
        });
        let work = read_work(&paths, &Programs::default(), &fake, &BTreeSet::new()).unwrap();
        assert!(work.candidates.is_empty());
        assert_eq!(
            fake.calls().len(),
            4,
            "bd list, assignable-beads, bugfix-candidates and second-look-beads, nothing else"
        );
    }

    #[test]
    fn read_candidates_refuses_a_role_that_is_not_a_planning_role() {
        let paths = paths_at(Path::new("/consumer"));
        let fake = FakeCommands::always("[]");
        assert!(matches!(read_candidates(&paths, &fake, "verifier"), Err(ReadError::Invalid { .. })));
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn a_failed_assignable_read_fails_the_work_read() {
        let paths = paths_at(Path::new("/consumer"));
        let script = paths.scripts_dir.join("assignable-beads");
        let bugfix = paths.scripts_dir.join("bugfix-candidates");
        let second_look = paths.scripts_dir.join("second-look-beads");
        let fake = FakeCommands::new(move |call: &Call| {
            if call.program == script {
                Err(exit(1, "assignable-beads: bd ready failed"))
            } else if call.program == bugfix {
                Ok(b"[]".to_vec())
            } else if call.program == second_look {
                Ok(b"".to_vec())
            } else {
                Ok(BUCKETED_BEADS.as_bytes().to_vec())
            }
        });
        assert!(read_work(&paths, &Programs::default(), &fake, &BTreeSet::new()).is_err());
    }

    /// A `bd` that exits non-zero is a failure, not a set of empty queues: an empty board and an
    /// unreadable one are opposite screens.
    #[test]
    fn work_reader_preserves_bd_failure() {
        let paths = paths_at(Path::new("/consumer"));
        let fake = FakeCommands::failing(|| exit(1, "bd list failed: database is locked"));
        match read_work(&paths, &Programs::default(), &fake, &BTreeSet::new()) {
            Err(ReadError::Exit { status, stderr, .. }) => {
                assert_eq!(status, Some(1));
                assert!(stderr.contains("database is locked"), "{stderr}");
            }
            other => panic!("expected the bd failure, got {other:?}"),
        }
    }

    #[test]
    fn work_reader_rejects_invalid_json() {
        let paths = paths_at(Path::new("/consumer"));
        assert!(matches!(
            read_work(&paths, &Programs::default(), &FakeCommands::always("bd: nothing to list\n"), &BTreeSet::new()),
            Err(ReadError::Invalid { .. })
        ));
    }

    /// A `bd` that never answers surfaces as the timeout it was, not as an empty board: without
    /// the bound the Work pane would say `refreshing...` forever, since the request is in flight
    /// and no later tick replaces it. That the timed-out child is also KILLED AND REAPED is the
    /// runner's own contract, proved in `tests/command_runner.rs`.
    #[test]
    fn work_reader_timeout_kills_and_reaps_bd() {
        let paths = paths_at(Path::new("/consumer"));
        let fake = FakeCommands::failing(|| ReadError::Timeout {
            source: "/somewhere/bd".into(),
            seconds: 5,
        });
        match read_work(&paths, &Programs::default(), &fake, &BTreeSet::new()) {
            Err(ReadError::Timeout { seconds, source }) => {
                assert_eq!(seconds, 5);
                assert!(source.program().ends_with("bd"), "the failure names the program: {source}");
            }
            other => panic!("expected Timeout, got {other:?}"),
        }
    }

    // --- the roster's declaration and the project's spacing (cb-kcs.4.1) -----------------------

    #[test]
    fn the_roster_declares_what_to_start_and_what_to_arm() {
        let paths = paths_at(Path::new("/consumer"));
        let fake = FakeCommands::new(|call: &Call| match call.args.first().map(String::as_str) {
            Some("--autostart") => Ok(b"Cyclops\nRogue\n".to_vec()),
            Some("--standby") => Ok(b"Xavier\nBeast\n".to_vec()),
            _ => Ok(b"Cyclops\timplementer\timplementer\n".to_vec()),
        });

        assert_eq!(
            read_autostart_names(&paths, &fake).unwrap(),
            vec!["Cyclops".to_string(), "Rogue".to_string()]
        );
        assert_eq!(
            read_standby_names(&paths, &fake).unwrap(),
            vec!["Xavier".to_string(), "Beast".to_string()]
        );

        // One flag each, and nothing else: two reads of one declaration.
        let calls = fake.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].args, vec!["--autostart"]);
        assert_eq!(calls[1].args, vec!["--standby"]);
    }

    #[test]
    fn a_project_conf_read_that_fails_keeps_the_default_and_names_the_key() {
        let paths = paths_at(Path::new("/consumer"));
        let timed_out = FakeCommands::new(|call: &Call| match call.args[0].as_str() {
            "role_start_spacing_verifier" => Ok(b"45\n".to_vec()),
            key => Err(ReadError::Timeout {
                source: Invocation::new(Path::new("/consumer/scripts/project-conf"), &[key]),
                seconds: 5,
            }),
        });
        let complaint = |key: &str, default: &str| {
            format!(
                "project.conf: {key} could not be read, using {default}: project-conf did not answer within 5s"
            )
        };

        let (declared, complaints) =
            read_role_spacing(&paths, &["producer", "verifier"], &timed_out);
        assert_eq!(declared, BTreeMap::from([("verifier".to_string(), 45)]));
        assert_eq!(complaints, vec![complaint("role_start_spacing_producer", "30")]);
        assert_eq!(
            read_ux_multiple(&paths, &timed_out),
            (1, Some(complaint("planner_buffer_multiple", "1")))
        );
        assert_eq!(
            read_work_refresh(&paths, &timed_out),
            (crate::app::WORK_REFRESH_INTERVAL, Some(complaint(WORK_REFRESH_KEY, "30")))
        );

        // A non-zero exit is a failed read too, said on one line.
        let refused = FakeCommands::failing(|| exit(2, "the declaration\nhas moved\n"));
        assert_eq!(
            read_ux_multiple(&paths, &refused).1.as_deref(),
            Some(
                "project.conf: planner_buffer_multiple could not be read, using 1: fake exited with status Some(2): the declaration has moved"
            )
        );
    }

    #[test]
    fn project_conf_declares_the_role_spacing_and_names_a_bad_one() {
        let paths = paths_at(Path::new("/consumer"));
        let fake = FakeCommands::new(|call: &Call| match call.args.first().map(String::as_str) {
            Some("role_start_spacing_planner") => Ok(b"45\n".to_vec()),
            Some("role_start_spacing_producer") => Ok(b"30s\n".to_vec()),
            _ => Ok(b"\n".to_vec()),
        });

        let (declared, complaints) = read_role_spacing(
            &paths,
            &["planner", "producer", "verifier", "orchestrator"],
            &fake,
        );
        assert_eq!(declared.get("planner"), Some(&45));
        assert_eq!(declared.get("orchestrator"), None);
        // A value that is not a whole number of seconds is a third answer, said out loud once.
        assert_eq!(declared.get("producer"), None);
        assert_eq!(
            complaints,
            vec![
                "project.conf: role_start_spacing_producer is not a whole number of seconds (\"30s\"); using 30.".to_string()
            ]
        );
    }

    #[test]
    fn project_conf_declares_the_role_cadence_and_names_a_bad_one() {
        let paths = paths_at(Path::new("/consumer"));
        let fake = FakeCommands::new(|call: &Call| match call.args.first().map(String::as_str) {
            Some("role_cadence_architect") => Ok(b"60\n".to_vec()),
            Some("role_cadence_qa") => Ok(b"1h\n".to_vec()),
            _ => Ok(b"\n".to_vec()),
        });

        let (declared, complaints) =
            read_role_cadence(&paths, &["architect", "qa", "reviewer", "user-feedback"], &fake);
        assert_eq!(declared.get("architect"), Some(&60));
        assert_eq!(declared.get("user-feedback"), None);
        assert_eq!(declared.get("qa"), None);
        assert_eq!(
            complaints,
            vec![
                "project.conf: role_cadence_qa is not a whole number of seconds (\"1h\"); using 3600.".to_string()
            ]
        );
        assert!(fake.calls().iter().all(|call| call.args.len() == 1), "one key per call");
    }

    #[test]
    fn project_conf_declares_the_ux_multiple_and_names_a_bad_one() {
        let paths = paths_at(Path::new("/consumer"));
        let declared = FakeCommands::new(|_: &Call| Ok(b"2\n".to_vec()));
        assert_eq!(read_ux_multiple(&paths, &declared), (2, None));

        let bad = FakeCommands::new(|_: &Call| Ok(b"0\n".to_vec()));
        assert_eq!(
            read_ux_multiple(&paths, &bad),
            (
                1,
                Some(
                    "project.conf: planner_buffer_multiple is not a whole number above zero (\"0\"); using 1."
                        .to_string()
                )
            )
        );

        // Nothing declared: 1.
        let absent = FakeCommands::new(|_: &Call| Ok(b"\n".to_vec()));
        assert_eq!(read_ux_multiple(&paths, &absent), (1, None));
    }

    #[test]
    fn project_conf_declares_the_work_refresh_and_names_a_bad_one() {
        let paths = paths_at(Path::new("/consumer"));
        let default = crate::app::WORK_REFRESH_INTERVAL;
        let declared = FakeCommands::new(|call: &Call| {
            assert_eq!(call.args, vec![WORK_REFRESH_KEY.to_string()]);
            Ok(b"2\n".to_vec())
        });
        assert_eq!(read_work_refresh(&paths, &declared), (Duration::from_secs(2), None));

        // Zero would read the board on every tick; a unit suffix is not whole seconds.
        for bad in ["0", "30s"] {
            let answer = format!("{bad}\n").into_bytes();
            let fake = FakeCommands::new(move |_: &Call| Ok(answer.clone()));
            assert_eq!(
                read_work_refresh(&paths, &fake),
                (
                    default,
                    Some(format!(
                        "project.conf: work_refresh_seconds is not a whole number above zero (\"{bad}\"); using 30."
                    ))
                ),
                "declared {bad:?}"
            );
        }

        // Nothing declared: the built-in thirty.
        let absent = FakeCommands::new(|_: &Call| Ok(b"\n".to_vec()));
        assert_eq!(read_work_refresh(&paths, &absent), (default, None));
    }

    // --- the gh reader (cb-kcs.4.3) ------------------------------------------------------------

    /// A fake `gh`, dispatching on the argv the reader passed. Nothing here may reach the
    /// network, which nothing here could: no process is started at all.
    fn fake_gh(me_fails: bool) -> FakeCommands {
        FakeCommands::new(move |call: &Call| {
            if call.args == GH_ISSUES_ARGV {
                Ok(br#"[{"number":212,"updatedAt":"2026-09-01T10:00:00Z"}]"#.to_vec())
            } else if call.args == GH_PRS_ARGV {
                Ok(br#"[{"number":244,"updatedAt":"2026-09-01T10:00:00Z","isDraft":false,"author":{"login":"someone"}}]"#.to_vec())
            } else if call.args == GH_ME_ARGV {
                if me_fails {
                    Err(ReadError::Exit {
                        source: "gh".into(),
                        status: Some(4),
                        stderr: "gh: not logged in".into(),
                    })
                } else {
                    Ok(b"navigator\n".to_vec())
                }
            } else {
                panic!("unexpected gh argv: {:?}", call.args)
            }
        })
    }

    #[test]
    fn gh_answers_with_what_is_open_and_who_you_are() {
        let fake = fake_gh(false);
        let paths = paths_at(Path::new("/consumer"));
        let mut me = None;

        let snapshot = read_gh(&paths, &Programs::default(), &mut me, &fake).unwrap();
        assert_eq!(snapshot.issues[0].number, 212);
        assert_eq!(snapshot.prs[0].number, 244);
        assert_eq!(snapshot.me.as_deref(), Some("navigator"));

        let calls = fake.calls();
        assert_eq!(calls[0].args, GH_ISSUES_ARGV);
        assert_eq!(calls[1].args, GH_PRS_ARGV);
        assert_eq!(calls[2].args, GH_ME_ARGV);

        // Thirty seconds, not `COMMAND_TIMEOUT`'s five: these are network calls, and a slow
        // answer read as a failure would put `gh?` on two rows. A bash fixture cannot see the
        // bound it was run under, so until cb-x3u this constant was asserted by nothing.
        for call in &calls {
            assert_eq!(call.timeout, Duration::from_secs(30), "{:?}", call.args);
            assert_eq!(call.cwd.as_deref(), Some(paths.consumer_root.as_path()));
        }

        // The login answers the same thing for the life of the process, so it is asked for until
        // it answers and then never again.
        read_gh(&paths, &Programs::default(), &mut me, &fake).unwrap();
        assert_eq!(
            fake.calls().iter().filter(|c| c.args == GH_ME_ARGV).count(),
            1,
            "the learnt login is not asked for again"
        );
    }

    #[test]
    fn a_failed_issue_list_is_a_failed_read() {
        let fake = FakeCommands::failing(|| exit(1, "gh: rate limited"));
        let paths = paths_at(Path::new("/consumer"));
        let mut me = None;
        let err = read_gh(&paths, &Programs::default(), &mut me, &fake).unwrap_err();
        match err {
            ReadError::Exit { stderr, .. } => assert!(stderr.contains("rate limited")),
            other => panic!("expected Exit, got {other:?}"),
        }
    }

    #[test]
    fn a_failed_login_leaves_the_lists_answering() {
        let fake = fake_gh(true);
        let paths = paths_at(Path::new("/consumer"));
        let mut me = None;
        let snapshot = read_gh(&paths, &Programs::default(), &mut me, &fake)
            .expect("the two lists answered");
        assert_eq!(snapshot.issues.len(), 1);
        assert_eq!(snapshot.me, None, "and the login is still unknown");
    }
    // --- the six sweeps ------------------------------------------------------------------

    /// Every sweep answers `[]`, the roster and `ps` answer nothing interesting. The scripts are
    /// run in `Sweep::ALL` order, with `--json`, from the consumer root, under `SWEEP_TIMEOUT`.
    #[test]
    fn an_empty_sweep_is_an_answer() {
        let paths = paths_at(Path::new("/repo"));
        let commands = FakeCommands::new(|call: &Call| {
            let program = call.program.file_name().unwrap().to_string_lossy().into_owned();
            match program.as_str() {
                "roster" => Ok(b"Cyclops\timplementer\timplementer\n".to_vec()),
                "ps" => Ok(Vec::new()),
                _ => Ok(b"[]".to_vec()),
            }
        });
        assert_eq!(read_sweeps(&paths, &Programs::default(), &commands).unwrap(), Vec::new());
        let sweeps: Vec<(String, Vec<String>, Duration)> = commands
            .calls()
            .into_iter()
            .filter(|call| call.program.to_string_lossy().contains("sweep-"))
            .map(|call| {
                (
                    call.program.file_name().unwrap().to_string_lossy().into_owned(),
                    call.args.clone(),
                    call.timeout,
                )
            })
            .collect();
        assert_eq!(
            sweeps.iter().map(|(name, ..)| name.as_str()).collect::<Vec<_>>(),
            vec![
                "sweep-epics.sh",
                "sweep-assignees.sh",
                "sweep-verdicts.sh",
                "sweep-paused.sh",
            ]
        );
        for (name, args, timeout) in &sweeps {
            assert_eq!(args, &vec!["--json".to_string()], "{name}");
            // Not `COMMAND_TIMEOUT`: one of the four `git fetch`es, and five seconds would print
            // `sweep-verdicts failed` on any slow network.
            assert_eq!(*timeout, Duration::from_secs(120), "{name}");
        }
    }

    /// The chain stops at the first script that does not answer, names it in the one word the
    /// header shows, and starts no later script - which is what lets the header name exactly one.
    #[test]
    fn a_sweep_that_does_not_answer_stops_the_chain_and_names_itself() {
        let paths = paths_at(Path::new("/repo"));
        let commands = FakeCommands::new(|call: &Call| {
            let program = call.program.file_name().unwrap().to_string_lossy().into_owned();
            match program.as_str() {
                "sweep-assignees.sh" => Err(exit(1, "bd is not on PATH")),
                "roster" => Ok(b"Cyclops\timplementer\timplementer\n".to_vec()),
                "ps" => Ok(Vec::new()),
                _ => Ok(b"[]".to_vec()),
            }
        });
        let error = read_sweeps(&paths, &Programs::default(), &commands).unwrap_err();
        assert!(matches!(&error, ReadError::Sweep { script, .. } if script == "sweep-assignees"));
        assert_eq!(error.to_string(), "sweep-assignees failed");
        // One word on the header, the whole failure in the log: the navigator chose the first,
        // and the second is what makes a red section diagnosable at all.
        let cause = error.cause().expect("a sweep failure carries its cause");
        assert!(cause.contains("bd is not on PATH"), "{cause:?}");
        let ran: Vec<String> = commands
            .calls()
            .into_iter()
            .map(|call| call.program.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(!ran.iter().any(|name| name == "sweep-verdicts.sh"), "{ran:?}");
        // And no snapshot was taken either: a chain that stopped has nothing to judge.
        assert!(!ran.iter().any(|name| name == "roster"), "{ran:?}");
    }

    /// Exit zero and a body that is not the JSON array it promised. Falling back to an empty
    /// vector here would draw a clean fleet for a script nobody could read.
    #[test]
    fn a_sweep_that_prints_garbage_is_a_failure_not_an_empty_answer() {
        let paths = paths_at(Path::new("/repo"));
        let commands = FakeCommands::new(|call: &Call| {
            let program = call.program.file_name().unwrap().to_string_lossy().into_owned();
            match program.as_str() {
                "sweep-epics.sh" => Ok(b"not json".to_vec()),
                _ => Ok(b"[]".to_vec()),
            }
        });
        let error = read_sweeps(&paths, &Programs::default(), &commands).unwrap_err();
        assert_eq!(error.to_string(), "sweep-epics failed");
        // And the parse error is kept too, which is the one cause a re-run cannot show you.
        let cause = error.cause().expect("a sweep failure carries its cause");
        assert!(cause.contains("sweep-epics.sh"), "{cause:?}");
    }

    /// Two sweeps can list the same bead - an assigned bead whose verdict has gone stale - so a
    /// candidate looked up by id after the judging could be the wrong sweep's, and the evidence
    /// the label prints would come out `nil`. The shared table cannot catch this: every row of it
    /// feeds exactly one sweep.
    #[test]
    fn a_finding_is_labelled_from_its_own_sweeps_candidate() {
        let paths = ReaderPaths {
            shared_root: PathBuf::from("/repo/shared"),
            ..paths_at(Path::new("/repo"))
        };
        let commands = FakeCommands::new(|call: &Call| {
            let program = call.program.file_name().unwrap().to_string_lossy().into_owned();
            match program.as_str() {
                "roster" => Ok(b"Storm\timplementer\timplementer\n".to_vec()),
                "ps" => Ok(Vec::new()),
                // The same bead, from both sweeps, each carrying only its own sweep's evidence.
                "sweep-assignees.sh" => Ok(br#"[{"id":"cb-x","assignee":"Storm","priority":2,
                    "age_min":30}]"#
                    .to_vec()),
                "sweep-verdicts.sh" => Ok(br#"[{"id":"cb-x","priority":2,
                    "verified_at":"0b444332aa","merges_since":2}]"#
                    .to_vec()),
                _ => Ok(b"[]".to_vec()),
            }
        });
        let findings = read_sweeps(&paths, &Programs::default(), &commands).unwrap();
        assert_eq!(
            findings.iter().map(|j| j.label.as_str()).collect::<Vec<_>>(),
            vec![
                "unassign cb-x — Storm is not running",
                "recheck cb-x — verdict at 0b444332, 2 merges since",
            ],
            "{findings:#?}"
        );
    }

    /// The snapshot's names are the roster's IMPLEMENTERS alone. An interactive agent's name on a
    /// bead was put there by hand, and undoing that is not this view's to do.
    #[test]
    fn the_snapshot_counts_only_implementers() {
        let paths = paths_at(Path::new("/repo"));
        let commands = FakeCommands::new(|call: &Call| {
            let program = call.program.file_name().unwrap().to_string_lossy().into_owned();
            match program.as_str() {
                "roster" => Ok(b"Xavier\tplanner\tinteractive\nCyclops\timplementer\timplementer\n".to_vec()),
                "ps" => Ok(Vec::new()),
                "sweep-assignees.sh" => Ok(br#"[{"id":"cb-a","assignee":"Xavier","age_min":300,
                    "priority":0},{"id":"cb-b","assignee":"Cyclops","age_min":300,"priority":0}]"#
                    .to_vec()),
                _ => Ok(b"[]".to_vec()),
            }
        });
        let findings = read_sweeps(&paths, &Programs::default(), &commands).unwrap();
        assert_eq!(
            findings.iter().map(|j| j.finding.id()).collect::<Vec<_>>(),
            vec!["cb-b"]
        );
        // And the label is the one the shared table pins, built from the candidate this finding
        // was judged from rather than from any other.
        assert_eq!(findings[0].label, "unassign cb-b — Cyclops is not running");
    }

    // --- history -------------------------------------------------------------------------------

    #[test]
    fn read_history_asks_fleet_history_for_a_summary() {
        let fake = FakeCommands::always(
            br#"[{"agent":"Cyclops","state":"working","count":3,"total_min":40.0,
                  "median_min":12.0,"max_min":20.0,"open_min":2.4}]"#
                .to_vec(),
        );
        let paths = paths_at(Path::new("/consumer"));

        let rows = read_history(&paths, &fake).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].agent, "Cyclops");
        assert_eq!(rows[0].open_min, Some(2.4));

        let calls = fake.calls();
        assert_eq!(calls.len(), 1, "one program, run once");
        assert!(calls[0].program.ends_with("fleet-history"), "{:?}", calls[0].program);
        assert_eq!(calls[0].args, vec!["--summary".to_string()]);
        assert_eq!(calls[0].cwd.as_deref(), Some(paths.consumer_root.as_path()));
        assert_eq!(calls[0].timeout, HISTORY_TIMEOUT);
    }

    /// `Ok(vec![])` is a fleet in which nothing is running, which is an ordinary and reassuring
    /// screen; the script failing must not draw it.
    #[test]
    fn a_failed_history_read_is_never_an_empty_answer() {
        let fake = FakeCommands::failing(|| exit(1, "no transitions log"));
        let error = read_history(&paths_at(Path::new("/consumer")), &fake).unwrap_err();
        assert!(matches!(error, ReadError::Exit { .. }), "{error:?}");

        // Output that is not the JSON array it promised is `Invalid`, naming the script.
        let garbage = FakeCommands::always("not json");
        let error = read_history(&paths_at(Path::new("/consumer")), &garbage).unwrap_err();
        match error {
            ReadError::Invalid { source, .. } => {
                assert!(source.program().ends_with("fleet-history"), "{source}")
            }
            other => panic!("{other:?}"),
        }
    }

    // --- fleet health --------------------------------------------------------------------------

    #[test]
    fn read_health_asks_fleet_health_for_json() {
        let fake = FakeCommands::always(crate::model::MOCKUP_REPORT_JSON);
        let paths = paths_at(Path::new("/consumer"));

        let health = read_health(&paths, &fake).unwrap();
        assert_eq!(health, crate::model::mockup_report());

        let calls = fake.calls();
        assert_eq!(calls.len(), 1, "one program, run once");
        assert!(calls[0].program.ends_with("fleet-health"), "{:?}", calls[0].program);
        assert_eq!(calls[0].args, vec!["--json".to_string()]);
        assert_eq!(calls[0].cwd.as_deref(), Some(paths.consumer_root.as_path()));
        assert_eq!(calls[0].timeout, HEALTH_TIMEOUT);
    }

    /// `Ok(FleetHealth::default())` is a fleet in perfect health that nobody could look at.
    #[test]
    fn a_broken_health_answer_is_an_error_naming_its_argv() {
        let fake = FakeCommands::failing(|| exit(1, "no decisions log"));
        let error = read_health(&paths_at(Path::new("/consumer")), &fake).unwrap_err();
        assert!(matches!(error, ReadError::Exit { .. }), "{error:?}");

        let garbage = FakeCommands::always("not json");
        let error = read_health(&paths_at(Path::new("/consumer")), &garbage).unwrap_err();
        let message = error.log_message();
        assert!(message.contains("fleet-health"), "{message}");
        assert!(message.contains("--json"), "{message}");
    }

    #[test]
    fn the_detail_reader_names_the_bead_readonly_and_the_shared_root() {
        let fake = FakeCommands::always(r#"[{"id":"cb-41r","description":"d","design":"g"}]"#);
        let paths = paths_at(Path::new("/consumer"));

        let detail =
            read_bead_detail(&paths, &Programs::default(), &fake, "cb-41r").unwrap();
        assert_eq!(detail.description.as_deref(), Some("d"));
        assert_eq!(detail.design.as_deref(), Some("g"));

        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        let root = paths.shared_root.to_string_lossy().into_owned();
        assert_eq!(
            calls[0].args,
            vec!["--readonly", "-C", &root, "show", "cb-41r", "--json"]
        );
        assert_eq!(calls[0].timeout, BD_TIMEOUT);
        assert_eq!(calls[0].cwd, None);
    }

    #[test]
    fn the_record_reader_keeps_every_field_bd_answers() {
        let fake = FakeCommands::always(
            r#"[{"id":"cb-41r","notes":"n","metadata":{"k":"v"},"dependencies":[{"id":"cb-1"}]}]"#,
        );
        let paths = paths_at(Path::new("/consumer"));

        let record = read_bead_record(&paths, &Programs::default(), &fake, "cb-41r").unwrap();
        assert_eq!(record["notes"], "n");
        assert_eq!(record["metadata"]["k"], "v");
        assert_eq!(record["dependencies"][0]["id"], "cb-1");

        let root = paths.shared_root.to_string_lossy().into_owned();
        assert_eq!(
            fake.calls()[0].args,
            vec!["--readonly", "-C", &root, "show", "cb-41r", "--json"]
        );
        assert!(read_bead_record(&paths, &Programs::default(), &FakeCommands::always("[]"), "x").is_err());
        assert!(read_bead_record(&paths, &Programs::default(), &FakeCommands::always("[1]"), "x").is_err());
        assert!(read_bead_record(&paths, &Programs::default(), &FakeCommands::always(r#"[{"id":"x"},{"id":"y"}]"#), "x").is_err());
    }

    #[test]
    fn a_detail_read_that_answers_nothing_is_an_error() {
        let fake = FakeCommands::always("[]");
        let paths = paths_at(Path::new("/consumer"));
        assert!(read_bead_detail(&paths, &Programs::default(), &fake, "cb-x").is_err());
    }
}
