//! One agent CLI per pty, and the pure functions that turn its bytes into a pane.
//!
//! The module splits the way the rest of the crate does. The **pure half** - `key_bytes`,
//! `paste_bytes`, `exit_line`, `materialise`, `transcript` - is tested over hand-driven parsers
//! and plain data. The **impure half** - `Session`, `SessionHost` - owns a process. `crate::ui`
//! sees neither: it is handed a slice of already-materialised `Line`s, exactly as it is handed
//! the Work pane's lines, which is what keeps `ui::draw` pure while a child writes continuously
//! into a parser on another thread.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use chrono::{DateTime, Utc};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::history::History;
use crate::readers::{ReadError, ReaderPaths};

/// How many lines of a finished pass are kept. The navigator's number, agreed in the parent
/// epic's interview and unchanged here.
pub const SCROLLBACK_LINES: usize = 10_000;

/// How often an unchanged publication is rewritten, so a reader can tell a live publisher from a
/// file a crashed view left behind. `cerebro-web` treats one older than three of these as gone
/// (`SCREEN_STALE_SECONDS`), a literal twin.
pub const SCREEN_REFRESH: Duration = Duration::from_secs(5);

/// How long the pane must hold a new size before the child is told it. A window being dragged
/// or animated sends a burst of sizes, and a CLI that is still drawing for one of them when the
/// next arrives wraps its lines at a width it no longer has.
pub const RESIZE_SETTLE: Duration = Duration::from_millis(150);

/// How large a session's output log may grow before it starts again from the current screen,
/// which drops the history the old log held.
pub const LOG_LIMIT: u64 = 8 * 1024 * 1024;

/// One live session, as `SessionHost::publish` writes it for readers outside this process. `log`
/// names a file beside it holding the session's pty output as it arrived: it opens with
/// `CSI 8 ; rows ; cols t` and the screen at the moment recording began, and carries the same
/// sequence wherever the pty was resized, and `crate::history`'s OSC wherever the alternate screen
/// scrolled a line away. A new name means a new log, to be read from the start.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PublishedSession {
    pub name: String,
    pub log: String,
    pub updated_at: DateTime<Utc>,
    /// The Unix socket whose connections type into the session, as `crate::inbox` reads them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
}

/// The file a session's output is appended to. Only ever touched with the session's parser and
/// history locks held, in that order, so what is in the log and what is in the parser never
/// disagree.
struct Recorder {
    dir: std::path::PathBuf,
    name: String,
    file: std::fs::File,
    log: String,
    written: u64,
    limit: u64,
    generation: u32,
}

static LOG_SEQUENCE: AtomicUsize = AtomicUsize::new(0);

/// `CSI 8 ; rows ; cols t`, the xterm sequence that resizes a terminal.
fn size_sequence(rows: u16, cols: u16) -> Vec<u8> {
    format!("\u{1b}[8;{rows};{cols}t").into_bytes()
}

impl Recorder {
    /// Open a new log for NAME in DIR, starting from the lines HISTORY kept and SCREEN's current
    /// state.
    fn open(
        dir: &std::path::Path,
        name: &str,
        limit: u64,
        generation: u32,
        screen: &vt100::Screen,
        history: &History,
    ) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let log = format!(
            "{name}.{}-{}-{generation}.log",
            std::process::id(),
            LOG_SEQUENCE.fetch_add(1, Ordering::SeqCst)
        );
        let file = std::fs::File::create(dir.join(&log))?;
        let mut recorder =
            Self { dir: dir.to_path_buf(), name: name.to_string(), file, log, written: 0, limit, generation };
        let (rows, cols) = screen.size();
        let mut header = size_sequence(rows, cols);
        history.retained().for_each(|line| header.extend_from_slice(line));
        if screen.alternate_screen() {
            // The normal screen first, so leaving the alternate one restores what the pty has.
            let mut normal = vt100::Parser::new(rows, cols, 0);
            *normal.screen_mut() = screen.clone();
            normal.process(b"\x1b[?1049l");
            header.extend(normal.screen().contents_formatted());
            header.extend(normal.screen().cursor_state_formatted());
            header.extend(b"\x1b[?1049h");
        }
        header.extend(screen.contents_formatted());
        header.extend(screen.cursor_state_formatted());
        recorder.append(&header)?;
        Ok(recorder)
    }

    fn append(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.file.write_all(bytes)?;
        self.written += bytes.len() as u64;
        Ok(())
    }

    /// Append BYTES, which SCREEN has already processed, starting a fresh log when this one is
    /// full. `Err` drops the recorder; the next `publish` opens a new one.
    fn record(&mut self, bytes: &[u8], screen: &vt100::Screen, history: &History) -> std::io::Result<()> {
        self.append(bytes)?;
        if self.written > self.limit {
            let next = Self::open(&self.dir, &self.name, self.limit, self.generation + 1, screen, history)?;
            drop(std::mem::replace(self, next));
        }
        Ok(())
    }
}

impl Drop for Recorder {
    /// A log is only worth keeping while its session runs: a rotated, replaced or ended one goes.
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.dir.join(&self.log));
    }
}

/// Append BYTES to the session's log, if it has one, dropping the recorder when that fails.
fn record(recorder: &Mutex<Option<Recorder>>, bytes: &[u8], screen: &vt100::Screen, history: &History) {
    if let Ok(mut slot) = recorder.lock() {
        if slot.as_mut().is_some_and(|recorder| recorder.record(bytes, screen, history).is_err()) {
            slot.take();
        }
    }
}

/// How old an unreferenced log or a publication must be before `sweep` takes it for a gone
/// view's leftovers. `cerebro-web`'s `SCREEN_STALE_SECONDS`, a literal twin.
const ORPHAN_AGE: Duration = Duration::from_secs(15);

/// Remove what a fleet view that has gone left in DIR: publications it stopped refreshing, and
/// logs no fresh publication names. A log younger than `ORPHAN_AGE` is kept whatever names it,
/// since a live view may have just rotated to it and not yet published the new name.
fn sweep(dir: &std::path::Path, at: DateTime<Utc>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let files: Vec<std::path::PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    let mut named = std::collections::BTreeSet::new();
    for path in files.iter().filter(|path| path.extension().is_some_and(|ext| ext == "json")) {
        let publication = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<PublishedSession>(&text).ok());
        let fresh = publication.as_ref().is_some_and(|publication| {
            at.signed_duration_since(publication.updated_at).num_seconds()
                < ORPHAN_AGE.as_secs() as i64
        });
        match publication {
            Some(publication) if fresh => {
                named.insert(publication.log);
            }
            _ => {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    for path in files.iter().filter(|path| path.extension().is_some_and(|ext| ext == "log")) {
        let listed = path.file_name().and_then(|name| name.to_str()).is_some_and(|name| named.contains(name));
        let old = std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= ORPHAN_AGE);
        if !listed && old {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The size a pty is opened at, before the first frame has told us how big the pane is.
pub const INITIAL_ROWS: u16 = 24;
pub const INITIAL_COLS: u16 = 80;

/// The bytes a child should receive for KEY, or `None` when this crate has no mapping for it.
///
/// `None` is dropped in silence - the navigator's choice, taken over naming the key in the
/// header. The table is incomplete by construction (S2): `F(5)`-`F(12)`, keypad keys and most
/// modifier combinations beyond a plain Ctrl or Alt have no entry, and each of those is a bug
/// report this crate now owns. `Tab` is `0x09` and `Shift-Tab` is `ESC [ Z` (cb-lmk): both are the
/// agent's, and `F1`-`F3` are the way out of a session. A terminal on the kitty protocol reports
/// Shift-Tab as `Tab` with `SHIFT`, which is the same key and gets the same bytes.
///
/// `Backspace` is `0x7f`, not `0x08`: that is what every terminal the fleet runs under sends by
/// default and what an agent CLI's line editor expects. `Ctrl-H` remains available as `0x08`
/// through the CONTROL arm.
pub fn key_bytes(key: KeyEvent) -> Option<Vec<u8>> {
    // A terminal with the kitty protocol on reports releases too, and forwarding both halves of
    // one keystroke would type everything twice - the reason `App::on_key` returns early on one.
    if key.kind == KeyEventKind::Release {
        return None;
    }
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Char(c) if control => control_byte(c).map(|byte| vec![byte]),
        KeyCode::Char(c) if alt => {
            let mut bytes = vec![0x1b];
            bytes.extend_from_slice(c.encode_utf8(&mut [0u8; 4]).as_bytes());
            Some(bytes)
        }
        KeyCode::Char(c) => Some(c.encode_utf8(&mut [0u8; 4]).as_bytes().to_vec()),
        KeyCode::Enter => Some(vec![b'\r']),
        KeyCode::Backspace => Some(vec![0x7f]),
        KeyCode::Esc => Some(vec![0x1b]),
        KeyCode::Left => Some(b"\x1b[D".to_vec()),
        KeyCode::Right => Some(b"\x1b[C".to_vec()),
        KeyCode::Up => Some(b"\x1b[A".to_vec()),
        KeyCode::Down => Some(b"\x1b[B".to_vec()),
        KeyCode::Home => Some(b"\x1b[H".to_vec()),
        KeyCode::End => Some(b"\x1b[F".to_vec()),
        KeyCode::Insert => Some(b"\x1b[2~".to_vec()),
        KeyCode::Delete => Some(b"\x1b[3~".to_vec()),
        KeyCode::PageUp => Some(b"\x1b[5~".to_vec()),
        KeyCode::PageDown => Some(b"\x1b[6~".to_vec()),
        KeyCode::F(1) => Some(b"\x1bOP".to_vec()),
        KeyCode::F(2) => Some(b"\x1bOQ".to_vec()),
        KeyCode::F(3) => Some(b"\x1bOR".to_vec()),
        KeyCode::F(4) => Some(b"\x1bOS".to_vec()),
        // Guarded before plain `Tab`: the first matching arm wins.
        KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => Some(b"\x1b[Z".to_vec()),
        KeyCode::Tab => Some(vec![b'\t']),
        KeyCode::BackTab => Some(b"\x1b[Z".to_vec()),
        _ => None,
    }
}

/// The C0 control byte for `Ctrl-<c>`: `a`-`z` and the six punctuation keys ASCII actually
/// defines one for. Anything else - `Ctrl-1`, `Ctrl-ä` - has no byte and is dropped.
fn control_byte(c: char) -> Option<u8> {
    let upper = c.to_ascii_uppercase();
    match upper {
        'A'..='Z' | '@' | '[' | '\\' | ']' | '^' | '_' => Some(upper as u8 - b'@'),
        _ => None,
    }
}

/// The bracketed-paste opening marker a child recognises.
const PASTE_START: &[u8] = b"\x1b[200~";
/// Its closing marker.
const PASTE_END: &[u8] = b"\x1b[201~";

/// TEXT wrapped in the bracketed-paste markers a child recognises: `ESC [ 200 ~`, the text,
/// `ESC [ 201 ~`. An agent composer that treats a bare newline as submit therefore receives four
/// pasted lines as one block rather than submitting the first of them.
///
/// The text is passed through unchanged except that any `ESC [ 201 ~` inside it is stripped: a
/// paste that closes its own bracket would hand the rest of itself to the child as keystrokes.
pub fn paste_bytes(text: &str) -> Vec<u8> {
    let mut bytes = PASTE_START.to_vec();
    bytes.extend_from_slice(text.replace("\x1b[201~", "").as_bytes());
    bytes.extend_from_slice(PASTE_END);
    bytes
}

/// vt100's colour in ratatui's vocabulary: the default stays the terminal's own (`None`, so no
/// `fg`/`bg` is set at all), an indexed colour becomes `Color::Indexed` and a true colour
/// `Color::Rgb`. Both prototype runs are the evidence that this round trip preserves what an
/// agent CLI actually paints (S1's colour lists).
fn colour(from: vt100::Color) -> Option<Color> {
    match from {
        vt100::Color::Default => None,
        vt100::Color::Idx(index) => Some(Color::Indexed(index)),
        vt100::Color::Rgb(r, g, b) => Some(Color::Rgb(r, g, b)),
    }
}

/// A line the history kept, drawn as the row it was.
fn kept_line(runs: &[crate::history::Run]) -> Line<'static> {
    use crate::history::Colour;
    let colour = |from: &Option<Colour>| match from {
        Some(Colour::Index(index)) => Some(Color::Indexed(*index)),
        Some(Colour::Rgb(hex)) => {
            let channel = |at: usize| hex.get(at..at + 2).and_then(|pair| u8::from_str_radix(pair, 16).ok());
            Some(Color::Rgb(channel(1)?, channel(3)?, channel(5)?))
        }
        None => None,
    };
    let spans = runs.iter().map(|run| {
        let mut style = Style::default();
        if let Some(fg) = colour(&run.style.fg) {
            style = style.fg(fg);
        }
        if let Some(bg) = colour(&run.style.bg) {
            style = style.bg(bg);
        }
        for (on, modifier) in [
            (run.style.bold, Modifier::BOLD),
            (run.style.dim, Modifier::DIM),
            (run.style.italic, Modifier::ITALIC),
            (run.style.underline, Modifier::UNDERLINED),
            (run.style.inverse, Modifier::REVERSED),
        ] {
            if on {
                style = style.add_modifier(modifier);
            }
        }
        Span::styled(run.t.clone(), style)
    });
    Line::from(spans.collect::<Vec<_>>())
}

/// One cell's style, in ratatui's vocabulary.
fn cell_style(cell: &vt100::Cell) -> Style {
    let mut style = Style::default();
    if let Some(fg) = colour(cell.fgcolor()) {
        style = style.fg(fg);
    }
    if let Some(bg) = colour(cell.bgcolor()) {
        style = style.bg(bg);
    }
    for (on, modifier) in [
        (cell.bold(), Modifier::BOLD),
        (cell.dim(), Modifier::DIM),
        (cell.italic(), Modifier::ITALIC),
        (cell.underline(), Modifier::UNDERLINED),
        (cell.inverse(), Modifier::REVERSED),
    ] {
        if on {
            style = style.add_modifier(modifier);
        }
    }
    style
}

/// One row of SCREEN, as a `Line` whose spans carry the cell colours and attributes.
///
/// Cells are merged into a span while their style is unchanged, so a row of one colour is one
/// span rather than eighty. Trailing blank cells are dropped: a pane whose every row is padded to
/// its full width cannot be scrolled sensibly and doubles what a retained transcript costs.
///
/// A wide glyph's continuation cell contributes nothing - its contents belong to the cell before
/// it, and emitting them again would print the glyph twice.
fn row_line(screen: &vt100::Screen, row: u16, cols: u16) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut pending = String::new();
    let mut pending_style = Style::default();
    let flush = |text: &mut String, style: Style, spans: &mut Vec<Span<'static>>| {
        if !text.is_empty() {
            spans.push(Span::styled(std::mem::take(text), style));
        }
    };
    for col in 0..cols {
        let Some(cell) = screen.cell(row, col) else { continue };
        if cell.is_wide_continuation() {
            continue;
        }
        let style = cell_style(cell);
        let contents = cell.contents();
        // An untouched cell reads as empty; on screen it is a space, and a span of spaces is what
        // carries a background colour across a gap.
        let text = if contents.is_empty() { " " } else { contents };
        if style != pending_style {
            flush(&mut pending, pending_style, &mut spans);
            pending_style = style;
        }
        pending.push_str(text);
    }
    flush(&mut pending, pending_style, &mut spans);
    trim_trailing_blanks(&mut spans);
    Line::from(spans)
}

/// Drop the trailing run of unstyled spaces from SPANS - the padding a terminal row always
/// carries. A span that is blank but *styled* is kept: a coloured background running to the edge
/// of the screen is something the child painted deliberately.
fn trim_trailing_blanks(spans: &mut Vec<Span<'static>>) {
    while let Some(last) = spans.last_mut() {
        if last.style != Style::default() {
            break;
        }
        let trimmed = last.content.trim_end_matches(' ').to_string();
        if trimmed.is_empty() {
            spans.pop();
        } else {
            last.content = trimmed.into();
            break;
        }
    }
}

/// Every visible row of SCREEN, top to bottom.
pub fn materialise(screen: &vt100::Screen, rows: u16, cols: u16) -> Vec<Line<'static>> {
    (0..rows).map(|row| row_line(screen, row, cols)).collect()
}


/// The signal `portable_pty::Child::kill` sends FIRST on the platforms this fleet runs on.
///
/// **SIGHUP, not SIGKILL, and it is only the first of two.** The plan for cb-kcs.2.3 allowed for
/// either and asked for the crate to be read rather than assumed. `portable-pty` 0.9's
/// `ChildKiller for std::process::Child` (`src/lib.rs:340-373`) sends `libc::SIGHUP`, then polls
/// `try_wait` five times over about 200ms, and **falls through to `std::process::Child::kill` -
/// SIGKILL - if the child is still alive at the end of that**. So a child that installs a SIGHUP
/// handler and does not exit within the grace period dies by signal 9 while this constant says 1.
///
/// That is a known imprecision, and it is deliberately not papered over. This view can report a
/// number at all only because it asked for the kill - `ended_from` cannot, since 0.9 renders a
/// terminating signal as a NAME (`"Killed: 9"`) rather than as an integer - and the one number it
/// can state without guessing is the signal it causes to be delivered first. Reporting the
/// escalation honestly would need an exit status the crate does not expose; when it does, this is
/// the one place to change.
///
/// The same grace loop is why `Session::signal` is not free: `child.kill()` can block its caller -
/// the keystroke thread - for up to about 200ms.
const KILL_SIGNAL: i32 = 1;

/// How a child ended, in this crate's own vocabulary rather than the pty crate's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    Status(u32),
    Signal(i32),
    /// This view ended the session on purpose - a finished pass, or a stop flag.
    ByView,
}

/// The line the view writes under a finished pass, and whether it is a failure (red).
///
/// The three sentences are the navigator's own, verbatim (Q4): a failed pass is one red line and
/// keeps its ordinary border, because a red border is this view's spelling for *a reader failed*
/// and spending it here would make two different things look the same.
pub fn exit_line(name: &str, ended: Ended) -> (String, bool) {
    match ended {
        Ended::Status(0) => (format!("{name} finished with status 0."), false),
        Ended::Status(status) => (format!("{name} finished with status {status}."), true),
        Ended::Signal(signal) => (format!("{name} was killed by signal {signal}."), true),
        // ONE sentence for both causes - a finished pass and a stop flag - and in the ordinary
        // colour (the navigator's choice, Q3.1). Ending a session is technically a signal 9, so
        // without this a pass that went perfectly would close in red saying it was killed; and
        // the header notice has already said which of the two it was, so a second sentence here
        // would be two rules to keep in step.
        Ended::ByView => (format!("{name} finished its pass; the view ended it."), false),
    }
}

/// `portable_pty::ExitStatus` in this crate's vocabulary.
///
/// **Every non-success is `Status`, and `Signal` is never produced here.** The plan allowed for
/// either, depending on what the vendored crate can report, and 0.9 reports a terminating signal
/// as a NAME (`strsignal`: `"Killed: 9"`, `"Terminated"`) rather than as a number, while the
/// sentence the navigator approved carries a number. Rendering `was killed by signal Killed: 9.`
/// to keep the arm reachable would be worse than the documented degrade, so `Ended::Signal` is
/// reached by `exit_line`'s own unit case alone. Nothing in the fleet signals a session until `k`
/// lands in cb-kcs.2.3, and that is the bead where a number can be obtained honestly.
fn ended_from(status: portable_pty::ExitStatus) -> Ended {
    Ended::Status(status.exit_code())
}

/// How many lines have scrolled off PARSER's screen, at most `SCROLLBACK_LINES`.
///
/// `Parser::set_scrollback` clamps to what is actually available and `Screen::scrollback` reports
/// where it landed, so this asks the parser rather than the documentation. The offset is restored
/// to 0 before it returns: a parser left scrolled back would draw a live child's old screen.
fn scrollback_depth(parser: &mut vt100::Parser) -> usize {
    parser.screen_mut().set_scrollback(SCROLLBACK_LINES);
    let depth = parser.screen().scrollback();
    parser.screen_mut().set_scrollback(0);
    depth
}

/// The whole of a finished pass: every line that scrolled off, oldest first, then the final
/// screen, then the view's own closing lines.
///
/// Built once, when the child is reaped, and the parser and the pty are dropped immediately after
/// - a retained pass is a document, not a live terminal. Trailing blank lines are trimmed before
/// the closing lines are appended, or the exit line sits twenty rows below the last thing the
/// agent said.
pub fn transcript(
    parser: &mut vt100::Parser,
    rows: u16,
    cols: u16,
    ended: Ended,
    name: &str,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    // Each window's TOP row is the one line that window brought into view, so walking the offset
    // down from the deepest to one takes every scrolled-off line exactly once.
    for offset in (1..=scrollback_depth(parser)).rev() {
        parser.screen_mut().set_scrollback(offset);
        lines.push(row_line(parser.screen(), 0, cols));
    }
    parser.screen_mut().set_scrollback(0);
    lines.extend(materialise(parser.screen(), rows, cols));
    while lines.last().is_some_and(|line| line.spans.is_empty()) {
        lines.pop();
    }
    let (text, failed) = exit_line(name, ended);
    let style = if failed { Style::default().fg(Color::Red) } else { Style::default() };
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(text, style)));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "End of retained scrollback. Up/Down scroll while focused.".to_string(),
        Style::default().add_modifier(Modifier::DIM),
    )));
    lines
}

/// Every non-blank line of the child's own screen, as one message.
///
/// The SCREEN rather than a transcript, so nothing here has to recognise - and so nothing here can
/// mistake - the closing lines a transcript appends.
fn screen_message(session: &Session, rows: u16, cols: u16) -> String {
    let Some(lines) = session.screen(rows, cols) else { return String::new() };
    let text: Vec<String> = lines
        .iter()
        .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>())
        .map(|line| line.trim_end().to_string())
        .filter(|line| !line.trim().is_empty())
        .collect();
    text.join("\n")
}

/// The last non-blank line of MESSAGE, or `None` when the child painted nothing at all.
///
/// `screen_message` has already dropped blank lines and trimmed the rest, so this is its last
/// entry. One line, not a tail: `errors.jsonl` is read by opening it.
fn last_screen_line(message: &str) -> Option<String> {
    message.lines().next_back().map(str::to_string)
}

/// A refusal, as the lines the pane draws: the launcher's own words in red, then what to do.
///
/// `scripts/launch-refused` writes exactly `cerebro: $message` to stderr, and the approved pane
/// drops that prefix before showing it - the pane's title already says whose refusal it is.
fn refusal_lines(message: &str) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = message
        .lines()
        .map(|line| line.strip_prefix("cerebro: ").unwrap_or(line).to_string())
        .map(|line| Line::from(Span::styled(line, Style::default().fg(Color::Red))))
        .collect();
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "The launcher refused, and said nothing.".to_string(),
            Style::default().fg(Color::Red),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Press s to try again.".to_string(),
        Style::default().add_modifier(Modifier::DIM),
    )));
    lines
}

/// Write PUBLICATION to `DIR/<name>.json` through a rename, so a reader never sees half a file.
fn write_publication(dir: &std::path::Path, publication: &PublishedSession) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let text = serde_json::to_string(publication).map_err(std::io::Error::other)?;
    let partial = dir.join(format!(".{}.json.partial", publication.name));
    std::fs::write(&partial, text)?;
    std::fs::rename(&partial, dir.join(format!("{}.json", publication.name)))
}

/// The names a supervising fleet view shows on standby - armed, and not parked by a failed start -
/// as it publishes them for readers outside this process. Only this view knows them: a kill, a
/// give-up, a lease handed over or a manual start changes the armed set, never the roster.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PublishedStandby {
    pub names: std::collections::BTreeSet<String>,
    /// The socket that asks this view to start, finish or kill (`control`), while it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<String>,
    /// The bead this view handed each agent it started, until its state file names one - what the
    /// fleet pane draws a starting or an `up` row's bead from.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub handed: std::collections::BTreeMap<String, String>,
    /// Every agent this view holds a live session for (`SessionHost::is_live`): the hosted bit
    /// the lifecycle decisions read, so a reader outside this process asks them the same question.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub hosted: std::collections::BTreeSet<String>,
    /// The names whose session this view is closing, so a reader holds those rows to their last
    /// word as the view does (`model::hold_closing_rows`).
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub closing: std::collections::BTreeSet<String>,
    pub updated_at: DateTime<Utc>,
}

impl PublishedStandby {
    /// What a reader outside the view composes its rows from, as `App::finish_refresh` does: this
    /// publication's names are already net of the parked, so none are parked here.
    pub fn facts<'a>(&self, previous: &'a [crate::model::FleetRow]) -> crate::model::FleetFacts<'a> {
        crate::model::FleetFacts {
            previous,
            closing: self.closing.clone(),
            starting: self.handed.clone(),
            armed: self.names.clone(),
            parked: Default::default(),
        }
    }
}

/// Writes `PublishedStandby` when the names change and every `SCREEN_REFRESH` regardless, so a
/// reader can tell a live view from a file a gone one left behind.
#[derive(Default)]
pub struct StandbyPublisher {
    last: Option<(PublishedStandby, Instant)>,
}

impl StandbyPublisher {
    pub fn publish(&mut self, path: &std::path::Path, publication: PublishedStandby, now: Instant) {
        let due = self.last.as_ref().is_none_or(|(last, when)| {
            last.names != publication.names
                || last.control != publication.control
                || last.handed != publication.handed
                || last.hosted != publication.hosted
                || last.closing != publication.closing
                || now.saturating_duration_since(*when) >= SCREEN_REFRESH
        });
        if !due {
            return;
        }
        if write_atomically(path, &publication).is_ok() {
            self.last = Some((publication, now));
        }
    }

    /// Stop refreshing once this view stops supervising, and publish at once if it supervises
    /// again. The file is left to go stale rather than removed: by now it may be the new
    /// supervisor's, and a view that does not supervise writes nothing.
    pub fn withdraw(&mut self) {
        self.last = None;
    }
}

fn write_atomically(path: &std::path::Path, value: &impl serde::Serialize) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(dir)?;
    let text = serde_json::to_string(value).map_err(std::io::Error::other)?;
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("publication");
    let partial = dir.join(format!(".{name}.partial"));
    std::fs::write(&partial, text)?;
    std::fs::rename(&partial, path)
}

/// One agent CLI, in one pty, with one thread draining it.
///
/// The `Arc<RwLock<Parser>>` belongs to this struct rather than to the pty, which is the whole
/// reason a killed child's screen is still drawable (S4): the reader thread ends at EOF and the
/// parser it wrote into is untouched.
pub struct Session {
    name: String,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    writer: crate::inbox::Writer,
    parser: Arc<RwLock<vt100::Parser>>,
    /// Bytes seen so far. Zero is what `SessionView::Starting` means.
    seen: Arc<AtomicUsize>,
    size: (u16, u16),
    /// A size the pane has asked for and since when, until it has held for `RESIZE_SETTLE`.
    asked: Option<((u16, u16), Instant)>,
    /// How many lines above the bottom the view is scrolled back; 0 follows the child.
    back: usize,
    /// Which screen, and how many lines it had kept, when the view was last drawn.
    mark: Option<(bool, u64)>,
    reader: Option<std::thread::JoinHandle<()>>,
    /// The lines the child's alternate screen scrolled away, which the log carries.
    history: Arc<Mutex<History>>,
    /// Where the child's output is also written, once `publish` has started recording it.
    recorder: Arc<Mutex<Option<Recorder>>>,
    /// Where readers outside this process type in, opened with the recording.
    inbox: Mutex<Option<crate::inbox::Inbox>>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").field("name", &self.name).field("size", &self.size).finish()
    }
}

fn spawn_error(name: &str, error: impl std::fmt::Display) -> ReadError {
    ReadError::Spawn { source: format!("the session for {name}").into(), message: error.to_string() }
}

impl Session {
    /// Spawn `<scripts_dir>/launch <name>` in a fresh pty, with the consumer root as its working
    /// directory and this process's environment.
    ///
    /// That environment is the navigator's own: `scripts/cerebro-tui` builds this binary and execs
    /// it itself rather than through `cargo run`, so nothing cargo or rustup's proxy injects is
    /// here to pass on (ah-4n2r). No `env_remove` in this file, and none in `scripts/launch`.
    ///
    /// The command is the launcher and the agent's name, and `--bead <id>` when the view handed
    /// the agent a bead (cb-10d.1) - nothing else. No model flag, no provider flag, no prompt:
    /// every one of those is the launcher's own business, and a second opinion here is a second
    /// answer.
    pub fn spawn(name: &str, paths: &ReaderPaths, bead: Option<&str>) -> Result<Self, ReadError> {
        let mut command = portable_pty::CommandBuilder::new(paths.scripts_dir.join("launch"));
        command.arg(name);
        if let Some(bead) = bead {
            command.arg("--bead");
            command.arg(bead);
        }
        command.cwd(&paths.consumer_root);
        Self::spawn_command(name, command, INITIAL_ROWS, INITIAL_COLS)
    }

    /// `spawn`, with the command given rather than built: the seam every pty case runs through,
    /// so no test ever starts a real agent - which would claim a bead.
    pub fn spawn_command(
        name: &str,
        command: portable_pty::CommandBuilder,
        rows: u16,
        cols: u16,
    ) -> Result<Self, ReadError> {
        let rows = rows.max(1);
        let cols = cols.max(1);
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .map_err(|error| spawn_error(name, error))?;
        let child = pair.slave.spawn_command(command).map_err(|error| spawn_error(name, error))?;
        // The slave is dropped here, with the child holding the only other reference to it: that
        // is what makes the master read EOF when the child ends, and the reader thread finish.
        drop(pair.slave);
        let mut reader =
            pair.master.try_clone_reader().map_err(|error| spawn_error(name, error))?;
        let writer = pair.master.take_writer().map_err(|error| spawn_error(name, error))?;
        let parser = Arc::new(RwLock::new(vt100::Parser::new(rows, cols, SCROLLBACK_LINES)));
        let seen = Arc::new(AtomicUsize::new(0));
        let thread_parser = Arc::clone(&parser);
        let thread_seen = Arc::clone(&seen);
        let recorder: Arc<Mutex<Option<Recorder>>> = Arc::new(Mutex::new(None));
        let thread_recorder = Arc::clone(&recorder);
        let history = Arc::new(Mutex::new(History::default()));
        let thread_history = Arc::clone(&history);
        // Unconditional, whether or not the pane is visible or focused: a child that writes more
        // than the pty buffer holds blocks for ever if nobody drains it.
        let handle = std::thread::spawn(move || {
            let mut buffer = [0u8; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        if let Ok(mut parser) = thread_parser.write() {
                            let mut history = thread_history.lock().unwrap_or_else(|e| e.into_inner());
                            let output = history.process(&mut parser, &buffer[..count]);
                            record(&thread_recorder, &output, parser.screen(), &history);
                        }
                        thread_seen.fetch_add(count, Ordering::SeqCst);
                    }
                }
            }
        });
        Ok(Self {
            name: name.to_string(),
            child,
            master: pair.master,
            writer: Arc::new(Mutex::new(writer)),
            parser,
            seen,
            size: (rows, cols),
            asked: None,
            back: 0,
            mark: None,
            reader: Some(handle),
            history,
            recorder,
            inbox: Mutex::new(None),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Ask for the pane's size at AT: the child is told once the same size has held for
    /// `RESIZE_SETTLE`, and until then keeps the size it has.
    pub fn request_size(&mut self, rows: u16, cols: u16, at: Instant) {
        let want = (rows.max(1), cols.max(1));
        if want == self.size {
            self.asked = None;
            return;
        }
        match self.asked {
            Some((size, since)) if size == want => {
                if at.saturating_duration_since(since) >= RESIZE_SETTLE {
                    self.asked = None;
                    self.resize(want.0, want.1);
                }
            }
            _ => self.asked = Some((want, at)),
        }
    }

    /// Tell the child the pane's size, if it has changed. The navigator chose the pane's real
    /// size over a floor of 80x24 (Q6): a two-row pane means a two-row agent.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        let (rows, cols) = (rows.max(1), cols.max(1));
        if self.size == (rows, cols) {
            return;
        }
        self.size = (rows, cols);
        let size = portable_pty::PtySize { rows, cols, pixel_width: 0, pixel_height: 0 };
        // The child hears of the size only once the screen before it is taken, under the lock
        // the reader needs, so its redraw cannot be read first and taken for that screen.
        let Ok(mut parser) = self.parser.write() else {
            let _ = self.master.resize(size);
            return;
        };
        let mut history = self.history.lock().unwrap_or_else(|e| e.into_inner());
        history.resizing(parser.screen());
        history.resize(parser.screen().size().0, rows);
        parser.screen_mut().set_size(rows, cols);
        let _ = self.master.resize(size);
        record(&self.recorder, &size_sequence(rows, cols), parser.screen(), &history);
    }

    /// Send bytes to the child. A write that fails is dropped - the child is on its way out, and
    /// the exit is what the pane will show.
    /// Dropped while the web console's typing holds the pty, which may be for as long as the
    /// child is not reading: this is the view's own thread, and nothing may stop it.
    pub fn send(&mut self, bytes: &[u8]) {
        let mut writer = match self.writer.try_lock() {
            Ok(writer) => writer,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return,
        };
        if writer.write_all(bytes).is_ok() {
            let _ = writer.flush();
        }
    }

    /// `Some(ended)` once the child has exited; never blocks.
    pub fn poll_exit(&mut self) -> Option<Ended> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(ended_from(status)),
            // A child whose status cannot be read at all is gone as far as this view is concerned,
            // and saying so is better than a pane that stays live for ever.
            Err(_) => Some(Ended::Status(1)),
            Ok(None) => None,
        }
    }

    /// The child's current screen, materialised. `None` before the first byte, which is what
    /// `SessionView::Starting` is derived from.
    pub fn screen(&self, rows: u16, cols: u16) -> Option<Vec<Line<'static>>> {
        if self.seen.load(Ordering::SeqCst) == 0 {
            return None;
        }
        let parser = self.parser.read().ok()?;
        Some(materialise(parser.screen(), rows, cols))
    }

    /// Scroll the view LINES further back, or forward when negative. The next `view` clamps it.
    pub fn scroll(&mut self, lines: isize) {
        self.back = self.back.saturating_add_signed(lines);
    }

    /// The child's screen, or scrolled back `back` lines through what scrolled off it: the lines
    /// the history kept on the alternate screen - the web console's - and vt100's own scrollback
    /// on the normal one. Scrolled back, the lines on show stay put while the child writes more.
    /// `None` before the first byte, and the offset the view was drawn at.
    pub fn view(&mut self, rows: u16, cols: u16) -> Option<(Vec<Line<'static>>, usize)> {
        if self.seen.load(Ordering::SeqCst) == 0 {
            return None;
        }
        let mut parser = self.parser.write().ok()?;
        let history = self.history.lock().unwrap_or_else(|e| e.into_inner());
        let alternate = parser.screen().alternate_screen();
        let (depth, kept) = if alternate {
            (history.depth(), history.kept())
        } else {
            (scrollback_depth(&mut parser), history.scrolled_off())
        };
        if let Some((was_alternate, was_kept)) = self.mark {
            if self.back > 0 && was_alternate == alternate {
                self.back = self.back.saturating_add(kept.saturating_sub(was_kept) as usize);
            }
        }
        self.mark = Some((alternate, kept));
        self.back = self.back.min(depth);
        let lines = if self.back == 0 {
            materialise(parser.screen(), rows, cols)
        } else if alternate {
            let screen = materialise(parser.screen(), rows, cols);
            let end = depth + screen.len() - self.back;
            let start = end.saturating_sub(usize::from(rows));
            (start..end)
                .map(|index| if index < depth { kept_line(&history.runs(index)) } else { screen[index - depth].clone() })
                .collect()
        } else {
            parser.screen_mut().set_scrollback(self.back);
            let lines = materialise(parser.screen(), rows, cols);
            parser.screen_mut().set_scrollback(0);
            lines
        };
        Some((lines, self.back))
    }

    /// Start recording the child's output to a log in DIR, unless it already is, and return the
    /// log's name. Taken under the parser lock, so every byte lands in the log exactly once: in
    /// the opening screen, or appended after it.
    /// The log, and the inbox once there is one: a session is typed into from outside only
    /// while it is published.
    fn recording(&self, dir: &std::path::Path, limit: u64) -> Option<(String, Option<String>)> {
        let parser = self.parser.read().ok()?;
        let history = self.history.lock().unwrap_or_else(|e| e.into_inner());
        let mut slot = self.recorder.lock().ok()?;
        if slot.is_none() {
            *slot = Recorder::open(dir, &self.name, limit, 0, parser.screen(), &history).ok();
        }
        let log = slot.as_ref().map(|recorder| recorder.log.clone())?;
        let mut inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        if inbox.is_none() {
            let file = format!("{}.sock", log.trim_end_matches(".log"));
            *inbox = crate::inbox::Inbox::open(&file, Arc::clone(&self.writer)).ok();
        }
        let input = inbox.as_ref().map(|inbox| inbox.path().to_string_lossy().into_owned());
        Some((log, input))
    }

    /// Where the child's cursor is, as (row, column) inside the pane's inner rect.
    pub fn cursor(&self) -> (u16, u16) {
        self.parser
            .read()
            .map(|parser| parser.screen().cursor_position())
            .unwrap_or((0, 0))
    }

    /// Everything the pass left behind. Consumes the session: the pty and the parser go with it.
    pub fn into_transcript(mut self, rows: u16, cols: u16, ended: Ended) -> Vec<Line<'static>> {
        // The reader thread is joined first, so every byte the child wrote before it died is in
        // the parser before the transcript is taken from it.
        self.stop();
        let name = self.name.clone();
        match self.parser.write() {
            Ok(mut parser) => transcript(&mut parser, rows, cols, ended, &name),
            // A poisoned lock means the reader thread panicked mid-write; the pass still ended,
            // and the line saying so is the one thing worth keeping.
            Err(_) => {
                let (text, failed) = exit_line(&name, ended);
                let style =
                    if failed { Style::default().fg(Color::Red) } else { Style::default() };
                vec![Line::from(Span::styled(text, style))]
            }
        }
    }

    /// Signal the child and leave it to be reaped by the next `sync`, so a killed pass becomes an
    /// ordinary retained transcript rather than vanishing. Returns the signal that is sent first -
    /// see `KILL_SIGNAL`, including what the pty crate does when the child ignores it.
    ///
    /// The reader thread is NOT joined here: it ends at EOF on its own, and joining it would make
    /// a keystroke wait for the child's whole output to drain. `child.kill()` itself is not
    /// instant either - `KILL_SIGNAL` has the measurement - but it is bounded and short.
    fn signal(&mut self) -> i32 {
        let _ = self.child.kill();
        KILL_SIGNAL
    }

    /// Kill the child and let the reader thread end at EOF. Idempotent: `into_transcript` calls
    /// it, and so does `Drop`.
    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Session {
    /// A pane the navigator can no longer see must not leave an agent running against a bead
    /// nobody is watching.
    fn drop(&mut self) {
        self.stop();
    }
}


/// What the Session pane shows, materialised before the frame so `ui` stays pure over `App`.
#[derive(Clone, Debug, PartialEq)]
pub enum SessionView {
    /// No live session and no retained pass for the selection. `ui` draws its three existing
    /// bodies from this, unchanged.
    None,
    /// Spawned, and the child has printed nothing yet.
    Starting,
    /// At most the pane's own height, rebuilt every frame - which costs nothing. BACK is how
    /// many lines above the child's bottom row the view is scrolled; 0 follows it.
    Live { lines: Vec<Line<'static>>, cursor: (u16, u16), back: usize },
    /// A launch this view attempted and the launcher refused. Kept until that agent is started
    /// again, exactly as a retained pass is, and drawn in a red pane.
    Refused { lines: Arc<Vec<Line<'static>>>, at: DateTime<Utc> },
    /// Up to `SCROLLBACK_LINES` lines, built once when the child is reaped and shared by
    /// reference from then on. **The `Arc` is load-bearing**: `sync` runs five times a second,
    /// and cloning ten thousand `Line`s per frame would be the most expensive thing this program
    /// does.
    Ended { lines: Arc<Vec<Line<'static>>>, at: DateTime<Utc> },
}

impl Default for SessionView {
    fn default() -> Self {
        Self::None
    }
}

/// `cerebro-return-delay`'s default (`emacs/cerebro.el:1976-1989`), 0.3 seconds.
pub const RETURN_DELAY: Duration = Duration::from_millis(300);

/// A pass that has ended, kept until that agent starts again.
#[derive(Clone, Debug)]
pub struct Retained {
    pub lines: Arc<Vec<Line<'static>>>,
    pub at: DateTime<Utc>,
}

/// A stop this view performed, remembered until the child is reaped, so the retained pass says
/// what happened rather than what the pty crate could see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Deliberate {
    /// `k`: the navigator killed it, with this signal.
    Killed(i32),
    /// Supervision ended it: a finished pass, or a stop flag.
    ByView,
}

/// Every session this process is hosting, plus every pass it has retained, by agent name.
///
/// `main` owns it. `App` never does: `App` is what the renderer reads, and a struct holding
/// process handles is not something `ui::draw` should be able to reach.
#[derive(Default, Debug)]
pub struct SessionHost {
    live: HashMap<String, Session>,
    retained: HashMap<String, Retained>,
    /// Launches this view attempted and the launcher refused, kept until that agent starts again.
    refused: HashMap<String, Retained>,
    /// Stops this view performed, remembered until the child is reaped. The reap path trusts
    /// this over whatever the pty crate says the status was, because this view is the one that
    /// stopped the child - and 0.9 renders a terminating signal as a NAME rather than a number.
    ending: HashMap<String, Deliberate>,
    /// Each name's last abnormal exit, kept by the host because the host is what reaps. Cleared
    /// by a start, exactly as a retained pass is: a verdict that outlived the run that produced
    /// it would sit on a row whose session is perfectly healthy.
    exits: BTreeMap<String, crate::lifecycle::LastExit>,
    /// Carriage returns owed to sessions that have been typed a line, and when each is due.
    pending: Vec<(String, Instant)>,
    /// Children reaped since `take_reaped` was last called, and the last line each painted.
    /// See it.
    reaped: Vec<(String, Ended, Option<String>)>,
    /// What `publish` last wrote for each name: the log it named, and when.
    published: HashMap<String, (String, Instant)>,
    /// `LOG_LIMIT`, unless a case has set a smaller one.
    log_limit: Option<u64>,
    /// Whether `publish` has swept DIR of a gone view's leftovers yet.
    swept: bool,
}

impl SessionHost {
    /// Start NAME. Replaces that agent's retained pass, which is what "retained until the next
    /// start" means. Refuses when NAME already has a live session.
    pub fn spawn(
        &mut self,
        name: &str,
        paths: &ReaderPaths,
        bead: Option<&str>,
    ) -> Result<(), ReadError> {
        self.insert(name, Session::spawn(name, paths, bead)?);
        Ok(())
    }

    /// `spawn`, with the session already made - the seam the cases use, and the one `cb-kcs.2.3`
    /// will put behind the `s` key.
    pub fn insert(&mut self, name: &str, session: Session) {
        self.retained.remove(name);
        self.refused.remove(name);
        self.ending.remove(name);
        self.exits.remove(name);
        self.live.insert(name.to_string(), session);
    }

    /// Kill NAME's live session, if there is one, and delete its state file. Returns whether there
    /// was one.
    ///
    /// The child is killed and left to be reaped by the next `sync`, so a killed pass becomes an
    /// ordinary retained view carrying `<Name> was killed by signal 1.` - the navigator's choice
    /// (Q13), and where `k` parts company with Emacs, which removes the buffer and its output
    /// with it. The stop flag is NOT touched: `k` is not a retire.
    pub fn kill(&mut self, paths: &ReaderPaths, name: &str) -> bool {
        let Some(session) = self.live.get_mut(name) else { return false };
        let signal = session.signal();
        self.ending.insert(name.to_string(), Deliberate::Killed(signal));
        // A state file that outlives its session outlives its pid, and a pid is reused.
        let _ = crate::lifecycle::delete_state_file(paths, name);
        true
    }

    /// End NAME's session because the view decided to - a finished pass, or a stop flag.
    ///
    /// Kills the child, records that this view did it so the reap says so rather than reporting a
    /// killing, and deletes the state file: a file naming a session that has been ended is a
    /// claim about a pid that no longer exists, and pids are recycled. The stop flag is NOT
    /// touched - clearing it belongs to a retire and to nothing else, and the caller does it.
    ///
    /// **The retained transcript is always kept** (the navigator's choice, Q4). `emacs/cerebro.el`
    /// keeps a buffer for an interactive role and a `waiting` implementer and kills it for an
    /// `idle` or `standby` one; that exception is deliberately not carried over. One rule instead
    /// of two, and a transcript thrown away cannot be recovered.
    ///
    /// Returns whether there was a session to end.
    pub fn end(&mut self, paths: &ReaderPaths, name: &str) -> bool {
        let Some(session) = self.live.get_mut(name) else { return false };
        session.signal();
        self.ending.insert(name.to_string(), Deliberate::ByView);
        let _ = crate::lifecycle::delete_state_file(paths, name);
        true
    }

    /// NAME's last abnormal exit, if it had one.
    pub fn last_exit(&self, name: &str) -> Option<crate::lifecycle::LastExit> {
        self.exits.get(name).copied()
    }

    /// Every child reaped since this was last called, and what ended it.
    ///
    /// A queue rather than a field on `exits`, because the two answer different questions:
    /// `exits` is the row's standing verdict and forgets a clean ending, where this is the record
    /// of an ending having happened at all - which is what cb-kcs.4.4's `exit` line is. Drained
    /// once per frame; nothing here writes a file, and this module keeps its own contract of
    /// knowing nothing about the log.
    ///
    /// **This call is the only thing that bounds the queue** - `main::log_exits` is its one caller
    /// and runs once per frame, so a host nobody drains keeps one entry per session it ever
    /// reaped. That is every bare `SessionHost` in the tests, where it is a handful of entries and
    /// the host is dropped with the case.
    pub fn take_reaped(&mut self) -> Vec<(String, Ended, Option<String>)> {
        std::mem::take(&mut self.reaped)
    }

    /// Every name's last abnormal exit, for `App::set_exits`. A small map cloned once per frame.
    pub fn exits(&self) -> BTreeMap<String, crate::lifecycle::LastExit> {
        self.exits.clone()
    }

    /// Every name this view has told to close and whose child it has not yet reaped - the window
    /// `supervisable` describes just below, named so a row can be drawn honestly across it
    /// (cb-m0c). For `App::set_closing`, beside `exits`.
    pub fn ending_names(&self) -> std::collections::BTreeSet<String> {
        self.ending.keys().cloned().collect()
    }

    /// Is NAME a session this view may act on - live, and not one it has already stopped?
    ///
    /// `is_live` alone is not that: `end` and `kill` leave the child to be reaped by the next
    /// `sync`, so a name stays `is_live` for a frame or two after this view has finished with it,
    /// and a supervision loop reading `is_live` would end the same session on every tick and
    /// announce it every time.
    pub fn supervisable(&self, name: &str) -> bool {
        self.is_live(name) && !self.ending.contains_key(name)
    }

    /// The names of EVERY live session, in ROSTER order first: the quit-refusal pane names them,
    /// and a map's iteration order would reorder them between frames.
    ///
    /// A live session whose name the roster does not carry is still named, sorted, after the rest.
    /// That is not tidiness: the quit refusal is built from this list, and a name missing from it
    /// is an agent this view would kill on the way out - which is the one thing that pane exists
    /// to prevent. The roster is empty until a fleet read has succeeded, so it happens.
    pub fn live_names(&self, roster_order: &[String]) -> Vec<String> {
        let mut named: Vec<String> =
            roster_order.iter().filter(|name| self.live.contains_key(*name)).cloned().collect();
        let mut rest: Vec<String> = self
            .live
            .keys()
            .filter(|name| !roster_order.contains(name))
            .cloned()
            .collect();
        rest.sort();
        named.extend(rest);
        named
    }

    /// Record that NAME's launch was refused, with the launcher's own words. Replaces that agent's
    /// retained pass, the way a start does.
    ///
    /// It also records the refusal as that name's last exit. A launch that never became a process
    /// has no status for `classify_exit` to read, and without this it would leave no verdict at
    /// all - so `model::apply_standby` would restate the row as `Standby` and the trigger, having
    /// no `started_at` to measure a floor against, would launch it again on the next fleet read,
    /// for ever (cb-kcs.4.1's Q5, and the 135-launches shape it exists to prevent).
    pub fn note_refusal(&mut self, name: &str, message: &str, at: DateTime<Utc>) {
        self.retained.remove(name);
        let lines = refusal_lines(message);
        self.refused.insert(name.to_string(), Retained { lines: Arc::new(lines), at });
        self.exits.insert(name.to_string(), crate::lifecycle::LastExit::Refused);
    }

    /// Record that the view has stopped retrying NAME. Overwrites whatever exit record it had -
    /// the give-up is the more useful of the two, and the code it replaces is already on the
    /// retained screen. `insert` removing NAME's entry is what makes `s` the way back.
    pub fn note_gave_up(&mut self, name: &str, failures: u32) {
        self.exits
            .insert(name.to_string(), crate::lifecycle::LastExit::GaveUp { failures });
    }

    /// How many children are alive.
    pub fn live_count(&self) -> usize {
        self.live.len()
    }

    /// Is NAME's session live and able to take a keystroke?
    pub fn is_live(&self, name: &str) -> bool {
        self.live.contains_key(name)
    }

    /// Scroll NAME's live view LINES further back, or forward when negative.
    pub fn scroll(&mut self, name: &str, lines: isize) {
        if let Some(session) = self.live.get_mut(name) {
            session.scroll(lines);
        }
    }

    /// Forward BYTES to NAME's live session, if there is one.
    pub fn send(&mut self, name: &str, bytes: &[u8]) {
        if let Some(session) = self.live.get_mut(name) {
            session.send(bytes);
        }
    }

    /// Send TEXT to NAME's session now, and its carriage return `RETURN_DELAY` later.
    ///
    /// Two writes, not one, and this is not a nicety: sent together they arrive in one terminal
    /// read, and a TUI that treats a burst ending in a return as a paste puts the newline in its
    /// composer instead of submitting it - which leaves a nudged agent sitting on the message it
    /// was nudged with.
    ///
    /// It goes through `send`, which does not care whether the pane is focused: a nudge is the
    /// view typing into a session nobody is looking at.
    pub fn type_line(&mut self, name: &str, text: &str, at: Instant) {
        if !self.is_live(name) {
            return;
        }
        self.send(name, text.as_bytes());
        self.pending.push((name.to_string(), at + RETURN_DELAY));
    }

    /// Send any carriage return that has come due. Called once per loop iteration, beside `sync`.
    ///
    /// A name whose session has gone in the meantime is dropped silently, exactly as the elisp
    /// timer re-checks buffer liveness before it sends.
    pub fn flush_returns(&mut self, at: Instant) {
        let due: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, when)| *when <= at)
            .map(|(name, _)| name.clone())
            .collect();
        self.pending.retain(|(_, when)| *when > at);
        for name in due {
            self.send(&name, b"\r");
        }
    }

    /// Record each live session's output to a log in DIR and publish `DIR/<name>.json` naming
    /// it, for readers outside this process; withdraw both for any session no longer live.
    ///
    /// The publication is rewritten when its log changes, and every `SCREEN_REFRESH` regardless,
    /// so its `updated_at` says the publisher is alive. A failed write is dropped: the next frame
    /// tries again, and the pane here is unaffected.
    pub fn publish(&mut self, dir: &std::path::Path, now: Instant, at: DateTime<Utc>) {
        if !self.swept {
            self.swept = true;
            sweep(dir, at);
        }
        let gone: Vec<String> =
            self.published.keys().filter(|name| !self.live.contains_key(*name)).cloned().collect();
        for name in gone {
            // The log went with its session's recorder.
            self.published.remove(&name);
            let _ = std::fs::remove_file(dir.join(format!("{name}.json")));
        }
        let limit = self.log_limit.unwrap_or(LOG_LIMIT);
        for (name, session) in &self.live {
            let Some((log, input)) = session.recording(dir, limit) else { continue };
            let due = match self.published.get(name) {
                None => true,
                Some((last, when)) => {
                    *last != log || now.saturating_duration_since(*when) >= SCREEN_REFRESH
                }
            };
            if !due {
                continue;
            }
            let publication =
                PublishedSession { name: name.clone(), log: log.clone(), updated_at: at, input };
            if write_publication(dir, &publication).is_ok() {
                self.published.insert(name.clone(), (log, now));
            }
        }
    }

    /// Start every log from now on again once it passes LIMIT bytes, rather than `LOG_LIMIT`.
    pub fn limit_logs(&mut self, limit: u64) {
        self.log_limit = Some(limit);
    }

    /// Once per frame: reap any child that has exited into `retained`, resize the selected
    /// agent's session to the pane it is drawn in, and return what the pane should show.
    ///
    /// ROWS and COLS are the Session pane's own inner geometry from `ui::metrics`, so the child
    /// is always the size of the pane it is drawn in.
    pub fn sync(
        &mut self,
        selected: Option<&str>,
        rows: u16,
        cols: u16,
        now: DateTime<Utc>,
    ) -> SessionView {
        // Every child is reaped, not only the selected one: an unwatched pass that ended must
        // still become a retained transcript, and its pty must still be released.
        let ended: Vec<(String, Ended)> = self
            .live
            .iter_mut()
            .filter_map(|(name, session)| session.poll_exit().map(|ended| (name.clone(), ended)))
            .collect();
        for (name, end) in ended {
            let Some(mut session) = self.live.remove(&name) else { continue };
            // This view knows what it signalled; the pty crate cannot say. See `KILL_SIGNAL`.
            let end = match self.ending.remove(&name) {
                Some(Deliberate::Killed(signal)) => Ended::Signal(signal),
                Some(Deliberate::ByView) => Ended::ByView,
                None => end,
            };
            // The reader thread is joined BEFORE the screen is read: `Child::try_wait` answers
            // as soon as the child is gone, which can be before the parser has seen its last
            // bytes. `stop` is idempotent, so `into_transcript`'s own call below is a no-op.
            //
            // `Session::signal` avoids this join on purpose - it runs on a KEYSTROKE, and the
            // master's EOF waits for every process holding the slave, a shim's grandchild
            // included. Here the child is already REAPED, so the only bytes left are ones
            // already written, and the transcript path has always joined at exactly this point.
            // The refusal branch below is the one that did not, which is the defect cured.
            session.stop();
            let (child_rows, child_cols) = session.size;
            let message = screen_message(&session, child_rows, child_cols);
            self.reaped.push((name.clone(), end, last_screen_line(&message)));
            match crate::lifecycle::classify_exit(end) {
                Some(exit) => {
                    self.exits.insert(name.clone(), exit);
                }
                None => {
                    self.exits.remove(&name);
                }
            }
            // `scripts/launch-preflight` and `scripts/launch` refuse with exit 2 and one line on
            // stderr in every one of their refusal paths; `launch` then EXECS the agent CLI, so
            // every other non-zero status belongs to the CLI rather than to the launcher.
            //
            // The refusal's words are taken from the CHILD'S OWN SCREEN, before the transcript is
            // built: a transcript carries `exit_line`'s closing lines too, and recognising those
            // by their wording would make the refusal pane quote the exit line back at the
            // navigator the day that sentence changed.
            if end == Ended::Status(2) {
                self.note_refusal(&name, &message, now);
                continue;
            }
            // The transcript is taken at the size the child was last drawn at, which is the size
            // its own screen was written for.
            let lines = session.into_transcript(child_rows, child_cols, end);
            self.retained.insert(name, Retained { lines: Arc::new(lines), at: now });
        }
        let Some(name) = selected else { return SessionView::None };
        if let Some(session) = self.live.get_mut(name) {
            session.request_size(rows, cols, Instant::now());
            return match session.view(rows, cols) {
                Some((lines, back)) => SessionView::Live { lines, cursor: session.cursor(), back },
                // Spawned and silent: never `None`, which would read as "no session at all".
                None => SessionView::Starting,
            };
        }
        if let Some(refused) = self.refused.get(name) {
            return SessionView::Refused { lines: Arc::clone(&refused.lines), at: refused.at };
        }
        match self.retained.get(name) {
            Some(retained) => {
                SessionView::Ended { lines: Arc::clone(&retained.lines), at: retained.at }
            }
            None => SessionView::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe;

    fn standby_at(path: &std::path::Path) -> Option<PublishedStandby> {
        std::fs::read_to_string(path).ok().map(|text| serde_json::from_str(&text).unwrap())
    }

    #[test]
    fn standby_is_rewritten_when_it_changes_and_on_the_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/standby.json");
        let names = |list: &[&str]| list.iter().map(|name| name.to_string()).collect();
        let start = Instant::now();
        let at = |seconds: i64| DateTime::<Utc>::from_timestamp(1_000 + seconds, 0).unwrap();
        let mut publisher = StandbyPublisher::default();
        let standby = |names, updated_at| PublishedStandby { names, updated_at, ..Default::default() };

        publisher.publish(&path, standby(names(&["Moira"]), at(0)), start);
        assert_eq!(standby_at(&path).unwrap(), standby(names(&["Moira"]), at(0)));

        publisher.publish(&path, standby(names(&["Moira"]), at(1)), start + Duration::from_secs(1));
        assert_eq!(standby_at(&path).unwrap().updated_at, at(0), "unchanged and not yet due");

        publisher.publish(&path, standby(names(&[]), at(2)), start + Duration::from_secs(2));
        assert_eq!(standby_at(&path).unwrap(), standby(names(&[]), at(2)));

        publisher.publish(&path, standby(names(&[]), at(7)), start + Duration::from_secs(2) + SCREEN_REFRESH);
        assert_eq!(standby_at(&path).unwrap().updated_at, at(7), "refreshed");

        publisher.withdraw();
        assert_eq!(standby_at(&path).unwrap().updated_at, at(7), "another view's file is not touched");
        publisher.publish(&path, standby(names(&[]), at(8)), start + Duration::from_secs(8));
        assert_eq!(standby_at(&path).unwrap().updated_at, at(8), "supervising again publishes at once");
        let socket = PublishedStandby { control: Some("/tmp/c.sock".into()), ..standby(names(&[]), at(9)) };
        publisher.publish(&path, socket.clone(), start + Duration::from_secs(9));
        assert_eq!(standby_at(&path).unwrap().control.as_deref(), Some("/tmp/c.sock"), "a control socket, at once");
        let handed = [("Cyclops".to_string(), "cb-njw".to_string())].into_iter().collect();
        publisher.publish(&path, PublishedStandby { handed, ..socket }, start + Duration::from_secs(10));
        assert_eq!(standby_at(&path).unwrap().handed["Cyclops"], "cb-njw", "a handed bead, at once");
    }

    #[test]
    fn standby_publication_carries_and_republishes_hosted_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/standby.json");
        let start = Instant::now();
        let at = |seconds: i64| DateTime::<Utc>::from_timestamp(1_000 + seconds, 0).unwrap();
        let mut publisher = StandbyPublisher::default();
        let quiet = PublishedStandby { updated_at: at(0), ..Default::default() };
        publisher.publish(&path, quiet.clone(), start);
        let hosted = ["Moira".to_string()].into_iter().collect();
        publisher.publish(&path, PublishedStandby { hosted, updated_at: at(1), ..quiet }, start + Duration::from_secs(1));
        let read = standby_at(&path).unwrap();
        assert_eq!(read.updated_at, at(1), "a change in what the view hosts publishes at once");
        assert!(read.hosted.contains("Moira"));

        let old: PublishedStandby =
            serde_json::from_str(r#"{"names":["Storm"],"updated_at":"2026-01-01T00:00:00Z"}"#).unwrap();
        assert!(old.hosted.is_empty(), "an older view's file hosts nothing");
        assert!(old.closing.is_empty(), "and closes nothing");

        let closing = ["Moira".to_string()].into_iter().collect();
        publisher.publish(&path, PublishedStandby { closing, updated_at: at(2), ..read }, start + Duration::from_secs(2));
        let read = standby_at(&path).unwrap();
        assert_eq!(read.updated_at, at(2), "a change in what the view closes publishes at once");
        assert!(read.closing.contains("Moira"));
    }

    /// cb-n6ht: a reader composing from the publication holds a closing row as the view does.
    #[test]
    fn a_publication_composes_rows_as_the_view_does() {
        use crate::model::{compose_fleet, AgentKind, FleetRow, RowState};
        let row = |state| FleetRow {
            name: "Storm".into(),
            role: "producer".into(),
            kind: AgentKind::Interactive,
            state,
            phase: None,
            bead: Some("cb-1".into()),
            since: None,
            phase_since: None,
            pid: None,
            turn_ended: None,
            sessions: 0,
            diagnostic: None,
        };
        let published = PublishedStandby { closing: ["Storm".to_string()].into_iter().collect(), ..Default::default() };
        let previous = vec![row(RowState::Waiting)];
        let rows = compose_fleet(vec![row(RowState::Up)], &published.facts(&previous));
        assert_eq!(rows[0].state, RowState::Waiting);
        let open = compose_fleet(vec![row(RowState::Up)], &PublishedStandby::default().facts(&previous));
        assert_eq!(open[0].state, RowState::Up, "nothing closing, nothing held");
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn with(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn keys_become_the_bytes_a_child_expects() {
        let cases: Vec<(KeyEvent, Vec<u8>)> = vec![
            (key(KeyCode::Char('a')), vec![97]),
            (with(KeyCode::Char('c'), KeyModifiers::CONTROL), vec![3]),
            (with(KeyCode::Char('@'), KeyModifiers::CONTROL), vec![0]),
            (with(KeyCode::Char('x'), KeyModifiers::ALT), vec![27, 120]),
            (key(KeyCode::Enter), vec![13]),
            (key(KeyCode::Backspace), vec![127]),
            (key(KeyCode::Esc), vec![27]),
            (key(KeyCode::Left), vec![27, 91, 68]),
            (key(KeyCode::Right), vec![27, 91, 67]),
            (key(KeyCode::Up), vec![27, 91, 65]),
            (key(KeyCode::Down), vec![27, 91, 66]),
            (key(KeyCode::Home), vec![27, 91, 72]),
            (key(KeyCode::End), vec![27, 91, 70]),
            (key(KeyCode::Insert), vec![27, 91, 50, 126]),
            (key(KeyCode::Delete), vec![27, 91, 51, 126]),
            (key(KeyCode::PageUp), vec![27, 91, 53, 126]),
            (key(KeyCode::PageDown), vec![27, 91, 54, 126]),
            (key(KeyCode::F(1)), vec![27, 79, 80]),
            (key(KeyCode::F(4)), vec![27, 79, 83]),
            // A multi-byte char travels as its UTF-8, not as a lossy single byte.
            (key(KeyCode::Char('ä')), vec![0xc3, 0xa4]),
        ];
        for (event, expected) in cases {
            assert_eq!(key_bytes(event), Some(expected), "for {event:?}");
        }
    }

    #[test]
    fn an_unmapped_key_produces_no_bytes() {
        assert_eq!(key_bytes(key(KeyCode::F(9))), None);
        assert_eq!(
            key_bytes(with(KeyCode::Char('1'), KeyModifiers::CONTROL)),
            None
        );
        let mut release = key(KeyCode::Char('a'));
        release.kind = KeyEventKind::Release;
        assert_eq!(key_bytes(release), None);
    }

    /// cb-lmk: both tabs are the agent's, in every encoding a terminal reports Shift-Tab by.
    #[test]
    fn tab_and_back_tab_become_their_terminal_bytes() {
        assert_eq!(key_bytes(key(KeyCode::Tab)), Some(vec![9]));
        assert_eq!(key_bytes(key(KeyCode::BackTab)), Some(b"\x1b[Z".to_vec()));
        assert_eq!(
            key_bytes(with(KeyCode::BackTab, KeyModifiers::SHIFT)),
            Some(b"\x1b[Z".to_vec())
        );
        assert_eq!(
            key_bytes(with(KeyCode::Tab, KeyModifiers::SHIFT)),
            Some(b"\x1b[Z".to_vec())
        );
    }

    /// `Ctrl-I` IS `0x09`, and always was - the same byte `Tab` itself sends since cb-lmk.
    #[test]
    fn ctrl_i_still_sends_a_literal_tab() {
        assert_eq!(
            key_bytes(with(KeyCode::Char('i'), KeyModifiers::CONTROL)),
            Some(vec![9])
        );
    }

    /// A parser of the given size, fed BYTES.
    fn parser(rows: u16, cols: u16, bytes: &[u8]) -> vt100::Parser {
        let mut parser = vt100::Parser::new(rows, cols, SCROLLBACK_LINES);
        parser.process(bytes);
        parser
    }

    fn texts(line: &Line<'static>) -> Vec<String> {
        line.spans.iter().map(|span| span.content.to_string()).collect()
    }

    #[test]
    fn a_coloured_line_materialises_into_styled_spans() {
        // Bold red `hi', then ordinary `there'.
        let parser = parser(4, 20, b"\x1b[1;31mhi\x1b[0m there");
        let lines = materialise(parser.screen(), 4, 20);
        assert_eq!(texts(&lines[0]), vec!["hi".to_string(), " there".to_string()]);
        assert_eq!(
            lines[0].spans[0].style,
            Style::default().fg(Color::Indexed(1)).add_modifier(Modifier::BOLD)
        );
        assert_eq!(lines[0].spans[1].style, Style::default());
        // The row is twenty cells wide and the padding is gone.
        assert_eq!(lines[0].spans.len(), 2);
    }

    #[test]
    fn an_indexed_and_a_true_colour_both_survive() {
        let parser = parser(2, 20, b"\x1b[38;5;208ma\x1b[38;2;10;20;30mb");
        let lines = materialise(parser.screen(), 2, 20);
        assert_eq!(lines[0].spans[0].style.fg, Some(Color::Indexed(208)));
        assert_eq!(lines[0].spans[1].style.fg, Some(Color::Rgb(10, 20, 30)));
    }

    #[test]
    fn a_blank_screen_materialises_to_blank_lines() {
        let parser = parser(3, 10, b"");
        let lines = materialise(parser.screen(), 3, 10);
        assert_eq!(lines.len(), 3);
        for line in &lines {
            assert!(line.spans.is_empty(), "expected an empty line, got {line:?}");
        }
    }


    /// A `/bin/sh -c' session, at the given size. POSIX utilities only, and never
    /// `scripts/launch': a case that started a real agent would claim a bead.
    fn shell(script: &str, rows: u16, cols: u16) -> Session {
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.arg("-c");
        command.arg(script);
        // A child that inherited the developer's own TERM would emit whatever that terminal
        // wants; `dumb' keeps the bytes a plain stream on every machine.
        command.env("TERM", "dumb");
        Session::spawn_command("Cyclops", command, rows, cols).expect("the session spawns")
    }

    /// Poll until PREDICATE holds; panic with what the screen said if it never does. A bare
    /// `sleep' is either flaky or slow, and an unbounded loop is a CI job that hangs until the
    /// runner kills it. `probe::POLL_BOUND' is the bound every other child in this crate already
    /// gets (`readers.rs').
    fn settle(session: &mut Session, what: &str, mut predicate: impl FnMut(&mut Session) -> bool) {
        if !probe::wait_until(probe::POLL_BOUND, || predicate(session)) {
            panic!("never settled: {what}\nscreen was {:?}", session.screen(24, 80));
        }
    }

    /// The screen's rows as plain text, blank rows and all.
    fn screen_text(session: &Session, rows: u16, cols: u16) -> Vec<String> {
        session
            .screen(rows, cols)
            .unwrap_or_default()
            .iter()
            .map(|line| texts(line).join(""))
            .collect()
    }

    fn published(dir: &std::path::Path, name: &str) -> Option<PublishedSession> {
        let text = std::fs::read_to_string(dir.join(format!("{name}.json"))).ok()?;
        Some(serde_json::from_str(&text).expect("a published session is valid JSON"))
    }

    /// The log NAME's publication points at, lossily as text; `None` until both exist.
    fn recorded(dir: &std::path::Path, name: &str) -> Option<(String, String)> {
        let publication = published(dir, name)?;
        let bytes = std::fs::read(dir.join(&publication.log)).ok()?;
        Some((publication.log, String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// Publish until NAME's log satisfies WANTED, and return it.
    fn record_until(
        host: &mut SessionHost,
        dir: &std::path::Path,
        name: &str,
        wanted: impl Fn(&str) -> bool,
    ) -> (String, String) {
        probe::wait_for(probe::POLL_BOUND, || {
            host.publish(dir, Instant::now(), Utc::now());
            recorded(dir, name).filter(|(_, log)| wanted(log))
        })
        .unwrap_or_else(|| panic!("never recorded; last saw {:?}", recorded(dir, name)))
    }

    #[test]
    fn a_live_session_records_its_output_for_other_readers() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = SessionHost::default();
        host.insert("Storm", shell(r#"printf "hello from storm\r\n"; sleep 5"#, 12, 40));
        let (_, log) = record_until(&mut host, dir.path(), "Storm", |log| {
            log.contains("hello from storm")
        });
        assert!(log.starts_with("\u{1b}[8;12;40t"), "the log opens with its size: {log:?}");
        assert_eq!(published(dir.path(), "Storm").unwrap().name, "Storm");
    }

    /// What the web console types reaches the child as the view's own keyboard does.
    #[test]
    fn a_recorded_session_takes_input_through_its_published_inbox() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let mut host = SessionHost::default();
        host.insert("Storm", shell(r#"stty -echo; printf "ready\r\n"; read line; printf "got %s\r\n" "$line"; sleep 5"#, 12, 40));
        record_until(&mut host, dir.path(), "Storm", |log| log.contains("ready"));
        let inbox = published(dir.path(), "Storm").unwrap().input.expect("a live session publishes where to type");

        let mut stream = std::os::unix::net::UnixStream::connect(&inbox).unwrap();
        stream.write_all(&crate::inbox::framed(b"hello\r")).unwrap();
        let mut taken = [0u8; 1];
        std::io::Read::read_exact(&mut stream, &mut taken).unwrap();
        assert_eq!(taken, [1], "the inbox says it took the message");
        drop(stream);

        record_until(&mut host, dir.path(), "Storm", |log| log.contains("got hello"));
    }

    /// The web console's typing may hold the pty for as long as the child is not reading; the
    /// view's own thread must not wait for it.
    #[test]
    fn the_views_own_keys_never_wait_for_the_web_consoles_typing() {
        let mut session = shell("sleep 5", 12, 40);
        let writer = Arc::clone(&session.writer);
        let held = writer.lock().unwrap();

        session.send(b"x");

        drop(held);
    }

    #[test]
    fn a_session_that_is_gone_takes_no_more_input() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = SessionHost::default();
        host.insert("Storm", shell(r#"printf "ready\r\n"; sleep 5"#, 12, 40));
        record_until(&mut host, dir.path(), "Storm", |log| log.contains("ready"));
        let inbox = published(dir.path(), "Storm").unwrap().input.unwrap();

        drop(host);

        assert!(std::os::unix::net::UnixStream::connect(&inbox).is_err());
        assert!(!std::path::Path::new(&inbox).exists());
    }

    #[test]
    fn output_is_recorded_once_whenever_recording_begins() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = SessionHost::default();
        host.insert("Storm", shell(r#"printf "first\r\n"; sleep 0.3; printf "later\r\n"; sleep 5"#, 12, 40));
        let (_, log) = record_until(&mut host, dir.path(), "Storm", |log| log.contains("later"));
        assert_eq!(log.matches("first").count(), 1, "{log:?}");
    }

    #[test]
    fn a_log_begun_on_the_alternate_screen_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = SessionHost::default();
        host.insert("Storm", shell(r#"printf "shell prompt\033[?1049hfull screen"; sleep 5"#, 12, 40));
        let seen = probe::wait_until(probe::POLL_BOUND, || {
            host.sync(Some("Storm"), 12, 40, Utc::now());
            host.live.get("Storm").is_some_and(|session| {
                session.parser.read().is_ok_and(|parser| {
                    parser.screen().alternate_screen() && parser.screen().contents().contains("full screen")
                })
            })
        });
        assert!(seen, "the child reached the alternate screen");
        let (_, log) = record_until(&mut host, dir.path(), "Storm", |log| log.contains("full screen"));
        let mut replay = vt100::Parser::new(12, 40, 0);
        replay.process(log.as_bytes());
        assert!(replay.screen().alternate_screen(), "the replay is on the alternate screen: {log:?}");
        assert!(replay.screen().contents().contains("full screen"), "{log:?}");
        replay.process(b"\x1b[?1049l");
        assert!(
            replay.screen().contents().contains("shell prompt"),
            "leaving the alternate screen restores the normal one: {log:?}"
        );
    }

    #[test]
    fn a_resize_is_recorded_in_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = SessionHost::default();
        host.insert("Storm", shell(r#"printf "sized\r\n"; sleep 5"#, 12, 40));
        record_until(&mut host, dir.path(), "Storm", |log| log.contains("sized"));
        host.sync(Some("Storm"), 20, 60, Utc::now());
        std::thread::sleep(RESIZE_SETTLE);
        host.sync(Some("Storm"), 20, 60, Utc::now());
        record_until(&mut host, dir.path(), "Storm", |log| log.contains("\u{1b}[8;20;60t"));
    }

    #[test]
    fn a_full_log_starts_again_from_the_current_screen() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = SessionHost::default();
        host.limit_logs(256);
        host.insert("Storm", shell(r#"i=0; while [ $i -lt 40 ]; do printf "line %s\r\n" $i; i=$((i+1)); sleep 0.02; done; sleep 5"#, 12, 40));
        let (first, _) = record_until(&mut host, dir.path(), "Storm", |_| true);
        let (second, log) = record_until(&mut host, dir.path(), "Storm", |log| log.contains("line 39"));
        assert_ne!(first, second, "the log was replaced");
        assert!(!dir.path().join(&first).exists(), "the full log is removed");
        assert!(log.starts_with("\u{1b}[8;12;40t"), "{log:?}");
    }

    #[test]
    fn lines_the_alternate_screen_scrolls_away_outlive_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = SessionHost::default();
        host.limit_logs(1024);
        host.insert("Storm", shell(r#"printf "\033[?1049h"; sleep 0.3; i=0; while [ $i -lt 80 ]; do printf "line %s\r\n" $i; i=$((i+1)); sleep 0.01; done; sleep 5"#, 4, 40));
        let (first, _) = record_until(&mut host, dir.path(), "Storm", |_| true);
        let (last, log) = record_until(&mut host, dir.path(), "Storm", |log| log.contains("line 79"));
        assert_ne!(first, last, "the log was replaced");
        assert!(log.contains(&format!("\u{1b}]{};[{{\"t\":\"line 0\"}}]\u{7}", crate::history::HISTORY_OSC)), "{log:?}");
        assert!(log.contains("\"line 75\""), "{log:?}");
    }

    #[test]
    fn an_unchanged_publication_is_rewritten_only_to_stay_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = SessionHost::default();
        host.insert("Storm", shell(r#"printf "steady\r\n"; sleep 5"#, 12, 40));
        let start = Instant::now();
        probe::wait_for(probe::POLL_BOUND, || {
            host.publish(dir.path(), start, Utc::now());
            published(dir.path(), "Storm")
        })
        .expect("the session is published");
        std::fs::remove_file(dir.path().join("Storm.json")).unwrap();
        host.publish(dir.path(), start + Duration::from_secs(1), Utc::now());
        assert!(published(dir.path(), "Storm").is_none(), "nothing changed, nothing written");
        host.publish(dir.path(), start + SCREEN_REFRESH, Utc::now());
        assert!(published(dir.path(), "Storm").is_some(), "rewritten so readers see it is live");
    }

    #[test]
    fn an_ended_session_withdraws_its_publication_and_log() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = SessionHost::default();
        host.insert("Storm", shell(r#"printf "bye\r\n"; sleep 1"#, 12, 40));
        let (log, _) = record_until(&mut host, dir.path(), "Storm", |_| true);
        let gone = probe::wait_until(probe::POLL_BOUND, || {
            host.sync(None, 12, 40, Utc::now());
            host.publish(dir.path(), Instant::now(), Utc::now());
            !host.is_live("Storm") && published(dir.path(), "Storm").is_none()
        });
        assert!(gone, "the publication outlived its session");
        assert!(!dir.path().join(log).exists(), "the log outlived its session");
    }

    #[test]
    fn replacing_a_live_session_removes_the_old_log() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = SessionHost::default();
        host.insert("Storm", shell(r#"printf "old\r\n"; sleep 5"#, 12, 40));
        let (old, _) = record_until(&mut host, dir.path(), "Storm", |log| log.contains("old"));
        host.insert("Storm", shell(r#"printf "new\r\n"; sleep 5"#, 12, 40));
        let (new, _) = record_until(&mut host, dir.path(), "Storm", |log| log.contains("new"));
        assert_ne!(old, new);
        assert!(!dir.path().join(old).exists(), "the replaced session's log is removed");
    }

    #[test]
    fn a_first_publish_sweeps_what_a_gone_view_left_behind() {
        let dir = tempfile::tempdir().unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(60);
        let age = |path: &std::path::Path| {
            std::fs::File::options().write(true).open(path).unwrap().set_modified(old).unwrap();
        };
        let stale = PublishedSession {
            name: "Rogue".into(),
            log: "Rogue.1-0-0.log".into(),
            updated_at: Utc::now() - chrono::Duration::seconds(60),
            input: None,
        };
        let fresh = PublishedSession {
            name: "Storm".into(),
            log: "Storm.2-0-0.log".into(),
            updated_at: Utc::now(),
            input: None,
        };
        write_publication(dir.path(), &stale).unwrap();
        write_publication(dir.path(), &fresh).unwrap();
        for log in ["Rogue.1-0-0.log", "Storm.2-0-0.log", "Orphan.3-0-0.log", "Young.4-0-0.log"] {
            std::fs::write(dir.path().join(log), "x").unwrap();
        }
        for log in ["Rogue.1-0-0.log", "Storm.2-0-0.log", "Orphan.3-0-0.log"] {
            age(&dir.path().join(log));
        }

        SessionHost::default().publish(dir.path(), Instant::now(), Utc::now());

        let left: std::collections::BTreeSet<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        let expected: std::collections::BTreeSet<String> =
            ["Storm.json", "Storm.2-0-0.log", "Young.4-0-0.log"].map(String::from).into();
        assert_eq!(left, expected, "a live publisher's files and a just-made log are kept");
    }

    #[test]
    fn a_launcher_that_exits_two_becomes_a_refusal() {
        let mut host = SessionHost::default();
        host.insert(
            "Rogue",
            shell(r#"printf "cerebro: agents/implementer.md is missing\r\n" >&2; exit 2"#, 24, 80),
        );
        let view = settle_host(&mut host, "Rogue", |view| {
            matches!(view, SessionView::Refused { .. })
        });
        let SessionView::Refused { lines, .. } = view else { panic!("not a refusal: {view:?}") };
        let text = probe::text_of(&lines);
        assert!(
            text.iter().any(|line| line == "agents/implementer.md is missing"),
            "the launcher's own words, without its prefix: {text:?}"
        );
        assert!(
            !text.iter().any(|line| line.contains("cerebro: ")),
            "the prefix is dropped: {text:?}"
        );
    }

    /// Exit 2 is the launcher's; every other non-zero status belongs to the agent CLI it execs.
    #[test]
    fn any_other_non_zero_status_is_an_ordinary_ended_pass() {
        let mut host = SessionHost::default();
        host.insert("Rogue", shell("exit 101", 24, 80));
        let view = settle_host(&mut host, "Rogue", |view| {
            matches!(view, SessionView::Ended { .. } | SessionView::Refused { .. })
        });
        assert!(matches!(view, SessionView::Ended { .. }), "{view:?}");
    }

    #[test]
    fn starting_again_replaces_a_refusal() {
        let mut host = SessionHost::default();
        host.note_refusal("Rogue", "cerebro: nope", at("2026-01-01T00:00:00Z"));
        host.insert("Rogue", shell("sleep 5", 24, 80));
        let view = host.sync(Some("Rogue"), 24, 80, at("2026-01-01T00:00:01Z"));
        assert!(matches!(view, SessionView::Starting | SessionView::Live { .. }), "{view:?}");
    }

    #[test]
    fn a_killed_session_says_it_was_killed() {
        let mut host = SessionHost::default();
        host.insert("Cyclops", shell("while :; do sleep 1; done", 24, 80));
        let paths = ReaderPaths {
            consumer_root: std::path::PathBuf::from("/nonexistent"),
            shared_root: std::path::PathBuf::from("/nonexistent"),
            scripts_dir: std::path::PathBuf::from("/nonexistent"),
        };
        assert!(host.kill(&paths, "Cyclops"));
        assert!(!host.kill(&paths, "Storm"), "a name with no session here is not killed");

        let view = settle_host(&mut host, "Cyclops", |view| {
            matches!(view, SessionView::Ended { .. })
        });
        let SessionView::Ended { lines, .. } = view else { panic!("{view:?}") };
        let text = probe::text_of(&lines);
        assert!(
            text.iter().any(|line| line == "Cyclops was killed by signal 1."),
            "this view sent the signal and knows which, and 0.9 sends SIGHUP: {text:?}"
        );
        let killed = lines
            .iter()
            .find(|line| texts(line).join("") == "Cyclops was killed by signal 1.")
            .expect("the exit line");
        assert_eq!(killed.spans[0].style.fg, Some(Color::Red));
    }

    #[test]
    fn a_session_the_view_ended_says_so_rather_than_reading_as_killed() {
        // Ending a session IS a signal 9 (or a SIGHUP that escalates), and saying so to somebody
        // whose agent worked perfectly is exactly the wrong sentence.
        let (text, failed) = exit_line("Cyclops", Ended::ByView);
        assert_eq!(text, "Cyclops finished its pass; the view ended it.");
        assert!(!failed, "a pass the view ended on purpose is not a failure");
    }

    #[test]
    fn a_transcript_of_a_view_ended_pass_closes_with_that_line() {
        let mut parser = vt100::Parser::new(4, 20, SCROLLBACK_LINES);
        parser.process(b"the pass\r\n");
        let lines = transcript(&mut parser, 4, 20, Ended::ByView, "Cyclops");
        let text = probe::text_of(&lines);
        assert!(
            text.iter().any(|line| line == "Cyclops finished its pass; the view ended it."),
            "{text:?}"
        );
        let closing = lines
            .iter()
            .find(|line| texts(line).join("") == "Cyclops finished its pass; the view ended it.")
            .expect("the exit line");
        assert_eq!(closing.spans[0].style.fg, None, "ended on purpose is not red");
    }

    #[test]
    fn end_kills_retains_and_takes_the_state_file_with_it() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let paths = ReaderPaths {
            consumer_root: dir.path().join("worktree"),
            shared_root: dir.path().to_path_buf(),
            scripts_dir: dir.path().join("scripts"),
        };
        std::fs::create_dir_all(dir.path().join(".cerebro/state")).expect("the state directory");
        let state = crate::lifecycle::state_file_path(&paths, "Cyclops");
        let flag = crate::lifecycle::stop_flag_path(&paths, "Cyclops");
        std::fs::write(&state, "{}").expect("a state file");
        std::fs::write(&flag, "").expect("a stop flag");

        let mut host = SessionHost::default();
        host.insert("Cyclops", shell("while :; do sleep 1; done", 24, 80));
        assert!(host.supervisable("Cyclops"));
        assert!(host.end(&paths, "Cyclops"));
        // Between the end and the reap the child is still `is_live`, and a supervision loop
        // reading THAT would end the same session on every tick and announce it every time.
        assert!(host.is_live("Cyclops"));
        assert!(!host.supervisable("Cyclops"));
        assert!(!host.end(&paths, "Storm"), "a name with no session here is not ended");

        assert!(!state.exists(), "a file naming an ended session names a pid that is gone");
        assert!(flag.exists(), "clearing the flag belongs to a retire, and the caller does it");

        let view = settle_host(&mut host, "Cyclops", |view| {
            matches!(view, SessionView::Ended { .. })
        });
        let SessionView::Ended { lines, .. } = view else { panic!("{view:?}") };
        assert!(
            probe::text_of(&lines).iter().any(|line| line == "Cyclops finished its pass; the view ended it."),
            "the transcript is kept, and closes with the view's own sentence"
        );
    }

    /// The reap is the only place a verdict is recorded, and a start is the only thing that
    /// clears one - a verdict that outlived the run that produced it would sit on a row whose
    /// session is perfectly healthy.
    #[test]
    fn a_reaped_child_leaves_a_verdict_until_it_starts_again() {
        let mut host = SessionHost::default();
        host.insert("Storm", shell("exit 2", 24, 80));
        settle_host(&mut host, "Storm", |view| matches!(view, SessionView::Refused { .. }));
        assert_eq!(host.last_exit("Storm"), Some(crate::lifecycle::LastExit::Refused));

        host.insert("Rogue", shell("exit 101", 24, 80));
        settle_host(&mut host, "Rogue", |view| matches!(view, SessionView::Ended { .. }));
        assert_eq!(host.last_exit("Rogue"), Some(crate::lifecycle::LastExit::Code(101)));
        assert_eq!(host.exits().len(), 2, "one per name that has had an abnormal exit");

        // A clean exit is no verdict at all: a blank BEAD column is what "nobody started it"
        // looks like, and that is the truth for a pass that ended with status 0.
        host.insert("Gambit", shell("exit 0", 24, 80));
        settle_host(&mut host, "Gambit", |view| matches!(view, SessionView::Ended { .. }));
        assert_eq!(host.last_exit("Gambit"), None);

        // And neither is this view's own doing: an end reaps as `ByView`, a kill as a signal.
        let paths = ReaderPaths {
            consumer_root: std::path::PathBuf::from("/nonexistent"),
            shared_root: std::path::PathBuf::from("/nonexistent"),
            scripts_dir: std::path::PathBuf::from("/nonexistent"),
        };
        host.insert("Cyclops", shell("while :; do sleep 1; done", 24, 80));
        assert!(host.end(&paths, "Cyclops"));
        settle_host(&mut host, "Cyclops", |view| matches!(view, SessionView::Ended { .. }));
        assert_eq!(host.last_exit("Cyclops"), None);

        // Starting again is what clears a verdict.
        host.insert("Storm", shell("sleep 5", 24, 80));
        assert_eq!(host.last_exit("Storm"), None);
        assert_eq!(host.exits().len(), 1, "only Rogue's verdict is left");
    }

    #[test]
    fn a_typed_line_sends_its_return_separately() {
        let mut host = SessionHost::default();
        host.insert(
            "Cyclops",
            shell(r#"while read line; do printf "got:%s\r\n" "$line"; done"#, 24, 80),
        );
        let at = std::time::Instant::now();
        host.type_line("Cyclops", "hello", at);
        // Before the delay, nothing more is sent: a burst ending in a return would be read as a
        // paste, and the agent would sit on the line it was typed.
        host.flush_returns(at);
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            !host_text(&mut host, "Cyclops").iter().any(|line| line.contains("got:hello")),
            "the line was submitted before its return was due"
        );

        host.flush_returns(at + RETURN_DELAY);
        assert!(
            probe::wait_until(probe::POLL_BOUND, || {
                host_text(&mut host, "Cyclops").iter().any(|line| line.contains("got:hello"))
            }),
            "the return never arrived"
        );
    }

    /// The live screen of NAME's session, as plain strings.
    fn host_text(host: &mut SessionHost, name: &str) -> Vec<String> {
        probe::view_text(&host.sync(Some(name), 24, 80, at("2026-01-01T00:00:00Z")))
    }

    #[test]
    fn live_names_follow_the_roster_rather_than_the_map() {
        let mut host = SessionHost::default();
        for name in ["Cyclops", "Xavier", "Beast"] {
            host.insert(name, shell("sleep 5", 24, 80));
        }
        let order: Vec<String> =
            ["Xavier", "Beast", "Storm", "Cyclops"].iter().map(|n| n.to_string()).collect();
        assert_eq!(
            host.live_names(&order),
            vec!["Xavier".to_string(), "Beast".to_string(), "Cyclops".to_string()]
        );
    }

    /// Poll `sync` until PREDICATE holds, so a case never depends on how fast a child exits.
    fn settle_host(
        host: &mut SessionHost,
        name: &str,
        predicate: impl Fn(&SessionView) -> bool,
    ) -> SessionView {
        let mut last = SessionView::None;
        let settled = probe::wait_for(probe::POLL_BOUND, || {
            let view = host.sync(Some(name), 24, 80, at("2026-01-01T00:00:00Z"));
            if predicate(&view) {
                return Some(view);
            }
            last = view;
            None
        });
        match settled {
            Some(view) => view,
            None => panic!("never settled for {name}: {last:?}"),
        }
    }

    #[test]
    fn a_child_that_prints_appears_on_the_session_screen() {
        let mut session = shell(r#"printf "hello from the pty\r\n""#, 24, 80);
        settle(&mut session, "the greeting", |session| {
            screen_text(session, 24, 80).first().is_some_and(|line| line == "hello from the pty")
        });
    }

    #[test]
    fn a_session_with_no_output_yet_has_no_screen() {
        // A child that says nothing for a moment: the pane must be able to tell "spawned, nothing
        // yet" from "no session", which is what `SessionView::Starting' is.
        let session = shell("sleep 5", 24, 80);
        assert!(session.screen(24, 80).is_none());
    }

    #[test]
    fn bytes_written_to_a_session_come_back_as_output() {
        let mut session = shell(r#"read line; printf "got:%s\r\n" "$line""#, 24, 80);
        session.send(b"hi\r");
        settle(&mut session, "the echoed line", |session| {
            screen_text(session, 24, 80).iter().any(|line| line.contains("got:hi"))
        });
    }

    #[test]
    fn a_new_size_reaches_the_child_once_it_has_held() {
        let mut session = shell("read _", 24, 80);
        let start = Instant::now();
        session.request_size(10, 40, start);
        session.request_size(10, 40, start + RESIZE_SETTLE / 2);
        assert_eq!(session.size, (24, 80), "not yet settled");

        session.request_size(12, 40, start + RESIZE_SETTLE);
        assert_eq!(session.size, (24, 80), "a new size starts the wait again");
        session.request_size(12, 40, start + RESIZE_SETTLE * 2);
        assert_eq!(session.size, (12, 40));

        session.request_size(24, 80, start + RESIZE_SETTLE * 3);
        session.request_size(12, 40, start + RESIZE_SETTLE * 3);
        session.request_size(12, 40, start + RESIZE_SETTLE * 5);
        assert_eq!(session.size, (12, 40), "a size asked for and dropped again is never sent");
    }

    #[test]
    fn resizing_the_pane_resizes_the_child() {
        let mut session = shell("stty size; read _; stty size", 24, 80);
        settle(&mut session, "the first size", |session| {
            screen_text(session, 24, 80).iter().any(|line| line.contains("24 80"))
        });
        session.resize(10, 40);
        session.send(b"\r");
        settle(&mut session, "the second size", |session| {
            screen_text(session, 10, 40).iter().any(|line| line.contains("10 40"))
        });
    }

    #[test]
    fn exit_lines_read_as_agreed() {
        assert_eq!(
            exit_line("Cyclops", Ended::Status(0)),
            ("Cyclops finished with status 0.".to_string(), false)
        );
        assert_eq!(
            exit_line("Cyclops", Ended::Status(101)),
            ("Cyclops finished with status 101.".to_string(), true)
        );
        assert_eq!(
            exit_line("Cyclops", Ended::Signal(9)),
            ("Cyclops was killed by signal 9.".to_string(), true)
        );
    }

    #[test]
    fn a_finished_child_leaves_its_screen_and_a_status_line() {
        let mut session = shell(r#"printf "done\r\n""#, 24, 80);
        let mut ended = None;
        settle(&mut session, "the exit", |session| {
            ended = session.poll_exit();
            ended.is_some()
        });
        assert_eq!(ended, Some(Ended::Status(0)));
        let lines = probe::text_of(&session.into_transcript(24, 80, Ended::Status(0)));
        assert_eq!(
            lines,
            vec![
                "done".to_string(),
                String::new(),
                "Cyclops finished with status 0.".to_string(),
                String::new(),
                "End of retained scrollback. Up/Down scroll while focused.".to_string(),
            ]
        );
    }

    #[test]
    fn a_failing_child_is_reported_with_its_status() {
        let mut session = shell("exit 101", 24, 80);
        let mut ended = None;
        settle(&mut session, "the exit", |session| {
            ended = session.poll_exit();
            ended.is_some()
        });
        assert_eq!(ended, Some(Ended::Status(101)));
        let (text, failed) = exit_line("Cyclops", ended.unwrap());
        assert_eq!(text, "Cyclops finished with status 101.");
        assert!(failed);
        let lines = session.into_transcript(24, 80, ended.unwrap());
        let status = lines.iter().find(|line| texts(line).join("").starts_with("Cyclops")).unwrap();
        assert_eq!(status.spans[0].style.fg, Some(Color::Red));
    }

    #[test]
    fn the_retained_transcript_carries_every_line_that_scrolled_off() {
        let mut session = shell(
            r#"i=1; while [ $i -le 200 ]; do printf "line %s\r\n" $i; i=$((i+1)); done"#,
            24,
            80,
        );
        let mut ended = None;
        settle(&mut session, "the exit", |session| {
            ended = session.poll_exit();
            ended.is_some()
        });
        let lines = probe::text_of(&session.into_transcript(24, 80, ended.unwrap()));
        assert_eq!(lines.first().map(String::as_str), Some("line 1"));
        // The three closing lines the view adds sit under the last thing the agent said.
        let content: Vec<&String> = lines.iter().take(lines.len() - 4).collect();
        assert_eq!(content.last().map(|line| line.as_str()), Some("line 200"));
        assert_eq!(lines.iter().filter(|line| *line == "line 137").count(), 1);
    }


    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn a_finished_session_becomes_a_retained_pass_and_starting_again_replaces_it() {
        let mut host = SessionHost::default();
        host.insert("Cyclops", shell(r#"printf "first pass\r\n""#, 24, 80));
        // `last` is kept for the panic below: on a timeout the message must say what the view
        // actually was, which is the whole point of it.
        let mut last = SessionView::None;
        let view = probe::wait_for(probe::POLL_BOUND, || {
            let view = host.sync(Some("Cyclops"), 24, 80, at("2026-09-01T15:42:00Z"));
            if matches!(view, SessionView::Ended { .. }) {
                return Some(view);
            }
            last = view;
            None
        })
        .unwrap_or(last);
        let SessionView::Ended { lines, at: ended_at } = view else {
            panic!("expected a retained pass, got {view:?}");
        };
        assert_eq!(ended_at, at("2026-09-01T15:42:00Z"));
        assert!(probe::text_of(&lines).iter().any(|line| line == "first pass"), "{:?}", probe::text_of(&lines));
        assert_eq!(host.live_count(), 0);

        // Starting again throws the retained pass away: it is kept until the next start, and no
        // longer.
        host.insert("Cyclops", shell("sleep 5", 24, 80));
        let view = host.sync(Some("Cyclops"), 24, 80, at("2026-09-01T15:45:00Z"));
        assert_eq!(view, SessionView::Starting);
        assert!(host.is_live("Cyclops"));
    }

    #[test]
    fn sync_returns_none_for_an_agent_with_neither() {
        let mut host = SessionHost::default();
        assert_eq!(host.sync(Some("Moira"), 24, 80, at("2026-09-01T15:42:00Z")), SessionView::None);
        assert_eq!(host.sync(None, 24, 80, at("2026-09-01T15:42:00Z")), SessionView::None);
    }

    #[test]
    fn live_count_counts_only_live_children() {
        let mut host = SessionHost::default();
        assert_eq!(host.live_count(), 0);
        host.insert("Cyclops", shell("sleep 5", 24, 80));
        host.insert("Moira", shell("sleep 5", 24, 80));
        assert_eq!(host.live_count(), 2);
        // Two children are independently selectable, and neither answers for the other.
        host.send("Cyclops", b"");
        assert!(host.is_live("Moira"));
        assert!(!host.is_live("Beast"));
    }

    #[test]
    fn a_paste_is_wrapped_in_bracketed_paste_markers() {
        assert_eq!(
            paste_bytes("one\ntwo"),
            b"\x1b[200~one\ntwo\x1b[201~".to_vec()
        );
        // A payload that closes its own bracket would hand the rest of itself to the child as
        // keystrokes; the marker is stripped and the rest travels as pasted text.
        assert_eq!(
            paste_bytes("a\x1b[201~rm -rf /"),
            b"\x1b[200~arm -rf /\x1b[201~".to_vec()
        );
    }

    #[test]
    fn a_name_the_view_gave_up_on_carries_its_count() {
        let mut host = SessionHost::default();
        host.note_refusal("Xavier", "cerebro: nope", at("2026-01-01T00:00:00Z"));
        host.note_gave_up("Xavier", 5);
        assert_eq!(
            host.last_exit("Xavier"),
            Some(crate::lifecycle::LastExit::GaveUp { failures: 5 }),
            "the give-up replaces whatever record the name had"
        );
        // `s` is the way back: a start clears it, as it clears every other kind.
        host.insert("Xavier", shell("exit 0", 24, 80));
        assert_eq!(host.last_exit("Xavier"), None);
    }

    /// The view of NAME once PREDICATE holds of its text, read at ROWS x COLS as the loop does.
    fn view_until(host: &mut SessionHost, name: &str, rows: u16, cols: u16, what: &str, predicate: impl Fn(&[String]) -> bool) -> SessionView {
        let mut last = SessionView::None;
        let found = probe::wait_until(probe::POLL_BOUND, || {
            last = host.sync(Some(name), rows, cols, Utc::now());
            predicate(&probe::view_text(&last))
        });
        assert!(found, "{what}: {:?}", probe::view_text(&last));
        last
    }

    const TWENTY: &str = r#"i=0; while [ $i -lt 20 ]; do printf "line %s\r\n" $i; i=$((i+1)); done"#;

    fn back_of(view: &SessionView) -> usize {
        match view {
            SessionView::Live { back, .. } => *back,
            other => panic!("not live: {other:?}"),
        }
    }

    /// PgUp in the view scrolls the history it kept, the web console's, and the child sees none of it.
    #[test]
    fn a_live_alternate_screen_scrolls_back_through_its_history() {
        let mut host = SessionHost::default();
        host.insert("Storm", shell(&format!(r#"printf "\033[?1049h"; {TWENTY}; sleep 5"#), 4, 40));
        view_until(&mut host, "Storm", 4, 40, "the last line", |rows| rows.iter().any(|row| row == "line 19"));

        host.scroll("Storm", 4);
        let view = host.sync(Some("Storm"), 4, 40, Utc::now());

        assert_eq!(probe::view_text(&view), vec!["line 13", "line 14", "line 15", "line 16"]);
        assert_eq!(back_of(&view), 4);
    }

    #[test]
    fn a_live_normal_screen_scrolls_back_through_its_scrollback() {
        let mut host = SessionHost::default();
        host.insert("Storm", shell(&format!("{TWENTY}; sleep 5"), 4, 40));
        view_until(&mut host, "Storm", 4, 40, "the last line", |rows| rows.iter().any(|row| row == "line 19"));

        host.scroll("Storm", 4);
        let view = host.sync(Some("Storm"), 4, 40, Utc::now());

        assert_eq!(probe::view_text(&view), vec!["line 13", "line 14", "line 15", "line 16"]);
    }

    /// Scrolled back, the lines on show stay put while the child goes on writing.
    #[test]
    fn a_scrolled_back_view_holds_still_while_output_arrives() {
        for alternate in ["", r#"printf "\033[?1049h"; "#] {
            let dir = tempfile::tempdir().unwrap();
            let go = dir.path().join("go");
            let script = format!(
                r#"{alternate}{TWENTY}; while [ ! -f {go} ]; do sleep 0.02; done; printf "more 1\r\nmore 2\r\nmore 3\r\n"; sleep 5"#,
                go = go.display()
            );
            let mut host = SessionHost::default();
            host.insert("Storm", shell(&script, 4, 40));
            view_until(&mut host, "Storm", 4, 40, "the last line", |rows| rows.iter().any(|row| row == "line 19"));
            host.scroll("Storm", 4);
            host.sync(Some("Storm"), 4, 40, Utc::now());

            std::fs::write(&go, "").unwrap();
            let mut view = SessionView::None;
            let moved_on = probe::wait_until(probe::POLL_BOUND, || {
                view = host.sync(Some("Storm"), 4, 40, Utc::now());
                back_of(&view) == 7
            });

            assert!(moved_on, "{alternate:?}: {view:?}");
            assert_eq!(probe::view_text(&view), vec!["line 13", "line 14", "line 15", "line 16"], "{alternate:?}");
        }
    }

    /// The view scrolls no further than what was kept, and returns to the bottom.
    #[test]
    fn a_scrolled_back_view_stops_at_both_ends_and_a_key_returns_it() {
        let mut host = SessionHost::default();
        host.insert("Storm", shell(&format!(r#"printf "\033[?1049h"; {TWENTY}; sleep 5"#), 4, 40));
        view_until(&mut host, "Storm", 4, 40, "the last line", |rows| rows.iter().any(|row| row == "line 19"));

        host.scroll("Storm", 1000);
        let view = host.sync(Some("Storm"), 4, 40, Utc::now());
        assert_eq!(back_of(&view), 17, "the seventeen lines kept, no more");
        assert_eq!(probe::view_text(&view), vec!["line 0", "line 1", "line 2", "line 3"]);

        host.scroll("Storm", -1000);
        assert_eq!(back_of(&host.sync(Some("Storm"), 4, 40, Utc::now())), 0);

        host.scroll("Storm", 4);
        host.sync(Some("Storm"), 4, 40, Utc::now());
        host.send("Storm", b"x");
        assert_eq!(back_of(&host.sync(Some("Storm"), 4, 40, Utc::now())), 4, "the view's own nudges leave it where it is");
    }
}
