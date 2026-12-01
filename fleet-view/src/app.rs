//! The screen's pure display state, its refresh schedule, and the one worker thread that keeps
//! the reader's blocking calls off the drawing thread.
//!
//! Everything a frame is drawn from lives in `App`, and every transition it can make is a method
//! here. `crate::ui` renders `App` and nothing else; `main` owns the terminal and the event loop.
//! Two rules the navigator agreed to (`docs/ui/cb-vyp-read-only-view.html`) are enforced here
//! rather than in the renderer:
//!
//! - a failed refresh never destroys a snapshot that is still worth reading. It becomes stale,
//!   carrying both the moment it was read and the moment the refresh failed.
//! - a refresh already in flight swallows another request, so `g` held down cannot queue a
//!   hundred `ps` runs. `refreshing` is the whole of that rule, and `begin_refresh` is its only
//!   door.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::text::Line;
use unicode_width::UnicodeWidthStr;

use crate::supervisor::{ReadOnlyReason, SupervisionMode};
use crate::model::{
    self, Bead, BeadDetailFields, FleetHealth, FleetRow, GhSnapshot, HealthFinding, HealthTone,
    HistoryRow, RowState, WorkBuckets,
};
use crate::lifecycle::LastExit;
use crate::session::SessionView;
use crate::readers::{
    read_bead_detail, read_fleet, read_gh, read_health, read_history,
    read_ship, read_sweeps, read_work, ShipAct,
    Commands, Judged, Programs, ReaderPaths, ReadError,
};
use crate::review;
use crate::sweeps::Finding;
use crate::ui::{mouse_target, Divider, MouseTarget};
use crate::triggers::GhAnswer;

/// How often the fleet is re-read while nobody touches the keyboard. Agreed in the parent epic's
/// interview: fast enough that a claim appears while the navigator is still looking at the row,
/// slow enough that a `ps` per tick is not what the machine is doing.
pub const FLEET_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// How often the bead panel is re-read. Six times the fleet's interval, and agreed separately in
/// the same interview: work moves in the minutes a bead takes, not in the seconds a claim takes,
/// and each read is a whole `bd` query against the shared board.
pub const WORK_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// How often `gh` is asked what is open. Ten minutes, the elisp view's own number
/// (`cerebro-gh-refresh-seconds`, `emacs/cerebro.el:5741`): each answer is three network calls,
/// and the two roles it feeds are on an hourly floor anyway, so a ten-minute reader is already
/// finer-grained than anything it can cause. Never on the five-second tick.
pub const GH_REFRESH_INTERVAL: Duration = Duration::from_secs(600);

/// How often the six sweeps re-run. Ten minutes, `cerebro-sweep-refresh-seconds`
/// (`emacs/cerebro.el`): six scripts, three of which fetch from origin, against a thirty-second
/// `bd list`. Never on the five-second tick.
pub const SWEEP_REFRESH_INTERVAL: Duration = Duration::from_secs(600);

/// How often `scripts/fleet-history` is asked what the fleet has been doing.
///
/// Five minutes, `cerebro-history-refresh-seconds` (`emacs/cerebro.el`): it is a `jq` walk over a
/// log that grows without limit, and what it feeds is a line saying how long an agent has been
/// where it is - which does not change meaningfully inside five minutes. Never on the five-second
/// tick.
pub const HISTORY_REFRESH_INTERVAL: Duration = Duration::from_secs(300);

/// How often the Team decisions queue is read (cb-zeih.1). Five seconds, the fleet's tick: it is a
/// directory of small local files, and a rule change waits on the navigator, so a new one should
/// reach the header count while the navigator is still looking.
pub const DECISIONS_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// How often `scripts/fleet-health` is asked what the logs say (cb-xhu.4.2).
///
/// Five minutes, `HISTORY_REFRESH_INTERVAL`'s own value and for its reason: a `jq` walk over logs
/// that grow without limit, feeding lines that do not change meaningfully inside five minutes.
/// Never on the five-second tick.
pub const HEALTH_REFRESH_INTERVAL: Duration = Duration::from_secs(300);

/// How often the ship sweep runs (cb-tbrh). A minute: each sweep takes every bead one step, so this
/// is the longest a green pull request waits. `scripts/ship` refuses a hand-over when no sweep ran
/// in ten minutes, so this stays well under that.
pub const SHIP_INTERVAL: Duration = Duration::from_secs(60);

/// What a pane has to show, and how sure it is of it.
///
/// The four states are distinct on purpose: "nothing yet" and "nothing, and here is why" are
/// different screens, and so are "this is current" and "this was current at 12:14:04 and the
/// refresh at 12:14:05 failed".
#[derive(Clone, Debug, PartialEq)]
pub enum PaneContent<T> {
    Loading,
    Fresh {
        value: T,
        read_at: DateTime<Utc>,
    },
    Stale {
        value: T,
        read_at: DateTime<Utc>,
        failed_at: DateTime<Utc>,
        error: String,
    },
    Unavailable {
        failed_at: DateTime<Utc>,
        error: String,
    },
}

/// Optional emphasis for a bead row in the Work pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkBeadTone {
    /// A planned, unclaimed bead an producer could take right now.
    Ready,
    /// A planned, unclaimed bead waiting on blockers.
    Waiting,
}

impl<T> PaneContent<T> {
    /// The held value, to be changed in place. The one caller is `App::begin_write`, applying the
    /// overlay to the buckets already on screen so the row changes on the keystroke's own frame.
    pub fn value_mut(&mut self) -> Option<&mut T> {
        match self {
            Self::Fresh { value, .. } | Self::Stale { value, .. } => Some(value),
            Self::Loading | Self::Unavailable { .. } => None,
        }
    }

    /// The value still worth rendering, fresh or stale; `None` while loading or unavailable.
    pub fn value(&self) -> Option<&T> {
        match self {
            Self::Fresh { value, .. } | Self::Stale { value, .. } => Some(value),
            Self::Loading | Self::Unavailable { .. } => None,
        }
    }
}

/// One pane's content plus whether a read for it is in flight right now, and its own scroll
/// offset. Bundling all three here is what keeps them from drifting apart: a pane's rendered
/// content, its refresh status and its viewport position are one unit, not three parallel fields
/// on `App` that could disagree about which pane they belong to.
#[derive(Clone, Debug, PartialEq)]
pub struct Pane<T> {
    pub content: PaneContent<T>,
    pub refreshing: bool,
    /// The first line of this pane's own body the viewport shows. Kept as a pane-local offset
    /// rather than a selected row, because there is no selection in this read-only screen and a
    /// refresh must leave the navigator looking at the same place. Fleet and Work are separate
    /// widgets and scroll independently - this offset belongs to this pane and no other.
    pub scroll: usize,
}

impl<T> Pane<T> {
    /// Claim this pane's one in-flight slot: true when the request may go to its worker, false
    /// when one is already running and this one is dropped. Per pane, deliberately - a global
    /// busy bit would let the five-second fleet cadence starve the thirty-second work read.
    fn begin(&mut self) -> bool {
        if self.refreshing {
            return false;
        }
        self.refreshing = true;
        true
    }

    /// The only content transition there is, and the only place `refreshing` is cleared.
    ///
    /// A success always wins - it replaces a stale snapshot and its error together. A failure
    /// keeps whatever was worth reading: `Fresh`/`Stale` become `Stale` with the original
    /// `read_at` preserved (the value is as old as its read, not as old as the failure), while
    /// `Loading`/`Unavailable` have nothing to keep and become `Unavailable`.
    fn finish(&mut self, result: Result<T, ReadError>, at: DateTime<Utc>) {
        self.refreshing = false;
        match result {
            Ok(value) => {
                self.content = PaneContent::Fresh { value, read_at: at };
            }
            Err(error) => {
                let message = error.to_string();
                let previous = std::mem::replace(&mut self.content, PaneContent::Loading);
                self.content = match previous {
                    PaneContent::Fresh { value, read_at }
                    | PaneContent::Stale { value, read_at, .. } => PaneContent::Stale {
                        value,
                        read_at,
                        failed_at: at,
                        error: message,
                    },
                    PaneContent::Loading | PaneContent::Unavailable { .. } => {
                        PaneContent::Unavailable {
                            failed_at: at,
                            error: message,
                        }
                    }
                };
            }
        }
    }

    /// Pull this pane's own scroll back only when its own rendered content no longer reaches it.
    ///
    /// Called after a frame is laid out, never before: it is the *rendered* content that decides
    /// what is scrollable, and a refresh that returns the same content must leave the navigator
    /// looking at exactly where they left it. Each pane clamps against its own geometry alone -
    /// a shrinking Work pane must never pull back the Fleet pane's offset, or the reverse.
    pub fn clamp_scroll(&mut self, content_lines: usize, viewport_lines: usize) {
        clamp_scroll(&mut self.scroll, content_lines, viewport_lines);
    }
}

impl<T> Default for Pane<T> {
    fn default() -> Self {
        Self {
            content: PaneContent::Loading,
            refreshing: false,
            scroll: 0,
        }
    }
}

/// Which of the three widgets the keyboard acts on. Fleet is focused on startup; `Tab` cycles it
/// forward and `F1`/`F2`/`F3` jump to a pane, and arrow/page keys act on the focused pane
/// alone - moving the selection under Fleet, and that pane's own scroll under Work and Session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PaneFocus {
    #[default]
    Fleet,
    Work,
    Session,
}

impl PaneFocus {
    /// Tab: Fleet -> Work -> Session -> Fleet.
    pub fn next(self) -> Self {
        match self {
            Self::Fleet => Self::Work,
            Self::Work => Self::Session,
            Self::Session => Self::Fleet,
        }
    }

    /// F1, F2, F3 -> Fleet, Work, Session. Every other function key: `None`.
    ///
    /// The one place a function key becomes a pane. `is_pane_key` below and `App::on_key`'s
    /// `KeyCode::F` arm both read it, so the set of keys held back from a hosted agent and the
    /// set that actually moves focus can never disagree.
    pub fn from_function_key(n: u8) -> Option<Self> {
        match n {
            1 => Some(Self::Fleet),
            2 => Some(Self::Work),
            3 => Some(Self::Session),
            _ => None,
        }
    }
}

/// The navigator's divider overrides, in OUTER cells and rows (borders included).
///
/// `None` means "as the layout would have it": the fixed `LEFT_COLUMN`, and a pane's own natural
/// height under the existing caps. Stored UNCLAMPED and clamped where it is used, so a terminal
/// that shrinks and grows again gives the navigator back the size they set rather than the size
/// that happened to fit at the smallest moment.
///
/// Memory only, by the same rule as `App::armed` - never a file, never persisted (the navigator's
/// choice, cb-bch.1 round one). Split and stacked keep separate fields because they are separate
/// layouts: a size set on a wide screen survives a narrow spell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PaneSizes {
    /// Split layout: the left column's outer width.
    pub left_column: Option<u16>,
    /// Split layout: Fleet's outer height inside that column.
    pub split_fleet_rows: Option<u16>,
    /// Stacked layout: Fleet's outer height.
    pub stacked_fleet_rows: Option<u16>,
    /// Stacked layout: Work's outer height.
    pub stacked_work_rows: Option<u16>,
}

impl PaneSizes {
    /// True while every divider is where the layout would have put it.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Which divider a resize chord is aimed at, and which way it moves.
///
/// `Shorter`/`Taller` are named for what happens to the pane ABOVE the divider, which is the pane
/// the chord's arrow points away from: `Shift-↓` moves the divider down and makes that pane taller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resize {
    Narrower,
    Wider,
    Shorter,
    Taller,
    Reset,
}

/// What one frame's layout actually came to, for the resize decision to start from.
///
/// Recorded by `App::note_layout` from `ui::layout_facts`, which calls the same `split` the frame
/// was drawn from - so a chord and a border can never disagree about where the divider is. The
/// three sizes are the OUTER sizes as drawn, whether they came from an override or from the
/// layout's own rule, which is what lets a chord start from the natural height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutFacts {
    /// False while `ui::too_small` is true: there is no layout to move a divider in.
    pub usable: bool,
    /// False below `SPLIT_COLUMNS`, where the panes stack.
    pub split: bool,
    /// The whole screen's width.
    pub width: u16,
    /// The height below the one-line header.
    pub available: u16,
    /// The left column's outer width. `width` in the stacked layout.
    pub left_column: u16,
    /// Fleet's outer height.
    pub fleet_rows: u16,
    /// Work's outer height.
    pub work_rows: u16,
    /// The Fleet pane's outer rect as the frame was drawn. `Rect::default()` while `!usable`.
    pub fleet: Rect,
    /// The Work pane's outer rect. `Rect::default()` while `!usable`.
    pub work: Rect,
    /// The Session pane's outer rect. `Rect::default()` while `!usable`.
    pub session: Rect,
}

impl Default for LayoutFacts {
    fn default() -> Self {
        Self {
            usable: false,
            split: false,
            width: 0,
            available: 0,
            left_column: 0,
            fleet_rows: 0,
            work_rows: 0,
            fleet: Rect::new(0, 0, 0, 0),
            work: Rect::new(0, 0, 0, 0),
            session: Rect::new(0, 0, 0, 0),
        }
    }
}

/// What a resize chord decides: the sizes to keep, and the line to say about it.
///
/// `notice: None` means say nothing at all, which is the too-small frame and nothing else. A chord
/// that moves nothing still carries a notice - a key that silently does nothing is the failure
/// this whole vocabulary exists to prevent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResizeOutcome {
    pub sizes: PaneSizes,
    pub notice: Option<String>,
}

/// A divider being dragged: which one, and which of its two cells was grabbed.
///
/// Memory only and per-gesture: it exists between a left-button press on a divider and the release
/// that ends it. A press anywhere else clears it, so a release lost to a terminal that swallowed
/// it cannot leave the view dragging for ever.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Drag {
    pub divider: Divider,
    pub grab: u16,
}

/// How close together two presses on one divider count as a double-click.
///
/// 400ms, the shape of every desktop toolkit's default. A longer window makes two deliberate drags
/// of the same divider read as a reset; a shorter one makes a real double-click miss.
pub const DOUBLE_CLICK_MS: i64 = 400;

/// How many lines one wheel notch scrolls the Session pane. Three, the terminal convention.
///
/// The Fleet selection and the Work cursor move ONE per notch instead: a selection that jumps
/// three rows at a time is disorienting in a way a transcript scrolling three lines is not.
pub const WHEEL_LINES: usize = 3;

/// How often an out-of-bounds copy pointer advances the source pane.
pub const COPY_AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(200);

/// The visual content and body geometry captured when a copy starts.
#[derive(Clone, Debug, PartialEq)]
pub struct CopySnapshot {
    pub pane: PaneFocus,
    pub body: Rect,
    pub document: Vec<Line<'static>>,
    pub scroll: usize,
    pub viewport_lines: usize,
}

/// The terminal-cell endpoint of a copy gesture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CopyEndpoint {
    pub line: usize,
    pub column: usize,
}

/// A retained or active pane copy. Its document and scroll are independent of later refreshes.
#[derive(Clone, Debug, PartialEq)]
pub struct CopySelection {
    pub snapshot: CopySnapshot,
    pub anchor: CopyEndpoint,
    pub current: CopyEndpoint,
    pub pointer: (u16, u16),
    pub active: bool,
    next_autoscroll: Instant,
}

impl CopySelection {
    fn new(snapshot: CopySnapshot, pointer: (u16, u16), now: Instant) -> Option<Self> {
        let endpoint = endpoint_for_pointer(&snapshot, pointer);
        Some(Self {
            snapshot,
            anchor: endpoint,
            current: endpoint,
            pointer,
            active: true,
            next_autoscroll: now + COPY_AUTOSCROLL_INTERVAL,
        })
    }

    pub fn source(&self) -> PaneFocus {
        self.snapshot.pane
    }

    pub fn update_pointer(&mut self, pointer: (u16, u16)) {
        self.pointer = pointer;
        self.current = endpoint_for_pointer(&self.snapshot, pointer);
    }

    pub fn complete(&mut self) -> String {
        self.active = false;
        self.text()
    }

    pub fn text(&self) -> String {
        let (start, end) = ordered_endpoints(self.anchor, self.current);
        let Some(first) = self.snapshot.document.get(start.line..) else {
            return String::new();
        };
        let count = end.line.saturating_sub(start.line) + 1;
        first
            .iter()
            .take(count)
            .enumerate()
            .map(|(offset, line)| {
            let line_number = start.line + offset;
            let line_width = copy_width(line);
            let from = if line_number == start.line { start.column } else { 0 };
            let to = if line_number == end.line {
                end.column
            } else {
                line_width.saturating_sub(1)
            };
            text_in_cells(line, from, to)
        })
        .collect::<Vec<_>>()
        .join("\n")
    }

    pub fn cell_selected(&self, line: usize, column: usize) -> bool {
        let (start, end) = ordered_endpoints(self.anchor, self.current);
        if line < start.line || line > end.line {
            return false;
        }
        let first = if line == start.line { start.column } else { 0 };
        let last = if line == end.line {
            end.column
        } else {
            self.snapshot
                .document
                .get(line)
                .map(copy_width)
                .unwrap_or(0)
                .saturating_sub(1)
        };
        first <= last && (first..=last).contains(&column)
    }

    fn advance(&mut self, now: Instant) {
        if !self.active || now < self.next_autoscroll {
            return;
        }
        let above = self.pointer.1 < self.snapshot.body.y;
        let below = self.pointer.1 >= self.snapshot.body.bottom();
        if above && self.snapshot.scroll > 0 {
            self.snapshot.scroll -= 1;
            self.current = endpoint_for_pointer(&self.snapshot, self.pointer);
        } else if below {
            let max_scroll = self
                .snapshot
                .document
                .len()
                .saturating_sub(self.snapshot.viewport_lines);
            if self.snapshot.scroll < max_scroll {
                self.snapshot.scroll += 1;
                self.current = endpoint_for_pointer(&self.snapshot, self.pointer);
            }
        }
        self.next_autoscroll = now + COPY_AUTOSCROLL_INTERVAL;
    }
}

fn ordered_endpoints(
    first: CopyEndpoint,
    second: CopyEndpoint,
) -> (CopyEndpoint, CopyEndpoint) {
    if first <= second {
        (first, second)
    } else {
        (second, first)
    }
}

fn endpoint_for_pointer(snapshot: &CopySnapshot, pointer: (u16, u16)) -> CopyEndpoint {
    let body = snapshot.body;
    let row = pointer
        .1
        .saturating_sub(body.y)
        .min(body.height.saturating_sub(1)) as usize;
    let column = pointer
        .0
        .saturating_sub(body.x)
        .min(body.width.saturating_sub(1)) as usize;
    let line = snapshot
        .scroll
        .saturating_add(row)
        .min(snapshot.document.len().saturating_sub(1));
    let column = snapshot
        .document
        .get(line)
        .map(|line| snap_column(line, column))
        .unwrap_or(0);
    CopyEndpoint { line, column }
}

pub(crate) fn copy_width(line: &Line<'_>) -> usize {
    let mut column: usize = 0;
    let mut content_width: usize = 0;
    for span in &line.spans {
        for character in span.content.chars() {
            let width = character.to_string().width();
            if character != ' ' && width > 0 {
                content_width = column.saturating_add(width);
            }
            column = column.saturating_add(width);
        }
    }
    content_width
}

fn text_in_cells(line: &Line<'_>, start: usize, end: usize) -> String {
    if start > end {
        return String::new();
    }
    let mut column = 0;
    let mut selected = String::new();
    let mut previous_selected = false;
    for span in &line.spans {
        for character in span.content.chars() {
            let width = character.to_string().width();
            let character_selected = if width == 0 {
                previous_selected
            } else {
                column <= end && column.saturating_add(width) > start
            };
            if character_selected {
                selected.push(character);
            }
            previous_selected = character_selected;
            column = column.saturating_add(width);
        }
    }
    selected
}

fn snap_column(line: &Line<'_>, column: usize) -> usize {
    let width = copy_width(line);
    if width == 0 {
        return 0;
    }
    let target = column.min(width - 1);
    let mut offset: usize = 0;
    for span in &line.spans {
        for character in span.content.chars() {
            let width = character.to_string().width();
            if width == 0 {
                continue;
            }
            if target < offset.saturating_add(width) {
                return offset;
            }
            offset = offset.saturating_add(width);
        }
    }
    width.saturating_sub(1)
}

/// The gold line a divider's new size gets, from the mockup's §5 and nowhere else.
///
/// `resize_action` words its two size lines through this rather than with its own `format!`: a
/// chord and a drag move the same divider, and two spellings of one event is exactly what one
/// function prevents. Sizes are OUTER, borders included.
pub fn size_notice(divider: Divider, outer: u16) -> String {
    match divider {
        Divider::LeftColumn => format!("left column {outer} cells"),
        Divider::SplitFleet | Divider::StackedFleet => format!("Fleet {outer} rows"),
        Divider::StackedWork => format!("Work {outer} rows"),
    }
}

/// The gold line a double-clicked divider gets. The mockup's §5, last row.
pub fn reset_notice(divider: Divider, screen_width: u16) -> String {
    match divider {
        // The number the reset actually produces, which is width-dependent since cb-hjf.
        Divider::LeftColumn => format!(
            "left column back to {} cells",
            crate::ui::default_left_column(screen_width)
        ),
        Divider::SplitFleet | Divider::StackedFleet => "Fleet back to its own height".to_string(),
        Divider::StackedWork => "Work back to its own height".to_string(),
    }
}

/// The outer size a divider dragged to (COLUMN, ROW) should take, already clamped.
///
/// GRAB is the offset from `MouseTarget::Divider`, which is what keeps the grabbed cell under the
/// pointer. Returns the `PaneSizes` that stores it and the clamped OUTER size.
///
/// A drag past a floor or a ceiling stops there and reports the clamped size — it does NOT say
/// `left column is as narrow as it goes`. Those four sentences are the chords', where nothing moves
/// and a silent key would be a dead key; a drag that visibly stops needs no sentence, and one
/// repeated on every drag event would be noise.
///
/// Every subtraction is saturating: the pointer can be above or left of the pane's own origin, and
/// a wrap there would be a divider that jumps to 65535 and clamps to the ceiling, which looks like
/// a bug in the clamp rather than in the arithmetic.
pub fn drag_action(
    drag: Drag,
    column: u16,
    row: u16,
    sizes: PaneSizes,
    facts: LayoutFacts,
) -> (PaneSizes, u16) {
    match drag.divider {
        Divider::LeftColumn => {
            let requested = column.saturating_add(1).saturating_sub(drag.grab);
            let outer = crate::ui::clamp_left_column(requested, facts.width);
            (PaneSizes { left_column: Some(outer), ..sizes }, outer)
        }
        Divider::SplitFleet => {
            let requested = row
                .saturating_add(1)
                .saturating_sub(facts.fleet.y)
                .saturating_sub(drag.grab);
            // Fleet and Work together are the left column's whole height, which is the
            // `column_height` that clamp takes.
            let outer = crate::ui::clamp_split_fleet(
                requested,
                facts.fleet.height.saturating_add(facts.work.height),
            );
            (PaneSizes { split_fleet_rows: Some(outer), ..sizes }, outer)
        }
        Divider::StackedFleet => {
            let requested = row
                .saturating_add(1)
                .saturating_sub(facts.fleet.y)
                .saturating_sub(drag.grab);
            let outer = crate::ui::clamp_stacked_fleet(requested, facts.available);
            (PaneSizes { stacked_fleet_rows: Some(outer), ..sizes }, outer)
        }
        Divider::StackedWork => {
            let requested = row
                .saturating_add(1)
                .saturating_sub(facts.work.y)
                .saturating_sub(drag.grab);
            let outer =
                crate::ui::clamp_stacked_work(requested, facts.available, facts.fleet.height);
            (PaneSizes { stacked_work_rows: Some(outer), ..sizes }, outer)
        }
    }
}

/// Put one divider back where the layout would have it, and say so.
///
/// It derives for itself whether that divider had moved: an override already `None` gets the
/// mockup's `panes are already at their default sizes` — the same sentence `Shift-Home` gets — and
/// one that was `Some` gets `reset_notice(divider)`.
pub fn reset_divider(divider: Divider, sizes: PaneSizes, screen_width: u16) -> (PaneSizes, String) {
    let (after, moved) = match divider {
        Divider::LeftColumn => {
            (PaneSizes { left_column: None, ..sizes }, sizes.left_column.is_some())
        }
        Divider::SplitFleet => {
            (PaneSizes { split_fleet_rows: None, ..sizes }, sizes.split_fleet_rows.is_some())
        }
        Divider::StackedFleet => {
            (PaneSizes { stacked_fleet_rows: None, ..sizes }, sizes.stacked_fleet_rows.is_some())
        }
        Divider::StackedWork => {
            (PaneSizes { stacked_work_rows: None, ..sizes }, sizes.stacked_work_rows.is_some())
        }
    };
    if moved {
        (after, reset_notice(divider, screen_width))
    } else {
        (sizes, "panes are already at their default sizes".to_string())
    }
}

/// The ONE place a resize chord's meaning is decided. Pure over the four arguments: `App::on_key`
/// applies the sizes and puts the notice up, and nothing else reads it.
///
/// Every ceiling and floor is asked of the same `ui::clamp_*` functions `ui::split` lays the frame
/// out with, which is what lets "as wide as it goes" be the width the border actually stops at
/// rather than a second opinion about it. A chord that moves nothing still carries a notice; the
/// only silent case is a frame too small to have a layout at all.
pub fn resize_action(
    resize: Resize,
    sizes: PaneSizes,
    focus: PaneFocus,
    facts: LayoutFacts,
) -> ResizeOutcome {
    let say = |text: String| ResizeOutcome { sizes, notice: Some(text) };
    if !facts.usable {
        return ResizeOutcome { sizes, notice: None };
    }
    if resize == Resize::Reset {
        return if sizes.is_default() {
            say("panes are already at their default sizes".into())
        } else {
            ResizeOutcome {
                sizes: PaneSizes::default(),
                notice: Some("panes back to their default sizes".into()),
            }
        };
    }

    // One step, in the direction the arrow points. No accelerator: terminal key repeat covers a
    // long move with one held key, and a second step size is a second thing to learn.
    let stepped = |current: u16, up: bool| {
        if up {
            current.saturating_add(1)
        } else {
            current.saturating_sub(1)
        }
    };

    match resize {
        Resize::Narrower | Resize::Wider => {
            if !facts.split {
                return say("nothing to widen while the panes are stacked".into());
            }
            let wider = resize == Resize::Wider;
            let want = crate::ui::clamp_left_column(
                stepped(facts.left_column, wider),
                facts.width,
            );
            if want == facts.left_column {
                let edge = if wider { "wide" } else { "narrow" };
                return say(format!("left column is as {edge} as it goes"));
            }
            ResizeOutcome {
                sizes: PaneSizes { left_column: Some(want), ..sizes },
                notice: Some(size_notice(Divider::LeftColumn, want)),
            }
        }
        Resize::Shorter | Resize::Taller => {
            let taller = resize == Resize::Taller;
            let edge = if taller { "tall" } else { "short" };
            if facts.split {
                // One column, one horizontal divider: focus chooses nothing here.
                let want = crate::ui::clamp_split_fleet(
                    stepped(facts.fleet_rows, taller),
                    facts.available,
                );
                if want == facts.fleet_rows {
                    return say(format!("Fleet is as {edge} as it goes"));
                }
                return ResizeOutcome {
                    sizes: PaneSizes { split_fleet_rows: Some(want), ..sizes },
                    notice: Some(size_notice(Divider::SplitFleet, want)),
                };
            }
            // Stacked: the divider BELOW the focused pane, which is why Session has none.
            match focus {
                PaneFocus::Fleet => {
                    let want = crate::ui::clamp_stacked_fleet(
                        stepped(facts.fleet_rows, taller),
                        facts.available,
                    );
                    if want == facts.fleet_rows {
                        return say(format!("Fleet is as {edge} as it goes"));
                    }
                    ResizeOutcome {
                        sizes: PaneSizes { stacked_fleet_rows: Some(want), ..sizes },
                        notice: Some(size_notice(Divider::StackedFleet, want)),
                    }
                }
                PaneFocus::Work => {
                    let want = crate::ui::clamp_stacked_work(
                        stepped(facts.work_rows, taller),
                        facts.available,
                        facts.fleet_rows,
                    );
                    if want == facts.work_rows {
                        return say(format!("Work is as {edge} as it goes"));
                    }
                    ResizeOutcome {
                        sizes: PaneSizes { stacked_work_rows: Some(want), ..sizes },
                        notice: Some(size_notice(Divider::StackedWork, want)),
                    }
                }
                PaneFocus::Session => say("nothing below Session to move".into()),
            }
        }
        Resize::Reset => unreachable!("answered above"),
    }
}

/// Does this key move focus between panes, whoever currently holds the keyboard?
///
/// `main.rs` asks this to decide what a focused live session does NOT receive. `Tab` is not in
/// it: inside a session `Tab` belongs to the agent (cb-lmk), and `App::on_key` acts on it only
/// when no session holds the keyboard, which is when `route_key` never asks this.
pub fn is_pane_key(code: KeyCode) -> bool {
    matches!(code, KeyCode::F(n) if PaneFocus::from_function_key(n).is_some())
}

/// Which resize a key asks for, if any. The ONE place the five keys are spelled.
///
/// `SHIFT` and nothing else: any other modifier disqualifies, so `Ctrl-Shift-←` and `Alt-←` still
/// reach a hosted agent, and a plain arrow still scrolls.
///
/// `Shift` and not `Ctrl` (cb-bch.1, second pass): macOS binds all four `Ctrl`-arrows by default -
/// Spaces on left and right, Mission Control and Application Windows on up and down - and takes
/// them before any terminal sees them, so the chords this shipped with never arrived at all. The
/// five `Shift` keys were probed in the navigator's own terminal before they were agreed.
///
/// `Shift-Home` and not `Ctrl-=` for the reset: `Ctrl-=` is neither a control byte nor a CSI
/// sequence, and macOS Terminal.app and iTerm2 send nothing at all for it, so binding it would
/// ship a key that silently does nothing in the navigator's own terminal (round three).
pub fn resize_key(key: KeyEvent) -> Option<Resize> {
    if key.modifiers != KeyModifiers::SHIFT {
        return None;
    }
    match key.code {
        KeyCode::Left => Some(Resize::Narrower),
        KeyCode::Right => Some(Resize::Wider),
        KeyCode::Up => Some(Resize::Shorter),
        KeyCode::Down => Some(Resize::Taller),
        KeyCode::Home => Some(Resize::Reset),
        _ => None,
    }
}

/// Every key a focused live session never receives: the ones that move focus between panes, the
/// ones that move a divider, and `F4`, which opens Team decisions (cb-zeih.1). The ONE place that set is named; `main.rs` asks this.
pub fn is_view_key(key: KeyEvent) -> bool {
    is_pane_key(key.code) || resize_key(key).is_some() || key.code == KeyCode::F(4)
}

/// The Session pane's own scroll offset, and the lines one frame draws it from. It has no reader
/// and therefore no `PaneContent`: what it shows is a child's screen, materialised by
/// `SessionHost::sync` BEFORE the frame, or one of the bodies derived from the selection and the
/// supervision mode.
///
/// `App` holds no pty, no thread and no child - only the value the renderer reads. That is what
/// keeps `ui::draw` pure while a reader thread writes into a parser continuously: the child's
/// bytes reach the screen only through a view frozen before the frame began.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionPane {
    pub scroll: usize,
    pub view: SessionView,
    /// Lines the wheel has asked a live view to scroll back since the last frame, forward when
    /// negative; the loop hands them to the session, which holds the offset.
    nudge: isize,
}

impl SessionPane {
    /// The wheel's lines since the last call.
    pub fn take_nudge(&mut self) -> isize {
        std::mem::take(&mut self.nudge)
    }

    /// The same clamp the reader panes get, against this pane's own geometry alone.
    pub fn clamp_scroll(&mut self, content_lines: usize, viewport_lines: usize) {
        clamp_scroll(&mut self.scroll, content_lines, viewport_lines);
    }
}

/// One line of the Fleet pane's body, in order, saying what that line IS rather than how it
/// looks.
///
/// This is the one owner of the body's shape. `ui::fleet_document` renders this list one `Line`
/// per element, and `App::move_selection` finds a row's document line by looking for its
/// `Row(index)` here; neither keeps arithmetic of its own. A line added above the table - by this
/// pane's future lifecycle keys, or by anything else - is added here once and both readers follow
/// it.
#[derive(Clone, Debug, PartialEq)]
pub enum FleetBodyLine {
    /// "Loading fleet..." - a pane that has never had a snapshot.
    Loading,
    /// The retained error a stale pane opens with.
    RetainedError(String),
    /// The error an unavailable pane shows instead of a table.
    Failure(String),
    /// A spacer.
    Blank,
    /// "No fleet snapshot is available."
    NoSnapshot,
    /// "Press g to retry."
    Retry,
    /// "The last successful fleet snapshot remains visible." - a stale pane's closing line.
    StaleTrailer,
    /// The table's column heading.
    Heading,
    /// The fleet row at this index in the pane's own rows.
    Row(usize),
    /// The diagnostic line under the row at this index.
    Diagnostic(usize),
}

/// The Fleet pane's body, line by line, from the pane's content alone.
///
/// It asks neither the clock nor the pane's width, which is what lets `App::move_selection` place
/// a row on a keypress without building a frame: the fleet body's LINE COUNT does not depend on
/// width, only its column layout does.
pub fn fleet_body(content: &PaneContent<Vec<FleetRow>>) -> Vec<FleetBodyLine> {
    fn table(rows: &[FleetRow], out: &mut Vec<FleetBodyLine>) {
        out.push(FleetBodyLine::Heading);
        for (index, row) in rows.iter().enumerate() {
            out.push(FleetBodyLine::Row(index));
            if row.state == RowState::Invalid && row.diagnostic.is_some() {
                out.push(FleetBodyLine::Diagnostic(index));
            }
        }
    }

    let mut body = Vec::new();
    match content {
        PaneContent::Loading => body.push(FleetBodyLine::Loading),
        PaneContent::Fresh { value, .. } => table(value, &mut body),
        PaneContent::Stale { value, error, .. } => {
            body.push(FleetBodyLine::RetainedError(error.clone()));
            body.push(FleetBodyLine::Blank);
            table(value, &mut body);
            body.push(FleetBodyLine::Blank);
            body.push(FleetBodyLine::StaleTrailer);
        }
        PaneContent::Unavailable { error, .. } => {
            body.push(FleetBodyLine::Failure(error.clone()));
            body.push(FleetBodyLine::Blank);
            body.push(FleetBodyLine::NoSnapshot);
            body.push(FleetBodyLine::Retry);
        }
    }
    body
}

/// Which line of BODY the fleet row at INDEX occupies, or `None` when this body has no such row -
/// a loading or unavailable pane has no table at all.
pub fn body_line_of_row(body: &[FleetBodyLine], index: usize) -> Option<usize> {
    body.iter().position(|entry| *entry == FleetBodyLine::Row(index))
}

/// How many rows of one Work section are drawn before the rest become `+N more`.
///
/// Eight, so the sections worth reading are not pushed off the bottom by the third. The way past
/// it is `Enter` on the `+N more` row, which opens that one section (cb-kcs.5.4).
pub const WORK_ROWS_PER_SECTION: usize = 8;

/// The title of the one Work section that is hidden rather than drawn as `(none)` when empty
/// (cb-lz5.1). Spelled once, because the array entry and the skip must not drift.
pub const UX_AGREED_SECTION: &str = "Ready to produce";
/// The beads on Psylocke's second-look list (`WorkBuckets::second_look_beads`); hidden while
/// empty, like `UX_AGREED_SECTION`, since most boards have none most of the time (cb-wf24).
pub const SECOND_LOOK_SECTION: &str = "Second look";

/// How a section orders its rows and what it puts at the far end of one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SectionKind {
    /// Priority, then id: P0 reads first, and a tie does not shuffle between redraws.
    Open,
    /// `Open`'s order, plus how long the bead has been waiting for a person.
    Paused,
    /// Newest first. Priority says nothing about finished work - a merged P3 is no less done
    /// than a merged P0 - so this section answers "what just landed" instead.
    Merged,
}

/// One of the Work pane's own failure states, as a line rather than as a colour: `app.rs` owns
/// the order, `ui.rs` owns the colours and the words' styling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkNotice {
    Loading,
    /// The gold error line above a stale snapshot.
    Stale(String),
    /// `The last successful work snapshot remains visible.`
    StaleFooter,
    /// The red error line of a pane with nothing to keep.
    Unavailable(String),
    /// `No work snapshot is available.`
    NoSnapshot,
    /// `Press g to retry.`
    Retry,
}

/// What the Work cursor stands on. Three kinds, because three kinds of row can be acted on.
///
/// A NAME in every case, never an index - `App::selected`'s rule: the findings are replaced
/// wholesale every ten minutes and the beads every thirty seconds, and an index would silently
/// come to mean a different bead or a different destructive command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkCursor {
    /// A sweep finding, by `Finding::key()`.
    Finding(String),
    /// A bead, by id.
    Bead(String),
    /// The `+N more` / `all N shown` row of the named section.
    More(&'static str),
}

/// One drawn line of the Work pane, saying what that line IS rather than how it looks.
///
/// `work_body` is the ONE place the pane's structure is decided: the renderer turns each of these
/// into a `Line` and computes no structure of its own, so the row the cursor is on and the row
/// that is drawn cannot come from two pieces of arithmetic. Before cb-kcs.5.4 this covered only
/// what lay above the six queues, and a cursor that walks bead rows cannot live with that.
///
/// `PartialEq` and never `Eq`: `HistoryRow`'s neighbours carry `f64`.
#[derive(Clone, Debug, PartialEq)]
pub enum WorkBodyLine<'a> {
    /// `Sweeps {n}`, and the failed script beside it when there is one.
    SweepHeader { count: usize, error: Option<String> },
    /// The finding at this index in `App::work_findings`, and its key.
    Finding { index: usize, key: String },
    /// A spacer.
    Blank,
    /// A line of the work pane's own failure states. Never selectable.
    Notice(WorkNotice),
    SectionHeader { title: &'static str, count: usize },
    Bead {
        bead: &'a Bead,
        suffix: Option<String>,
        tone: Option<WorkBeadTone>,
    },
    /// `  (none)`.
    Empty,
    /// The `+N more` row, or the `all N shown` row of an open section.
    More { section: &'static str, hidden: usize, expanded: bool },
    HistoryHeader { count: usize, failed: bool },
    HistoryRow { text: String, long: bool },
    /// `Health {n}`, and `fleet-health failed` beside it when the last run failed.
    HealthHeader { count: usize, failed: bool },
    /// One finding, already worded by `model::health_findings`. Named `HealthRow` and not
    /// `HealthFinding` so it does not read as the `model::HealthFinding` it carries.
    HealthRow { text: String, tone: HealthTone },
    /// One agent of the open give list, directly beneath the bead it was opened on (cb-10d.5).
    /// Never a cursor target: the list has a cursor of its own.
    GiveRow { candidate: crate::give::Candidate, name_width: usize, selected: bool },
    /// `Needs your review  <count>`, or the bare title while there is no count to give
    /// (cb-zeih.6).
    ReviewHeader { count: Option<usize> },
    /// One line of the review section that is not a row: its states, the selected review's
    /// version, the comment editor. Already worded by `review`.
    ReviewLine { text: String, tone: ReviewTone },
    /// The selected review's keys, which the renderer shortens to the width it has.
    ReviewActions { open_new: bool, approve: bool, send_back: bool },
}

/// How a review line is coloured: `app.rs` says what the line is, `ui.rs` how it looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewTone {
    /// The selected review's version line.
    Detail,
    /// A state or a hint.
    Dim,
    /// Something the navigator must act on, or that failed.
    Error,
    /// Approved, waiting to merge.
    Good,
    /// A key that acts on the row, drawn as the review keys are.
    Keys,
    /// The comment being written.
    Comment,
}

impl WorkBodyLine<'_> {
    /// What the cursor would be on this line, or `None` for a line no key acts on - a header, a
    /// blank, `(none)`, a notice, a History row or a Health row. A grey row therefore always means a key will
    /// do something here.
    pub fn cursor(&self) -> Option<WorkCursor> {
        match self {
            Self::Finding { key, .. } => Some(WorkCursor::Finding(key.clone())),
            Self::Bead { bead, .. } => Some(WorkCursor::Bead(bead.id.clone())),
            Self::More { section, .. } => Some(WorkCursor::More(section)),
            _ => None,
        }
    }
}

/// What the Session pane is drawing INSTEAD of the selected agent's session.
///
/// At most one, by construction: two `Option` fields would need a precedence rule in
/// `session_title`, `session_document`, `session_has_keyboard`, `set_session_view` and
/// `drop_pin`, and a path that set one without clearing the other would be a silent two-tenant
/// pane.
///
/// `PartialEq` without `Eq`, for `BeadDetail`'s own reason.
#[derive(Clone, Debug, PartialEq)]
pub enum SessionPin {
    Bead(BeadDetail),
    /// The whole `fleet-health` report, drawn from `App::health` — there is nothing to hold here,
    /// because `h` starts no read of its own.
    Health,
}

/// A bead pinned in the Session pane: the row as it was when `Enter` was pressed, and what
/// `bd show` has said about it so far.
///
/// `PartialEq` without `Eq`, deliberately: `Bead::metadata` is a `serde_json::Value`, which is
/// not `Eq`. Restoring the derive the plan named does not compile.
#[derive(Clone, Debug, PartialEq)]
pub struct BeadDetail {
    pub bead: Bead,
    pub body: DetailBody,
}

/// What `bd show` has said about a pinned bead so far. The whole state machine: no `Pane<T>`,
/// because there is no staleness protocol and no retained value here - a failed read shows one
/// red line and `g` retries, which is what the navigator chose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetailBody {
    /// The read is in flight. `Reading cb-41r…`
    Reading,
    Ready(BeadDetailFields),
    /// The read failed. The pane says `bd show <id> failed` and `Press g to retry.`; this string
    /// is the underlying cause, for `errors.jsonl` alone - never drawn.
    Failed(String),
}

/// One drawn line of a pinned bead, saying what that line IS rather than how it looks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BeadBodyLine {
    /// The bead's own title, wrapped. Bold.
    Title(String),
    /// `open · feature · P2 · planned · Rogue · gh-212 · updated 14:02`, wrapped. Dim.
    Fields(String),
    Blank,
    /// A line of the description or the design, wrapped. `heading` is true for a line that began
    /// with `#` BEFORE wrapping, and only its first wrapped piece - a continuation is body text.
    Body { text: String, heading: bool },
    /// `Reading cb-41r…`, `No description.`, `No design.`, `Press g to retry.` Dim.
    Dim(String),
    /// `bd show cb-41r failed`. Red.
    Error(String),
}

/// The pane's title tail: `P2 feature`, or `feature` when the bead has no priority.
pub fn bead_title(bead: &Bead) -> String {
    match bead.priority {
        Some(p) => format!("P{p} {}", bead.issue_type),
        None => bead.issue_type.clone(),
    }
}

/// Hard-wrap TEXT at WIDTH terminal cells, on whitespace where it can and mid-word where a token
/// is longer than the pane. Widths are cells (`unicode-width`), never bytes or `char`s.
///
/// Wrapping happens here rather than in the renderer because `render_bordered_pane` sets no
/// `.wrap` and must not start (`src/ui.rs`): it renders the viewport slice, not the document,
/// which is what makes a ten-thousand-line transcript free to draw - and what would make the
/// `Rows n–m of total` cue count lines that were never drawn.
pub(crate) fn wrap_cells(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if text.is_empty() {
        return vec![String::new()];
    }
    // Walked as alternating runs of whitespace and non-whitespace rather than `split(' ')`, so a
    // line's own indentation survives: this pane exists to read design fields, and those are
    // markdown with indented code blocks and nested bullets. A `split` drops every empty token,
    // which turned `  - b` into a sibling of the bullet above it.
    let mut tokens: Vec<String> = Vec::new();
    for ch in text.chars() {
        let same = tokens
            .last()
            .is_some_and(|last| last.ends_with(' ') == (ch == ' '));
        if same {
            tokens.last_mut().expect("checked above").push(ch);
        } else {
            tokens.push(ch.to_string());
        }
    }
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;
    for token in tokens {
        let token_width = UnicodeWidthStr::width(token.as_str());
        if current_width + token_width <= width {
            current.push_str(&token);
            current_width += token_width;
            continue;
        }
        // The whitespace a break falls on is the break, and is dropped with it.
        if token.starts_with(' ') {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
            continue;
        }
        if !current.is_empty() {
            // Trailing whitespace goes with the break it fell on, so a wrapped line never carries
            // a space the pane has to account for.
            let broken = std::mem::take(&mut current);
            lines.push(broken.trim_end().to_string());
            current_width = 0;
        }
        if token_width <= width {
            current.push_str(&token);
            current_width = token_width;
            continue;
        }
        // A token longer than the pane is broken mid-word rather than overflowing it.
        for ch in token.chars() {
            let cw = UnicodeWidthStr::width(ch.to_string().as_str());
            if current_width + cw > width {
                lines.push(std::mem::take(&mut current));
                current_width = 0;
            }
            current.push(ch);
            current_width += cw;
        }
    }
    lines.push(current);
    lines
}

/// The one dim line under the title. Absent fields are dropped with their separator; labels are
/// one field, joined among themselves by a comma with no space. `docs/ui/cb-41r-bead-detail.html`
/// is the specification.
fn fields_line(bead: &Bead) -> String {
    let mut fields = vec![bead.status.clone(), bead.issue_type.clone()];
    fields.push(format!("P{}", bead.priority.unwrap_or(4)));
    if !bead.labels.is_empty() {
        fields.push(bead.labels.join(","));
    }
    if let Some(assignee) = &bead.assignee {
        fields.push(assignee.clone());
    }
    if let Some(external) = &bead.external_ref {
        fields.push(external.clone());
    }
    if let Some(at) = bead.updated_at {
        fields.push(format!("updated {}", at.format("%H:%M")));
    }
    fields.join(" · ")
}

/// Wrap one stored field - a description or a design - into `Body` lines, picking out any line
/// that began with `#` as a heading. Only the first wrapped piece of such a line is a heading.
fn body_lines(text: &str, width: usize) -> Vec<BeadBodyLine> {
    let mut lines = Vec::new();
    for source in text.lines() {
        let heading = source.trim_start().starts_with('#');
        for (index, piece) in wrap_cells(source, width).into_iter().enumerate() {
            lines.push(BeadBodyLine::Body { text: piece, heading: heading && index == 0 });
        }
    }
    if lines.is_empty() {
        lines.push(BeadBodyLine::Body { text: String::new(), heading: false });
    }
    lines
}

/// One drawn line of the pinned health report, saying what that line IS rather than how it looks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HealthBodyLine {
    /// `Fleet health — last 24h`. Bold.
    Title(String),
    /// `2026-09-03T13:20:00Z → 2026-09-04T13:20:00Z`. Dim.
    Window(String),
    Blank,
    /// `Starts per name`, with `ceiling 8` as a dim note two cells after it.
    Section { title: String, note: Option<String> },
    Row { text: String, tone: Option<HealthTone> },
    /// `nothing in the window`, `not counted (…)`, `Reading fleet health…`, `Press g to retry.`
    Dim(String),
    /// `fleet-health failed`. Red.
    Error(String),
}

/// The clock a `disarmed` row is drawn with: `HH:MM`, or the raw `ts` when it will not parse.
///
/// The raw string rather than a `??:??` placeholder: a writer that changed shape should be
/// visible, not hidden.
fn health_clock(ts: &str) -> String {
    match DateTime::parse_from_rfc3339(ts) {
        Ok(when) => when.with_timezone(&Utc).format("%H:%M").to_string(),
        Err(_) => ts.to_string(),
    }
}

/// The words an empty section says. One spelling, one assertion: a section that is empty and one
/// that is missing must not look alike.
const HEALTH_NOTHING: &str = "  nothing in the window";

/// The four sections of the report itself, in the script's own order and spelling.
fn health_sections(value: &FleetHealth) -> Vec<HealthBodyLine> {
    let mut body = Vec::new();
    let mut section = |title: &str, note: Option<String>, rows: Vec<HealthBodyLine>| {
        if !body.is_empty() {
            body.push(HealthBodyLine::Blank);
        }
        body.push(HealthBodyLine::Section { title: title.to_string(), note });
        if rows.is_empty() {
            body.push(HealthBodyLine::Dim(HEALTH_NOTHING.into()));
        } else {
            body.extend(rows);
        }
    };

    section(
        "Starts per name",
        Some(format!("ceiling {}", value.start_ceiling)),
        value
            .starts
            .iter()
            .map(|row| HealthBodyLine::Row {
                text: format!("  {:<10.10} {:>3}", row.agent, row.count),
                tone: row.over.then_some(HealthTone::Alert),
            })
            .collect(),
    );

    // Only the roles that hold beads are rows; the rest are named on one trailing line, so a
    // Forge with three no-op passes never reads as a fault.
    let mut passes: Vec<HealthBodyLine> = value
        .passes
        .iter()
        .filter(|row| row.holds_beads)
        .map(|row| HealthBodyLine::Row {
            text: format!("  {:<10.10} {} of {}", row.agent, row.noop, row.total),
            tone: model::health_passes_finding(row).then_some(HealthTone::Warn),
        })
        .collect();
    let mut uncounted: Vec<&str> = value
        .passes
        .iter()
        .filter(|row| !row.holds_beads)
        .map(|row| row.agent.as_str())
        .collect();
    uncounted.sort_unstable();
    let uncounted_line = (!uncounted.is_empty()).then(|| {
        HealthBodyLine::Dim(format!(
            "  not counted (these roles hold no bead): {}",
            uncounted.join(", ")
        ))
    });
    if passes.is_empty() {
        // An empty section says so first, and the uncounted names follow it.
        passes.push(HealthBodyLine::Dim(HEALTH_NOTHING.into()));
    }
    passes.extend(uncounted_line);
    section("Passes that held no bead", None, passes);

    section(
        "Running now",
        Some(format!("long > {}m", value.long_minutes)),
        value
            .running
            .iter()
            .map(|row| {
                let what = match &row.phase {
                    Some(phase) => format!("{}/{}", row.state, phase),
                    None => row.state.clone(),
                };
                HealthBodyLine::Row {
                    text: format!(
                        "  {:<10.10} {:<16.16} {:>3}m  {}",
                        row.agent,
                        what,
                        row.minutes.round() as i64,
                        row.bead.as_deref().unwrap_or("-")
                    ),
                    tone: row.long.then_some(HealthTone::Alert),
                }
            })
            .collect(),
    );

    section(
        "Disarmed or given up on",
        None,
        value
            .disarmed
            .iter()
            .map(|row| HealthBodyLine::Row {
                text: format!(
                    "  {:<5} {:<10.10} {}",
                    health_clock(&row.ts),
                    row.agent.as_deref().unwrap_or("-"),
                    row.detail
                ),
                tone: None,
            })
            .collect(),
    );
    body
}

/// Every line of the pinned health report, from whatever `App::health` is holding.
///
/// It takes no width: the lines are built at their natural width and `ui.rs` truncates them to
/// cells, exactly as it truncates a sweep finding. NOT wrapped like `bead_body`, because these
/// are columns and a wrapped column is unreadable.
pub fn health_body(health: &Pane<FleetHealth>) -> Vec<HealthBodyLine> {
    let report = |value: &FleetHealth| {
        let mut body = vec![
            HealthBodyLine::Title(format!("Fleet health — last {}", model::health_span(value))),
            HealthBodyLine::Window(format!("{} → {}", value.since, value.until)),
            HealthBodyLine::Blank,
        ];
        body.extend(health_sections(value));
        body
    };
    match &health.content {
        PaneContent::Loading => vec![HealthBodyLine::Dim("Reading fleet health…".into())],
        PaneContent::Fresh { value, .. } => report(value),
        PaneContent::Stale { value, .. } => {
            let mut body = vec![
                HealthBodyLine::Error("fleet-health failed".into()),
                HealthBodyLine::Blank,
            ];
            body.extend(report(value));
            body.push(HealthBodyLine::Blank);
            body.push(HealthBodyLine::Dim(
                "The last successful health report remains visible.".into(),
            ));
            body
        }
        PaneContent::Unavailable { .. } => vec![
            HealthBodyLine::Error("fleet-health failed".into()),
            HealthBodyLine::Dim("Press g to retry.".into()),
        ],
    }
}

/// Every line of the pinned bead, in order: title, blank, fields, blank, description, blank,
/// design. WIDTH is the pane's inner width in terminal cells.
///
/// No clock is injected and none is read: the only time it draws is the bead's own `updated_at`.
pub fn bead_body(detail: &BeadDetail, width: usize) -> Vec<BeadBodyLine> {
    let id = &detail.bead.id;
    let mut body: Vec<BeadBodyLine> = wrap_cells(&detail.bead.title, width)
        .into_iter()
        .map(BeadBodyLine::Title)
        .collect();
    body.push(BeadBodyLine::Blank);
    body.extend(wrap_cells(&fields_line(&detail.bead), width).into_iter().map(BeadBodyLine::Fields));
    body.push(BeadBodyLine::Blank);
    match &detail.body {
        DetailBody::Reading => body.push(BeadBodyLine::Dim(format!("Reading {id}…"))),
        DetailBody::Failed(_) => {
            body.push(BeadBodyLine::Error(format!("bd show {id} failed")));
            body.push(BeadBodyLine::Dim("Press g to retry.".into()));
        }
        DetailBody::Ready(fields) => {
            match fields.description.as_deref().filter(|t| !t.trim().is_empty()) {
                Some(text) => body.extend(body_lines(text, width)),
                None => body.push(BeadBodyLine::Dim("No description.".into())),
            }
            body.push(BeadBodyLine::Blank);
            match fields.design.as_deref().filter(|t| !t.trim().is_empty()) {
                Some(text) => body.extend(body_lines(text, width)),
                None => body.push(BeadBodyLine::Dim("No design.".into())),
            }
        }
    }
    body
}

/// The whole Work document, in order: the Health section, the Sweeps section, the seven queues,
/// then History.
///
/// The Sweeps section is FIRST on the screen (the navigator's choice: this pane shows about
/// fourteen rows of a forty-one row document, and a section below the fold is one nobody
/// presses), and History is LAST - the `M-x cerebro` order, so the two views read alike.
///
/// Nothing at all for Sweeps - not even a blank - when there are no findings and no error. That
/// is deliberately unlike the queues, which print `(none)` - all but `Ready to produce`, which is
/// hidden when empty for this same reason (cb-lz5.1): an empty Sweeps section is the
/// ORDINARY result of every render but one. A FAILED sweep with nothing to keep still draws its
/// header, because a clean fleet and a fleet nobody could look at must not draw the same blank.
///
/// History is the one section that does NOT follow that rule: a first failure draws no section at
/// all, because a machine that has never run the fleet has no transitions log and the script
/// exiting 1 there is the ordinary state rather than news.
pub fn work_body(app: &App, now: DateTime<Utc>) -> Vec<WorkBodyLine<'_>> {
    let mut body = Vec::new();
    body.extend(health_section_body(app));
    body.extend(sweeps_body(app));
    body.extend(queues_body(app, now));
    body.extend(history_body(app));
    body
}

fn pane_error<T>(content: &PaneContent<T>) -> Option<String> {
    match content {
        PaneContent::Stale { error, .. } | PaneContent::Unavailable { error, .. } => {
            Some(error.clone())
        }
        PaneContent::Loading | PaneContent::Fresh { .. } => None,
    }
}

fn sweeps_body(app: &App) -> Vec<WorkBodyLine<'static>> {
    let findings = app.work_findings();
    let error = pane_error(&app.sweeps.content);
    if findings.is_empty() && error.is_none() {
        return Vec::new();
    }
    let mut body = vec![WorkBodyLine::SweepHeader { count: findings.len(), error }];
    for (index, judged) in findings.iter().enumerate() {
        body.push(WorkBodyLine::Finding { index, key: judged.finding.key() });
    }
    body.push(WorkBodyLine::Blank);
    body
}

/// The Health section: one line per finding worth interrupting the navigator for (cb-xhu.4.2).
///
/// FIRST on the screen, above Sweeps: a fleet that is stuck is the thing a navigator most needs
/// told without asking.
///
/// It follows HISTORY's rule and not the Sweeps': nothing at all - no header - when there are no
/// findings, and **a first failure draws no section either**, because a machine that has never
/// run the fleet has no logs and `fleet-health` exits non-zero there, which is ordinary rather
/// than news. A failure that has rows to keep draws the header with `failed: true`.
///
/// A trailing `Blank` and never a leading one, since it is first.
fn health_section_body(app: &App) -> Vec<WorkBodyLine<'static>> {
    let findings = app.health_findings();
    if findings.is_empty() {
        return Vec::new();
    }
    let failed = pane_error(&app.health.content).is_some();
    let mut body = vec![WorkBodyLine::HealthHeader { count: findings.len(), failed }];
    for finding in findings {
        body.push(WorkBodyLine::HealthRow { text: finding.text, tone: finding.tone });
    }
    body.push(WorkBodyLine::Blank);
    body
}

fn queues_body(app: &App, now: DateTime<Utc>) -> Vec<WorkBodyLine<'_>> {
    let mut body = review_section_body(app);
    body.extend(match &app.work.content {
        PaneContent::Loading => vec![WorkBodyLine::Notice(WorkNotice::Loading)],
        PaneContent::Fresh { value, .. } => sections_body(app, value, now),
        PaneContent::Stale { value, error, .. } => {
            let mut body = vec![
                WorkBodyLine::Notice(WorkNotice::Stale(error.clone())),
                WorkBodyLine::Blank,
            ];
            body.extend(sections_body(app, value, now));
            body.push(WorkBodyLine::Blank);
            body.push(WorkBodyLine::Notice(WorkNotice::StaleFooter));
            body
        }
        PaneContent::Unavailable { error, .. } => vec![
            WorkBodyLine::Notice(WorkNotice::Unavailable(error.clone())),
            WorkBodyLine::Blank,
            WorkBodyLine::Notice(WorkNotice::NoSnapshot),
            WorkBodyLine::Notice(WorkNotice::Retry),
        ],
    });
    body
}

/// *Needs your review* (cb-zeih.6): first of the queues, drawn in every state of the work read,
/// since a review waiting on the navigator is the one queue that holds a merge up. A board that
/// cannot be read says so here rather than drawing "nothing needs your review"; a stale one keeps
/// its rows and offers no decision on them.
fn review_section_body(app: &App) -> Vec<WorkBodyLine<'_>> {
    let line = |text: &str, tone| WorkBodyLine::ReviewLine { text: text.to_string(), tone };
    let (buckets, stale) = match &app.work.content {
        PaneContent::Loading => {
            return vec![
                WorkBodyLine::ReviewHeader { count: None },
                line(review::LOADING, ReviewTone::Dim),
                WorkBodyLine::Blank,
            ]
        }
        PaneContent::Unavailable { .. } => {
            return vec![
                WorkBodyLine::ReviewHeader { count: None },
                line(review::UNREADABLE, ReviewTone::Error),
                WorkBodyLine::Blank,
            ]
        }
        PaneContent::Fresh { value, .. } => (value, false),
        PaneContent::Stale { value, .. } => (value, true),
    };
    let sorted: Vec<(&Bead, review::Review)> = sorted_by_priority(&buckets.reviews)
        .into_iter()
        .filter_map(|bead| review::review_of(bead).map(|r| (bead, r)))
        .collect();
    let mut body = vec![WorkBodyLine::ReviewHeader { count: Some(sorted.len()) }];
    if stale {
        body.push(line(review::UNREADABLE, ReviewTone::Error));
        body.push(line(review::STALE, ReviewTone::Dim));
    }
    if sorted.is_empty() {
        body.push(line(review::NOTHING, ReviewTone::Dim));
    }
    let hidden = sorted.len().saturating_sub(WORK_ROWS_PER_SECTION);
    let expanded = hidden > 0 && app.expanded.contains(review::SECTION);
    let shown = if expanded { sorted.len() } else { WORK_ROWS_PER_SECTION };
    for (bead, review) in sorted.into_iter().take(shown) {
        let selected = app.work_cursor.as_ref() == Some(&WorkCursor::Bead(bead.id.clone()));
        body.push(WorkBodyLine::Bead { bead, suffix: Some(review.suffix().to_string()), tone: None });
        if selected {
            body.extend(review_detail(app, &review, stale));
        }
    }
    if hidden > 0 {
        body.push(WorkBodyLine::More { section: review::SECTION, hidden, expanded });
    }
    body.push(WorkBodyLine::Blank);
    body
}

/// The lines under the selected review's row: what it covers and its keys, or the open editor.
fn review_detail(app: &App, review: &review::Review, stale: bool) -> Vec<WorkBodyLine<'static>> {
    let line = |text: String, tone| WorkBodyLine::ReviewLine { text, tone };
    let mut body = Vec::new();
    if let Some(editor) = app.review_editor.as_ref().filter(|e| e.id == review.id) {
        body.push(line(review::send_title(&review.id), ReviewTone::Detail));
        for text in editor.lines() {
            body.push(line(text, ReviewTone::Comment));
        }
        body.push(line(format!("{}   {}", review::SEND_KEY, review::CANCEL_KEY), ReviewTone::Dim));
        if editor.saving {
            body.push(line(review::saving(&review.id), ReviewTone::Dim));
        } else if let Some(message) = &editor.message {
            body.push(line(message.clone(), ReviewTone::Error));
        }
        return body;
    }
    match &review.state {
        review::ReviewState::Epic => {
            body.push(line(review::EPIC_EVIDENCE.to_string(), ReviewTone::Detail));
            body.push(line(review::OPEN_EPIC.to_string(), ReviewTone::Keys));
        }
        review::ReviewState::Approved => {
            body.push(line(review::approved(&review.head), ReviewTone::Good));
            body.push(line(review::NO_DECISION.to_string(), ReviewTone::Dim));
        }
        state => {
            body.push(match state {
                review::ReviewState::Changed { approved } => {
                    line(review::changed(approved, &review.head), ReviewTone::Detail)
                }
                _ => line(review::evidence_for(&review.head), ReviewTone::Detail),
            });
            if !review.evidence_ready {
                body.push(line(review::NOT_READY.to_string(), ReviewTone::Error));
            }
            body.push(WorkBodyLine::ReviewActions {
                open_new: review.since().is_some(),
                approve: review.evidence_ready && !stale,
                send_back: !stale,
            });
        }
    }
    if let Some((_, text)) = app.review_note.as_ref().filter(|(id, _)| *id == review.id) {
        body.push(line(text.clone(), ReviewTone::Error));
    }
    body
}

/// The seven queues, in the order work moves in read backwards, and in the panel's own spelling.
fn sections_body<'a>(
    app: &App,
    buckets: &'a WorkBuckets,
    now: DateTime<Utc>,
) -> Vec<WorkBodyLine<'a>> {
    let sections: [(&'static str, &'a Vec<Bead>, SectionKind); 8] = [
        ("Claimed", &buckets.claimed, SectionKind::Open),
        ("Planned, unclaimed", &buckets.planned, SectionKind::Open),
        ("Being planned", &buckets.being_planned, SectionKind::Open),
        (UX_AGREED_SECTION, &buckets.ux_agreed, SectionKind::Open),
        ("Unplanned", &buckets.unplanned, SectionKind::Open),
        ("Waiting on you", &buckets.paused, SectionKind::Paused),
        (SECOND_LOOK_SECTION, &buckets.second_look_beads, SectionKind::Open),
        ("Merged, unverified", &buckets.merged, SectionKind::Merged),
    ];
    let planned_ready: std::collections::BTreeSet<String> =
        buckets.assignable.iter().map(|bead| bead.id.clone()).collect();
    let mut body = Vec::new();
    for (index, (title, beads, kind)) in sections.into_iter().enumerate() {
        // The one section that is hidden rather than shown as `(none)': in a project running the
        // combined `planner' role no bead ever carries `ux:agreed', so an always-drawn header
        // would put a permanently empty section on every fleet not running the cb-lz5 trial. The
        // rule Sweeps, Health and History already follow, applied to one queue.
        if (title == UX_AGREED_SECTION || title == SECOND_LOOK_SECTION) && beads.is_empty() {
            continue;
        }
        if index > 0 {
            body.push(WorkBodyLine::Blank);
        }
        body.extend(section_body(app, title, beads, kind, &planned_ready, now));
    }
    body
}

/// One section: its title with the FULL count, then at most `WORK_ROWS_PER_SECTION` rows - or all
/// of them when the navigator has opened it - then what is left.
///
/// A section with nothing hidden is never expandable, so `expanded` naming it changes nothing.
fn section_body<'a>(
    app: &App,
    title: &'static str,
    beads: &'a [Bead],
    kind: SectionKind,
    planned_ready: &std::collections::BTreeSet<String>,
    now: DateTime<Utc>,
) -> Vec<WorkBodyLine<'a>> {
    let sorted = match kind {
        SectionKind::Merged => sorted_by_recency(beads),
        SectionKind::Open | SectionKind::Paused => sorted_by_priority(beads),
    };
    let mut body = vec![WorkBodyLine::SectionHeader { title, count: sorted.len() }];
    if sorted.is_empty() {
        body.push(WorkBodyLine::Empty);
        return body;
    }
    let hidden = sorted.len().saturating_sub(WORK_ROWS_PER_SECTION);
    let expanded = hidden > 0 && app.expanded.contains(title);
    let shown = if expanded { sorted.len() } else { WORK_ROWS_PER_SECTION };
    for bead in sorted.iter().take(shown) {
        let suffix = row_suffix(bead, kind, now);
        let tone = if title == "Planned, unclaimed" {
            if planned_ready.contains(&bead.id) {
                Some(WorkBeadTone::Ready)
            } else {
                Some(WorkBeadTone::Waiting)
            }
        } else {
            None
        };
        body.push(WorkBodyLine::Bead { bead, suffix, tone });
        if let Some(picker) = app.give.as_ref().filter(|p| p.bead == bead.id) {
            let candidates = crate::give::candidates(
                bead,
                app.fleet_rows(),
                &app.starting_beads(),
                &app.releasing,
            );
            let name_width = candidates
                .iter()
                .map(|c| unicode_width::UnicodeWidthStr::width(c.name.as_str()))
                .max()
                .unwrap_or(0);
            for candidate in candidates {
                let selected = candidate.name == picker.cursor;
                body.push(WorkBodyLine::GiveRow { candidate, name_width, selected });
            }
        }
    }
    if hidden > 0 {
        body.push(WorkBodyLine::More { section: title, hidden, expanded });
    }
    body
}

/// The History section: one line per agent that is running something right now.
///
/// Nothing at all - no header - when nothing is running, exactly as the Sweeps section does and
/// for the same reason: a section saying `(none)` every five minutes is noise. A failed run keeps
/// the rows it had and names the script in red beside the header; a first failure has nothing to
/// keep and draws no section, which is the ordinary state of a machine that has never run the
/// fleet.
fn history_body(app: &App) -> Vec<WorkBodyLine<'static>> {
    let lines: Vec<(String, bool)> = app
        .history_rows()
        .iter()
        .filter_map(model::history_line)
        .collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let failed = pane_error(&app.history.content).is_some();
    let mut body = vec![
        WorkBodyLine::Blank,
        WorkBodyLine::HistoryHeader { count: lines.len(), failed },
    ];
    for (text, long) in lines {
        body.push(WorkBodyLine::HistoryRow { text, long });
    }
    body
}

/// Every bead of every section of BUCKETS.
fn bucket_beads(buckets: &WorkBuckets) -> impl Iterator<Item = &Bead> {
    [
        &buckets.reviews,
        &buckets.claimed,
        &buckets.planned,
        &buckets.being_planned,
        &buckets.ux_agreed,
        &buckets.unplanned,
        &buckets.paused,
        &buckets.merged,
    ]
    .into_iter()
    .flat_map(|section| section.iter())
}

/// Overwrite each bead's priority with the one it has been asked to have.
///
/// Called on the buckets a work read just returned, AND on the buckets already on screen when a
/// write is asked for - so the row changes on the keystroke's own frame and the next keystroke
/// computes its nudge from what the row says. One rule, both moments.
///
/// No re-partition is needed: `partition_beads` splits on status and labels, never on priority.
/// The sections need no re-sort either: `sorted_by_priority` runs at render time. The start
/// queues do, below. `linked` is left alone - it carries no priority and renders nothing.
fn apply_pending_priority(overlay: &BTreeMap<String, PendingPriority>, buckets: &mut WorkBuckets) {
    if overlay.is_empty() {
        return;
    }
    for section in [
        &mut buckets.reviews,
        &mut buckets.claimed,
        &mut buckets.planned,
        &mut buckets.being_planned,
        &mut buckets.ux_agreed,
        &mut buckets.unplanned,
        &mut buckets.paused,
        &mut buckets.second_look_beads,
        &mut buckets.merged,
    ] {
        for bead in section.iter_mut() {
            if let Some(entry) = overlay.get(&bead.id) {
                bead.priority = Some(entry.to);
            }
        }
    }
    // The queues a start is handed from ARE re-sorted (cb-1nuk): the next session takes the first
    // entry, so a bead raised on screen but not in its queue was passed over for P3 beads until
    // the board was read again. `(priority, id)` is the scripts' own `sort_by(.priority, .id)`,
    // `None` first as jq sorts null, so a list nothing touched keeps the script's order exactly.
    let queues = [&mut buckets.assignable, &mut buckets.bugfixable]
        .into_iter()
        .chain(buckets.candidates.values_mut());
    for queue in queues {
        let mut touched = false;
        for candidate in queue.iter_mut() {
            if let Some(entry) = overlay.get(&candidate.id) {
                candidate.priority = Some(entry.to);
                touched = true;
            }
        }
        if touched {
            queue.sort_by(|a, b| (a.priority, &a.id).cmp(&(b.priority, &b.id)));
        }
    }
}

pub fn sorted_by_priority(beads: &[Bead]) -> Vec<&Bead> {
    let mut sorted: Vec<&Bead> = beads.iter().collect();
    // A missing priority sorts after P4 rather than before P0: an unranked bead is not urgent.
    sorted.sort_by(|a, b| {
        a.priority
            .unwrap_or(9)
            .cmp(&b.priority.unwrap_or(9))
            .then_with(|| a.id.cmp(&b.id))
    });
    sorted
}

pub fn sorted_by_recency(beads: &[Bead]) -> Vec<&Bead> {
    let mut sorted: Vec<&Bead> = beads.iter().collect();
    // Undated last, and the id breaks every tie: this list is redrawn on a timer, and one that
    // reorders under the navigator's eyes is unreadable.
    sorted.sort_by(|a, b| {
        match (a.updated_at, b.updated_at) {
            (Some(a), Some(b)) => b.cmp(&a),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
        .then_with(|| a.id.cmp(&b.id))
    });
    sorted
}

/// How long this bead has been waiting for a person, or an em dash when it never said.
///
/// The one place the empty string `elapsed` returns becomes something the eye can find: a bead
/// parked before the pause sites wrote `metadata.paused_at` has no age, and rendering it as a
/// small number would read as "just now".
/// The right-aligned column on a bead row, or `None` for a row that has none.
///
/// The Waiting-on-you section's age wins that column wherever it has one - the age is the whole
/// reason that section carries a column at all. Everywhere else a childless epic says so, because
/// its row is otherwise indistinguishable from a bead that wants a plan when it wants a split.
/// A bead of type `epic` that reaches a section IS childless, by `model::partition_beads` - the
/// test is not repeated here (cb-hzl).
fn row_suffix(bead: &Bead, kind: SectionKind, now: DateTime<Utc>) -> Option<String> {
    if bead.awaits_plan_review() {
        return Some(PLAN_ROW_HINT.to_string());
    }
    if bead.plan_approved_unclaimed() {
        return Some(PLAN_APPROVED_ROW.to_string());
    }
    match kind {
        SectionKind::Paused => Some(paused_age(bead, now)),
        SectionKind::Open | SectionKind::Merged => {
            (bead.issue_type == "epic").then(|| "epic".to_string())
        }
    }
}

/// What a work-list row waiting for plan review says (cb-zeih.7).
pub const PLAN_ROW_HINT: &str = "Enter Open plan";
/// What the row of an approved plan nobody has taken yet says.
pub const PLAN_APPROVED_ROW: &str = "Plan approved — ready to build";

pub fn paused_age(bead: &Bead, now: DateTime<Utc>) -> String {
    let age = crate::ui::elapsed(bead.paused_at(), now);
    if age.is_empty() {
        "—".to_string()
    } else {
        age
    }
}

/// Which line of BODY the cursor stands on, or `None` when nothing on screen carries it.
pub fn work_line_of_cursor(body: &[WorkBodyLine], cursor: &WorkCursor) -> Option<usize> {
    body.iter().position(|entry| entry.cursor().as_ref() == Some(cursor))
}

/// Pull SCROLL back only when CONTENT_LINES no longer reaches it. The one owner of that rule,
/// shared by `Pane<T>` and `SessionPane` so a third widget cannot acquire a fourth spelling.
pub fn clamp_scroll(scroll: &mut usize, content_lines: usize, viewport_lines: usize) {
    let max = content_lines.saturating_sub(viewport_lines);
    if *scroll > max {
        *scroll = max;
    }
}

/// One pane's geometry for a drawn frame: how many lines its body came to, and how many the
/// viewport actually shows once its border is taken off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneMetrics {
    pub content_lines: usize,
    pub viewport_lines: usize,
    /// The pane's inner width in cells. Needed because a pty has to be told a width, and
    /// `ui::metrics` is the one place a pane's geometry is computed.
    pub inner_width: usize,
}

/// The geometry one draw of `App` at one `now` in one `Rect` would produce, one `PaneMetrics` per
/// widget. `ui::metrics` derives this from the same pure layout `ui::draw` renders from, so a
/// page size, a clamp and a range cue can never be computed from three different geometries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Metrics {
    pub fleet: PaneMetrics,
    pub work: PaneMetrics,
    pub session: PaneMetrics,
}

/// What the caller must do about the key or tick it just handed over. The app itself starts no
/// process and ends no program: it says what is wanted, and `main` does it.
///
/// `RefreshAll` is "attempt each pane independently", never "all or none": the caller calls each
/// pane's own `begin_*_refresh`, and a `false` from one says nothing about the others. It was
/// `RefreshAll` until cb-kcs.5.1 gave the screen a third reader; the doc above is what it always
/// meant, so this is a rename rather than a third meaning for a word that says "two".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppAction {
    None,
    RefreshFleet,
    RefreshWork,
    /// Re-run the sweeps alone. What `x` asks for once its command has run: a finding acted on
    /// must not stay on screen for up to ten minutes.
    RefreshSweeps,
    RefreshAll,
    /// Read the bead `App::bead_detail` now names. What `Enter` on a bead row asks for.
    ReadBead,
    /// Read the plan on the open review page (cb-zeih.7); `App::begin_plan_read` names the bead.
    ReadPlan,
    /// Send this board write to the write worker (cb-21g). `App` still starts no process: it says
    /// what is wanted and `dispatch` does it, off the drawing thread.
    Write(WriteRequest),
    /// Copy the completed pane selection to the terminal clipboard.
    Copy(String),
    /// Re-read the Team decisions queue alone (cb-zeih.1).
    RefreshDecisions,
    /// Append this decision to the rule-decisions log, then hand the result to
    /// `DecisionsView::recorded` (cb-zeih.1). `App` writes no file; `main` does.
    RecordDecision { fingerprint: String, verdict: crate::team_decisions::Verdict },
    /// Serve ID's evidence page - a bead's at a head (cb-zeih.6), or an epic's review
    /// (cb-zeih.9) - and open it in the navigator's browser.
    OpenEvidence { id: String, page: EvidencePage },
    Quit,
}

/// The open give list (cb-10d.5): the bead it was opened on and the agent under its cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GivePicker {
    pub bead: String,
    pub cursor: String,
}

/// One bead's requested priority, and whether the write that asked for it has answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingPriority {
    pub to: u8,
    pub settled: bool,
}

/// How the header's notice slot is coloured, and whether a keystroke clears it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeTone {
    /// Gold. Something happened. Cleared by the next keystroke.
    News,
    /// Red. Something is broken. Cleared by the next keystroke.
    Urgent,
    /// Dim. A board write is still running. NOT cleared by a keystroke: a line that says work is
    /// happening stays true while the work is happening (cb-21g).
    Pending,
}

/// Everything one frame is drawn from.
#[derive(Debug)]
pub struct App {
    pub fleet: Pane<Vec<FleetRow>>,
    pub work: Pane<WorkBuckets>,
    /// The Session pane's scroll offset. Not a `Pane<T>`: no reader stands behind it.
    pub session: SessionPane,
    /// The selected agent, held by NAME rather than by index: the roster can shrink, and an
    /// index would silently come to mean a different agent. `None` only before the first
    /// successful fleet read, or when the fleet is empty.
    pub selected: Option<String>,
    /// A one-line message shown in the header in place of the refresh/stale span, and cleared by
    /// the next key press, unless its tone is `Pending`. Coloured by `notice_tone`.
    pub notice: Option<String>,
    /// How the notice slot is coloured, and whether a keystroke clears it.
    ///
    /// Set by whichever writer put the line there: a stale colour is a worse lie than a stale
    /// line. `Pending` is the one tone a keystroke does not clear (cb-21g).
    pub notice_tone: NoticeTone,
    /// Each name's last abnormal exit, as of the last frame. Copied from `SessionHost` by the
    /// event loop, never read from it here: `ui::draw` is pure over `App`, and a renderer that
    /// could reach the host could reach a `vt100::Parser` and a child process with it.
    ///
    /// It is deliberately NOT written into `FleetRow::bead`: that field is what an agent's state
    /// file said, and a renderer's convenience must not make it lie to anything else reading a
    /// row.
    pub exits: BTreeMap<String, LastExit>,
    /// The names whose session this view is closing, from `SessionHost::ending_names`. Filled
    /// once per loop iteration beside `exits`, and read by `hold_closing_rows` (cb-m0c).
    pub closing: BTreeSet<String>,
    /// The BEAD column of each standby row, as of the last frame. Copied in by the event loop
    /// from `triggers::standby_label`, never computed here: `ui::draw` may not reach a
    /// `TriggerFacts` any more than it may reach a child process, and the label depends on facts
    /// the work reader supplies. The twin of `App::exits`, set the same way, once per iteration.
    pub standby_labels: BTreeMap<String, String>,
    /// The names this view will start again on their trigger. The port of `cerebro--armed`, and
    /// like it, memory only - never a file, never persisted.
    ///
    /// It is on `App` rather than beside the `SessionHost` because `ui::draw` is pure over `&App`
    /// and the standby row is drawn from it. The rule, rather than a list of the call sites that
    /// kept going stale: a successful launch arms, whoever asked for it; a retire, a `k`, a
    /// give-up and a view that may not supervise disarm; a pass that merely ends does not, which
    /// is the whole point of the set. `docs/ui/cb-op0-arming.html` §6 is the table.
    pub armed: BTreeSet<String>,
    /// The view's own record of what it handed each producer it started, until that session
    /// reports (cb-10d.1). Memory only. Written by `main::start_due`, `s`, and autostart; dropped
    /// by `main::give_back` and by a confirmed `k`. NOT `FleetRow::bead`, which stays the state
    /// file's.
    pub handed: std::collections::BTreeMap<String, String>,
    /// Give-backs this view has asked for, by agent name: the bead, and whether the write is still
    /// running or failed at a time. Its beads are spoken for until the entry goes.
    pub releasing: std::collections::BTreeMap<String, model::Releasing>,
    /// Give-backs whose write answered that the bead is back on the board, as (name, bead), not
    /// yet handed to the start ledger (cb-4yj4). `start_due` drains it.
    pub returned: Vec<(String, String)>,
    /// Claims `release-bead --ended` kept, as (name, bead): memory only, so `give_back` does not
    /// ask again every minute. Pruned to what the board still shows; a restarted view asks once
    /// more (cb-10d.4).
    pub kept: std::collections::BTreeSet<(String, String)>,
    /// When each red line was last said, by key: `release:<name>:<bead>`, `tidy:<bead>`.
    complaints: std::collections::BTreeMap<String, DateTime<Utc>>,
    /// Beads given by hand from this window (`a`, cb-10d.5) whose start this window has not seen
    /// yet: agent name -> bead. Memory only. Drawn as `starting` exactly as `handed` is, and
    /// counted as spoken for. Dropped by `prune_given`.
    pub given: BTreeMap<String, String>,
    /// The open give list, if any (cb-10d.5).
    pub give: Option<GivePicker>,
    /// The `given` names as they stood when the in-flight work read was ASKED for - the
    /// `work_settled_at_request` rule: only a read that began after the give answered may drop one.
    work_given_at_request: Vec<String>,
    /// Trees handed to `release-bead --worktree`, by bead: `None` while it runs, `Some(at)` when
    /// it failed at AT. Memory only; the records on disk are the durable truth (cb-10d.3).
    pub tidying: std::collections::BTreeMap<String, Option<DateTime<Utc>>>,
    tidy_outbox: Vec<TidyRequest>,
    /// Board writes the loop decided on rather than a key; drained into `dispatch` once per loop.
    outbox: Vec<WriteRequest>,
    /// The names whose stop flag is set, as of the last frame. Copied in by the event loop from
    /// `lifecycle::stop_flag_set`, never read from the filesystem here: `ui::draw` is pure over
    /// `App`. The twin of `App::exits` and `App::standby_labels`, set the same way, once per
    /// iteration — and unconditionally, because a flag is true whoever set it and this view draws
    /// it whether or not it may supervise.
    pub flagged: BTreeSet<String>,

    /// Names already logged for the stuck stretch they are in now (cb-ykz.2).
    ///
    /// Cleared for a name the moment its row stops being stuck: a set never cleared logs a
    /// stopped session once and then never again, even after it recovers and stops a second time
    /// (`cerebro--stuck-logged`).
    pub stuck_logged: BTreeSet<String>,

    /// Names resumed while stuck, and what their state file said when the line was typed:
    /// `(since, phase_since)`. An entry means *this name has been asked to carry on and has
    /// recorded nothing since*, which is what turns a second stuck stretch into an end.
    ///
    /// NOT cleared when the row stops being stuck - that is the trap this whole memory exists to
    /// avoid. The typed line itself clears `turn_ended`, so the row is un-stuck on the very next
    /// tick; a set cleared there would forget every resume it ever made and could never escalate.
    /// It is cleared when the pair MOVES, when the row leaves `Working`, and when the session
    /// ends.
    ///
    /// Only ever recorded for a row whose `since` is `Some`: a missing timestamp is not evidence
    /// that nothing happened, exactly as `stood: None` is never an expired grace.
    pub resumed: BTreeMap<String, (Option<DateTime<Utc>>, Option<DateTime<Utc>>)>,

    /// Names already told to carry on within the stuck stretch they are in now.
    ///
    /// `resumed` cannot do this job: a row whose `since` is absent is never recorded there (a
    /// missing timestamp is not evidence), so without this set such a row would be told again on
    /// every five-second tick for ever - and it is exactly the row least able to answer. Cleared
    /// the moment the row stops being stuck, the shape `stuck_logged` has, which is why it is a
    /// second set rather than a field of the first.
    pub resumed_this_stretch: BTreeSet<String>,
    /// The navigator's divider overrides. Memory only; see `PaneSizes`.
    pub panes: PaneSizes,
    /// What the last drawn frame's layout came to. `App` still computes no geometry of its own:
    /// this is written by `note_layout` and read by the resize arm of `on_key`, exactly as
    /// `fleet_viewport` is written by `note_metrics`.
    layout: LayoutFacts,
    /// The divider the pointer is currently dragging, if any. See `Drag`.
    pub drag: Option<Drag>,
    /// Whether plain left drags begin a pane-bounded copy rather than their usual mouse action.
    ///
    /// This is a mode rather than a modified mouse gesture because terminals reserve modified
    /// drags for their own whole-window text selection before the TUI can receive them.
    pub copy_mode: bool,
    /// The pane copy being drawn or retained, if any.
    pub copy: Option<CopySelection>,
    /// The last left-button press that landed on a divider, for the double-click test: which
    /// divider, and when. Cleared by a press that is not on a divider, and by the double-click it
    /// completes — so three presses in a row are a double-click and then a fresh single one, never
    /// two overlapping doubles.
    last_divider_press: Option<(Divider, DateTime<Utc>)>,
    /// Which widget the keyboard currently acts on. Fleet by default.
    pub focus: PaneFocus,
    /// What this process is allowed to do with the checkout it is drawing (cb-kcs.1).
    ///
    /// Display state only: the lease itself lives in `main.rs`, because binding a listener is not
    /// something a struct the renderer reads should be able to do. The header line is the whole of
    /// its surface - the navigator chose that over an Ownership pane, so that ownership never
    /// takes a row or a Tab stop from Fleet and Work.
    pub supervision: SupervisionMode,
    /// The confirmation the screen is waiting on. While this is `Some`, the header shows its text
    /// in gold and EVERY key is consumed by it: `y` acts, anything else cancels silently and does
    /// nothing else, so `q` at a kill prompt cancels the kill and does not also quit (Q10).
    pub confirm: Option<Prompt>,
    /// The live agents that refused a quit, in fleet order. While this is `Some`, the whole screen
    /// is the refusal pane and ANY key clears it and does nothing else (Q8).
    pub quit_refusal: Option<Vec<String>>,
    pub quit: bool,
    /// The Fleet pane's viewport height from the last frame that was actually drawn.
    ///
    /// A refresh can move the selected row's document line with nothing pressed - a Fresh -> Stale
    /// transition shifts the whole table down by `FLEET_STALE_PREFIX_LINES`, and
    /// `reconcile_selection` can land on a row that is off screen - and following it needs a
    /// viewport. `App` has no geometry of its own, so the loop hands it the last one it drew
    /// (`note_metrics`); before the first frame it is zero, which `follow_selection` floors at one.
    fleet_viewport: usize,
    last_fleet_request: Option<Instant>,
    last_work_request: Option<Instant>,
    /// The work pane's cadence: `WORK_REFRESH_INTERVAL` unless the project declares
    /// `work_refresh_seconds` (cb-u71s), set once at startup by `set_work_refresh_interval`.
    work_refresh_interval: Duration,
    /// When the board was last ASKED, in wall-clock terms - for the read whose value the pane
    /// still holds. See `begin_work_refresh`.
    work_requested_at: Option<DateTime<Utc>>,
    /// The in-flight read's request time, until it answers. Promoted into `work_requested_at`
    /// only on SUCCESS, which is `cerebro--beads-read-at`'s own rule
    /// (`emacs/cerebro.el:5588-5596`): a `Stale` pane goes on handing out its last good buckets,
    /// so a request time moved by a read that failed would pair old ids with a young age.
    work_request_pending: Option<DateTime<Utc>>,
    /// What `gh` last said. A third `Pane<T>` rather than a field of its own, because the four
    /// content states ARE the staleness protocol the cadence triggers need - see
    /// `triggers::GhAnswer`. It is never rendered: no widget draws it, and it takes no Tab stop.
    /// `Pane` earns its place here for `finish`'s transitions and its own in-flight slot, not for
    /// its scroll offset.
    pub gh: Pane<GhSnapshot>,
    last_gh_request: Option<Instant>,
    /// What the six sweeps last found, on its own cadence and its own in-flight slot. A
    /// `Pane<T>` for its `finish` transitions above all: a sweep that fails must not destroy
    /// findings still worth reading, and one that answers with nothing must clear them.
    ///
    /// Its `scroll` is unused - the findings are drawn inside the Work pane, which owns the
    /// offset - and that is the price of one pane type rather than two.
    pub sweeps: Pane<Vec<Judged>>,
    last_sweep_request: Option<Instant>,
    /// Which row of the Work pane the cursor stands on: a finding, a bead, or a `+N more` row.
    ///
    /// A name, never an index, for `App::selected`'s reason: the findings are replaced wholesale
    /// every ten minutes and the beads every thirty seconds, and an index would silently come to
    /// mean a different bead or a different destructive command.
    pub work_cursor: Option<WorkCursor>,
    /// Sections the navigator has opened with `Enter`, by title. Survives a work refresh and `g`,
    /// and lives only as long as the process: a rerank of fifteen beads must not be interrupted
    /// by the section shutting under the cursor.
    pub expanded: BTreeSet<&'static str>,
    /// The last priority this view changed, as `(id, the priority it had)`.
    ///
    /// One step, because the case it exists for is a mis-keyed digit and the notice is the only
    /// warning there was. `cerebro--last-priority-change`. Spent only by USING it: it survives a
    /// refresh, a `g` and the bead scrolling out of view, and a later change overwrites it.
    pub last_priority_change: Option<(String, Option<u8>)>,
    /// Board writes asked for, and answered. They are equal when nothing is in flight, and an
    /// answer whose arrival makes them equal is the NEWEST write's - which is what decides
    /// whether its sentence may take the header from a dim line for a write still running.
    /// Counters rather than ids: one worker thread and one FIFO channel answer in request order.
    pub writes_requested: u64,
    pub writes_answered: u64,
    /// The priority each bead has been ASKED to have, held over whatever the board last said.
    ///
    /// Without it the thirty-second board read shows a reranked bead at its old priority until
    /// the next read - the navigator declined that (cb-21g, round one).
    pub pending_priority: BTreeMap<String, PendingPriority>,
    /// The settled entries as they stood when the in-flight work read was ASKED for. A read that
    /// began after a write settled is a read that saw it, and only such a read may drop the
    /// entry; a read already in flight when the key was pressed may not.
    work_settled_at_request: Vec<(String, u8)>,
    /// What the Session pane is showing instead of a session, or `None` for the ordinary day.
    ///
    /// A SNAPSHOT rather than a live view of the board (the navigator's choice): the row was
    /// copied out of the Work pane when `Enter` was pressed, so the heading never changes under
    /// somebody reading it and the pane goes on drawing after the bead leaves the queues
    /// entirely. `g` is what re-reads it. Memory only, like `expanded`.
    pub pin: Option<SessionPin>,
    /// What `scripts/fleet-history --summary` last said, on its own five-minute cadence and its
    /// own in-flight slot. A `Pane<T>` for `finish`'s transitions above all: a failed run must not
    /// destroy rows still worth reading, and the header names the script in red while it holds
    /// them.
    ///
    /// Its `scroll` is unused - History is drawn inside the Work pane, which owns the offset -
    /// and that is the price of one pane type rather than two.
    pub history: Pane<Vec<HistoryRow>>,
    last_history_request: Option<Instant>,
    /// The Team decisions queue (cb-zeih.1), on its own cadence and in-flight slot, so a failed
    /// read keeps the last saved list as `Stale`, which is what the refresh-failed state draws.
    pub rule_queue: Pane<crate::team_decisions::RuleQueue>,
    last_decisions_request: Option<Instant>,
    /// The Team decisions screen: open or not, and where its cursor is.
    pub decisions: crate::team_decisions::DecisionsView,
    /// The plan review page (cb-zeih.7): open over the whole screen while it is `Some`.
    pub plan_review: Option<crate::plan_review::PlanReview>,
    /// A read of the open plan is in flight, and when the last one was asked for.
    plan_reading: bool,
    plan_read_at: Option<Instant>,
    /// What `scripts/fleet-health --json` last said, on its own five-minute cadence and its own
    /// in-flight slot — `history`'s shape exactly, and for its reasons. Its `scroll` is unused:
    /// the findings are drawn inside the Work pane and the pinned report inside the Session pane,
    /// and each of those owns its own offset.
    pub health: Pane<FleetHealth>,
    last_health_request: Option<Instant>,
    /// The ship sweep's clock and in-flight slot (cb-tbrh). No `Pane`: nothing of it is drawn.
    last_ship_request: Option<Instant>,
    ship_in_flight: bool,
    /// The send-back comment being written (cb-zeih.6). While open it owns the keyboard.
    pub review_editor: Option<review::CommentEditor>,
    /// Comments not sent, by bead: an editor closed by a change under it keeps its text here for
    /// the next `r`. Memory only, as agreed: closing the view loses them.
    pub review_drafts: BTreeMap<String, String>,
    /// A review's own line under its row, by bead: evidence that is not ready or did not open.
    pub review_note: Option<(String, String)>,
}

/// A question the screen is waiting on. `k` is the only key that asks (the navigator's choice),
/// and it asks two different questions: a live session is killed, a standby row is disarmed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Prompt {
    /// The agent to kill, and the gold line `lifecycle::kill_prompt` already built.
    Kill { name: String, text: String },
    /// The agent to disarm, and the gold line already built by `lifecycle::disarm_prompt`.
    Disarm { name: String, text: String },
    /// The sweep finding to act on, and the gold line `sweeps::prompt` built for it. The one
    /// prompt that is not about a session: it writes to the shared board, which is deliberately
    /// outside the supervision lease.
    Sweep { finding: Finding, text: String },
    /// `k` on a starting row (cb-10d.1): the agent whose start to stop, and the standby row's own
    /// disarm line. On `y` the name is disarmed, killed and its handed bead given back.
    Stop { name: String, text: String },
    /// `v` on a review row (cb-zeih.6): the bead, the exact head the navigator approves, and the
    /// question. `y` writes the approval of that head and no other.
    Approve { id: String, head: String, text: String },
}

impl Prompt {
    /// The gold line the header draws for whichever prompt is up.
    ///
    /// A method rather than a `match` in the renderer, and that is the whole of cb-4cn: `ui.rs`
    /// rendered `Prompt::Kill` by name, so cb-kcs.4.1's disarm confirmation was built and never
    /// drawn - a destructive question the navigator could not see, answered by their next
    /// keystroke. A fourth variant cannot repeat it.
    pub fn text(&self) -> &str {
        match self {
            Self::Kill { text, .. }
            | Self::Disarm { text, .. }
            | Self::Sweep { text, .. }
            | Self::Stop { text, .. }
            | Self::Approve { text, .. } => text,
        }
    }
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    /// Drop a completed copy before its source pane accepts newer content.
    ///
    /// The copy snapshot must survive an active drag so its endpoints cannot move under the
    /// pointer. Once copied, however, continuing to render it would freeze a live Session pane.
    fn clear_completed_copy_from(&mut self, pane: PaneFocus) {
        if self
            .copy
            .as_ref()
            .is_some_and(|copy| copy.source() == pane && !copy.active)
        {
            self.copy = None;
        }
    }

    pub fn new() -> Self {
        Self::with_supervision(SupervisionMode::ReadOnly(ReadOnlyReason::NotOwned))
    }

    /// An `App` whose ownership is known before the first frame.
    ///
    /// `new()` starts at `NotOwned`, which is the `Cerebro — starting` frame the mockup shows:
    /// nothing has been asked for yet and nothing has failed. Production constructs through this
    /// once the first acquire has answered, so that frame is the real half-second before the
    /// window takes charge rather than a default nobody sees.
    pub fn with_supervision(supervision: SupervisionMode) -> Self {
        Self {
            fleet: Pane::default(),
            work: Pane::default(),
            session: SessionPane::default(),
            selected: None,
            notice: None,
            notice_tone: NoticeTone::News,
            exits: BTreeMap::new(),
            closing: BTreeSet::new(),
            standby_labels: BTreeMap::new(),
            armed: BTreeSet::new(),
            handed: std::collections::BTreeMap::new(),
            releasing: std::collections::BTreeMap::new(),
            returned: Vec::new(),
            kept: std::collections::BTreeSet::new(),
            complaints: std::collections::BTreeMap::new(),
            tidying: std::collections::BTreeMap::new(),
            tidy_outbox: Vec::new(),
            outbox: Vec::new(),
            flagged: BTreeSet::new(),
            stuck_logged: BTreeSet::new(),
            resumed: BTreeMap::new(),
            resumed_this_stretch: BTreeSet::new(),
            panes: PaneSizes::default(),
            layout: LayoutFacts::default(),
            drag: None,
            copy_mode: false,
            copy: None,
            last_divider_press: None,
            focus: PaneFocus::default(),
            supervision,
            confirm: None,
            quit_refusal: None,
            quit: false,
            fleet_viewport: 0,
            last_fleet_request: None,
            last_work_request: None,
            work_refresh_interval: WORK_REFRESH_INTERVAL,
            work_requested_at: None,
            work_request_pending: None,
            gh: Pane::default(),
            last_gh_request: None,
            sweeps: Pane::default(),
            last_sweep_request: None,
            work_cursor: None,
            expanded: BTreeSet::new(),
            last_priority_change: None,
            writes_requested: 0,
            writes_answered: 0,
            pending_priority: BTreeMap::new(),
            work_settled_at_request: Vec::new(),
            given: BTreeMap::new(),
            give: None,
            work_given_at_request: Vec::new(),
            pin: None,
            history: Pane::default(),
            last_history_request: None,
            rule_queue: Pane::default(),
            last_decisions_request: None,
            decisions: Default::default(),
            plan_review: None,
            plan_reading: false,
            plan_read_at: None,
            health: Pane::default(),
            last_health_request: None,
            last_ship_request: None,
            ship_in_flight: false,
            review_editor: None,
            review_drafts: BTreeMap::new(),
            review_note: None,
        }
    }

    /// Replace the ownership this view reports. Display state, and nothing else: the lease is the
    /// controller's, and this cannot bind, release or write anything.
    pub fn set_supervision(&mut self, supervision: SupervisionMode) {
        self.supervision = supervision;
    }

    /// Refuse a quit over LIVE agents: show the pane, and undo the `quit` flag `on_key` set.
    pub fn refuse_quit(&mut self, live: Vec<String>) {
        self.quit = false;
        self.quit_refusal = Some(live);
    }

    /// Replace the standby conditions. One call per loop iteration, beside `set_exits`.
    pub fn set_standby_labels(&mut self, labels: BTreeMap<String, String>) {
        self.standby_labels = labels;
    }

    /// The rows the fleet pane last read, or an empty slice. What `main` walks to supervise, to
    /// start, and to note who was seen up.
    pub fn fleet_rows(&self) -> &[FleetRow] {
        self.fleet.content.value().map(Vec::as_slice).unwrap_or(&[])
    }

    /// The planning roles on the fleet this view is showing, whose candidates the work read lists
    /// (`model::planning_roles_of`). Empty before the first fleet read (cb-10d.2.2).
    pub fn planning_roles(&self) -> BTreeSet<String> {
        crate::model::planning_roles_of(self.fleet_rows())
    }

    /// The names whose recorded exit keeps their row `Dead` rather than restating it as
    /// `Standby` (`cerebro--failed-names`), which asks whether the record has anything to SAY
    /// rather than whether one exists:
    ///
    ///     LastExit::Refused        -> parked. The launcher said why, and it will not say
    ///                                anything different in thirty seconds.
    ///     LastExit::GaveUp { .. }  -> parked. Nothing is coming; `s` is the way back.
    ///     LastExit::Code(_)        -> NOT parked. A session that died - the machine slept, the
    ///                                process was killed from outside, the agent crashed - is
    ///                                promised a retry on the backoff, so its row stays `Standby`
    ///                                (cb-ccl).
    ///
    /// cb-kcs.4.1 passed the whole key set of `exits` to `apply_standby`, which parked every
    /// failure, because there was no backoff yet and a silently crashing agent would have been
    /// relaunched every five seconds. This REPLACES that: two answers to one question is how a
    /// row and a decision come to disagree.
    pub fn parked_names(&self) -> BTreeSet<String> {
        self.exits
            .iter()
            .filter(|(_, exit)| !matches!(exit, LastExit::Code(_)))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// The names a dead row of which this view draws as `Standby`: armed, not parked, and not
    /// handed a bead (a handed row is `Starting`). What it publishes for `cerebro-web`.
    pub fn standby_names(&self) -> BTreeSet<String> {
        let parked = self.parked_names();
        let handed = self.starting_beads();
        self.armed
            .iter()
            .filter(|name| !parked.contains(*name) && !handed.contains_key(*name))
            .cloned()
            .collect()
    }

    /// Re-run `model::apply_standby` over the rows the fleet pane already holds, with `armed` and
    /// `parked_names` as they are NOW.
    ///
    /// `finish_refresh` applies standby when rows arrive, so a row that stops being armed between
    /// two fleet reads would otherwise keep a blue dotted circle for up to five seconds - and the
    /// one thing this must never draw is a row promising a retry the view has just decided
    /// against. `route_key`'s confirmed disarm solves the same problem with `AppAction::
    /// RefreshFleet`; giving up happens inside the loop, where no key is being routed and no
    /// refresh can be asked for.
    ///
    /// It never changes freshness, `read_at` or the error - it is not a refresh and must not be
    /// mistaken for one.
    pub fn reapply_standby(&mut self) {
        let parked = self.parked_names();
        let armed = self.armed.clone();
        let handed = self.starting_beads();
        let restate = |rows: Vec<FleetRow>| {
            model::apply_standby(model::apply_starting(rows, &handed), &armed, &parked)
        };
        match std::mem::replace(&mut self.fleet.content, PaneContent::Loading) {
            PaneContent::Fresh { value, read_at } => {
                self.fleet.content = PaneContent::Fresh { value: restate(value), read_at };
            }
            PaneContent::Stale { value, read_at, failed_at, error } => {
                self.fleet.content =
                    PaneContent::Stale { value: restate(value), read_at, failed_at, error };
            }
            other => self.fleet.content = other,
        }
    }

    /// Replace the verdicts. One call per loop iteration, beside `set_session_view`.
    pub fn set_exits(&mut self, exits: BTreeMap<String, LastExit>) {
        self.exits = exits;
    }

    /// The names whose session this view is closing, from `SessionHost::ending_names`. One call
    /// per loop iteration, beside `set_exits`.
    pub fn set_closing(&mut self, closing: BTreeSet<String>) {
        self.closing = closing;
    }

    /// Replace the set of stop-flagged names. One call per loop iteration, beside `set_exits`.
    pub fn set_flagged(&mut self, flagged: BTreeSet<String>) {
        self.flagged = flagged;
    }

    /// Put TEXT in the notice slot. The one writer other than `reconcile_selection`; `on_key`
    /// remains the one place it is cleared.
    pub fn set_notice(&mut self, text: String) {
        self.notice = Some(text);
        self.notice_tone = NoticeTone::News;
    }

    /// Put TEXT in the notice slot, in red: something is broken rather than something happened.
    pub fn set_error_notice(&mut self, text: String) {
        self.notice = Some(text);
        self.notice_tone = NoticeTone::Urgent;
    }

    /// Put TEXT in the notice slot, dim: a board write is still running (cb-21g). Not cleared by
    /// a keystroke - see `clear_notice`.
    pub fn set_pending_notice(&mut self, text: String) {
        self.notice = Some(text);
        self.notice_tone = NoticeTone::Pending;
    }

    /// The ONE place the notice slot is cleared. A `Pending` notice survives, because the write
    /// it describes has not finished; every other tone goes.
    pub fn clear_notice(&mut self) {
        if self.notice_tone != NoticeTone::Pending {
            self.notice = None;
            self.notice_tone = NoticeTone::News;
        }
    }

    /// Every roster name, in fleet order, for `SessionHost::live_names` to ORDER its answer by.
    ///
    /// Empty until a fleet read has succeeded, and that is exactly why it may not be the whole of
    /// the answer: `live_names` names every live session and uses this only for the order, so a
    /// child hosted before the first successful read is still named and still refuses a quit. A
    /// caller that treated an empty roster as "nothing is live" would let `q` through and let
    /// `Session::Drop` kill the agents on the way out.
    pub fn roster_order(&self) -> Vec<String> {
        self.fleet
            .content
            .value()
            .map(|rows| rows.iter().map(|row| row.name.clone()).collect())
            .unwrap_or_default()
    }

    /// The selected fleet row, when a successful read has one under that name.
    pub fn selected_row(&self) -> Option<&FleetRow> {
        let name = self.selected.as_deref()?;
        self.fleet.content.value()?.iter().find(|row| row.name == name)
    }

    /// The schedule: a request for each pane at once, then one no sooner than that pane's own
    /// interval after it last *started* a read.
    ///
    /// It counts from the request, not from the answer, so a reader that takes four seconds does
    /// not turn a five-second cadence into nine. The two panes are timed separately: a work read
    /// that is due says nothing about the fleet, and a fleet read that is refused says nothing
    /// about the work. Recording the moment is `begin_*_refresh`'s job and not this function's,
    /// so a request this returns and the caller cannot start is asked for again on the next tick
    /// rather than silently postponed by a whole interval.
    pub fn on_tick(&mut self, now: Instant) -> AppAction {
        if let Some(copy) = self.copy.as_mut() {
            copy.advance(now);
        }
        let due = |last: Option<Instant>, interval: Duration| match last {
            None => true,
            Some(last) => now.duration_since(last) >= interval,
        };
        match (
            due(self.last_fleet_request, FLEET_REFRESH_INTERVAL),
            due(self.last_work_request, self.work_refresh_interval),
        ) {
            (true, true) => AppAction::RefreshAll,
            (true, false) => AppAction::RefreshFleet,
            (false, true) => AppAction::RefreshWork,
            (false, false) => AppAction::None,
        }
    }

    /// One mouse event. METRICS is the frame that was last drawn, for the same reason `on_key`
    /// takes a viewport: the wheel acts on the pane under the POINTER, not on the focused one, so
    /// one viewport number would not do.
    ///
    /// Returns `AppAction` for `on_key`'s reason and to deliver a completed copy payload without
    /// making the mouse path write to the terminal.
    pub fn on_mouse(
        &mut self,
        event: MouseEvent,
        metrics: Metrics,
        snapshot: Option<CopySnapshot>,
        now: DateTime<Utc>,
    ) -> AppAction {
        // An open give list is closed by a click, which is used up; a mere motion leaves it open.
        if self.give.is_some() {
            if !matches!(event.kind, MouseEventKind::Moved) {
                self.close_give();
            }
            return AppAction::None;
        }
        // A modal owns the screen: a prompt consumes every key by construction, and a stray click
        // must not act behind one or clear its gold text. The send-back comment is drawn under its
        // row and owns the keyboard, so nothing may move that row from under it (cb-zeih.6).
        if self.quit_refusal.is_some() || self.confirm.is_some() || self.review_editor.is_some() {
            return AppAction::None;
        }
        // The plan review page covers the screen: the wheel scrolls the plan (never the
        // amendment's cursor), and nothing reaches the work list beneath, whose selected row the
        // page returns to.
        if let Some(review) = self.plan_review.as_ref() {
            let code = match event.kind {
                _ if review.editor.is_some() => return AppAction::None,
                MouseEventKind::ScrollUp => KeyCode::Up,
                MouseEventKind::ScrollDown => KeyCode::Down,
                _ => return AppAction::None,
            };
            return self.on_plan_review_key(KeyEvent::from(code));
        }
        if self.copy_mode
            && event.kind == MouseEventKind::Down(MouseButton::Left)
            && event.modifiers.is_empty()
        {
            self.drag = None;
            self.last_divider_press = None;
            if let Some(snapshot) = snapshot {
                self.copy = CopySelection::new(snapshot, (event.column, event.row), Instant::now());
            }
            return AppAction::None;
        }
        if event.kind == MouseEventKind::Drag(MouseButton::Left) {
            if let Some(copy) = self.copy.as_mut().filter(|copy| copy.active) {
                copy.update_pointer((event.column, event.row));
                return AppAction::None;
            }
        }
        if event.kind == MouseEventKind::Up(MouseButton::Left) {
            if let Some(copy) = self.copy.as_mut().filter(|copy| copy.active) {
                copy.update_pointer((event.column, event.row));
                let text = copy.complete();
                self.copy_mode = false;
                return AppAction::Copy(text);
            }
        }
        // Dropped BEFORE `clear_notice`: `EnableMouseCapture` turns on any-event tracking, so a
        // pointer merely crossing the window would otherwise wipe the line the last keystroke put
        // up.
        match event.kind {
            MouseEventKind::Down(MouseButton::Left)
            | MouseEventKind::Drag(MouseButton::Left)
            | MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown => {}
            // A release ends the gesture and nothing else — and it does NOT clear the notice: the
            // agreed words say the line is cleared by the next KEYSTROKE, and letting go of a
            // divider is the moment the navigator reads the size they just set.
            MouseEventKind::Up(MouseButton::Left) => {
                self.drag = None;
                // `last_divider_press` is deliberately left alone: it is what the next press's
                // double-click test reads.
                return AppAction::None;
            }
            _ => return AppAction::None,
        }
        self.clear_notice();

        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                match mouse_target(event.column, event.row, self.layout) {
                    MouseTarget::Divider(divider, grab) => {
                        let double = self.last_divider_press.is_some_and(|(previous, at)| {
                            let since = (now - at).num_milliseconds();
                            // `>= 0` so a clock that went backwards is a fresh press rather than a
                            // double-click.
                            previous == divider && (0..=DOUBLE_CLICK_MS).contains(&since)
                        });
                        if double {
                            let (sizes, notice) =
                                reset_divider(divider, self.panes, self.layout.width);
                            self.panes = sizes;
                            self.set_notice(notice);
                            self.drag = None;
                            self.last_divider_press = None;
                        } else {
                            self.drag = Some(Drag { divider, grab });
                            self.last_divider_press = Some((divider, now));
                        }
                    }
                    MouseTarget::Pane(pane) => {
                        self.drag = None;
                        self.last_divider_press = None;
                        self.click_in_pane(pane, event.row, metrics, now);
                    }
                    MouseTarget::Nothing => {
                        self.drag = None;
                        self.last_divider_press = None;
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                // With no press behind it this is a text selection the terminal is no longer
                // making, not a resize.
                if let Some(drag) = self.drag {
                    let (sizes, outer) =
                        drag_action(drag, event.column, event.row, self.panes, self.layout);
                    self.panes = sizes;
                    self.set_notice(size_notice(drag.divider, outer));
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = event.kind == MouseEventKind::ScrollUp;
                self.wheel(up, event.column, event.row, metrics, now);
            }
            _ => {}
        }
        AppAction::None
    }

    /// A left click inside PANE's outer rect. Focus always; the row, if it landed on one.
    ///
    /// Unlike `Enter` under Fleet (cb-d31) this NEVER refuses: `Tab` into an empty Session pane
    /// has always worked, and a click on a pane is `Tab`-shaped rather than `Enter`-shaped.
    fn click_in_pane(&mut self, pane: PaneFocus, row: u16, metrics: Metrics, now: DateTime<Utc>) {
        // Through `set_focus` rather than by assigning `self.focus`, so arriving at Fleet drops a
        // pinned bead exactly as cb-lor says it must, whichever way the navigator arrived.
        self.set_focus(pane);
        let (outer, m, scroll) = match pane {
            PaneFocus::Fleet => (self.layout.fleet, metrics.fleet, self.fleet.scroll),
            PaneFocus::Work => (self.layout.work, metrics.work, self.work.scroll),
            // The Session pane's own rows carry nothing to select: focus, and nothing else.
            PaneFocus::Session => return,
        };
        // Each of these three returns having already set the focus: the top or bottom border, the
        // range cue row, and a pane whose reader has never answered are all "focus this pane and
        // change nothing else".
        let Some(inner_row) = row.checked_sub(outer.y + 1).map(usize::from) else { return };
        if inner_row >= m.viewport_lines {
            return;
        }
        // `render_bordered_pane`'s own `clamped_scroll`, written the same way: the renderer clamps
        // the offset it draws from and the loop clamps `App`'s stored one only AFTER the frame, so
        // for one frame the two differ and a click would land a row away from what was seen.
        let scroll = scroll.min(m.content_lines.saturating_sub(m.viewport_lines));
        let line = scroll + inner_row;

        match pane {
            PaneFocus::Fleet => {
                let body = fleet_body(&self.fleet.content);
                let Some(&FleetBodyLine::Row(index)) = body.get(line) else { return };
                let Some(rows) = self.fleet.content.value() else { return };
                let Some(clicked) = rows.get(index) else { return };
                // No `follow_selection`: the row is under the pointer, so it is on screen by
                // construction, and scrolling to it would move the table under the click.
                self.selected = Some(clicked.name.clone());
            }
            PaneFocus::Work => {
                let body = work_body(self, now);
                let Some(cursor) = body.get(line).and_then(|line| line.cursor()) else { return };
                // Assigned directly rather than through `place_work_cursor`, for
                // `follow_selection`'s reason: the row is already visible.
                self.work_cursor = Some(cursor);
            }
            PaneFocus::Session => {}
        }
    }

    /// One wheel notch over the pane under the POINTER. It never changes focus: whatever had the
    /// keyboard keeps it.
    fn wheel(
        &mut self,
        up: bool,
        column: u16,
        row: u16,
        metrics: Metrics,
        now: DateTime<Utc>,
    ) {
        let delta: isize = if up { -1 } else { 1 };
        match mouse_target(column, row, self.layout) {
            MouseTarget::Pane(PaneFocus::Fleet) => {
                self.move_selection(delta, metrics.fleet.viewport_lines.max(1));
            }
            MouseTarget::Pane(PaneFocus::Work) => {
                if !self.move_work_cursor(delta, metrics.work.viewport_lines.max(1), now) {
                    // NOT through `focused_scroll_mut`, which reads `self.focus`: the wheel acts
                    // on the pane under the POINTER, and that helper would scroll whichever pane
                    // happens to be focused.
                    self.work.scroll = if up {
                        self.work.scroll.saturating_sub(1)
                    } else {
                        self.work.scroll.saturating_add(1)
                    };
                }
            }
            MouseTarget::Pane(PaneFocus::Session)
                if self.pin.is_none() && matches!(self.session.view, SessionView::Live { .. }) =>
            {
                let lines = WHEEL_LINES as isize;
                self.session.nudge += if up { lines } else { -lines };
            }
            MouseTarget::Pane(PaneFocus::Session) => {
                // The loop clamps this after the next frame, exactly as it does for the arrows.
                self.session.scroll = if up {
                    self.session.scroll.saturating_sub(WHEEL_LINES)
                } else {
                    self.session.scroll.saturating_add(WHEEL_LINES)
                };
            }
            MouseTarget::Divider(_, _) | MouseTarget::Nothing => {}
        }
    }

    /// The whole keyboard contract this method owns: focus, scroll, refresh, quit.
    ///
    /// The lifecycle keys are NOT here. `main::route_key` takes `s`, `f` and `k` before this is
    /// reached, and the quit-refusal and kill-confirmation panes consume every key ahead of it, so
    /// by the time a key arrives here it is one of the movement, refresh and quit keys alone. They
    /// cannot travel through this method because `AppAction` is `Copy` and field-less and is
    /// compared with `==` in the loop, so no variant may carry an agent's name.
    ///
    /// `viewport_lines` is what PageUp/PageDown move the focused pane by: that pane's own body
    /// height the last frame actually showed, so a page is a page of what the navigator is
    /// looking at in the widget they are looking at. `App::focused_viewport` is the one place the
    /// at-least-one floor on that number is applied; this method never applies its own.
    /// NOW is threaded in rather than asked of the clock: `work_body` needs one for the `Paused`
    /// suffix, and a key case that called `Utc::now()` would race the wall clock in every test.
    pub fn on_key(
        &mut self,
        key: KeyEvent,
        viewport_lines: usize,
        now: DateTime<Utc>,
    ) -> AppAction {
        // A terminal that reports key releases (Windows, and any terminal with the kitty
        // protocol on) would otherwise scroll twice per keystroke.
        if key.kind == KeyEventKind::Release {
            return AppAction::None;
        }
        // A notice is transient by design: it survives exactly until the navigator touches the
        // keyboard, whatever they press.
        self.clear_notice();
        // Before the match: the plain arrow arms below gate on focus and not on modifiers, so a
        // `Shift-↑` reaching them would scroll a pane instead of moving a divider.
        if let Some(resize) = resize_key(key) {
            let outcome = resize_action(resize, self.panes, self.focus, self.layout);
            self.panes = outcome.sizes;
            if let Some(text) = outcome.notice {
                self.set_notice(text);
            }
            return AppAction::None;
        }
        match key.code {
            KeyCode::Char('c') if key.modifiers.is_empty() => {
                self.copy_mode = !self.copy_mode;
                self.set_notice(if self.copy_mode {
                    "Copy mode: drag to select".to_string()
                } else {
                    "Copy mode off".to_string()
                });
                AppAction::None
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.quit = true;
                AppAction::Quit
            }
            KeyCode::Char('q') | KeyCode::Esc => {
                self.quit = true;
                AppAction::Quit
            }
            KeyCode::Char('g') => AppAction::RefreshAll,
            // cb-zeih.1: Team decisions. `F4` from anywhere, a live session included, since
            // `is_view_key` holds it back from the agent; `D` only reaches here when no session
            // has the keyboard, so in a live session it stays the agent's.
            KeyCode::F(4) => {
                let from_session = self.session_has_keyboard();
                self.decisions.open(from_session);
                AppAction::RefreshDecisions
            }
            KeyCode::Char('D') if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
                self.decisions.open(false);
                AppAction::RefreshDecisions
            }
            // `Tab` walks the panes forward; `F1`-`F3` jump. `Shift-Tab` is not the view's
            // (cb-lmk) - it belongs to the hosted agent - so it falls through to nothing, in
            // either encoding. A boundary clamps within the focused pane; it never transfers
            // focus on its own.
            KeyCode::Tab if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.set_focus(self.focus.next());
                AppAction::None
            }
            // cb-5kk: three keys straight to the three panes, from any focus. Deliberately
            // `Tab`-shaped and not `Enter`-shaped: it moves focus and does nothing else, so it
            // does NOT refuse an empty Session pane the way `Enter` under Fleet does. `Tab` into
            // an empty Session pane has always worked, and these keys are that key with the
            // cycle skipped.
            //
            // cb-lor: `F1` does drop a bead pinned in the Session pane - not because it is
            // `Enter`-shaped, but because ARRIVING AT FLEET drops one, whichever key arrives.
            // That is `set_focus`'s rule and not this arm's, which is why `F2` and `F3` are
            // unaffected.
            //
            // No modifier gate, exactly as `Tab` and `BackTab` have none: a terminal that reports
            // `SHIFT` or `CTRL` alongside `F(1)` still means the Fleet pane.
            KeyCode::F(n) if PaneFocus::from_function_key(n).is_some() => {
                // A no-op when it names the focused pane: the assignment is the no-op, so there
                // is no branch and nothing to say.
                self.set_focus(PaneFocus::from_function_key(n).expect("guarded above"));
                AppAction::None
            }
            // Under Fleet these four move the SELECTION and let the pane follow it; under Work
            // and Session they move that pane's own offset, as they always have.
            KeyCode::Up if self.focus == PaneFocus::Fleet => {
                self.move_selection(-1, viewport_lines);
                AppAction::None
            }
            KeyCode::Down if self.focus == PaneFocus::Fleet => {
                self.move_selection(1, viewport_lines);
                AppAction::None
            }
            KeyCode::PageUp if self.focus == PaneFocus::Fleet => {
                self.move_selection(-(viewport_lines as isize), viewport_lines);
                AppAction::None
            }
            KeyCode::PageDown if self.focus == PaneFocus::Fleet => {
                self.move_selection(viewport_lines as isize, viewport_lines);
                AppAction::None
            }
            // Under Work these four move the CURSOR while there are findings to move over, and
            // that pane's own offset when there are none - which is the ordinary day, and the
            // whole reason `n`/`p` were not ported as keys of their own.
            KeyCode::Up if self.focus == PaneFocus::Work => {
                if !self.move_work_cursor(-1, viewport_lines, now) {
                    let scroll = self.focused_scroll_mut();
                    *scroll = scroll.saturating_sub(1);
                }
                AppAction::None
            }
            KeyCode::Down if self.focus == PaneFocus::Work => {
                if !self.move_work_cursor(1, viewport_lines, now) {
                    let scroll = self.focused_scroll_mut();
                    *scroll = scroll.saturating_add(1);
                }
                AppAction::None
            }
            KeyCode::PageUp if self.focus == PaneFocus::Work => {
                if !self.move_work_cursor(-(viewport_lines as isize), viewport_lines, now) {
                    let scroll = self.focused_scroll_mut();
                    *scroll = scroll.saturating_sub(viewport_lines);
                }
                AppAction::None
            }
            KeyCode::PageDown if self.focus == PaneFocus::Work => {
                if !self.move_work_cursor(viewport_lines as isize, viewport_lines, now) {
                    let scroll = self.focused_scroll_mut();
                    *scroll = scroll.saturating_add(viewport_lines);
                }
                AppAction::None
            }
            // `Enter` under Fleet is "Tab twice" in one key: it moves focus to the selected
            // agent's Session pane, and only when that pane is holding something. Refusing on an
            // empty pane is the navigator's own choice (cb-d31, round one) over always moving:
            // walking the roster with `Down` and pressing `Enter` on each row must not throw them
            // into an empty pane and make them `F1` back on every standby agent.
            KeyCode::Enter if self.focus == PaneFocus::Fleet => {
                if self.session_reachable() {
                    self.set_focus(PaneFocus::Session);
                    // The pane is the session's again: a bead pinned in it is dropped, and only
                    // when the move actually happened - a refusal keeps what was being read.
                    // Unreachable from the keyboard since cb-lor, because arriving at Fleet
                    // already dropped one; kept as the invariant it states.
                    self.drop_pin();
                } else if let Some(name) = self.selected.clone() {
                    // Gold: news, not a fault. `on_key` already cleared the slot above, so this
                    // is the one notice this keystroke leaves, and the next keystroke clears it.
                    self.set_notice(format!("{name} has no session"));
                }
                // Nothing selected: silent, exactly as `s`/`f`/`k` are with no row.
                AppAction::None
            }
            // `h`: pin the whole health report in the Session pane, or unpin it.
            //
            // Pins from ANY focus and moves focus to the Session pane, exactly as `Enter` on a
            // bead row does. Pressing `h` again unpins and leaves focus where it is, exactly as
            // `Enter` on the pinned bead does. It replaces a pinned bead, and a pinned bead
            // replaces it: `pin` holds one, by construction.
            //
            // It starts NO read - the report is whatever the five-minute reader last got - so
            // `h` can never fail and never blocks, and it still pins while the reader has never
            // answered, showing `Reading fleet health…`. `g` is what refreshes it.
            //
            // In `on_key` and not `main.rs`' `route_key`, unlike `x`, `s`/`f`/`k` and the
            // priority keys: those write to the board or to sessions, and this moves focus and
            // sets a field. `route_key` reaches it through its existing `app.on_key` tail, which
            // is already after the live-session branch, so a focused live session still receives
            // the byte.
            KeyCode::Char('h') if key.modifiers.is_empty() => {
                if self.health_pinned() {
                    self.drop_pin();
                } else {
                    self.pin = Some(SessionPin::Health);
                    self.set_focus(PaneFocus::Session);
                    // The report always opens at its top, whatever the pane was scrolled to.
                    self.session.scroll = 0;
                }
                AppAction::None
            }
            // `Enter` opens the section under a `+N more` row, and closes it again. The one way
            // past the eight-row cap, and the only reason a bead in the P4 backlog can be
            // reranked at all.
            KeyCode::Enter if self.focus == PaneFocus::Work => match self.work_cursor.clone() {
                Some(WorkCursor::More(section)) => {
                    if !self.expanded.remove(section) {
                        self.expanded.insert(section);
                    }
                    AppAction::None
                }
                Some(WorkCursor::Bead(id)) => {
                    match self.selected_bead(now).filter(|bead| bead.awaits_plan_review()) {
                        Some(bead) => {
                            self.plan_review =
                                Some(crate::plan_review::PlanReview::open(&bead.id, &bead.title));
                            AppAction::ReadPlan
                        }
                        None => self.toggle_bead_detail(&id, now),
                    }
                }
                // A finding, or nothing: does nothing and says nothing (the navigator's choice).
                _ => AppAction::None,
            },
            KeyCode::Up => {
                let scroll = self.focused_scroll_mut();
                *scroll = scroll.saturating_sub(1);
                AppAction::None
            }
            KeyCode::Down => {
                let scroll = self.focused_scroll_mut();
                *scroll = scroll.saturating_add(1);
                AppAction::None
            }
            KeyCode::PageUp => {
                let scroll = self.focused_scroll_mut();
                *scroll = scroll.saturating_sub(viewport_lines);
                AppAction::None
            }
            KeyCode::PageDown => {
                let scroll = self.focused_scroll_mut();
                *scroll = scroll.saturating_add(viewport_lines);
                AppAction::None
            }
            _ => AppAction::None,
        }
    }

    /// Move the selection by DELTA rows, saturating at both ends of the current fleet, and
    /// scroll the Fleet pane by the least that keeps the new row visible. With no rows, or no
    /// selection, it does nothing at all.
    fn move_selection(&mut self, delta: isize, viewport_lines: usize) {
        let Some(current) = self.selected_index() else { return };
        let Some(rows) = self.fleet.content.value() else { return };
        if rows.is_empty() {
            return;
        }
        let last = rows.len() - 1;
        let target = (current as isize)
            .saturating_add(delta)
            .clamp(0, last as isize) as usize;
        self.selected = Some(rows[target].name.clone());
        let body = fleet_body(&self.fleet.content);
        if let Some(line) = body_line_of_row(&body, target) {
            self.follow_selection(line, viewport_lines);
        }
    }

    /// Bring DOCUMENT_LINE into the Fleet pane's viewport, by the two rules below: the least
    /// movement that reveals it, except for the snap-to-top that follows.
    ///
    /// DOCUMENT_LINE is where the row sits in what `ui::fleet_document` produced, which is NOT
    /// the row index: the document opens with a heading line, and a row whose state file failed
    /// to parse contributes a second line of its own. `fleet_body` is the one place that shape
    /// lives.
    ///
    /// Two rules, and the second is the exception:
    ///
    /// - **Least movement.** A line already visible moves nothing; a line outside the viewport is
    ///   brought just inside it, from whichever side it left.
    /// - **A row inside the document's first viewport snaps to the top** (`document_line <
    ///   viewport`). That is deliberately MORE movement than least: it can fire on a row that is
    ///   already visible, and it does, so that walking back up to the top of the table brings the
    ///   column heading - and, under a stale pane, the retained error and its blank line - back
    ///   into view rather than leaving the table headless. It is bounded by the viewport rather
    ///   than unconditional because snapping to 0 on a pane with ONE visible line would scroll
    ///   the selection off it, which is exactly what the 40x12 floor gives Fleet in the stacked
    ///   layout.
    ///
    /// DOCUMENT_LINE comes from `body_line_of_row` over `fleet_body`, which is the one place the
    /// body's shape is known.
    fn follow_selection(&mut self, document_line: usize, viewport_lines: usize) {
        let viewport = viewport_lines.max(1);
        if document_line < viewport {
            self.fleet.scroll = 0;
        } else if document_line < self.fleet.scroll {
            self.fleet.scroll = document_line;
        } else if document_line >= self.fleet.scroll + viewport {
            self.fleet.scroll = document_line + 1 - viewport;
        }
    }

    /// A mutable handle on whichever pane's scroll offset the keyboard currently moves. Every
    /// pane's `scroll` is a `usize`, so this returns the same type whichever is focused and
    /// `on_key` never needs to know which one it moved.
    ///
    /// The `Fleet` arm is unreachable and required: the four guarded arms above intercept every
    /// key that would reach here under Fleet focus, because Fleet's arrows move the SELECTION.
    /// It stays for exhaustiveness, and returning that pane's own offset is the only answer that
    /// could not surprise a future caller.
    fn focused_scroll_mut(&mut self) -> &mut usize {
        match self.focus {
            PaneFocus::Fleet => &mut self.fleet.scroll,
            PaneFocus::Work => &mut self.work.scroll,
            PaneFocus::Session => &mut self.session.scroll,
        }
    }

    /// The focused pane's own viewport height, floored at one page. The single owner of that
    /// floor: callers pass this straight to `on_key` and never apply their own `.max(1)`.
    pub fn focused_viewport(&self, metrics: Metrics) -> usize {
        match self.focus {
            PaneFocus::Fleet => metrics.fleet.viewport_lines.max(1),
            PaneFocus::Work => metrics.work.viewport_lines.max(1),
            PaneFocus::Session => metrics.session.viewport_lines.max(1),
        }
    }

    /// Record what `ui::layout_facts` said this frame's layout came to. One call per loop
    /// iteration, beside `note_metrics`.
    pub fn note_layout(&mut self, facts: LayoutFacts) {
        self.layout = facts;
    }

    /// Remember the geometry of the frame just drawn, so a refresh that moves the selected row
    /// can scroll the Fleet pane to it without a keystroke.
    pub fn note_metrics(&mut self, metrics: Metrics) {
        self.fleet_viewport = metrics.fleet.viewport_lines;
    }

    /// Move focus to PANE, from wherever it is now.
    ///
    /// Arriving at Fleet drops a bead pinned in the Session pane (cb-lor), so that pane goes back
    /// to drawing the selected agent - its live session, one starting, its retained pass, its
    /// refused launch, or its ordinary empty body. Every other arrival leaves a pinned bead
    /// alone. The ONE place focus changes, so `Tab` and `F1` cannot answer this
    /// differently.
    pub fn set_focus(&mut self, pane: PaneFocus) {
        self.focus = pane;
        if pane == PaneFocus::Fleet {
            self.drop_pin();
        }
    }

    /// Unpin whatever the Session pane is drawing, and return that pane to its top.
    ///
    /// The one place `pin` is cleared. The scroll reset is what keeps a retained transcript or a
    /// refused launch from being drawn at the offset the bead was left at: `set_session_view`
    /// zeroes the offset only for a `Live` view, so nothing else would.
    pub fn drop_pin(&mut self) {
        self.pin = None;
        self.session.scroll = 0;
    }

    /// The pinned bead, or `None` when nothing — or the health report — is pinned.
    pub fn bead_detail(&self) -> Option<&BeadDetail> {
        match &self.pin {
            Some(SessionPin::Bead(detail)) => Some(detail),
            _ => None,
        }
    }

    /// Is the Session pane drawing the whole health report?
    pub fn health_pinned(&self) -> bool {
        matches!(self.pin, Some(SessionPin::Health))
    }

    /// Does the focused Session pane currently hold the keyboard?
    ///
    /// True only when the Session pane is focused AND its view is `Live`: an ended or absent
    /// session leaves the arrows, `g` and `q` exactly as they are, which is what makes a retained
    /// pass scrollable at all.
    pub fn session_has_keyboard(&self) -> bool {
        // A pinned bead is what the pane is drawing, so the child is invisible: forwarding keys
        // to it would have the navigator typing into an agent they cannot see, and would replace
        // the header with `<Name> has the keyboard`.
        self.pin.is_none()
            && !self.decisions.open
            && self.focus == PaneFocus::Session
            && matches!(self.session.view, SessionView::Live { .. })
    }

    /// Is there a session for `Enter` under Fleet focus to go to?
    ///
    /// True when an agent is selected AND the Session pane is holding something: a live child,
    /// one starting, a retained pass, or a refused launch. False only for `SessionView::None`.
    /// Supervision is not part of the question: a view that has lost the lease still holds the
    /// retained transcripts of the sessions it hosted, so the same rule serves both, which is the
    /// navigator's own choice. The one place this question is answered: the key below and the
    /// header's own hint both read it, so the clause and the key can never disagree. Matching
    /// `None` and negating - rather than listing the four positive variants - is deliberate: a
    /// fifth `SessionView` added later is content by default, which is the safe direction for a
    /// key that only moves focus.
    pub fn session_reachable(&self) -> bool {
        self.selected.is_some() && !matches!(self.session.view, SessionView::None)
    }

    /// Install the view `SessionHost::sync` materialised for this frame.
    ///
    /// A `Live` view is never scrolled - the child redraws itself into the pane, and there is
    /// nothing above the top row to reach - so this forces the offset to 0 while a session is
    /// live and leaves it alone otherwise.
    pub fn set_session_view(&mut self, view: SessionView) {
        self.clear_completed_copy_from(PaneFocus::Session);
        // ...and never while a bead is pinned, or the bead would be unscrollable for exactly as
        // long as the selected agent has a live child.
        if self.pin.is_none() && matches!(view, SessionView::Live { .. }) {
            self.session.scroll = 0;
        }
        self.session.view = view;
    }

    /// Claim the fleet's one in-flight slot: true when this request may go to the worker, false
    /// when one is already running and this one is dropped.
    ///
    /// AT is when the request is being made, and it is recorded only when the slot was free -
    /// a rejected duplicate neither postpones nor accelerates the next scheduled read.
    pub fn begin_refresh(&mut self, at: Instant) -> bool {
        if self.fleet.begin() {
            self.last_fleet_request = Some(at);
            true
        } else {
            false
        }
    }

    /// The work pane's cadence in place of `WORK_REFRESH_INTERVAL`: the project's
    /// `work_refresh_seconds`, read once at startup (`readers::read_work_refresh`).
    pub fn set_work_refresh_interval(&mut self, interval: Duration) {
        self.work_refresh_interval = interval;
    }

    /// The work pane's counterpart of `begin_refresh`, on its own slot and its own clock.
    ///
    /// `now` is the wall-clock moment the board was ASKED, held pending until the read answers.
    /// The triage guard needs that and not `Pane::read_at`, which is when the answer arrived -
    /// later, so an arrival-based age is smaller and passes the guard in cases the rule refuses
    /// (`cerebro--beads-read-at`'s own reason, `emacs/cerebro.el:5520-5527`). It reaches
    /// `work_requested_at` in `finish_work_refresh`, and only on success.
    pub fn begin_work_refresh(&mut self, at: Instant, now: DateTime<Utc>) -> bool {
        if self.work.begin() {
            self.last_work_request = Some(at);
            self.work_request_pending = Some(now);
            // Which overlay entries had settled when this read was ASKED for. Only those may be
            // dropped when it answers: a read already in flight saw nothing of them.
            self.work_settled_at_request = self
                .pending_priority
                .iter()
                .filter(|(_, entry)| entry.settled)
                .map(|(id, entry)| (id.clone(), entry.to))
                .collect();
            self.work_given_at_request = self.given.keys().cloned().collect();
            true
        } else {
            false
        }
    }

    /// Whether the sweeps are due at NOW. Kept off `on_tick`'s `AppAction` for `gh_due`'s
    /// reason: the enum is what the navigator's two panes need, and the sweeps have their own
    /// ten-minute clock that no keystroke schedules.
    pub fn sweep_due(&self, now: Instant) -> bool {
        match self.last_sweep_request {
            None => true,
            Some(last) => now.duration_since(last) >= SWEEP_REFRESH_INTERVAL,
        }
    }

    /// Claim the sweeps' in-flight slot and stamp the request. Its own slot, deliberately: a
    /// two-minute sweep chain behind a five-second fleet read is the one thing independent panes
    /// must not do.
    pub fn begin_sweep_refresh(&mut self, at: Instant) -> bool {
        if self.sweeps.begin() {
            self.last_sweep_request = Some(at);
            true
        } else {
            false
        }
    }

    /// The sweeps pane's content transition; see `Pane::finish` for the whole rule. It touches
    /// that pane and nothing else, and it reconciles the cursor against what came back.
    pub fn finish_sweep_refresh(&mut self, result: Result<Vec<Judged>, ReadError>, at: DateTime<Utc>) {
        let previous_index = self.work_cursor_index(at);
        let succeeded = result.is_ok();
        self.sweeps.finish(result, at);
        if succeeded {
            self.clear_completed_copy_from(PaneFocus::Work);
            self.reconcile_work_cursor(previous_index, at);
        }
    }

    /// The review on screen for bead ID, from the last successful board read.
    pub fn review_by_id(&self, id: &str) -> Option<review::Review> {
        let buckets = self.work.content.value()?;
        buckets.reviews.iter().find(|b| b.id == id).and_then(review::review_of)
    }

    /// The review row the Work cursor stands on.
    pub fn selected_review(&self) -> Option<review::Review> {
        match self.work_cursor.as_ref()? {
            WorkCursor::Bead(id) => self.review_by_id(id),
            _ => None,
        }
    }

    fn reviews_stale(&self) -> bool {
        matches!(self.work.content, PaneContent::Stale { .. })
    }

    /// Whether the decision ID at HEAD is still the one on screen to make.
    fn still_decidable(&self, id: &str, head: &str) -> bool {
        self.review_by_id(id).is_some_and(|r| r.head == head && r.decidable())
    }

    /// A board read that moved the bead on from the head being decided on - a new push, a merge,
    /// a send-back from elsewhere - closes the question and the editor, saving nothing; the comment
    /// is kept for the next `r`. Not while a send is in flight: its own answer says what happened.
    fn settle_review_decision(&mut self) {
        let mut changed = None;
        if let Some(Prompt::Approve { id, head, .. }) = &self.confirm {
            if !self.still_decidable(id, head) {
                changed = Some(id.clone());
                self.confirm = None;
            }
        }
        if let Some(editor) = self.review_editor.as_ref().filter(|e| !e.saving) {
            if !self.still_decidable(&editor.id, &editor.head) {
                let editor = self.review_editor.take().expect("checked above");
                self.review_drafts.insert(editor.id.clone(), editor.text);
                changed = Some(editor.id);
            }
        }
        if let Some(id) = changed {
            self.set_error_notice(review::changed_while(&id));
        }
    }

    /// `o`, `v` or `r` with the Work cursor on a review row (cb-zeih.6), or `None` for any other
    /// key or row, which the caller then routes as before.
    pub fn on_review_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        if key.kind == KeyEventKind::Release
            || key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return None;
        }
        let KeyCode::Char(c @ ('o' | 'v' | 'r')) = key.code else { return None };
        let review = self.selected_review()?;
        self.review_note = None;
        if review.state == review::ReviewState::Epic {
            if c == 'o' {
                return Some(AppAction::OpenEvidence { id: review.id, page: EvidencePage::Epic });
            }
            self.set_notice(review::EPIC_DECIDED_THERE.to_string());
            return Some(AppAction::None);
        }
        if c == 'o' {
            if !review.evidence_ready {
                self.review_note = Some((review.id, review::NOT_READY.to_string()));
                return Some(AppAction::None);
            }
            let since = review.since().map(str::to_string);
            let page = EvidencePage::Bead { head: review.head, since };
            return Some(AppAction::OpenEvidence { id: review.id, page });
        }
        if !review.decidable() {
            self.set_notice(review::NO_DECISION.to_string());
            return Some(AppAction::None);
        }
        if self.reviews_stale() {
            self.set_error_notice(review::STALE.to_string());
            return Some(AppAction::None);
        }
        if c == 'v' {
            if !review.evidence_ready {
                self.review_note = Some((review.id, review::NOT_READY.to_string()));
                return Some(AppAction::None);
            }
            let text = review::approve_prompt(&review.id, &review.head);
            self.confirm = Some(Prompt::Approve { id: review.id, head: review.head, text });
            return Some(AppAction::None);
        }
        let draft = self.review_drafts.remove(&review.id).unwrap_or_default();
        self.review_editor = Some(review::CommentEditor::new(&review.id, &review.head, draft));
        Some(AppAction::None)
    }

    /// A key while the comment editor is open, which takes every key; `None` when it is closed.
    pub fn on_editor_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        let editor = self.review_editor.as_mut()?;
        Some(match editor.on_key(key) {
            review::EditorAction::None => AppAction::None,
            review::EditorAction::Cancel => {
                let editor = self.review_editor.take().expect("open above");
                self.review_drafts.remove(&editor.id);
                AppAction::None
            }
            review::EditorAction::Send(comment) => {
                let (id, head) = (editor.id.clone(), editor.head.clone());
                if self.reviews_stale() {
                    let editor = self.review_editor.as_mut().expect("open above");
                    editor.saving = false;
                    editor.message = Some(review::STALE.to_string());
                    AppAction::None
                } else {
                    let decision = review::ReviewDecision::SendBack { comment };
                    AppAction::Write(WriteRequest::Review { id, head, decision })
                }
            }
        })
    }

    /// `y` to `Approve <id> at <short>?`: the approval of exactly that head, unless the bead has
    /// moved on since the question was asked, which saves nothing.
    pub fn confirm_approval(&mut self, id: String, head: String) -> AppAction {
        if !self.still_decidable(&id, &head) {
            self.set_error_notice(review::changed_while(&id));
            return AppAction::RefreshWork;
        }
        if self.reviews_stale() {
            self.set_error_notice(review::STALE.to_string());
            return AppAction::None;
        }
        AppAction::Write(WriteRequest::Review { id, head, decision: review::ReviewDecision::Approve })
    }

    /// What a decision came to, for the editor and the row. The header line is `finish_write`'s.
    fn finish_review(
        &mut self,
        id: String,
        decision: review::ReviewDecision,
        outcome: review::ReviewOutcome,
    ) -> AppAction {
        let editor_is_this = self.review_editor.as_ref().is_some_and(|e| e.id == id);
        match outcome {
            review::ReviewOutcome::Saved { .. } => {
                if matches!(decision, review::ReviewDecision::SendBack { .. }) && editor_is_this {
                    self.review_editor = None;
                    self.review_drafts.remove(&id);
                }
                AppAction::RefreshWork
            }
            review::ReviewOutcome::Changed { text } => {
                if editor_is_this {
                    let editor = self.review_editor.take().expect("checked above");
                    self.review_drafts.insert(id, editor.text);
                }
                self.set_error_notice(text);
                AppAction::RefreshWork
            }
            review::ReviewOutcome::NotReady { text } => {
                if let Some(editor) = self.review_editor.as_mut().filter(|_| editor_is_this) {
                    editor.saving = false;
                }
                self.review_note = Some((id, text));
                AppAction::RefreshWork
            }
            review::ReviewOutcome::Failed { text } => {
                if let Some(editor) = self.review_editor.as_mut().filter(|_| editor_is_this) {
                    editor.saving = false;
                    editor.message = Some(text);
                }
                AppAction::None
            }
        }
    }

    /// The evidence page did not open: say so under its row, and never that it did.
    pub fn evidence_failed(&mut self, id: String) {
        self.review_note = Some((id, review::OPEN_FAILED.to_string()));
    }

    /// Whether History is due at NOW. Its own clock, for `sweep_due`'s reason: a five-minute
    /// reader that no keystroke schedules has no business on the five-second tick.
    pub fn history_due(&self, now: Instant) -> bool {
        match self.last_history_request {
            None => true,
            Some(last) => now.duration_since(last) >= HISTORY_REFRESH_INTERVAL,
        }
    }

    /// Claim History's in-flight slot and stamp the request. Its own slot, deliberately.
    pub fn begin_history_refresh(&mut self, at: Instant) -> bool {
        if self.history.begin() {
            self.last_history_request = Some(at);
            true
        } else {
            false
        }
    }

    /// History's content transition; see `Pane::finish` for the whole rule. It touches that pane
    /// and nothing else.
    pub fn finish_history_refresh(
        &mut self,
        result: Result<Vec<HistoryRow>, ReadError>,
        at: DateTime<Utc>,
    ) {
        let previous_index = self.work_cursor_index(at);
        let succeeded = result.is_ok();
        self.history.finish(result, at);
        if succeeded {
            self.clear_completed_copy_from(PaneFocus::Work);
            self.reconcile_work_cursor(previous_index, at);
        }
    }

    /// Whether the Team decisions queue is due at NOW, on its own clock.
    pub fn decisions_due(&self, now: Instant) -> bool {
        self.last_decisions_request
            .map_or(true, |last| now.duration_since(last) >= DECISIONS_REFRESH_INTERVAL)
    }

    /// Claim the Team decisions queue's in-flight slot and stamp the request.
    pub fn begin_decisions_refresh(&mut self, at: Instant) -> bool {
        if self.rule_queue.begin() {
            self.last_decisions_request = Some(at);
            true
        } else {
            false
        }
    }

    /// The Team decisions queue's content transition; see `Pane::finish`.
    pub fn finish_decisions_refresh(
        &mut self,
        result: Result<crate::team_decisions::RuleQueue, ReadError>,
        at: DateTime<Utc>,
    ) {
        self.rule_queue.finish(result, at);
    }

    /// A key while Team decisions is open: the screen has the keyboard, whatever the focus.
    pub fn on_decisions_key(&mut self, key: KeyEvent) -> AppAction {
        use crate::team_decisions::ViewAction;
        if key.kind == KeyEventKind::Release {
            return AppAction::None;
        }
        self.clear_notice();
        match self.decisions.on_key(key, &self.rule_queue.content) {
            ViewAction::None | ViewAction::Close => AppAction::None,
            ViewAction::Refresh => AppAction::RefreshDecisions,
            ViewAction::Record { fingerprint, verdict } => {
                AppAction::RecordDecision { fingerprint, verdict }
            }
        }
    }

    /// Whether the ship sweep is due at NOW: only in a view that supervises, since the sweep
    /// merges and writes the board, and never while one is still running.
    pub fn ship_due(&self, now: Instant) -> bool {
        self.supervision.may_supervise()
            && !self.ship_in_flight
            && self.last_ship_request.map_or(true, |last| now.duration_since(last) >= SHIP_INTERVAL)
    }

    /// Claim the ship sweep's slot and stamp the request.
    pub fn begin_ship(&mut self, at: Instant) {
        self.ship_in_flight = true;
        self.last_ship_request = Some(at);
    }

    /// The sweep answered, however it went.
    pub fn finish_ship(&mut self) {
        self.ship_in_flight = false;
    }

    /// Whether the health report is due at NOW. Its own clock, for `history_due`'s reason.
    pub fn health_due(&self, now: Instant) -> bool {
        match self.last_health_request {
            None => true,
            Some(last) => now.duration_since(last) >= HEALTH_REFRESH_INTERVAL,
        }
    }

    /// Claim the health pane's in-flight slot and stamp the request. Its own slot, deliberately.
    pub fn begin_health_refresh(&mut self, at: Instant) -> bool {
        if self.health.begin() {
            self.last_health_request = Some(at);
            true
        } else {
            false
        }
    }

    /// The health pane's content transition; see `Pane::finish` for the whole rule. It touches
    /// that pane and nothing else, and it reconciles the Work cursor against what came back —
    /// the Health section sits above every selectable row, so its arrival moves them all.
    pub fn finish_health_refresh(
        &mut self,
        result: Result<FleetHealth, ReadError>,
        at: DateTime<Utc>,
    ) {
        let previous_index = self.work_cursor_index(at);
        let succeeded = result.is_ok();
        self.health.finish(result, at);
        if succeeded {
            self.clear_completed_copy_from(PaneFocus::Work);
            self.reconcile_work_cursor(previous_index, at);
        }
    }

    /// The findings the Work pane is currently showing, `Fresh` and `Stale` alike; empty
    /// otherwise. One accessor, so the cursor and the renderer cannot disagree.
    pub fn health_findings(&self) -> Vec<HealthFinding> {
        self.health.content.value().map(model::health_findings).unwrap_or_default()
    }

    /// The History rows the Work pane is currently showing, `Fresh` and `Stale` alike; empty
    /// otherwise.
    pub fn history_rows(&self) -> &[HistoryRow] {
        self.history.content.value().map(Vec::as_slice).unwrap_or(&[])
    }

    /// The findings the Work pane is currently showing, `Fresh` and `Stale` alike; empty
    /// otherwise. One accessor, so the cursor, the renderer and `x` cannot disagree about what is
    /// on screen.
    pub fn work_findings(&self) -> &[Judged] {
        self.sweeps.content.value().map(Vec::as_slice).unwrap_or(&[])
    }

    /// The document's selectable rows, in order: findings, bead rows and `+N more` rows.
    fn work_cursor_targets(&self, now: DateTime<Utc>) -> Vec<WorkCursor> {
        work_body(self, now)
            .iter()
            .filter_map(WorkBodyLine::cursor)
            .collect()
    }

    /// Where the cursor is among the document's selectable rows, if it is still one of them.
    pub fn work_cursor_index(&self, now: DateTime<Utc>) -> Option<usize> {
        let cursor = self.work_cursor.as_ref()?;
        self.work_cursor_targets(now).iter().position(|target| target == cursor)
    }

    /// The finding under the cursor, if the cursor is on one. What `x` acts on.
    pub fn selected_finding(&self) -> Option<&Judged> {
        let WorkCursor::Finding(key) = self.work_cursor.as_ref()? else {
            return None;
        };
        self.work_findings().iter().find(|judged| judged.finding.key() == *key)
    }

    /// The bead under the cursor, if the cursor is on one. What the priority keys act on.
    pub fn selected_bead(&self, now: DateTime<Utc>) -> Option<&Bead> {
        let WorkCursor::Bead(id) = self.work_cursor.as_ref()? else {
            return None;
        };
        work_body(self, now).into_iter().find_map(|line| match line {
            WorkBodyLine::Bead { bead, .. } if bead.id == *id => Some(bead),
            _ => None,
        })
    }

    /// `Enter` on a bead row. Pins it and moves focus to the Session pane, replaces a different
    /// pinned bead, or unpins THIS one and leaves focus on Work.
    ///
    /// Returns `AppAction::ReadBead` in the first two cases, which is what asks the loop to spawn
    /// the read; `AppAction::None` when it unpinned, and when the id is not in the current
    /// buckets at all (which the cursor rule makes unreachable from the keyboard, and which must
    /// still not panic).
    fn toggle_bead_detail(&mut self, id: &str, now: DateTime<Utc>) -> AppAction {
        if self.bead_detail().is_some_and(|detail| detail.bead.id == id) {
            self.drop_pin();
            return AppAction::None;
        }
        // `selected_bead` is the one place "find the cursor's bead in the document" is answered;
        // the id always comes from the cursor, so this is the same question. The clone ends the
        // immutable borrow before the mutation below.
        let Some(bead) = self.selected_bead(now).cloned() else {
            return AppAction::None;
        };
        self.pin = Some(SessionPin::Bead(BeadDetail { bead, body: DetailBody::Reading }));
        self.set_focus(PaneFocus::Session);
        // A bead always opens at its top, whatever the pane was scrolled to before.
        self.session.scroll = 0;
        AppAction::ReadBead
    }

    /// A key while the plan review page is open (cb-zeih.7). Every key is the page's.
    pub fn on_plan_review_key(&mut self, key: KeyEvent) -> AppAction {
        let Some(review) = self.plan_review.as_mut() else {
            return AppAction::None;
        };
        match review.on_key(key) {
            crate::plan_review::PlanAction::None => AppAction::None,
            crate::plan_review::PlanAction::Close => {
                self.close_plan_review();
                AppAction::None
            }
            crate::plan_review::PlanAction::Read => AppAction::ReadPlan,
            crate::plan_review::PlanAction::Decide { amended } => {
                let shown = review.shown().unwrap_or_default().to_string();
                AppAction::Write(WriteRequest::Plan { id: review.id.clone(), shown, amended })
            }
        }
    }

    /// Leave the page. The work cursor never moved, so the row that opened it is still selected
    /// wherever the board has since put it, and the Work pane has the focus it had.
    fn close_plan_review(&mut self) {
        self.plan_review = None;
        self.plan_reading = false;
        self.plan_read_at = None;
    }

    /// The bead whose plan to read now, or `None` with no page open or a read already in flight.
    pub fn begin_plan_read(&mut self, now: Instant) -> Option<String> {
        if self.plan_reading {
            return None;
        }
        let id = self.plan_review.as_ref()?.id.clone();
        self.plan_reading = true;
        self.plan_read_at = Some(now);
        Some(id)
    }

    /// Whether the open plan is due its re-read, which is how a change made elsewhere is noticed.
    pub fn plan_recheck_due(&self, now: Instant) -> bool {
        self.plan_review.as_ref().is_some_and(crate::plan_review::PlanReview::wants_recheck)
            && !self.plan_reading
            && self.plan_read_at.is_none_or(|at| {
                now.duration_since(at) >= crate::plan_review::RECHECK_INTERVAL
            })
    }

    /// A read of bead ID's plan. A page still loading takes it as the plan; a page showing one
    /// takes it as a re-read. A read for a page since closed or moved on is dropped.
    pub fn finish_plan_read(&mut self, id: &str, result: Result<BeadDetailFields, ReadError>) {
        let Some(review) = self.plan_review.as_mut().filter(|review| review.id == id) else {
            return;
        };
        self.plan_reading = false;
        let result = result.map(|fields| fields.design).map_err(|error| error.to_string());
        if review.body == crate::plan_review::PlanBody::Loading {
            review.on_read(result);
        } else {
            review.on_recheck(result);
        }
    }

    /// Land a finished `bd show`, or drop it.
    ///
    /// Does nothing at all when nothing is pinned or a different bead is - a read that answers
    /// after the navigator unpinned must not put a body back on screen.
    pub fn finish_bead_read(&mut self, id: &str, result: Result<BeadDetailFields, ReadError>) {
        let Some(SessionPin::Bead(detail)) = self.pin.as_mut() else {
            return;
        };
        if detail.bead.id != id {
            return;
        }
        detail.body = match result {
            Ok(fields) => DetailBody::Ready(fields),
            Err(error) => DetailBody::Failed(error.to_string()),
        };
    }

    /// Ask for the pinned bead again, from the top: what `g` does when one is pinned.
    pub fn restart_bead_read(&mut self) -> Option<String> {
        let Some(SessionPin::Bead(detail)) = self.pin.as_mut() else {
            return None;
        };
        detail.body = DetailBody::Reading;
        Some(detail.bead.id.clone())
    }

    /// Put the cursor back on something after a refresh that changed the document.
    ///
    /// A cursor whose row is gone takes the selectable row at its old index, clamped, and `None`
    /// when there is nothing selectable at all - and the FIRST row when there was no cursor and
    /// there now is one, which is what gives the navigator a grey row on the first frame with no
    /// separate code path.
    ///
    /// Unlike the fleet's selection it sets NO notice: a roster shrinking under the navigator is
    /// news, whereas this cursor is where they last happened to be. What guards them from acting
    /// on the wrong thing is the confirmation, which always names the command.
    fn reconcile_work_cursor(&mut self, previous_index: Option<usize>, now: DateTime<Utc>) {
        let targets = self.work_cursor_targets(now);
        if targets.is_empty() {
            self.work_cursor = None;
            return;
        }
        if self.work_cursor_index(now).is_some() {
            return;
        }
        let index = previous_index.unwrap_or(0).min(targets.len() - 1);
        self.work_cursor = Some(targets[index].clone());
    }

    /// Move the cursor by DELTA rows, saturating at both ends, and scroll the Work pane by the
    /// least that keeps the new line visible.
    ///
    /// Returns whether the cursor actually moved. FALSE means there was nothing selectable, or it
    /// was already at that end - and in both cases `on_key` scrolls the pane instead, which is
    /// what keeps the lines BELOW the last selectable row reachable at all: History and the stale
    /// footer carry no cursor by the navigator's own choice, so a cursor clamped at the last bead
    /// row would otherwise put the whole History section under a floor the pane could never
    /// scroll past.
    fn move_work_cursor(&mut self, delta: isize, viewport_lines: usize, now: DateTime<Utc>) -> bool {
        let targets = self.work_cursor_targets(now);
        if targets.is_empty() {
            return false;
        }
        // No cursor, or one naming a row that has gone - a section collapsed under it, a finding
        // acted on: seat it on the first row rather than treating it as index 0, which would make
        // an `Up` on a stale cursor look like a cursor already at the top and leave it stale for
        // ever.
        let Some(current) = self.work_cursor_index(now) else {
            self.place_work_cursor(targets[0].clone(), viewport_lines, now);
            return true;
        };
        let last = targets.len() - 1;
        let target = (current as isize).saturating_add(delta).clamp(0, last as isize) as usize;
        if target == current {
            return false;
        }
        self.place_work_cursor(targets[target].clone(), viewport_lines, now);
        true
    }

    /// Put the cursor on CURSOR and scroll the Work pane by the least that keeps its line visible,
    /// in both directions: a move onto a row already on screen leaves the pane exactly where it
    /// was, and one onto a row near the top of the document does not snap the pane to the top.
    fn place_work_cursor(
        &mut self,
        cursor: WorkCursor,
        viewport_lines: usize,
        now: DateTime<Utc>,
    ) {
        self.work_cursor = Some(cursor.clone());
        let line = work_line_of_cursor(&work_body(self, now), &cursor);
        if let Some(line) = line {
            self.scroll_work_to_line(line, viewport_lines);
        }
    }

    /// Scroll the Work pane by the least that keeps LINE visible.
    fn scroll_work_to_line(&mut self, line: usize, viewport_lines: usize) {
        let viewport = viewport_lines.max(1);
        if line < self.work.scroll {
            self.work.scroll = line;
        } else if line >= self.work.scroll + viewport {
            self.work.scroll = line + 1 - viewport;
        }
    }

    /// Beads this view is starting: `given` overlaid by `handed`, which wins on a shared name.
    pub fn starting_beads(&self) -> BTreeMap<String, String> {
        let mut out = self.given.clone();
        out.extend(self.handed.iter().map(|(k, v)| (k.clone(), v.clone())));
        out
    }

    /// Every bead a start may not be made with: `triggers::spoken_for` plus every given bead.
    pub fn spoken_for(&self) -> BTreeSet<String> {
        let mut spoken =
            crate::triggers::spoken_for(self.fleet_rows(), &self.handed, &self.releasing);
        spoken.extend(self.given.values().cloned());
        spoken
    }

    /// Drop a given entry once its start is seen: handed, giving back, or a row only an agent
    /// writes.
    pub fn prune_given(&mut self) {
        if self.given.is_empty() {
            return;
        }
        let reported: BTreeSet<String> = self
            .fleet_rows()
            .iter()
            .filter(|row| {
                matches!(
                    row.state,
                    RowState::Working
                        | RowState::Asking
                        | RowState::Waiting
                        | RowState::Idle
                        | RowState::Unknown(_)
                )
            })
            .map(|row| row.name.clone())
            .collect();
        let before = self.given.len();
        let handed = &self.handed;
        let releasing = &self.releasing;
        self.given.retain(|name, _| {
            !handed.contains_key(name) && !releasing.contains_key(name) && !reported.contains(name)
        });
        if self.given.len() != before {
            self.reapply_standby();
        }
    }

    /// The bead under the Work cursor, owned, when the cursor is on a bead.
    fn give_bead_under_cursor(&self, id: &str, now: DateTime<Utc>) -> Option<Bead> {
        work_body(self, now).into_iter().find_map(|line| match line {
            WorkBodyLine::Bead { bead, .. } if bead.id == id => Some(bead.clone()),
            _ => None,
        })
    }

    /// The document line of the open list's cursor row.
    fn give_cursor_line(&self, now: DateTime<Utc>) -> Option<usize> {
        let picker = self.give.as_ref()?;
        work_body(self, now).iter().position(|line| {
            matches!(line, WorkBodyLine::GiveRow { candidate, .. } if candidate.name == picker.cursor)
        })
    }

    fn keep_give_cursor_on_screen(&mut self, viewport_lines: usize, now: DateTime<Utc>) {
        if let Some(line) = self.give_cursor_line(now) {
            self.scroll_work_to_line(line, viewport_lines);
        }
    }

    /// `a` under Work focus: opens the list beneath the bead, or sets the gold refusal notice.
    pub fn open_give(&mut self, viewport_lines: usize, now: DateTime<Utc>) {
        let bead = match &self.work_cursor {
            Some(WorkCursor::Bead(_)) => self.selected_bead(now).cloned(),
            _ => None,
        };
        match crate::give::open(bead.as_ref(), self.fleet_rows(), &self.starting_beads(), &self.releasing) {
            crate::give::Opening::Open { cursor } => {
                let bead = bead.expect("an open list has a bead");
                self.give = Some(GivePicker { bead: bead.id, cursor });
                self.keep_give_cursor_on_screen(viewport_lines, now);
            }
            crate::give::Opening::Refuse(text) => self.set_notice(text),
        }
    }

    /// ↑/↓ inside the list.
    pub fn step_give(&mut self, delta: isize, viewport_lines: usize, now: DateTime<Utc>) {
        let Some(picker) = self.give.clone() else { return };
        let Some(bead) = self.give_bead_under_cursor(&picker.bead, now) else { return };
        let candidates = crate::give::candidates(
            &bead,
            self.fleet_rows(),
            &self.starting_beads(),
            &self.releasing,
        );
        let cursor = crate::give::step(&candidates, &picker.cursor, delta);
        self.give = Some(GivePicker { bead: picker.bead, cursor });
        self.keep_give_cursor_on_screen(viewport_lines, now);
    }

    /// Enter inside the list: the write after `begin_write`, or `None` after a refusal or a
    /// revalidation.
    pub fn choose_give(
        &mut self,
        bd: &std::path::Path,
        viewport_lines: usize,
        now: DateTime<Utc>,
    ) -> AppAction {
        let Some(picker) = self.give.clone() else { return AppAction::None };
        let bead = self.give_bead_under_cursor(&picker.bead, now);
        match crate::give::choose(
            &picker.bead,
            &picker.cursor,
            bead.as_ref(),
            self.fleet_rows(),
            &self.starting_beads(),
            &self.releasing,
        ) {
            crate::give::Choice::Give { name, bead } => {
                self.give = None;
                let request = WriteRequest::Give { name, bead };
                self.begin_write(&request, bd);
                AppAction::Write(request)
            }
            crate::give::Choice::Refuse(text) => {
                self.give = None;
                self.set_notice(text);
                AppAction::None
            }
            crate::give::Choice::Revalidate => {
                self.revalidate_give(viewport_lines, now);
                AppAction::None
            }
        }
    }

    /// Close with nothing written and nothing said. A `Pending` line survives.
    pub fn close_give(&mut self) {
        self.give = None;
        self.clear_notice();
    }

    /// Move the list cursor after anything changed, or close with its notice.
    pub fn revalidate_give(&mut self, viewport_lines: usize, now: DateTime<Utc>) {
        let Some(picker) = self.give.clone() else { return };
        let bead = self.give_bead_under_cursor(&picker.bead, now);
        match crate::give::revalidate(
            &picker.bead,
            &picker.cursor,
            bead.as_ref(),
            self.fleet_rows(),
            &self.starting_beads(),
            &self.releasing,
        ) {
            crate::give::Revalidated::Keep { cursor } => {
                if cursor != picker.cursor {
                    self.give = Some(GivePicker { bead: picker.bead, cursor });
                    self.keep_give_cursor_on_screen(viewport_lines, now);
                }
            }
            crate::give::Revalidated::Close { notice } => {
                self.give = None;
                if let Some(text) = notice {
                    self.set_notice(text);
                }
            }
        }
    }

    /// Whether a `gh` read is due at NOW. Kept off `on_tick`'s `AppAction` deliberately: that
    /// enum is a closed vocabulary of what the navigator's two panes need, and a third
    /// refreshable thing nobody draws would take it from five variants to eight.
    pub fn gh_due(&self, now: Instant) -> bool {
        match self.last_gh_request {
            None => true,
            Some(last) => now.duration_since(last) >= GH_REFRESH_INTERVAL,
        }
    }

    /// Claim the `gh` pane's in-flight slot and stamp the request. The twin of
    /// `begin_work_refresh`, on its own slot and its own clock.
    pub fn begin_gh_refresh(&mut self, at: Instant) -> bool {
        if self.gh.begin() {
            self.last_gh_request = Some(at);
            true
        } else {
            false
        }
    }

    /// The `gh` pane's content transition. It touches that pane and nothing else.
    pub fn finish_gh_refresh(&mut self, result: Result<GhSnapshot, ReadError>, at: DateTime<Utc>) {
        self.gh.finish(result, at);
    }

    /// The pane's content as a trigger reads it. See `triggers::GhAnswer` for the mapping, and
    /// why `Stale` - a value, and a newer failure - is `Failed` rather than `Answered`.
    pub fn gh_answer(&self) -> GhAnswer {
        match &self.gh.content {
            PaneContent::Loading => GhAnswer::Unanswered,
            PaneContent::Fresh { value, .. } => GhAnswer::Answered(value.clone()),
            PaneContent::Stale { .. } | PaneContent::Unavailable { .. } => GhAnswer::Failed,
        }
    }

    /// The selected agent's index in the current fleet rows, if there is one and it is still
    /// there. Re-derived every time rather than stored: only the name is state.
    pub fn selected_index(&self) -> Option<usize> {
        let name = self.selected.as_deref()?;
        let rows = self.fleet.content.value()?;
        rows.iter().position(|row| row.name == name)
    }

    /// Reconcile the selection against the rows a successful fleet read has just installed.
    ///
    /// PREVIOUS_INDEX is the index the selection had BEFORE this read, which is why it is a
    /// parameter: by the time this runs, the old rows are gone.
    ///
    /// Called from the `Ok` arm of `finish_refresh` alone. A failed refresh must never move or
    /// clear the selection - a five-second `ps` hiccup is not a roster change.
    fn reconcile_selection(&mut self, previous_index: Option<usize>) {
        // Read the rows in place rather than taking a copy: this runs every five seconds, and
        // the pane already owns them.
        let (first, still_there, replacement) = {
            let Some(rows) = self.fleet.content.value() else { return };
            let selected = self.selected.as_deref();
            (
                rows.first().map(|row| row.name.clone()),
                selected.is_some_and(|name| rows.iter().any(|row| row.name == name)),
                rows.get(previous_index.unwrap_or(0).min(rows.len().saturating_sub(1)))
                    .map(|row| row.name.clone()),
            )
        };
        let Some(lost) = self.selected.clone() else {
            // No selection yet: the first successful read selects the first row, silently.
            self.selected = first;
            return;
        };
        if still_there {
            return;
        }
        match replacement {
            Some(new) => {
                self.set_notice(format!("{lost} is no longer on the roster. Selected {new}."));
                self.selected = Some(new);
            }
            None => {
                self.selected = None;
                self.set_notice(format!("{lost} is no longer on the roster."));
            }
        }
    }

    /// The fleet pane's content transition; see `Pane::finish` for the whole rule.
    ///
    /// A successful read also reconciles the selection against the rows it brought back. A
    /// failure does not: a five-second `ps` hiccup must never silently reselect an agent.
    pub fn finish_refresh(&mut self, result: Result<Vec<FleetRow>, ReadError>, at: DateTime<Utc>) {
        let previous_index = self.selected_index();
        let succeeded = result.is_ok();
        // Applied on the way past, on success only, so the rows the pane holds are the rows any
        // reader inspects and a new caller cannot forget the transformation.
        let parked = self.parked_names();
        // Hold first, then standby: a held row is `Waiting`, which `apply_standby` leaves alone,
        // where the reverse order would restate a row before deciding whether to keep it at all.
        // The previous rows are the ones the pane still holds - read before `finish` replaces
        // them (cb-m0c).
        let closing = self.closing.clone();
        let starting = self.starting_beads();
        let previous = self.fleet_rows().to_vec();
        let result = result.map(|rows| {
            model::apply_standby(
                model::apply_starting(
                    model::hold_closing_rows(rows, &previous, &closing),
                    &starting,
                ),
                &self.armed,
                &parked,
            )
        });
        self.fleet.finish(result, at);
        if succeeded {
            self.clear_completed_copy_from(PaneFocus::Fleet);
            self.prune_given();
            self.reconcile_selection(previous_index);
            // A refresh can move the selected row's document line with nothing pressed: the stale
            // prefix appearing or going, and a reconciled selection landing on another row. Both
            // used to self-correct only on the next arrow press, which left the selection below
            // the fold in the meantime (cb-kcs.2.1's review, round 4).
            self.follow_current_selection();
        }
    }

    /// Scroll the Fleet pane to wherever the selection now sits, using the last drawn frame's
    /// viewport. Does nothing without rows or a selection.
    fn follow_current_selection(&mut self) {
        // Before the first frame there is no viewport to follow into, and guessing one would
        // scroll the heading off a pane nobody has drawn yet.
        if self.fleet_viewport == 0 {
            return;
        }
        let Some(index) = self.selected_index() else { return };
        // `fleet_body` already carries the stale prefix and every diagnostic line, so this asks
        // it rather than re-deriving an offset that would then have two owners (cb-0ps).
        let body = fleet_body(&self.fleet.content);
        let Some(line) = body_line_of_row(&body, index) else { return };
        self.follow_selection(line, self.fleet_viewport);
    }

    /// When the board was last ASKED, for the read whose value the pane still holds, or `None`
    /// before one has answered.
    pub fn work_requested_at(&self) -> Option<DateTime<Utc>> {
        self.work_requested_at
    }

    /// Record a write about to be sent: the dim line, the request counter, and - for a priority
    /// write - the overlay entry and the optimistic undo entry.
    ///
    /// Called from `route_key` immediately before it returns `AppAction::Write`, so `App` still
    /// starts no process: it says what is wanted and `dispatch` does it.
    /// May a give-back be asked for NAME now? No entry, or one whose write failed at least
    /// `RELEASE_RETRY_SECONDS` ago (cb-10d.1).
    pub fn may_release(&self, name: &str, now: DateTime<Utc>) -> bool {
        match self.releasing.get(name) {
            None => true,
            Some(entry) => entry
                .failed_at
                .is_some_and(|at| (now - at).num_seconds() >= RELEASE_RETRY_SECONDS),
        }
    }

    /// Record a give-back for NAME and queue its write for the loop to dispatch.
    pub fn queue_release(&mut self, name: &str, bead: &str, cause: crate::lifecycle::GiveBack) {
        self.releasing.insert(
            name.to_string(),
            model::Releasing { bead: bead.to_string(), failed_at: None, cause },
        );
        self.outbox.push(WriteRequest::Release {
            name: name.to_string(),
            bead: bead.to_string(),
            cause,
        });
    }

    /// The writes the loop decided on since it last asked.
    pub fn take_outbox(&mut self) -> Vec<WriteRequest> {
        std::mem::take(&mut self.outbox)
    }

    /// May BEAD's tree be handed to `release-bead --worktree` now? No entry, or one that failed
    /// at least `TIDY_RETRY_SECONDS` ago (cb-10d.3).
    pub fn may_tidy(&self, bead: &str, now: DateTime<Utc>) -> bool {
        match self.tidying.get(bead) {
            None => true,
            Some(None) => false,
            Some(Some(at)) => (now - *at).num_seconds() >= TIDY_RETRY_SECONDS,
        }
    }

    /// Record a tidy of NAME's tree for BEAD and queue it for the loop.
    pub fn queue_tidy(&mut self, name: &str, bead: &str) {
        self.tidying.insert(bead.to_string(), None);
        self.tidy_outbox.push(TidyRequest { name: name.to_string(), bead: bead.to_string() });
    }

    /// The tidies the loop decided on since it last asked.
    pub fn take_tidy_outbox(&mut self) -> Vec<TidyRequest> {
        std::mem::take(&mut self.tidy_outbox)
    }

    /// Settles a tidy. Never touches the notice: nothing about a tree is drawn (agreed).
    pub fn finish_tidy(&mut self, answer: &TidyAnswer, now: DateTime<Utc>) {
        match answer.outcome {
            crate::lifecycle::TidyOutcome::Failed { .. } | crate::lifecycle::TidyOutcome::Retry => {
                self.tidying.insert(answer.bead.clone(), Some(now));
            }
            _ => {
                self.tidying.remove(&answer.bead);
            }
        }
    }

    /// Say TEXT in red under KEY unless it was said under KEY less than ten minutes ago. Silent on
    /// a view that may not supervise: it releases nothing, so it has nothing to report (cb-10d.4).
    pub fn complain(&mut self, key: &str, text: String, now: DateTime<Utc>) {
        if !self.supervision.may_supervise() {
            return;
        }
        if self
            .complaints
            .get(key)
            .is_some_and(|at| (now - *at).num_seconds() < COMPLAINT_INTERVAL_SECONDS)
        {
            return;
        }
        self.complaints.insert(key.to_string(), now);
        self.set_error_notice(text);
    }

    /// A release or tidy under KEY succeeded: forget it, so a later failure is said at once. The
    /// line itself goes as any notice does - nothing is cleared here (no success line, agreed).
    pub fn settle_complaint(&mut self, key: &str) {
        self.complaints.remove(key);
    }

    /// NAME's give-back failed AT: its bead stays spoken for, and it is retried after a minute.
    pub fn note_release_failed(&mut self, name: &str, at: DateTime<Utc>) {
        if let Some(entry) = self.releasing.get_mut(name) {
            entry.failed_at = Some(at);
        }
    }

    pub fn begin_write(&mut self, request: &WriteRequest, bd: &std::path::Path) {
        self.writes_requested += 1;
        // A give-back has no provisional line: the agreed experience has none (cb-10d.1).
        if !matches!(request, WriteRequest::Release { .. } | WriteRequest::Plan { .. }) {
            self.set_pending_notice(request.pending_text(bd));
        }
        if let WriteRequest::Priority { id, from, to, undo } = request {
            // A newer write on the same bead replaces the entry outright: newest wins on screen.
            self.pending_priority
                .insert(id.clone(), PendingPriority { to: *to, settled: false });
            if !undo {
                // OPTIMISTIC: `u` pressed half a second after a digit must undo that digit, and
                // an entry that does not exist yet is a lost undo.
                self.last_priority_change = Some((id.clone(), *from));
            }
            // The buckets ALREADY on screen, not only the next read's: the row must change on
            // this frame, and the next keystroke computes its nudge from what the row says - two
            // quick `-`s on a P2 bead would otherwise both read P2 and both write P1.
            if let Some(buckets) = self.work.content.value_mut() {
                apply_pending_priority(&self.pending_priority, buckets);
            }
        }
    }

    /// Give up on every write still in flight, because the worker that would have answered them
    /// is gone.
    ///
    /// A write whose REQUEST was refused is answered by `WriteAnswer::undeliverable`; this is the
    /// other half - a request that was accepted and whose answer will never come. Without it one
    /// dead thread breaks three of this bead's rules at once and permanently: the counters never
    /// meet, so no later write takes the header; the dim line can never be cleared, because
    /// `clear_notice` refuses that tone; and every unsettled overlay entry outlives the session.
    ///
    /// A settled entry is kept: its write DID happen, and the board read that saw it is what
    /// drops it, exactly as ever.
    pub fn abandon_outstanding_writes(&mut self) {
        if self.writes_answered >= self.writes_requested {
            return;
        }
        self.writes_answered = self.writes_requested;
        self.pending_priority.retain(|_, entry| entry.settled);
        // Nothing was written, so there is nothing to undo.
        self.last_priority_change = None;
        self.set_error_notice(UNDELIVERABLE.to_string());
    }

    /// A write's answer: the header sentence, the overlay's settle-or-remove, and the undo entry.
    /// Returns what the caller must refresh.
    pub fn finish_write(&mut self, answer: WriteAnswer) -> AppAction {
        self.writes_answered += 1;
        let newest = self.writes_answered == self.writes_requested;
        // A failure always takes the header; a success takes it only when it is the newest write,
        // so an older write's sentence cannot replace the dim line of one still running.
        // A give-back that found its bead elsewhere has nothing to say (cb-10d.1), and neither
        // has one whose sentence is empty - a planning session that ended holding its bead
        // (cb-10d.2.2).
        // A take-back of a gone producer's claim says nothing either way, and a refused one is
        // said by the loop through `App::complain`, which has the clock this has not (cb-10d.4).
        let silent = matches!(
            &answer,
            WriteAnswer::Release {
                outcome: crate::lifecycle::ReleaseOutcome::Elsewhere
                    | crate::lifecycle::ReleaseOutcome::Closed
                    | crate::lifecycle::ReleaseOutcome::Kept { .. }
                    | crate::lifecycle::ReleaseOutcome::Retry
                    | crate::lifecycle::ReleaseOutcome::Running
                    | crate::lifecycle::ReleaseOutcome::Failed { .. },
                ..
            }
        ) || matches!(
            &answer,
            WriteAnswer::Release {
                outcome: crate::lifecycle::ReleaseOutcome::Returned { text }, ..
            } if text.is_empty()
        ) || matches!(
            &answer,
            WriteAnswer::Review {
                outcome: review::ReviewOutcome::Changed { .. } | review::ReviewOutcome::NotReady { .. },
                ..
            }
        ) || answer.text().is_empty() && matches!(&answer, WriteAnswer::Plan { .. });
        if answer.failed() && !matches!(answer, WriteAnswer::Release { .. }) {
            self.set_error_notice(answer.text().to_string());
        } else if newest && !silent {
            self.set_notice(answer.text().to_string());
        }
        match answer {
            WriteAnswer::Priority { id, from, to, undo, outcome } => {
                let failed = matches!(outcome, crate::lifecycle::PriorityOutcome::Failed { .. });
                // Only if the entry is still THIS write's: a newer one has replaced it otherwise,
                // and this answer is stale.
                if let Some(entry) = self.pending_priority.get(&id) {
                    if entry.to == to {
                        if failed {
                            self.pending_priority.remove(&id);
                        } else {
                            self.pending_priority
                                .insert(id.clone(), PendingPriority { to, settled: true });
                        }
                    }
                }
                if failed && !undo {
                    // The write never happened, so there is nothing to undo.
                    if self.last_priority_change.as_ref() == Some(&(id.clone(), from)) {
                        self.last_priority_change = None;
                    }
                } else if !failed && undo {
                    // `u` is one step back, spent by an undo that actually wrote.
                    if self.last_priority_change.as_ref().is_some_and(|(entry, _)| entry == &id) {
                        self.last_priority_change = None;
                    }
                }
                if failed { AppAction::None } else { AppAction::RefreshWork }
            }
            WriteAnswer::Finding { outcome } => {
                if matches!(outcome, crate::lifecycle::FindingOutcome::Failed { .. }) {
                    AppAction::None
                } else {
                    AppAction::RefreshSweeps
                }
            }
            WriteAnswer::Release { name, bead, outcome, .. } => {
                let action = match outcome {
                    crate::lifecycle::ReleaseOutcome::Returned { .. } => {
                        self.releasing.remove(&name);
                        self.returned.push((name, bead));
                        AppAction::RefreshWork
                    }
                    crate::lifecycle::ReleaseOutcome::Closed => {
                        self.releasing.remove(&name);
                        AppAction::RefreshWork
                    }
                    crate::lifecycle::ReleaseOutcome::Kept { .. } => {
                        self.releasing.remove(&name);
                        self.kept.insert((name, bead));
                        AppAction::None
                    }
                    crate::lifecycle::ReleaseOutcome::Elsewhere => {
                        self.releasing.remove(&name);
                        AppAction::None
                    }
                    // The entry stays, so its bead is still spoken for; the loop stamps
                    // `failed_at`.
                    crate::lifecycle::ReleaseOutcome::Retry
                    | crate::lifecycle::ReleaseOutcome::Running
                    | crate::lifecycle::ReleaseOutcome::Failed { .. } => AppAction::None,
                };
                self.prune_given();
                action
            }
            WriteAnswer::Review { id, decision, outcome, .. } => self.finish_review(id, decision, outcome),
            WriteAnswer::Plan { id, outcome } => {
                let page = self.plan_review.as_mut().filter(|review| review.id == id);
                let close = page.is_some_and(|review| review.on_decided(&outcome));
                if close {
                    self.close_plan_review();
                }
                match outcome {
                    crate::plan_review::PlanOutcome::Approved
                    | crate::plan_review::PlanOutcome::Amended => AppAction::RefreshWork,
                    _ => AppAction::None,
                }
            }
            WriteAnswer::Give { name, bead, outcome } => match outcome {
                crate::lifecycle::GiveOutcome::Failed { .. } => AppAction::None,
                crate::lifecycle::GiveOutcome::Ran { .. } => {
                    self.given.insert(name, bead);
                    self.reapply_standby();
                    AppAction::RefreshAll
                }
                crate::lifecycle::GiveOutcome::Pushed { text } => {
                    // Red although the write happened: the agreed record colours it red, the one
                    // place a give differs from the priority keys' gold `Pushed`.
                    self.set_error_notice(text);
                    self.given.insert(name, bead);
                    self.reapply_standby();
                    AppAction::RefreshAll
                }
            },
        }
    }

    /// The work pane's content transition. It touches the work pane and nothing else: a `bd` that
    /// cannot answer must not make the fleet rows beside it look stale.
    ///
    /// The overlay is settled and applied HERE, before the buckets reach the pane, so the whole
    /// document is consistent - see `apply_pending_priority`.
    pub fn finish_work_refresh(
        &mut self,
        mut result: Result<WorkBuckets, ReadError>,
        at: DateTime<Utc>,
    ) {
        let settled = std::mem::take(&mut self.work_settled_at_request);
        let given_then = std::mem::take(&mut self.work_given_at_request);
        if let Ok(buckets) = &result {
            // A give the board no longer shows - failed elsewhere, given back by the supervising
            // window, unassigned by hand - stops being drawn `starting` here (cb-10d.5).
            let mut dropped = false;
            for name in given_then {
                let Some(bead) = self.given.get(&name) else { continue };
                if !bucket_beads(buckets)
                    .any(|b| b.id == *bead && b.assignee.as_deref() == Some(name.as_str()))
                {
                    self.given.remove(&name);
                    dropped = true;
                }
            }
            if dropped {
                self.reapply_standby();
            }
        }
        if let Ok(buckets) = &mut result {
            for (id, to) in settled {
                if self.pending_priority.get(&id) == Some(&PendingPriority { to, settled: true }) {
                    self.pending_priority.remove(&id);
                }
            }
            apply_pending_priority(&self.pending_priority, buckets);
        }
        // The request time is promoted WITH the value and never ahead of it: a failed read leaves
        // `work_requested_at` pointing at the request that produced the buckets still held, so
        // the triage guard can never measure old ids against a young age.
        if result.is_ok() {
            self.work_requested_at = self.work_request_pending;
        }
        self.work_request_pending = None;
        let previous_index = self.work_cursor_index(at);
        let succeeded = result.is_ok();
        self.work.finish(result, at);
        // Every refresh that changes the document reconciles the cursor, not the sweeps alone:
        // the beads are replaced every thirty seconds and the cursor now walks them.
        if succeeded {
            self.clear_completed_copy_from(PaneFocus::Work);
            self.reconcile_work_cursor(previous_index, at);
            self.settle_review_decision();
        }
    }

}

/// One background thread per pane, running that pane's reader.
///
/// The UI thread may never block: a `ps` or a `bd` that takes five seconds to fail would
/// otherwise freeze the screen, keys and all, for exactly as long as the thing that went wrong.
/// So every read happens here, and the UI thread only ever asks (`request`) and looks (`poll`).
///
/// One thread and one request at a time per pane, deliberately: `App::begin_refresh` and
/// `App::begin_work_refresh` already guarantee a single in-flight read each, so a pool would only
/// add ways for two `ps` runs to overlap. Two workers rather than one shared thread, equally
/// deliberately: a thirty-second `bd` behind a five-second `ps` would make each wait for the
/// other, which is the one thing independent panes must not do.
pub struct Worker<T, Req = ()> {
    requests: Sender<Req>,
    results: Receiver<Result<T, ReadError>>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// Set the first time `poll` sees the result channel disconnected - the thread is gone, so
    /// nothing outstanding will ever be answered. `poll` alone cannot say so: it answers `None`
    /// for "nothing yet" and for "never", which are the same shape and not the same news.
    dead: std::cell::Cell<bool>,
}

/// The fleet's worker: `read_fleet` on its own thread.
pub type FleetWorker = Worker<Vec<FleetRow>>;
/// The bead panel's worker: `read_work` on its own thread.
/// Its request is the planning roles whose candidates to list (cb-10d.2.2).
pub type WorkWorker = Worker<WorkBuckets, BTreeSet<String>>;
impl<T: Send + 'static, Req: Send + 'static> Worker<T, Req> {
    /// `FnMut`, not `Fn`: the `gh` reader keeps the login it has learnt between requests, and the
    /// loop below calls it from one thread only. A `RefCell` in the closure instead would be
    /// interior mutability bought to preserve a bound nothing needed.
    fn spawn_reader(
        mut reader: impl FnMut(Req) -> Result<T, ReadError> + Send + 'static,
    ) -> Self {
        let (request_tx, request_rx) = mpsc::channel::<Req>();
        let (result_tx, result_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            // The loop ends when the sender is dropped, which is what `Drop` below does: the
            // thread cannot outlive the screen it reads for.
            while let Ok(request) = request_rx.recv() {
                if result_tx.send(reader(request)).is_err() {
                    break;
                }
            }
        });
        Self {
            requests: request_tx,
            results: result_rx,
            handle: Some(handle),
            dead: std::cell::Cell::new(false),
        }
    }

    /// Ask for one read, carrying the request the reader needs. False only when the worker
    /// thread is gone, which the caller shows as a failed refresh rather than treating as a
    /// reason to exit.
    pub fn request_with(&self, request: Req) -> bool {
        self.requests.send(request).is_ok()
    }

    /// A worker whose thread is already gone: every `request_with` is refused.
    ///
    /// The one shape a caller cannot build by hand - the channels are private - and the only way
    /// a case can exercise the undeliverable path without racing a real thread's death.
    pub fn stopped() -> Self {
        let (requests, _) = mpsc::channel();
        let (_, results) = mpsc::channel();
        Self { requests, results, handle: None, dead: std::cell::Cell::new(true) }
    }

    /// The finished read, if one is waiting. Never blocks.
    pub fn poll(&self) -> Option<Result<T, ReadError>> {
        match self.results.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.dead.set(true);
                None
            }
        }
    }

    /// True once `poll` has found the thread gone. A caller with work outstanding reads this to
    /// tell "no answer yet" from "no answer ever" - `poll` answers `None` for both.
    pub fn is_dead(&self) -> bool {
        self.dead.get()
    }
}

impl<T: Send + 'static> Worker<T, ()> {
    /// Ask for one read. The six readers that need no argument keep this call unchanged.
    pub fn request(&self) -> bool {
        self.requests.send(()).is_ok()
    }
}

impl Worker<Vec<FleetRow>> {
    pub fn spawn(paths: ReaderPaths, programs: Programs, commands: Commands) -> Self {
        Self::spawn_reader(move |()| read_fleet(&paths, &programs, commands.as_ref()))
    }
}

impl Worker<WorkBuckets, BTreeSet<String>> {
    pub fn spawn(paths: ReaderPaths, programs: Programs, commands: Commands) -> Self {
        Self::spawn_reader(move |roles: BTreeSet<String>| {
            read_work(&paths, &programs, commands.as_ref(), &roles)
        })
    }
}

/// The sweeps' worker: `read_sweeps` on its own thread.
///
/// A fifth thread rather than a call on the UI thread, for the reason the others exist: it is six
/// subprocesses, three of which fetch from origin, and a slow network would otherwise freeze the
/// screen - keys and all - for as long as the thing that went wrong.
pub type SweepWorker = Worker<Vec<Judged>>;

impl Worker<Vec<Judged>> {
    pub fn spawn(paths: ReaderPaths, programs: Programs, commands: Commands) -> Self {
        Self::spawn_reader(move |()| read_sweeps(&paths, &programs, commands.as_ref()))
    }
}

/// The ship sweep's worker (cb-tbrh): `readers::read_ship` on its own thread, since it merges
/// pull requests over the network and must hold up neither the screen nor the navigator's keys.
pub type ShipWorker = Worker<Vec<ShipAct>>;

impl Worker<Vec<ShipAct>> {
    pub fn spawn(paths: ReaderPaths, commands: Commands) -> Self {
        Self::spawn_reader(move |()| read_ship(&paths, commands.as_ref()))
    }
}

/// History's worker: `read_history` on its own thread.
///
/// A sixth thread rather than a call on the UI thread, for the reason the others exist: it is a
/// `jq` walk over a log that grows without limit, and a slow one would otherwise freeze the
/// screen - keys and all - for as long as it took.
pub type HistoryWorker = Worker<Vec<HistoryRow>>;

impl Worker<Vec<HistoryRow>> {
    pub fn spawn(paths: ReaderPaths, commands: Commands) -> Self {
        Self::spawn_reader(move |()| read_history(&paths, commands.as_ref()))
    }
}

/// Team decisions' worker: `read_rule_queue` on its own thread (cb-zeih.1), so a slow disk never
/// freezes the screen.
pub type DecisionsWorker = Worker<crate::team_decisions::RuleQueue>;

impl Worker<crate::team_decisions::RuleQueue> {
    pub fn spawn(paths: ReaderPaths) -> Self {
        Self::spawn_reader(move |()| crate::readers::read_rule_queue(&paths))
    }
}

/// Health's worker: `read_health` on its own thread (cb-xhu.4.2).
///
/// Its own thread rather than a call on the UI thread, for the reason the others exist: it is a
/// `jq` walk over logs that grow without limit, and a slow one would otherwise freeze the screen
/// - keys and all - for as long as it took.
pub type HealthWorker = Worker<FleetHealth>;

impl Worker<FleetHealth> {
    pub fn spawn(paths: ReaderPaths, commands: Commands) -> Self {
        Self::spawn_reader(move |()| read_health(&paths, commands.as_ref()))
    }
}

/// The GitHub reader's worker: `read_gh` on its own thread (`readers::read_gh`).
///
/// A fourth thread rather than a call on the UI thread, for the reason the other three exist: it
/// is three network calls, and a rate-limited `gh` would otherwise freeze the screen - keys and
/// all - for as long as the thing that went wrong.
pub type GhWorker = Worker<GhSnapshot>;

impl Worker<GhSnapshot> {
    /// The learnt login lives in the closure, so it survives between requests and is asked for
    /// only until it answers - which is why the reader bound is `FnMut`.
    pub fn spawn(paths: ReaderPaths, programs: Programs, commands: Commands) -> Self {
        let mut me: Option<String> = None;
        Self::spawn_reader(move |()| read_gh(&paths, &programs, &mut me, commands.as_ref()))
    }
}

/// The pinned bead's worker: `read_bead_detail` on its own thread, for the reason the other six
/// exist - a `bd` that will not answer must not freeze the screen, keys and all.
///
/// It answers with the id BESIDE the answer, which is what lets a late answer be dropped rather
/// than landed on whatever bead is pinned by then - and the FAILURE carries it too. `request_with`
/// sends into an unbounded channel, so `Enter` on A and then on B before A answers queues two
/// reads: an error without an id would say `bd show cb-B failed` about a bead still being read.
/// The inner `Result` is that answer; the outer one only ever succeeds.
pub type DetailWorker = Worker<(String, Result<BeadDetailFields, ReadError>), String>;

impl Worker<(String, Result<BeadDetailFields, ReadError>), String> {
    pub fn spawn(paths: ReaderPaths, programs: Programs, commands: Commands) -> Self {
        Self::spawn_reader(move |id: String| {
            let answer = read_bead_detail(&paths, &programs, commands.as_ref(), &id);
            Ok((id, answer))
        })
    }
}

/// A board write, decided on the UI thread and run on the write worker's.
///
/// It carries what `lifecycle::set_priority` and `lifecycle::run_finding` need and nothing more:
/// the decision (`lifecycle::priority_action`) is still made on the UI thread, so a keystroke that
/// writes nothing - `AlreadyThere`, `Nothing` - never reaches the worker at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteRequest {
    /// `bd update <id> --priority <to>`, then `bd dolt push`.
    Priority { id: String, from: Option<u8>, to: u8, undo: bool },
    /// A sweep finding's own command, then `bd dolt push`.
    Finding { finding: Finding },
    /// `scripts/release-bead NAME BEAD` - giving back a bead the view handed (cb-10d.1).
    Release { name: String, bead: String, cause: crate::lifecycle::GiveBack },
    /// `scripts/assign-bead --given NAME BEAD` - the navigator's `a` key (cb-10d.5).
    Give { name: String, bead: String },
    /// `scripts/impl-review` - the navigator's decision on ID at HEAD (cb-zeih.6).
    Review { id: String, head: String, decision: review::ReviewDecision },
    /// `scripts/plan-review approve ID` - the plan review page's decision (cb-zeih.7).
    Plan { id: String, shown: String, amended: Option<String> },
}

/// How long a failed give-back waits before it is asked for again.
pub const RELEASE_RETRY_SECONDS: i64 = 60;

/// How long a red release or tidy line stays quiet before the same one is said again (cb-10d.4).
///
/// The clock is never reset by a retry that also fails: saying the line once a minute would be the
/// header shouting over everything else, and saying it once only would let a fault that never
/// clears go unseen after the first frame. A second, DIFFERENT fault inside ten minutes has its own
/// key and is said at once, and every occurrence is still in `errors.jsonl`.
pub const COMPLAINT_INTERVAL_SECONDS: i64 = 600;

/// How long a failed tidy waits before the reconciler may hand its tree over again (cb-10d.3).
pub const TIDY_RETRY_SECONDS: i64 = 60;

impl WriteRequest {
    /// The dim line shown from the keystroke until this write answers. BD is `Programs::bd`, the
    /// same path `sweeps::finding_command` is given, so the two lines name the same command.
    pub fn pending_text(&self, bd: &std::path::Path) -> String {
        match self {
            // The finished sentences' own spelling (`lifecycle::set_priority`), with an ellipsis:
            // the colour alone carries too little (approved round two).
            WriteRequest::Priority { id, from, to, undo } => {
                if *undo {
                    format!("{id}: back to P{to}\u{2026}")
                } else {
                    let from = from.map(|p| p.to_string()).unwrap_or_else(|| "?".to_string());
                    format!("{id}: P{from} \u{2192} P{to}\u{2026}")
                }
            }
            WriteRequest::Finding { finding } => {
                format!("running {}\u{2026}", crate::sweeps::finding_command(finding, bd).join(" "))
            }
            // Never drawn: `begin_write` shows no provisional line for a give-back.
            WriteRequest::Release { .. } => String::new(),
            WriteRequest::Give { name, bead } => crate::give::pending(bead, name),
            WriteRequest::Review { id, .. } => review::saving(id),
            // Never drawn: the page itself says it is saving.
            WriteRequest::Plan { .. } => String::new(),
        }
    }
}

/// What a write did, with its request echoed beside it.
///
/// The echo is the `DetailWorker` rule and it is load-bearing for two things: the overlay entry
/// this answer settles, and the undo entry a failure revokes. Without it a late answer would be
/// applied to whatever the navigator has since pressed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteAnswer {
    Priority {
        id: String,
        from: Option<u8>,
        to: u8,
        undo: bool,
        outcome: crate::lifecycle::PriorityOutcome,
    },
    Finding { outcome: crate::lifecycle::FindingOutcome },
    Release {
        name: String,
        bead: String,
        cause: crate::lifecycle::GiveBack,
        outcome: crate::lifecycle::ReleaseOutcome,
    },
    Give { name: String, bead: String, outcome: crate::lifecycle::GiveOutcome },
    Review {
        id: String,
        head: String,
        decision: review::ReviewDecision,
        outcome: review::ReviewOutcome,
    },
    Plan { id: String, outcome: crate::plan_review::PlanOutcome },
}

impl WriteAnswer {
    /// The header sentence - already exact in both outcome enums, so nothing is re-spelled here.
    pub fn text(&self) -> &str {
        match self {
            WriteAnswer::Priority { outcome, .. } => match outcome {
                crate::lifecycle::PriorityOutcome::Ran { text }
                | crate::lifecycle::PriorityOutcome::Pushed { text }
                | crate::lifecycle::PriorityOutcome::Failed { text } => text,
            },
            WriteAnswer::Finding { outcome } => match outcome {
                crate::lifecycle::FindingOutcome::Ran { text }
                | crate::lifecycle::FindingOutcome::Pushed { text }
                | crate::lifecycle::FindingOutcome::Failed { text } => text,
            },
            WriteAnswer::Release { outcome, .. } => match outcome {
                crate::lifecycle::ReleaseOutcome::Returned { text }
                | crate::lifecycle::ReleaseOutcome::Failed { text } => text,
                crate::lifecycle::ReleaseOutcome::Elsewhere
                | crate::lifecycle::ReleaseOutcome::Closed
                | crate::lifecycle::ReleaseOutcome::Kept { .. }
                | crate::lifecycle::ReleaseOutcome::Retry
                | crate::lifecycle::ReleaseOutcome::Running => "",
            },
            WriteAnswer::Give { outcome, .. } => match outcome {
                crate::lifecycle::GiveOutcome::Ran { text }
                | crate::lifecycle::GiveOutcome::Pushed { text }
                | crate::lifecycle::GiveOutcome::Failed { text } => text,
            },
            WriteAnswer::Review { outcome, .. } => outcome.text(),
            // The only decision the header speaks of; every other is said on the page or by the
            // row it leaves behind.
            WriteAnswer::Plan { outcome, .. } => match outcome {
                crate::plan_review::PlanOutcome::Amended => crate::plan_review::AMENDMENT_SAVED,
                _ => "",
            },
        }
    }

    /// Whether `bd` refused. A push that failed is NOT a failure by this test: the write happened,
    /// and its own sentence already says the other machines cannot see it yet.
    pub fn failed(&self) -> bool {
        match self {
            WriteAnswer::Priority { outcome, .. } => {
                matches!(outcome, crate::lifecycle::PriorityOutcome::Failed { .. })
            }
            WriteAnswer::Finding { outcome } => {
                matches!(outcome, crate::lifecycle::FindingOutcome::Failed { .. })
            }
            WriteAnswer::Release { outcome, .. } => {
                matches!(outcome, crate::lifecycle::ReleaseOutcome::Failed { .. })
            }
            WriteAnswer::Give { outcome, .. } => {
                matches!(outcome, crate::lifecycle::GiveOutcome::Failed { .. })
            }
            WriteAnswer::Review { outcome, .. } => {
                matches!(outcome, review::ReviewOutcome::Failed { .. })
            }
            // Said on the page, which stays open for it, never in the header.
            WriteAnswer::Plan { .. } => false,
        }
    }

    /// The answer for a write that could never be sent, because the worker thread has stopped.
    /// Its sentence names that rather than blaming `bd`, which never ran.
    pub fn undeliverable(request: &WriteRequest) -> Self {
        let text = UNDELIVERABLE.to_string();
        match request {
            WriteRequest::Priority { id, from, to, undo } => WriteAnswer::Priority {
                id: id.clone(),
                from: *from,
                to: *to,
                undo: *undo,
                outcome: crate::lifecycle::PriorityOutcome::Failed { text },
            },
            WriteRequest::Finding { .. } => WriteAnswer::Finding {
                outcome: crate::lifecycle::FindingOutcome::Failed { text },
            },
            WriteRequest::Release { name, bead, cause } => WriteAnswer::Release {
                name: name.clone(),
                bead: bead.clone(),
                cause: *cause,
                outcome: crate::lifecycle::ReleaseOutcome::Failed {
                    text: crate::lifecycle::release_failure(name, bead),
                },
            },
            WriteRequest::Give { name, bead } => WriteAnswer::Give {
                name: name.clone(),
                bead: bead.clone(),
                outcome: crate::lifecycle::GiveOutcome::Failed { text },
            },
            WriteRequest::Review { id, head, decision } => WriteAnswer::Review {
                id: id.clone(),
                head: head.clone(),
                decision: decision.clone(),
                outcome: review::ReviewOutcome::Failed { text: review::save_failed(id) },
            },
            WriteRequest::Plan { id, .. } => WriteAnswer::Plan {
                id: id.clone(),
                outcome: crate::plan_review::PlanOutcome::Failed { message: text },
            },
        }
    }
}

/// The write path's counterpart of `main::worker_gone`'s `the reader thread has stopped`.
const UNDELIVERABLE: &str = "the write worker has stopped \u{2014} nothing was written";

/// The board writer's worker: `lifecycle::set_priority` and `lifecycle::run_finding` on their own
/// thread.
///
/// An eighth thread rather than a call on the UI thread, for the reason the other seven exist: a
/// `bd dolt push` is a network call bounded at thirty seconds, and running it here froze the
/// screen - keys and all - for as long as the remote took (cb-21g).
///
/// ONE worker, and one write at a time, deliberately: writes to the shared board must run in the
/// order the navigator pressed them, and a pool would let `3` overtake `0` on the same bead.
pub type WriteWorker = Worker<WriteAnswer, WriteRequest>;

impl Worker<WriteAnswer, WriteRequest> {
    pub fn spawn(paths: ReaderPaths, programs: Programs, commands: Commands) -> Self {
        // The outer `Result` only ever succeeds: a write's failure is inside the answer.
        Self::spawn_reader(move |request: WriteRequest| {
            Ok(run_write(&paths, &programs, commands.as_ref(), request))
        })
    }
}

/// One board write, with its request echoed into the answer.
///
/// A free function rather than a closure inside `Worker::spawn`, so a test can run exactly what
/// the worker thread runs without starting one.
pub fn run_write(
    paths: &ReaderPaths,
    programs: &Programs,
    commands: &dyn crate::readers::CommandRunner,
    request: WriteRequest,
) -> WriteAnswer {
    match request {
        WriteRequest::Priority { id, from, to, undo } => {
            let outcome = crate::lifecycle::set_priority(
                paths, programs, commands, &id, from, to, undo,
            );
            WriteAnswer::Priority { id, from, to, undo, outcome }
        }
        WriteRequest::Finding { finding } => WriteAnswer::Finding {
            outcome: crate::lifecycle::run_finding(paths, programs, commands, &finding),
        },
        WriteRequest::Release { name, bead, cause } => {
            let outcome = crate::lifecycle::release_bead(paths, commands, &name, &bead, cause);
            WriteAnswer::Release { name, bead, cause, outcome }
        }
        WriteRequest::Give { name, bead } => {
            let outcome = crate::lifecycle::give_bead(paths, commands, &name, &bead);
            WriteAnswer::Give { name, bead, outcome }
        }
        WriteRequest::Review { id, head, decision } => {
            let outcome = crate::lifecycle::decide_impl(paths, commands, &id, &head, &decision);
            WriteAnswer::Review { id, head, decision, outcome }
        }
        WriteRequest::Plan { id, shown, amended } => {
            let outcome =
                crate::lifecycle::decide_plan(paths, commands, &id, &shown, amended.as_deref());
            WriteAnswer::Plan { id, outcome }
        }
    }
}

/// `o` on a review row: which bead's evidence to serve, and which page serves it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceRequest {
    pub id: String,
    pub page: EvidencePage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvidencePage {
    /// `evidence-page <id> --at <head> [--since <approved>]` (cb-zeih.6).
    Bead { head: String, since: Option<String> },
    /// `epic-review-page <id>`, where the navigator approves or sends the epic back (cb-zeih.9).
    Epic,
}

/// Whether the page was served and handed to the browser. A failure is said under the row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceAnswer {
    pub id: String,
    pub opened: bool,
}

/// The evidence pages being served, one per bead. Shared between the worker that starts them and
/// `main`'s `Workers`, whose drop kills them all when the view quits: the worker thread is never
/// joined, and a server it alone held would outlive the view.
pub type EvidenceServers =
    std::sync::Arc<std::sync::Mutex<BTreeMap<String, crate::readers::EvidenceServer>>>;

/// How long `evidence-page` has to print its URL: it binds a port and reads nothing first.
const EVIDENCE_START_BOUND: Duration = Duration::from_secs(10);
/// How long the opener has to hand the URL to the browser.
const EVIDENCE_OPEN_BOUND: Duration = Duration::from_secs(10);

/// A thread of its own for the evidence pages: starting one waits on a child's first line, and
/// the opener is a program like any other, so neither may run on the drawing thread.
pub type EvidenceWorker = Worker<EvidenceAnswer, EvidenceRequest>;

impl Worker<EvidenceAnswer, EvidenceRequest> {
    pub fn spawn(
        paths: ReaderPaths,
        programs: Programs,
        commands: Commands,
        servers: EvidenceServers,
    ) -> Self {
        Self::spawn_reader(move |request: EvidenceRequest| {
            Ok(open_evidence(&paths, &programs, commands.as_ref(), &servers, request))
        })
    }
}

/// Serve REQUEST's evidence with `scripts/evidence-page <id> --at <head> [--since <approved>]`, or
/// an epic's with `scripts/epic-review-page <id>`, in the shared root and open its URL, replacing
/// any page already served for that bead. A page the browser was not handed is not kept.
pub fn open_evidence(
    paths: &ReaderPaths,
    programs: &Programs,
    commands: &dyn crate::readers::CommandRunner,
    servers: &EvidenceServers,
    request: EvidenceRequest,
) -> EvidenceAnswer {
    let EvidenceRequest { id, page } = request;
    let mut args = vec![id.as_str()];
    let script = match &page {
        EvidencePage::Bead { head, since } => {
            args.extend(["--at", head.as_str()]);
            if let Some(since) = since.as_deref() {
                args.extend(["--since", since]);
            }
            "evidence-page"
        }
        EvidencePage::Epic => "epic-review-page",
    };
    drop(servers.lock().map(|mut held| held.remove(&id)));
    let program = paths.scripts_dir.join(script);
    let opened = match crate::readers::EvidenceServer::start(
        &program,
        &args,
        &paths.shared_root,
        EVIDENCE_START_BOUND,
    ) {
        Ok((server, url)) => {
            let opened = commands.run(&programs.opener, &[&url], None, EVIDENCE_OPEN_BOUND).is_ok();
            if opened {
                if let Ok(mut held) = servers.lock() {
                    held.insert(id.clone(), server);
                }
            }
            opened
        }
        Err(_) => false,
    };
    EvidenceAnswer { id, opened }
}

/// A tree the reconciler handed to `release-bead --worktree` (cb-10d.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TidyRequest {
    pub name: String,
    pub bead: String,
}

/// What a tidy came to, with its request echoed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TidyAnswer {
    pub name: String,
    pub bead: String,
    pub outcome: crate::lifecycle::TidyOutcome,
}

/// The worktree tidier's worker (cb-10d.3): a tenth thread, and deliberately NOT the write worker.
/// A removal can delete a multi-gigabyte build directory and runs a `git fetch` and a `gh`, and on
/// the one write worker it would hold the navigator's priority keys behind it for tens of seconds
/// on every pass. Serial, so one tidy at a time.
pub type TidyWorker = Worker<TidyAnswer, TidyRequest>;

impl Worker<TidyAnswer, TidyRequest> {
    pub fn spawn(paths: ReaderPaths, commands: Commands) -> Self {
        Self::spawn_reader(move |request: TidyRequest| Ok(run_tidy(&paths, commands.as_ref(), request)))
    }
}

/// One tidy, with its request echoed into the answer - a free function so a test runs exactly
/// what the worker thread runs.
pub fn run_tidy(
    paths: &ReaderPaths,
    commands: &dyn crate::readers::CommandRunner,
    request: TidyRequest,
) -> TidyAnswer {
    let outcome = crate::lifecycle::tidy_worktree(paths, commands, &request.name, &request.bead);
    TidyAnswer { name: request.name, bead: request.bead, outcome }
}

impl<T, Req> Drop for Worker<T, Req> {
    fn drop(&mut self) {
        // Dropping the sender asks the loop to end, but do not join: a reader may be inside its
        // timeout while the navigator is quitting, and terminal cleanup must remain immediate.
        let (dead, _) = mpsc::channel();
        let sender = std::mem::replace(&mut self.requests, dead);
        drop(sender);
        drop(self.handle.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- cb-zeih.6: Needs your review ---------------------------------------------------------------

    const HEAD: &str = "b2c3d4e5f60718293a4b5c6d7e8f901234567890";
    const OLD: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";

    /// A bead `ship` holds: `impl:review` while it waits on the navigator, approved at APPROVED.
    fn review_bead(id: &str, waiting: bool, head: &str, approved: Option<&str>, ready: bool) -> Bead {
        let mut labels = vec!["shipping".to_string()];
        if waiting {
            labels.push("impl:review".into());
        }
        let mut metadata = serde_json::json!({ "ship_head": head, "ship_pr": "7" });
        if let Some(approved) = approved {
            metadata["impl_approved"] = approved.into();
        }
        if ready {
            metadata["impl_evidence"] = "yes".into();
        }
        Bead {
            status: "in_progress".into(),
            labels,
            assignee: Some("ship".into()),
            metadata,
            ..test_bead(id, Some(2))
        }
    }

    fn review_app(reviews: Vec<Bead>) -> App {
        let mut app = App::with_supervision(SupervisionMode::Supervising);
        app.finish_work_refresh(Ok(WorkBuckets { reviews, ..WorkBuckets::default() }), at(0));
        app
    }

    fn select(app: &mut App, id: &str) {
        app.work_cursor = Some(WorkCursor::Bead(id.to_string()));
    }

    fn review_lines(app: &App) -> Vec<String> {
        work_body(app, at(0))
            .iter()
            .filter_map(|line| match line {
                WorkBodyLine::ReviewHeader { count } => Some(format!("header {count:?}")),
                WorkBodyLine::ReviewLine { text, .. } => Some(text.clone()),
                WorkBodyLine::ReviewActions { open_new, approve, send_back } => {
                    Some(format!("actions {open_new} {approve} {send_back}"))
                }
                WorkBodyLine::Bead { bead, suffix, .. }
                    if bead.labels.iter().any(|l| l == "shipping" || l == "epic:review") =>
                {
                    Some(format!("row {} {}", bead.id, suffix.clone().unwrap_or_default()))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_review_section_says_what_the_read_came_to() {
        // Loading and a first failure say so rather than "nothing".
        let app = App::default();
        assert_eq!(review_lines(&app), ["header None", "Loading reviews..."]);
        let mut app = App::default();
        app.finish_work_refresh(Err(bd_failure()), at(0));
        assert_eq!(review_lines(&app), ["header None", "Couldn't load reviews. Try again with g."]);

        let app = review_app(vec![]);
        assert_eq!(review_lines(&app), ["header Some(0)", "Nothing needs your review."]);

        // A failed refresh keeps the last list, says so, and offers no decision on it.
        let mut app = review_app(vec![review_bead("cb-1", true, HEAD, None, true)]);
        select(&mut app, "cb-1");
        app.finish_work_refresh(Err(bd_failure()), at(5));
        assert_eq!(
            review_lines(&app),
            [
                "header Some(1)",
                "Couldn't load reviews. Try again with g.",
                "Showing the last successful read — decisions unavailable.",
                "row cb-1 review",
                "Evidence for b2c3d4e",
                "actions false false false",
            ]
        );
    }

    #[test]
    fn the_selected_review_shows_its_version_and_its_keys() {
        let mut app = review_app(vec![
            review_bead("cb-1", true, HEAD, None, true),
            review_bead("cb-2", true, HEAD, Some(OLD), true),
            review_bead("cb-3", false, HEAD, Some(HEAD), true),
            review_bead("cb-4", true, HEAD, None, false),
        ]);
        let detail = |app: &mut App, id: &str| {
            select(app, id);
            let lines = review_lines(app);
            let at = lines.iter().position(|l| l.starts_with(&format!("row {id} "))).unwrap();
            lines[at..]
                .iter()
                .skip(1)
                .take_while(|l| !l.starts_with("row "))
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(detail(&mut app, "cb-1"), ["Evidence for b2c3d4e", "actions false true true"]);
        assert_eq!(
            detail(&mut app, "cb-2"),
            ["Changed since approval of a1b2c3d — review b2c3d4e", "actions true true true"]
        );
        assert_eq!(
            detail(&mut app, "cb-3"),
            ["Approved b2c3d4e — waiting to merge", "No decision needed. A new change will need your review."]
        );
        assert_eq!(
            detail(&mut app, "cb-4"),
            [
                "Evidence for b2c3d4e",
                "Evidence isn't ready. Approval unavailable.",
                "actions false false true",
            ]
        );
        // Unselected rows carry only their word.
        assert!(review_lines(&app).contains(&"row cb-3 approved".to_string()));
        assert!(review_lines(&app).contains(&"row cb-2 changed".to_string()));
    }

    #[test]
    fn approval_asks_for_that_version_and_writes_it_on_yes() {
        let mut app = review_app(vec![review_bead("cb-1", true, HEAD, Some(OLD), true)]);
        select(&mut app, "cb-1");
        assert_eq!(
            app.on_review_key(key(KeyCode::Char('o'))),
            Some(AppAction::OpenEvidence {
                id: "cb-1".into(),
                page: EvidencePage::Bead { head: HEAD.into(), since: Some(OLD.into()) },
            }),
            "the evidence of the changes since the approval"
        );
        assert_eq!(app.on_review_key(key(KeyCode::Char('v'))), Some(AppAction::None));
        let Some(Prompt::Approve { id, head, text }) = app.confirm.clone() else {
            panic!("{:?}", app.confirm)
        };
        assert_eq!(text, "Approve cb-1 at b2c3d4e?  y / n");
        assert_eq!(
            app.confirm_approval(id, head),
            AppAction::Write(WriteRequest::Review {
                id: "cb-1".into(),
                head: HEAD.into(),
                decision: review::ReviewDecision::Approve,
            })
        );
        // Any key that is not a review key, or a row that is not a review, is not taken.
        assert_eq!(app.on_review_key(key(KeyCode::Char('x'))), None);
    }

    #[test]
    fn nothing_is_decided_on_evidence_that_is_not_ready_or_on_an_approved_head() {
        let mut app = review_app(vec![
            review_bead("cb-1", true, HEAD, None, false),
            review_bead("cb-3", false, HEAD, Some(HEAD), true),
        ]);
        select(&mut app, "cb-1");
        assert_eq!(app.on_review_key(key(KeyCode::Char('v'))), Some(AppAction::None));
        assert!(app.confirm.is_none());
        assert_eq!(app.on_review_key(key(KeyCode::Char('o'))), Some(AppAction::None));
        assert!(review_lines(&app).iter().filter(|l| l.as_str() == review::NOT_READY).count() == 2);

        select(&mut app, "cb-3");
        assert_eq!(app.on_review_key(key(KeyCode::Char('v'))), Some(AppAction::None));
        assert!(app.confirm.is_none());
        assert_eq!(app.notice.as_deref(), Some(review::NO_DECISION));
    }

    #[test]
    fn a_push_while_deciding_saves_nothing_and_says_so() {
        let mut app = review_app(vec![review_bead("cb-1", true, OLD, None, true)]);
        select(&mut app, "cb-1");
        app.on_review_key(key(KeyCode::Char('v')));
        let Some(Prompt::Approve { id, head, .. }) = app.confirm.clone() else { panic!() };

        // The refresh that sees the new head closes the question...
        app.finish_work_refresh(
            Ok(WorkBuckets { reviews: vec![review_bead("cb-1", true, HEAD, None, true)], ..WorkBuckets::default() }),
            at(5),
        );
        assert!(app.confirm.is_none());
        let changed = "cb-1 changed while you were deciding. No decision saved; review the new evidence.";
        assert_eq!(app.notice.as_deref(), Some(changed));
        // ...and a `y` that raced it writes nothing.
        app.notice = None;
        assert_eq!(app.confirm_approval(id, head), AppAction::RefreshWork);
        assert_eq!(app.notice.as_deref(), Some(changed));

        // The editor is closed the same way, its comment kept for the next `r`.
        app.on_review_key(key(KeyCode::Char('r')));
        app.on_editor_key(key(KeyCode::Char('h')));
        app.finish_work_refresh(
            Ok(WorkBuckets { reviews: vec![review_bead("cb-1", true, OLD, None, true)], ..WorkBuckets::default() }),
            at(10),
        );
        assert!(app.review_editor.is_none());
        app.on_review_key(key(KeyCode::Char('r')));
        assert_eq!(app.review_editor.as_ref().unwrap().text, "h");
    }

    #[test]
    fn the_comment_editor_takes_lines_sends_on_f2_and_keeps_a_failed_draft() {
        let mut app = review_app(vec![review_bead("cb-1", true, HEAD, None, true)]);
        select(&mut app, "cb-1");
        app.on_review_key(key(KeyCode::Char('r')));
        assert_eq!(app.on_editor_key(key(KeyCode::F(2))), Some(AppAction::None));
        assert!(review_lines(&app).contains(&"Enter a comment before sending.".to_string()));
        for code in [KeyCode::Char('a'), KeyCode::Enter, KeyCode::Char('b')] {
            app.on_editor_key(key(code));
        }
        assert!(review_lines(&app).contains(&"Send cb-1 back".to_string()));
        let send = app.on_editor_key(key(KeyCode::F(2)));
        assert_eq!(
            send,
            Some(AppAction::Write(WriteRequest::Review {
                id: "cb-1".into(),
                head: HEAD.into(),
                decision: review::ReviewDecision::SendBack { comment: "a\nb".into() },
            }))
        );
        let Some(AppAction::Write(request)) = send else { unreachable!() };
        app.begin_write(&request, std::path::Path::new("bd"));
        assert!(review_lines(&app).contains(&"Saving decision for cb-1...".to_string()));

        // A failed save leaves the comment open for another F2.
        let failed = WriteAnswer::undeliverable(&request);
        assert_eq!(app.finish_write(failed), AppAction::None);
        let editor = app.review_editor.as_ref().expect("still open");
        assert_eq!(editor.text, "a\nb");
        assert!(review_lines(&app).contains(&"Couldn't save the decision for cb-1. Try again.".to_string()));

        // A saved one closes it and says so.
        let WriteRequest::Review { id, head, decision } = request else { unreachable!() };
        let saved = WriteAnswer::Review {
            id,
            head,
            decision,
            outcome: review::ReviewOutcome::Saved { text: review::sent("cb-1") },
        };
        app.begin_write(&WriteRequest::Review { id: "cb-1".into(), head: HEAD.into(), decision: review::ReviewDecision::SendBack { comment: "a\nb".into() } }, std::path::Path::new("bd"));
        assert_eq!(app.finish_write(saved), AppAction::RefreshWork);
        assert!(app.review_editor.is_none());
        assert_eq!(app.notice.as_deref(), Some("cb-1 sent back with your comment."));

        // Esc discards a comment.
        app.on_review_key(key(KeyCode::Char('r')));
        app.on_editor_key(key(KeyCode::Char('z')));
        app.on_editor_key(key(KeyCode::Esc));
        assert!(app.review_editor.is_none());
        app.on_review_key(key(KeyCode::Char('r')));
        assert_eq!(app.review_editor.as_ref().unwrap().text, "");
    }

    /// The comment owns the keyboard, so the mouse may not move the row it is drawn under: a click
    /// or a wheel notch elsewhere would hide a comment that Esc then discards and F2 sends unseen.
    #[test]
    fn the_mouse_leaves_an_open_comment_where_it_is() {
        let mut app = review_app(vec![
            review_bead("cb-1", true, HEAD, None, true),
            review_bead("cb-2", true, HEAD, None, true),
        ]);
        app.note_layout(split_facts());
        let facts = split_facts();
        select(&mut app, "cb-1");
        app.on_review_key(key(KeyCode::Char('r')));
        app.on_editor_key(key(KeyCode::Char('h')));
        let focus = app.focus;
        for event in [
            wheel(false, 5, facts.work.y + 2),
            mouse_press(5, facts.work.y + 3),
            mouse_press(5, facts.fleet.y + 1),
        ] {
            assert_eq!(app.on_mouse(event, some_metrics(), None, at(1)), AppAction::None);
        }
        assert_eq!(app.work_cursor, Some(WorkCursor::Bead("cb-1".into())));
        assert_eq!(app.focus, focus);
        assert_eq!(app.review_editor.as_ref().map(|e| e.text.as_str()), Some("h"));
    }

    /// An epic waiting on its review (cb-zeih.9) is decided on its review page alone: `o` opens it,
    /// and `v` or `r` here say where the decision is made instead of asking anything.
    #[test]
    fn an_epic_review_opens_its_page_and_is_decided_only_there() {
        let epic = Bead {
            status: "open".into(),
            issue_type: "epic".into(),
            labels: vec!["epic:review".into()],
            ..test_bead("cb-9", Some(2))
        };
        let mut app = review_app(vec![epic]);
        select(&mut app, "cb-9");
        assert_eq!(
            review_lines(&app),
            ["header Some(1)", "row cb-9 epic review", "Evidence for the whole epic", "o Review evidence"]
        );
        assert_eq!(
            app.on_review_key(key(KeyCode::Char('o'))),
            Some(AppAction::OpenEvidence { id: "cb-9".into(), page: EvidencePage::Epic })
        );
        for c in ['v', 'r'] {
            app.notice = None;
            assert_eq!(app.on_review_key(key(KeyCode::Char(c))), Some(AppAction::None));
            assert_eq!(app.notice.as_deref(), Some("Approve or send back from the review page."));
            assert!(app.confirm.is_none());
            assert!(app.review_editor.is_none());
        }
    }

    // ---- cb-zeih.6: the evidence page ------------------------------------------------------------

    #[test]
    fn open_evidence_serves_the_head_since_the_approval_and_opens_its_url() {
        use crate::readers::testing::FakeCommands;
        let dir = tempfile::tempdir().unwrap();
        let scripts = dir.path().join("scripts");
        std::fs::create_dir(&scripts).unwrap();
        let argv = dir.path().join("argv");
        let page = scripts.join("evidence-page");
        std::fs::write(
            &page,
            format!(
                "#!/bin/sh\necho \"$@\" > '{}'\nprintf 'http://127.0.0.1:4242\\n'\nexec sleep 30\n",
                argv.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&page, std::fs::Permissions::from_mode(0o755)).unwrap();
        let paths = ReaderPaths {
            consumer_root: dir.path().into(),
            shared_root: dir.path().into(),
            scripts_dir: scripts.clone(),
        };
        let programs = Programs { opener: "/usr/bin/open-it".into(), ..Programs::default() };
        let servers = EvidenceServers::default();
        let request = EvidenceRequest {
            id: "cb-1".into(),
            page: EvidencePage::Bead { head: "b2c3d4e".into(), since: Some("a1b2c3d".into()) },
        };

        let opener = FakeCommands::always("");
        let answer = open_evidence(&paths, &programs, &opener, &servers, request.clone());
        assert_eq!(answer, EvidenceAnswer { id: "cb-1".into(), opened: true });
        assert_eq!(
            std::fs::read_to_string(&argv).unwrap().trim(),
            "cb-1 --at b2c3d4e --since a1b2c3d"
        );
        let calls = opener.calls();
        assert_eq!(calls[0].program, std::path::PathBuf::from("/usr/bin/open-it"));
        assert_eq!(calls[0].args, ["http://127.0.0.1:4242"]);
        assert!(servers.lock().unwrap().contains_key("cb-1"), "the page is served while read");

        // An opener that fails is a page nobody was shown: said, and not kept.
        let refusing = FakeCommands::failing(|| ReadError::Spawn {
            source: "open".into(),
            message: "no browser".into(),
        });
        let answer = open_evidence(&paths, &programs, &refusing, &servers, request.clone());
        assert_eq!(answer, EvidenceAnswer { id: "cb-1".into(), opened: false });
        assert!(servers.lock().unwrap().is_empty());

        // A page that cannot be served never reaches the opener.
        std::fs::write(&page, "#!/bin/sh\nexit 1\n").unwrap();
        let opener = FakeCommands::always("");
        let answer = open_evidence(&paths, &programs, &opener, &servers, request);
        assert!(!answer.opened);
        assert!(opener.calls().is_empty());
    }

    /// An epic's review is served by `epic-review-page <epic>` (cb-zeih.9), which reads the
    /// family's evidence itself: no head and no `--since`.
    #[test]
    fn open_evidence_serves_an_epic_review_page() {
        use crate::readers::testing::FakeCommands;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let scripts = dir.path().join("scripts");
        std::fs::create_dir(&scripts).unwrap();
        let argv = dir.path().join("argv");
        let page = scripts.join("epic-review-page");
        std::fs::write(
            &page,
            format!(
                "#!/bin/sh\necho \"$@\" > '{}'\nprintf 'http://127.0.0.1:4243/?token=t\\n'\nexec sleep 30\n",
                argv.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&page, std::fs::Permissions::from_mode(0o755)).unwrap();
        let paths = ReaderPaths {
            consumer_root: dir.path().into(),
            shared_root: dir.path().into(),
            scripts_dir: scripts,
        };
        let programs = Programs { opener: "/usr/bin/open-it".into(), ..Programs::default() };
        let servers = EvidenceServers::default();
        let opener = FakeCommands::always("");
        let request = EvidenceRequest { id: "cb-9".into(), page: EvidencePage::Epic };
        let answer = open_evidence(&paths, &programs, &opener, &servers, request);
        assert_eq!(answer, EvidenceAnswer { id: "cb-9".into(), opened: true });
        assert_eq!(std::fs::read_to_string(&argv).unwrap().trim(), "cb-9");
        assert_eq!(opener.calls()[0].args, ["http://127.0.0.1:4243/?token=t"]);
        assert!(servers.lock().unwrap().contains_key("cb-9"));
    }

    // ---- cb-tbrh: the ship sweep -----------------------------------------------------------------

    #[test]
    fn the_ship_sweep_is_asked_once_a_minute_and_one_at_a_time() {
        let mut app = App::with_supervision(crate::supervisor::SupervisionMode::Supervising);
        let start = Instant::now();
        assert!(app.ship_due(start), "nothing has been asked yet");
        app.begin_ship(start);
        assert!(!app.ship_due(start + SHIP_INTERVAL), "one is still in flight");
        app.finish_ship();
        assert!(!app.ship_due(start + SHIP_INTERVAL - Duration::from_secs(1)));
        assert!(app.ship_due(start + SHIP_INTERVAL));
    }

    #[test]
    fn a_view_that_does_not_supervise_never_ships() {
        let app = App::with_supervision(crate::supervisor::SupervisionMode::ReadOnly(
            crate::supervisor::ReadOnlyReason::OwnedBy,
        ));
        assert!(!app.ship_due(Instant::now()));
    }

    // ---- cb-10d.3: tidies -----------------------------------------------------------------------

    fn tidy_answer(outcome: crate::lifecycle::TidyOutcome) -> TidyAnswer {
        TidyAnswer { name: "Rogue".into(), bead: "cb-x".into(), outcome }
    }

    #[test]
    fn a_failed_tidy_is_retried_after_a_minute_and_draws_nothing() {
        let mut app = App::with_supervision(crate::supervisor::SupervisionMode::Supervising);
        let before = app.notice.clone();
        let t = Utc::now();
        assert!(app.may_tidy("cb-x", t));
        app.queue_tidy("Rogue", "cb-x");
        assert!(!app.may_tidy("cb-x", t));
        assert_eq!(app.take_tidy_outbox(), vec![TidyRequest { name: "Rogue".into(), bead: "cb-x".into() }]);
        app.finish_tidy(&tidy_answer(crate::lifecycle::TidyOutcome::Failed { cause: "x".into() }), t);
        assert!(!app.may_tidy("cb-x", t + chrono::Duration::seconds(59)));
        assert!(app.may_tidy("cb-x", t + chrono::Duration::seconds(60)));
        assert_eq!(app.notice, before);
    }

    #[test]
    fn a_settled_tidy_forgets_its_bead() {
        use crate::lifecycle::TidyOutcome;
        for outcome in [
            TidyOutcome::Removed,
            TidyOutcome::Kept { reason: "r".into() },
            TidyOutcome::Gone,
            TidyOutcome::Running,
        ] {
            let mut app = App::with_supervision(crate::supervisor::SupervisionMode::Supervising);
            let notice = app.notice.clone();
            let writes = app.writes_requested;
            app.queue_tidy("Rogue", "cb-x");
            app.finish_tidy(&tidy_answer(outcome.clone()), Utc::now());
            assert!(app.tidying.is_empty(), "{outcome:?}");
            assert_eq!(app.notice, notice);
            assert_eq!(app.writes_requested, writes);
        }
    }
    use crate::model::AgentKind;
    use std::sync::Arc;

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_767_225_600 + seconds, 0).expect("a valid timestamp")
    }

    fn row(name: &str) -> FleetRow {
        FleetRow {
            name: name.to_string(),
            role: "planner".into(),
            kind: AgentKind::Interactive,
            state: RowState::Idle,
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

    // --- the sweeps pane, its cadence, and the Work cursor (cb-kcs.5.1) ---------------------

    fn judged(action_id: &str) -> Judged {
        let finding = match action_id {
            "unassign" => Finding::Unassign { id: "cb-a".into(), priority: Some(2) },
            "recheck" => Finding::Recheck { id: "cb-b".into(), priority: Some(2) },
            "epic" => Finding::EpicClose { id: "cb-c".into() },
            other => panic!("no such fixture {other}"),
        };
        Judged { label: format!("{} — a line", finding.key()), finding }
    }

    fn sweep_error() -> ReadError {
        ReadError::Sweep { script: "sweep-epics".into(), cause: "bd exited 1".into() }
    }

    /// And a first failure has nothing to keep: the header still says `Sweeps 0`, with the
    /// reason, because a clean fleet and a fleet nobody could look at must not draw one blank.
    #[test]
    fn a_failed_first_sweep_has_no_findings_and_an_error() {
        let mut app = App::default();
        app.finish_sweep_refresh(Err(sweep_error()), at(0));
        assert!(app.work_findings().is_empty());
        assert_eq!(
            &work_body(&app, at(0))[..2],
            &[
                WorkBodyLine::SweepHeader { count: 0, error: Some("sweep-epics failed".into()) },
                WorkBodyLine::Blank,
            ]
        );
    }

    /// A success replaces value and error together, so a genuinely empty answer clears both the
    /// findings and the section.
    #[test]
    fn an_empty_answer_clears_the_section() {
        let mut app = App::default();
        app.finish_sweep_refresh(Err(sweep_error()), at(0));
        app.finish_sweep_refresh(Ok(Vec::new()), at(5));
        // No Sweeps section at all: the document opens with the reviews, still loading.
        assert_eq!(
            work_body(&app, at(0)).first(),
            Some(&WorkBodyLine::ReviewHeader { count: None })
        );
        assert_eq!(app.work_cursor, None);
    }

    /// The sweeps have their own in-flight slot and their own clock: a two-minute chain behind a
    /// five-second fleet read is the one thing independent panes must not do.
    #[test]
    fn the_sweep_cadence_is_its_own() {
        let mut app = App::default();
        let start = Instant::now();
        assert!(app.sweep_due(start), "nothing has been asked yet");
        assert!(app.begin_sweep_refresh(start));
        // A work read in flight says nothing about the sweeps, and the reverse.
        assert!(app.begin_work_refresh(start, Utc::now()));
        assert!(app.begin_refresh(start));
        app.finish_sweep_refresh(Ok(Vec::new()), at(0));
        assert!(!app.sweep_due(start + Duration::from_secs(599)));
        assert!(app.sweep_due(start + SWEEP_REFRESH_INTERVAL));
    }

    /// Under Work the arrows move the cursor while findings exist, and the pane follows it.
    #[test]
    fn the_work_cursor_moves_over_findings_only() {
        let mut app = App::default();
        app.focus = PaneFocus::Work;
        app.finish_sweep_refresh(
            Ok(vec![judged("unassign"), judged("recheck"), judged("epic")]),
            at(0),
        );
        // The first successful read puts the cursor on the first finding, silently.
        assert_eq!(app.work_cursor, Some(WorkCursor::Finding("unassign:cb-a".into())));
        app.on_key(key(KeyCode::Down), 10, at(0));
        assert_eq!(app.work_cursor, Some(WorkCursor::Finding("recheck:cb-b".into())));
        assert_eq!(app.selected_finding().map(|j| j.finding.key()).as_deref(), Some("recheck:cb-b"));
        // Saturating at both ends, exactly as the fleet selection is.
        app.on_key(key(KeyCode::PageDown), 10, at(0));
        assert_eq!(app.work_cursor, Some(WorkCursor::Finding("epic-close:cb-c".into())));
        app.on_key(key(KeyCode::PageUp), 10, at(0));
        assert_eq!(app.work_cursor, Some(WorkCursor::Finding("unassign:cb-a".into())));
        // And nothing scrolled: three findings fit a ten-line viewport.
        assert_eq!(app.work.scroll, 0);
    }

    /// On the ordinary day there are no findings at all, and the pane behaves exactly as it did
    /// before this bead - which is why `n`/`p` were not ported as keys of their own.
    #[test]
    fn the_work_cursor_scrolls_when_there_are_no_findings() {
        let mut app = App::default();
        app.focus = PaneFocus::Work;
        app.finish_sweep_refresh(Ok(Vec::new()), at(0));
        app.on_key(key(KeyCode::Down), 10, at(0));
        assert_eq!(app.work.scroll, 1);
        assert_eq!(app.work_cursor, None);
    }

    /// A cursor whose finding is gone takes the row at its old index, clamped - and says nothing.
    /// The findings are replaced every ten minutes and after every `x`; a gold line on each of
    /// those is the noise this section is careful about, and the confirmation is what guards the
    /// navigator from acting on the wrong thing.
    #[test]
    fn a_cursor_whose_finding_is_gone_takes_the_row_at_its_index_and_sets_no_notice() {
        let mut app = App::default();
        app.finish_sweep_refresh(
            Ok(vec![judged("unassign"), judged("recheck"), judged("epic")]),
            at(0),
        );
        app.focus = PaneFocus::Work;
        app.on_key(key(KeyCode::Down), 10, at(0));
        assert_eq!(app.work_cursor, Some(WorkCursor::Finding("recheck:cb-b".into())));
        // The middle finding is acted on and gone; index 1 is now the third.
        app.finish_sweep_refresh(Ok(vec![judged("unassign"), judged("epic")]), at(10));
        assert_eq!(app.work_cursor, Some(WorkCursor::Finding("epic-close:cb-c".into())));
        assert_eq!(app.notice, None);
        // Past the end, it clamps to the last.
        app.finish_sweep_refresh(Ok(vec![judged("unassign")]), at(20));
        assert_eq!(app.work_cursor, Some(WorkCursor::Finding("unassign:cb-a".into())));
        assert_eq!(app.notice, None);
    }

    /// A FAILED read never moves the cursor: a two-minute chain that timed out is not a finding
    /// being resolved.
    #[test]
    fn a_failed_sweep_leaves_the_cursor_alone() {
        let mut app = App::default();
        app.finish_sweep_refresh(Ok(vec![judged("unassign"), judged("recheck")]), at(0));
        app.focus = PaneFocus::Work;
        app.on_key(key(KeyCode::Down), 10, at(0));
        app.finish_sweep_refresh(Err(sweep_error()), at(5));
        assert_eq!(app.work_cursor, Some(WorkCursor::Finding("recheck:cb-b".into())));
    }

    /// The findings are the first lines of the Work document, so a finding's line depends on the
    /// sweeps alone - which is what lets the cursor place one without building a frame.
    #[test]
    fn a_findings_line_is_known_without_a_frame() {
        let mut app = App::default();
        app.finish_sweep_refresh(Ok(vec![judged("unassign"), judged("recheck")]), at(0));
        let body = work_body(&app, at(0));
        assert_eq!(
            &body[..4],
            &[
                WorkBodyLine::SweepHeader { count: 2, error: None },
                WorkBodyLine::Finding { index: 0, key: "unassign:cb-a".into() },
                WorkBodyLine::Finding { index: 1, key: "recheck:cb-b".into() },
                WorkBodyLine::Blank,
            ]
        );
        let line = |key: &str| {
            work_line_of_cursor(&body, &WorkCursor::Finding(key.to_string()))
        };
        assert_eq!(line("unassign:cb-a"), Some(1));
        assert_eq!(line("recheck:cb-b"), Some(2));
        assert_eq!(line("epic-close:cb-z"), None);
    }

    /// A pane with many findings scrolls to follow the cursor down, by the least that reveals it.
    #[test]
    fn the_work_pane_follows_its_cursor() {
        let mut app = App::default();
        let many: Vec<Judged> = (0..20)
            .map(|n| {
                let finding = Finding::Unassign { id: format!("cb-{n:02}"), priority: Some(2) };
                Judged { label: finding.key(), finding }
            })
            .collect();
        app.finish_sweep_refresh(Ok(many), at(0));
        app.focus = PaneFocus::Work;
        for _ in 0..10 {
            app.on_key(key(KeyCode::Down), 5, at(0));
        }
        assert_eq!(app.work_cursor, Some(WorkCursor::Finding("unassign:cb-10".into())));
        // Line 11 of the body (header, then ten findings above it), in a five-line viewport.
        assert_eq!(app.work.scroll, 7);
    }

    /// `fleet_body` is the one owner of the Fleet pane's body shape, and `body_line_of_row` is
    /// how a row index becomes a document line. Every kind of line the body can carry is here.
    #[test]
    fn the_body_names_where_every_kind_of_line_lands() {
        let invalid = |name: &str| FleetRow {
            state: RowState::Invalid,
            diagnostic: Some("bad json".into()),
            ..row(name)
        };

        let body = fleet_body(&PaneContent::Loading);
        assert_eq!(body, vec![FleetBodyLine::Loading]);
        assert_eq!(body_line_of_row(&body, 0), None, "a loading pane has no table");

        let body = fleet_body(&PaneContent::Unavailable {
            failed_at: at(5),
            error: "ps: boom".into(),
        });
        assert_eq!(
            body,
            vec![
                FleetBodyLine::Failure("ps: boom".into()),
                FleetBodyLine::Blank,
                FleetBodyLine::NoSnapshot,
                FleetBodyLine::Retry,
            ]
        );
        assert_eq!(body_line_of_row(&body, 0), None, "an unavailable pane has no table");

        let fresh = |rows: Vec<FleetRow>| PaneContent::Fresh { value: rows, read_at: at(0) };

        let body = fleet_body(&fresh(vec![]));
        assert_eq!(body, vec![FleetBodyLine::Heading], "an empty fleet still has its heading");
        assert_eq!(body_line_of_row(&body, 0), None);

        let body = fleet_body(&fresh(vec![row("A"), row("B"), row("C")]));
        assert_eq!(body_line_of_row(&body, 0), Some(1));
        assert_eq!(body_line_of_row(&body, 1), Some(2));
        assert_eq!(body_line_of_row(&body, 2), Some(3));

        // A diagnostic BEFORE the index costs a line; one AT it does not.
        let body = fleet_body(&fresh(vec![row("A"), invalid("B"), row("C"), invalid("D")]));
        assert_eq!(body_line_of_row(&body, 1), Some(2), "the invalid row's own line");
        assert_eq!(body_line_of_row(&body, 2), Some(4), "one diagnostic line above it");
        assert_eq!(body_line_of_row(&body, 3), Some(5));

        // An invalid row carrying no diagnostic emits no extra line.
        let body = fleet_body(&fresh(vec![
            FleetRow { diagnostic: None, ..invalid("A") },
            row("B"),
        ]));
        assert_eq!(body_line_of_row(&body, 1), Some(2));

        let body = fleet_body(&PaneContent::Stale {
            value: vec![row("A"), row("B"), row("C")],
            read_at: at(0),
            failed_at: at(5),
            error: "ps: boom".into(),
        });
        assert_eq!(body[0], FleetBodyLine::RetainedError("ps: boom".into()));
        assert_eq!(body[1], FleetBodyLine::Blank);
        assert_eq!(body[2], FleetBodyLine::Heading);
        assert_eq!(body[body.len() - 2], FleetBodyLine::Blank);
        assert_eq!(body[body.len() - 1], FleetBodyLine::StaleTrailer);
        assert_eq!(body_line_of_row(&body, 0), Some(3));
        assert_eq!(body_line_of_row(&body, 1), Some(4));
        assert_eq!(body_line_of_row(&body, 2), Some(5));
    }


    /// Two paths move the selected row's document line with nothing pressed: the stale prefix
    /// appearing (or going), and a reconciled selection landing on a row further down. Both used
    /// to leave the selection below the fold until the next arrow press (cb-kcs.2.1's review).
    #[test]
    fn a_refresh_scrolls_the_fleet_back_to_the_selected_row() {
        let rows: Vec<FleetRow> = (0..12)
            .map(|i| row(&format!("A{i:02}")))
            .collect();
        let mut app = App::new();
        app.note_metrics(Metrics {
            fleet: PaneMetrics { content_lines: 13, viewport_lines: 4, inner_width: 38 },
            work: PaneMetrics { content_lines: 0, viewport_lines: 4, inner_width: 38 },
            session: PaneMetrics { content_lines: 0, viewport_lines: 4, inner_width: 58 },
        });
        app.finish_refresh(Ok(rows.clone()), Utc::now());
        app.selected = Some("A08".to_string());
        app.fleet.scroll = 6;

        // A failed read makes the pane stale, which pushes the whole table down by the retained
        // error and its blank line - and a failure must not move the selection at all.
        app.finish_refresh(Err(failure()), Utc::now());
        assert_eq!(app.selected.as_deref(), Some("A08"));
        // The next successful read re-follows: A08 is document line 9, plus nothing (fresh again).
        app.finish_refresh(Ok(rows.clone()), Utc::now());
        assert!(
            app.fleet.scroll <= 9 && 9 < app.fleet.scroll + 4,
            "the selected row is inside the viewport again, scroll was {}",
            app.fleet.scroll
        );

        // And a selection that leaves the roster: the replacement is scrolled to as well.
        let shorter: Vec<FleetRow> = rows.iter().take(9).cloned().collect();
        app.fleet.scroll = 0;
        app.finish_refresh(Ok(shorter), Utc::now());
        assert_eq!(app.selected.as_deref(), Some("A08"), "the row at the old index, clamped");
        assert!(app.fleet.scroll > 0, "and the pane scrolled to it: {}", app.fleet.scroll);
    }

    fn failure() -> ReadError {
        ReadError::Exit {
            source: "ps".into(),
            status: Some(3),
            stderr: "ps: boom".into(),
        }
    }

    fn bd_failure() -> ReadError {
        ReadError::Exit {
            source: "bd".into(),
            status: Some(1),
            stderr: "bd list failed: database is locked".into(),
        }
    }

    /// Work buckets with IDS in the claimed queue - enough to tell one snapshot from another
    /// without repeating the partition's own contract, which `model` already owns.
    fn buckets(ids: &[&str]) -> WorkBuckets {
        WorkBuckets {
            claimed: ids
                .iter()
                .map(|id| crate::model::Bead {
                    id: (*id).to_string(),
                    title: "t".into(),
                    status: "in_progress".into(),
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
        }
    }

    /// What `main` does with a `RefreshAll`, followed by both answers arriving: the request time
    /// is recorded and neither slot is left in flight.
    fn started_both(app: &mut App, when: Instant) {
        start_fleet(app, when);
        assert!(app.begin_work_refresh(when, Utc::now()), "the work slot was free");
        app.finish_work_refresh(Ok(WorkBuckets::default()), at(0));
    }

    fn start_fleet(app: &mut App, when: Instant) {
        assert!(app.begin_refresh(when), "the fleet slot was free");
        app.finish_refresh(Ok(vec![]), at(0));
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn first_tick_requests_both_panes() {
        let mut app = App::new();
        assert!(matches!(app.fleet.content, PaneContent::Loading));
        assert!(matches!(app.work.content, PaneContent::Loading));
        assert_eq!(app.focus, PaneFocus::Fleet, "Fleet is focused on startup");
        assert_eq!(app.fleet.scroll, 0);
        assert_eq!(app.work.scroll, 0);
        assert!(!app.quit);

        let start = Instant::now();
        assert_eq!(app.on_tick(start), AppAction::RefreshAll);
        assert!(app.begin_refresh(start));
        assert!(app.begin_work_refresh(start, Utc::now()));
        // No second request on the very next tick: both reads are in flight and neither interval
        // has passed.
        assert_eq!(app.on_tick(start + Duration::from_millis(1)), AppAction::None);
    }

    #[test]
    fn fleet_refresh_is_due_every_five_seconds() {
        let mut app = App::new();
        let start = Instant::now();
        assert_eq!(app.on_tick(start), AppAction::RefreshAll);
        started_both(&mut app, start);
        assert_eq!(app.on_tick(start + Duration::from_millis(4_999)), AppAction::None);
        assert_eq!(app.on_tick(start + Duration::from_secs(5)), AppAction::RefreshFleet);
        start_fleet(&mut app, start + Duration::from_secs(5));
        assert_eq!(app.on_tick(start + Duration::from_secs(9)), AppAction::None);
        assert_eq!(app.on_tick(start + Duration::from_secs(10)), AppAction::RefreshFleet);
    }

    #[test]
    fn work_refresh_is_due_every_thirty_seconds() {
        let mut app = App::new();
        let start = Instant::now();
        assert_eq!(app.on_tick(start), AppAction::RefreshAll);
        started_both(&mut app, start);

        // Every fleet tick in between is the fleet's alone; the work read is not due again for
        // half a minute.
        for seconds in [5, 10, 15, 20, 26] {
            let at = start + Duration::from_secs(seconds);
            assert_eq!(app.on_tick(at), AppAction::RefreshFleet, "at {seconds}s");
            start_fleet(&mut app, at);
        }
        let at = start + Duration::from_secs(30);
        assert_eq!(app.on_tick(at), AppAction::RefreshWork, "the fleet is not due at 30s");
        started_both(&mut app, at);
        assert_eq!(app.on_tick(at + Duration::from_secs(30)), AppAction::RefreshAll);
    }

    /// cb-u71s: a project that declares `work_refresh_seconds` is read on that cadence instead
    /// of the built-in thirty seconds.
    #[test]
    fn work_refresh_follows_a_declared_interval() {
        let mut app = App::new();
        app.set_work_refresh_interval(Duration::from_secs(2));
        let start = Instant::now();
        assert_eq!(app.on_tick(start), AppAction::RefreshAll);
        started_both(&mut app, start);

        assert_eq!(app.on_tick(start + Duration::from_secs(1)), AppAction::None);
        assert_eq!(app.on_tick(start + Duration::from_secs(2)), AppAction::RefreshWork);
    }

    /// Each pane counts from its own last *start*, so a work read that took twenty seconds does
    /// not push the fleet's five-second cadence out, and a refused duplicate moves neither.
    #[test]
    fn fleet_and_work_cadences_are_independent() {
        let mut app = App::new();
        let start = Instant::now();
        assert_eq!(app.on_tick(start), AppAction::RefreshAll);
        assert!(app.begin_refresh(start));
        assert!(app.begin_work_refresh(start, Utc::now()));
        // The fleet answers; the work read is still running.
        app.finish_refresh(Ok(vec![row("Xavier")]), at(0));

        // A work read still in flight at 30s: the tick still says so, and the refusal leaves the
        // work clock where it was rather than postponing it by another thirty seconds.
        let due = start + Duration::from_secs(30);
        assert_eq!(app.on_tick(due), AppAction::RefreshAll);
        assert!(app.begin_refresh(due));
        assert!(!app.begin_work_refresh(due, Utc::now()), "the work read is still running");
        app.finish_refresh(Ok(vec![row("Xavier")]), at(1));

        assert_eq!(
            app.on_tick(due + Duration::from_millis(1)),
            AppAction::RefreshWork,
            "the refused work request is asked for again, not deferred"
        );
    }

    #[test]
    fn duplicate_refresh_is_ignored() {
        let mut app = App::new();
        let start = Instant::now();
        assert!(app.begin_refresh(start), "the first request takes the slot");
        assert!(app.fleet.refreshing);
        assert!(
            !app.begin_refresh(start + Duration::from_secs(1)),
            "a second request while one is in flight is dropped"
        );

        app.finish_refresh(Ok(vec![row("Xavier")]), at(0));
        assert!(!app.fleet.refreshing, "finishing always frees the slot");
        assert!(app.begin_refresh(start + Duration::from_secs(2)), "and the next request may take it");

        app.finish_refresh(Err(failure()), at(1));
        assert!(!app.fleet.refreshing, "a failed read frees the slot too");
    }

    /// The two slots are separate. A fleet read in flight may not swallow a work request, which
    /// is what a single global `busy` bit would have done six times a minute.
    #[test]
    fn a_work_read_in_flight_does_not_block_the_fleet() {
        let mut app = App::new();
        let start = Instant::now();
        assert!(app.begin_work_refresh(start, Utc::now()));
        assert!(app.work.refreshing);
        assert!(!app.fleet.refreshing, "and it never touched the fleet's slot");
        assert!(app.begin_refresh(start), "the fleet may still start its own read");

        app.finish_work_refresh(Ok(WorkBuckets::default()), at(0));
        assert!(!app.work.refreshing);
        assert!(app.fleet.refreshing, "finishing one pane frees only that pane");
    }

    #[test]
    fn first_failure_is_unavailable() {
        let mut app = App::new();
        app.begin_refresh(Instant::now());
        app.finish_refresh(Err(failure()), at(5));
        match &app.fleet.content {
            PaneContent::Unavailable { failed_at, error } => {
                assert_eq!(*failed_at, at(5));
                assert!(error.contains("boom"), "the exact error is kept: {error}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }

        // A second failure with still nothing to show stays unavailable, with the newer moment.
        app.begin_refresh(Instant::now());
        app.finish_refresh(Err(failure()), at(10));
        match &app.fleet.content {
            PaneContent::Unavailable { failed_at, .. } => assert_eq!(*failed_at, at(10)),
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    /// The whole point of two panes: `bd` being unreadable says nothing about the fleet, and the
    /// fleet being unreadable says nothing about the board.
    #[test]
    fn work_failure_does_not_stale_fleet() {
        let mut app = App::new();
        app.finish_refresh(Ok(vec![row("Xavier")]), at(4));
        app.finish_work_refresh(Ok(buckets(&["cb-1"])), at(4));

        app.finish_work_refresh(Err(bd_failure()), at(5));
        match &app.fleet.content {
            PaneContent::Fresh { read_at, .. } => assert_eq!(*read_at, at(4)),
            other => panic!("the fleet is untouched by a work failure: {other:?}"),
        }
        assert!(matches!(app.work.content, PaneContent::Stale { .. }));

        // And the other way round.
        app.finish_work_refresh(Ok(buckets(&["cb-1"])), at(6));
        app.finish_refresh(Err(failure()), at(7));
        match &app.work.content {
            PaneContent::Fresh { read_at, .. } => assert_eq!(*read_at, at(6)),
            other => panic!("the work pane is untouched by a fleet failure: {other:?}"),
        }
        assert!(matches!(app.fleet.content, PaneContent::Stale { .. }));
    }

    #[test]
    fn later_failure_keeps_the_last_snapshot_stale() {
        let mut app = App::new();
        app.begin_refresh(Instant::now());
        app.finish_refresh(Ok(vec![row("Xavier"), row("Beast")]), at(4));
        app.begin_refresh(Instant::now());
        app.finish_refresh(Err(failure()), at(5));

        match &app.fleet.content {
            PaneContent::Stale { value, read_at, failed_at, error } => {
                assert_eq!(value.len(), 2, "the rows are still worth reading");
                assert_eq!(*read_at, at(4), "read_at is when the rows were read");
                assert_eq!(*failed_at, at(5), "failed_at is when the refresh failed");
                assert!(error.contains("boom"));
            }
            other => panic!("expected Stale, got {other:?}"),
        }

        // Failing again keeps the same rows and the same read_at, moving only the failure.
        app.begin_refresh(Instant::now());
        app.finish_refresh(Err(failure()), at(10));
        match &app.fleet.content {
            PaneContent::Stale { value, read_at, failed_at, .. } => {
                assert_eq!(value.len(), 2);
                assert_eq!(*read_at, at(4));
                assert_eq!(*failed_at, at(10));
            }
            other => panic!("expected Stale, got {other:?}"),
        }
    }

    #[test]
    fn success_clears_a_stale_error() {
        let mut app = App::new();
        app.finish_refresh(Ok(vec![row("Xavier")]), at(4));
        app.finish_refresh(Err(failure()), at(5));
        app.finish_refresh(Ok(vec![row("Xavier"), row("Storm")]), at(9));

        match &app.fleet.content {
            PaneContent::Fresh { value, read_at } => {
                assert_eq!(value.len(), 2);
                assert_eq!(*read_at, at(9));
            }
            other => panic!("expected Fresh, got {other:?}"),
        }
    }

    /// Each pane clamps against its own content and viewport alone: a shrinking Work pane must
    /// Line and page movement on a pane that scrolls: Work, since Fleet's own arrows move the
    /// selection instead (cb-kcs.2.1).
    #[test]
    fn scroll_keys_move_by_line_or_viewport() {
        let mut app = App::new();
        app.focus = PaneFocus::Work;
        assert_eq!(app.on_key(key(KeyCode::Down), 10, at(0)), AppAction::None);
        assert_eq!(app.work.scroll, 1);
        assert_eq!(app.on_key(key(KeyCode::Down), 10, at(0)), AppAction::None);
        assert_eq!(app.work.scroll, 2);
        app.on_key(key(KeyCode::Up), 10, at(0));
        assert_eq!(app.work.scroll, 1);

        // The top is a floor, never a negative offset.
        app.on_key(key(KeyCode::Up), 10, at(0));
        app.on_key(key(KeyCode::Up), 10, at(0));
        assert_eq!(app.work.scroll, 0);

        app.on_key(key(KeyCode::PageDown), 10, at(0));
        assert_eq!(app.work.scroll, 10, "a page is the viewport the frame just showed");
        app.on_key(key(KeyCode::PageDown), 7, at(0));
        assert_eq!(app.work.scroll, 17);
        app.on_key(key(KeyCode::PageUp), 7, at(0));
        assert_eq!(app.work.scroll, 10);
        app.on_key(key(KeyCode::PageUp), 100, at(0));
        assert_eq!(app.work.scroll, 0);

        // A key release is the same keystroke reported twice; it moves nothing.
        let mut release = key(KeyCode::Down);
        release.kind = KeyEventKind::Release;
        assert_eq!(app.on_key(release, 10, at(0)), AppAction::None);
        assert_eq!(app.work.scroll, 0);
    }

    #[test]
    fn tab_cycles_fleet_work_session_and_backtab_does_nothing() {
        let mut app = App::new();
        assert_eq!(app.focus, PaneFocus::Fleet, "Fleet is focused on startup");

        for expected in [PaneFocus::Work, PaneFocus::Session, PaneFocus::Fleet, PaneFocus::Work] {
            assert_eq!(app.on_key(key(KeyCode::Tab), 10, at(0)), AppAction::None);
            assert_eq!(app.focus, expected);
        }

        // Shift-Tab is the hosted agent's (cb-lmk): in either encoding it moves nothing and
        // says nothing, at every focus.
        for focus in [PaneFocus::Fleet, PaneFocus::Work, PaneFocus::Session] {
            for shift_tab in [key(KeyCode::BackTab), KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT)] {
                let mut app = App::new();
                app.focus = focus;
                assert_eq!(app.on_key(shift_tab, 10, at(0)), AppAction::None);
                assert_eq!(app.focus, focus, "{shift_tab:?} from {focus:?}");
                assert!(app.notice.is_none(), "{shift_tab:?} says nothing");
            }
        }
    }

    /// cb-5kk: the one place a function key becomes a pane.
    #[test]
    fn function_keys_one_to_three_name_the_three_panes() {
        assert_eq!(PaneFocus::from_function_key(1), Some(PaneFocus::Fleet));
        assert_eq!(PaneFocus::from_function_key(2), Some(PaneFocus::Work));
        assert_eq!(PaneFocus::from_function_key(3), Some(PaneFocus::Session));
        for n in [0, 4, 5, 12] {
            assert_eq!(PaneFocus::from_function_key(n), None, "F{n} names no pane");
        }
    }

    fn split_facts() -> LayoutFacts {
        LayoutFacts {
            usable: true,
            split: true,
            width: 120,
            available: 29,
            left_column: 40,
            fleet_rows: 10,
            work_rows: 19,
            fleet: Rect::new(0, 1, 40, 10),
            work: Rect::new(0, 11, 40, 19),
            session: Rect::new(40, 1, 80, 29),
        }
    }

    fn stacked_facts() -> LayoutFacts {
        LayoutFacts {
            usable: true,
            split: false,
            width: 80,
            available: 29,
            left_column: 80,
            fleet_rows: 9,
            work_rows: 8,
            fleet: Rect::new(0, 1, 80, 9),
            work: Rect::new(0, 10, 80, 8),
            session: Rect::new(0, 18, 80, 12),
        }
    }

    #[test]
    fn a_drag_moves_the_divider_to_the_pointer() {
        let facts = split_facts();
        let (sizes, outer) = drag_action(
            Drag { divider: Divider::LeftColumn, grab: 0 },
            55,
            5,
            PaneSizes::default(),
            facts,
        );
        assert_eq!(outer, 56);
        assert_eq!(sizes, PaneSizes { left_column: Some(56), ..PaneSizes::default() });
    }

    #[test]
    fn a_drag_keeps_the_grabbed_cell_under_the_pointer() {
        let facts = split_facts();
        let (sizes, outer) = drag_action(
            Drag { divider: Divider::LeftColumn, grab: 1 },
            55,
            5,
            PaneSizes::default(),
            facts,
        );
        assert_eq!(outer, 55);
        assert_eq!(sizes.left_column, Some(55));
    }

    #[test]
    fn a_drag_past_a_floor_stops_at_the_floor() {
        let facts = split_facts();
        let (sizes, outer) =
            drag_action(Drag { divider: Divider::LeftColumn, grab: 0 }, 2, 5, PaneSizes::default(), facts);
        assert_eq!(outer, crate::ui::MIN_PANE_COLUMNS);
        assert_eq!(sizes.left_column, Some(crate::ui::MIN_PANE_COLUMNS));
    }

    #[test]
    fn a_drag_past_a_ceiling_stops_at_the_ceiling() {
        let facts = split_facts();
        let (sizes, outer) = drag_action(
            Drag { divider: Divider::LeftColumn, grab: 0 },
            250,
            5,
            PaneSizes::default(),
            facts,
        );
        let ceiling = facts.width - crate::ui::MIN_PANE_COLUMNS;
        assert_eq!(outer, ceiling);
        assert_eq!(sizes.left_column, Some(ceiling));
    }

    #[test]
    fn a_pointer_above_the_pane_does_not_wrap_the_size() {
        let facts = split_facts();
        let (sizes, outer) =
            drag_action(Drag { divider: Divider::SplitFleet, grab: 0 }, 5, 0, PaneSizes::default(), facts);
        assert_eq!(outer, crate::ui::MIN_PANE_ROWS, "no u16 wrap above the pane's own origin");
        assert_eq!(sizes.split_fleet_rows, Some(crate::ui::MIN_PANE_ROWS));
    }

    #[test]
    fn each_divider_writes_its_own_stored_size() {
        let split = split_facts();
        let (sizes, _) =
            drag_action(Drag { divider: Divider::LeftColumn, grab: 0 }, 55, 5, PaneSizes::default(), split);
        assert!(sizes.split_fleet_rows.is_none() && sizes.stacked_fleet_rows.is_none());

        let (sizes, outer) =
            drag_action(Drag { divider: Divider::SplitFleet, grab: 0 }, 5, 12, PaneSizes::default(), split);
        assert_eq!(sizes.split_fleet_rows, Some(outer));
        assert!(sizes.left_column.is_none() && sizes.stacked_work_rows.is_none());

        let stacked = stacked_facts();
        let (sizes, outer) = drag_action(
            Drag { divider: Divider::StackedFleet, grab: 0 },
            5,
            12,
            PaneSizes::default(),
            stacked,
        );
        assert_eq!(sizes.stacked_fleet_rows, Some(outer));
        assert!(sizes.stacked_work_rows.is_none());

        let (sizes, outer) = drag_action(
            Drag { divider: Divider::StackedWork, grab: 0 },
            5,
            20,
            PaneSizes::default(),
            stacked,
        );
        assert_eq!(sizes.stacked_work_rows, Some(outer));
        assert!(sizes.stacked_fleet_rows.is_none());
    }

    #[test]
    fn a_divider_size_is_worded_in_one_place() {
        assert_eq!(size_notice(Divider::LeftColumn, 56), "left column 56 cells");
        assert_eq!(size_notice(Divider::SplitFleet, 16), "Fleet 16 rows");
        assert_eq!(size_notice(Divider::StackedFleet, 16), "Fleet 16 rows");
        assert_eq!(size_notice(Divider::StackedWork, 12), "Work 12 rows");

        assert_eq!(
            reset_notice(Divider::LeftColumn, 100),
            format!("left column back to {} cells", crate::ui::LEFT_COLUMN)
        );
        assert_eq!(
            reset_notice(Divider::LeftColumn, 140),
            format!("left column back to {} cells", crate::ui::WIDE_LEFT_COLUMN),
            "the sentence names the number the reset actually produces"
        );
        assert_eq!(reset_notice(Divider::SplitFleet, 100), "Fleet back to its own height");
        assert_eq!(reset_notice(Divider::StackedWork, 100), "Work back to its own height");
    }

    #[test]
    fn resetting_one_divider_clears_that_divider_alone() {
        let sizes = PaneSizes {
            left_column: Some(56),
            split_fleet_rows: Some(16),
            ..PaneSizes::default()
        };
        let (after, notice) = reset_divider(Divider::LeftColumn, sizes, 140);
        assert_eq!(after.left_column, None);
        assert_eq!(after.split_fleet_rows, Some(16), "the other divider is untouched");
        assert_eq!(notice, reset_notice(Divider::LeftColumn, 140));
        assert_eq!(notice, "left column back to 52 cells", "on a window that can spare it");
    }

    #[test]
    fn resetting_a_divider_that_has_not_moved_says_so() {
        let (after, notice) = reset_divider(Divider::LeftColumn, PaneSizes::default(), 140);
        assert_eq!(after, PaneSizes::default());
        assert_eq!(notice, "panes are already at their default sizes");
    }

    fn mouse_press(column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn dragged(column: u16, row: u16) -> MouseEvent {
        MouseEvent { kind: MouseEventKind::Drag(MouseButton::Left), column, row, ..mouse_press(0, 0) }
    }

    fn released(column: u16, row: u16) -> MouseEvent {
        MouseEvent { kind: MouseEventKind::Up(MouseButton::Left), column, row, ..mouse_press(0, 0) }
    }

    fn copy_snapshot(pane: PaneFocus, lines: &[&str], scroll: usize) -> CopySnapshot {
        CopySnapshot {
            pane,
            body: Rect::new(1, 1, 20, 2),
            document: lines.iter().map(|line| Line::from((*line).to_string())).collect(),
            scroll,
            viewport_lines: 2,
        }
    }

    fn wheel(up: bool, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: if up { MouseEventKind::ScrollUp } else { MouseEventKind::ScrollDown },
            column,
            row,
            ..mouse_press(0, 0)
        }
    }

    fn no_metrics() -> Metrics {
        let pane = PaneMetrics { content_lines: 0, viewport_lines: 0, inner_width: 0 };
        Metrics { fleet: pane, work: pane, session: pane }
    }

    /// An `App` whose layout is `split_facts()`, which is what the mouse hit-tests against.
    fn mouse_app() -> App {
        let mut app = App::new();
        app.note_layout(split_facts());
        app
    }

    #[test]
    fn copy_extracts_reversed_multiline_ranges_on_terminal_cells() {
        let snapshot = copy_snapshot(PaneFocus::Work, &["alpha", "beta", "gamma"], 0);
        let mut selection =
            CopySelection::new(snapshot, (5, 2), Instant::now()).expect("copy starts on text");
        selection.update_pointer((2, 1));
        assert_eq!(selection.text(), "lpha\nbeta");
    }

    #[test]
    fn copy_snaps_wide_character_endpoints_as_one_cell_range() {
        let snapshot = copy_snapshot(PaneFocus::Session, &["A界Z"], 0);
        let mut selection =
            CopySelection::new(snapshot, (2, 1), Instant::now()).expect("copy starts on text");
        selection.update_pointer((3, 1));
        assert_eq!(selection.text(), "界");

        selection.update_pointer((4, 1));
        assert_eq!(selection.text(), "界Z");
    }

    #[test]
    fn copy_drops_trailing_structural_spaces_from_displayed_rows() {
        let snapshot = copy_snapshot(PaneFocus::Work, &["word   "], 0);
        let mut selection =
            CopySelection::new(snapshot, (1, 1), Instant::now()).expect("copy starts on text");
        selection.update_pointer((19, 1));
        assert_eq!(selection.text(), "word");
    }

    #[test]
    fn active_copy_scrolls_only_the_captured_source_and_retains_its_text() {
        let base = Instant::now();
        let mut selection = CopySelection::new(
            copy_snapshot(PaneFocus::Fleet, &["zero", "one", "two", "three", "four"], 1),
            (1, 1),
            base,
        )
        .expect("copy starts on text");
        selection.update_pointer((5, 3));
        selection.advance(base + COPY_AUTOSCROLL_INTERVAL);
        assert_eq!(selection.snapshot.scroll, 2);
        assert_eq!(selection.current.line, 3);
        assert_eq!(selection.text(), "one\ntwo\nthree");

        let mut app = App::new();
        app.copy = Some(selection);
        app.finish_refresh(Ok(vec![row("replacement")]), at(10));
        assert_eq!(
            app.copy.as_ref().expect("copy survives refresh").text(),
            "one\ntwo\nthree"
        );
    }

    #[test]
    fn copy_mode_drag_returns_copy_without_changing_focus_or_regular_selection_state() {
        let mut app = mouse_app();
        app.focus = PaneFocus::Session;
        let snapshot = copy_snapshot(PaneFocus::Fleet, &["first", "second"], 0);
        app.on_key(key(KeyCode::Char('c')), 10, at(0));

        assert_eq!(
            app.on_mouse(
                mouse_press(1, 1),
                no_metrics(),
                Some(snapshot),
                at(0),
            ),
            AppAction::None
        );
        app.on_mouse(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 5,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
            no_metrics(),
            None,
            at(0),
        );
        assert_eq!(
            app.on_mouse(
                MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    column: 5,
                    row: 2,
                    modifiers: KeyModifiers::NONE,
                },
                no_metrics(),
                None,
                at(0),
            ),
            AppAction::Copy("first\nsecon".into())
        );
        assert_eq!(app.focus, PaneFocus::Session);
        assert!(app.drag.is_none());
        assert!(!app.copy_mode, "copy mode ends once the selection is copied");
    }

    #[test]
    fn a_completed_session_copy_is_released_for_the_next_session_view() {
        let mut app = App::new();
        let mut copy = CopySelection::new(
            copy_snapshot(PaneFocus::Session, &["copied"], 0),
            (1, 1),
            Instant::now(),
        )
        .expect("copy starts on text");
        copy.complete();
        app.copy = Some(copy);

        app.set_session_view(SessionView::Live {
            lines: vec![Line::from("new session output")],
            cursor: (0, 0),
            back: 0,
        });

        assert!(app.copy.is_none(), "a completed snapshot cannot freeze Session");
        assert!(
            matches!(&app.session.view, SessionView::Live { lines, .. } if lines[0].to_string() == "new session output")
        );
    }

    #[test]
    fn copy_mode_click_without_a_snapshot_does_not_start_or_clear_copy() {
        let mut app = mouse_app();
        let mut retained = CopySelection::new(
            copy_snapshot(PaneFocus::Fleet, &["retained"], 0),
            (1, 1),
            Instant::now(),
        )
        .expect("copy starts on text");
        retained.update_pointer((8, 1));
        app.copy = Some(retained);
        app.on_key(key(KeyCode::Char('c')), 10, at(0));
        app.on_mouse(mouse_press(1, 1), no_metrics(), None, at(0));
        assert_eq!(
            app.copy.as_ref().map(CopySelection::text),
            Some("retained".to_string())
        );
    }

    #[test]
    fn a_plain_drag_only_starts_a_copy_after_entering_copy_mode() {
        let mut app = mouse_app();
        let snapshot = copy_snapshot(PaneFocus::Fleet, &["first"], 0);

        app.on_mouse(mouse_press(1, 1), no_metrics(), Some(snapshot.clone()), at(0));
        assert!(app.copy.is_none(), "ordinary clicks retain their existing behavior");

        app.on_key(key(KeyCode::Char('c')), 10, at(0));
        app.on_mouse(mouse_press(1, 1), no_metrics(), Some(snapshot), at(0));
        assert!(app.copy.is_some(), "copy mode owns the next plain drag");
    }

    #[test]
    fn pressing_a_divider_and_dragging_moves_it_and_says_so() {
        let mut app = mouse_app();
        let facts = split_facts();
        app.on_mouse(mouse_press(facts.left_column - 1, 5), no_metrics(), None, at(0));
        assert!(app.drag.is_some(), "the press started a drag");
        assert_eq!(app.notice, None, "a press that has moved nothing says nothing");

        app.on_mouse(dragged(55, 5), no_metrics(), None, at(0));
        assert_eq!(app.panes.left_column, Some(56));
        assert_eq!(app.notice.as_deref(), Some("left column 56 cells"));
    }

    #[test]
    fn a_press_that_is_not_on_a_divider_cancels_any_drag() {
        let mut app = mouse_app();
        let facts = split_facts();
        app.on_mouse(mouse_press(facts.left_column - 1, 5), no_metrics(), None, at(0));
        app.on_mouse(mouse_press(5, facts.fleet.y + 1), no_metrics(), None, at(0));
        assert!(app.drag.is_none());

        app.on_mouse(dragged(55, 5), no_metrics(), None, at(0));
        assert_eq!(app.panes.left_column, None, "a drag with no press behind it moves nothing");
    }

    #[test]
    fn a_drag_with_no_press_behind_it_moves_nothing() {
        let mut app = mouse_app();
        app.on_mouse(dragged(55, 5), no_metrics(), None, at(0));
        assert_eq!(app.panes, PaneSizes::default());
        assert_eq!(app.notice, None);
    }

    #[test]
    fn letting_go_of_a_divider_leaves_the_size_on_the_screen() {
        let mut app = mouse_app();
        let facts = split_facts();
        app.on_mouse(mouse_press(facts.left_column - 1, 5), no_metrics(), None, at(0));
        app.on_mouse(dragged(55, 5), no_metrics(), None, at(0));
        app.on_mouse(released(55, 5), no_metrics(), None, at(0));
        assert_eq!(
            app.notice.as_deref(),
            Some("left column 56 cells"),
            "the notice is cleared by the next KEYSTROKE, and a release is not one"
        );
    }

    #[test]
    fn a_release_ends_the_drag_and_leaves_the_double_click_memory() {
        let mut app = mouse_app();
        let facts = split_facts();
        let at = at(0);
        app.on_mouse(mouse_press(facts.left_column - 1, 5), no_metrics(), None, at);
        app.on_mouse(released(facts.left_column - 1, 5), no_metrics(), None, at);
        assert!(app.drag.is_none());

        // The next press inside the window is still the second half of a double-click.
        app.panes = PaneSizes { left_column: Some(56), ..PaneSizes::default() };
        app.on_mouse(
            mouse_press(facts.left_column - 1, 5),
            no_metrics(),
            None,
            at + chrono::Duration::milliseconds(100),
        );
        assert_eq!(app.panes.left_column, None);
    }

    #[test]
    fn a_second_press_on_one_divider_within_the_window_resets_it() {
        let mut app = mouse_app();
        let facts = split_facts();
        let at = at(0);
        app.on_mouse(mouse_press(facts.left_column - 1, 5), no_metrics(), None, at);
        app.on_mouse(dragged(55, 5), no_metrics(), None, at);
        app.on_mouse(released(55, 5), no_metrics(), None, at);
        app.on_mouse(
            mouse_press(facts.left_column - 1, 5),
            no_metrics(),
            None,
            at + chrono::Duration::milliseconds(200),
        );
        assert_eq!(app.panes.left_column, None);
        assert_eq!(
            app.notice.as_deref(),
            Some(format!("left column back to {} cells", crate::ui::LEFT_COLUMN).as_str())
        );
        assert!(app.drag.is_none(), "the reset does not then drag");
    }

    #[test]
    fn a_second_press_after_the_window_starts_a_fresh_drag() {
        let mut app = mouse_app();
        let facts = split_facts();
        let at = at(0);
        app.on_mouse(mouse_press(facts.left_column - 1, 5), no_metrics(), None, at);
        app.panes = PaneSizes { left_column: Some(56), ..PaneSizes::default() };
        app.on_mouse(
            mouse_press(facts.left_column - 1, 5),
            no_metrics(),
            None,
            at + chrono::Duration::milliseconds(DOUBLE_CLICK_MS + 1),
        );
        assert_eq!(app.panes.left_column, Some(56), "nothing was reset");
        assert!(app.drag.is_some());
    }

    #[test]
    fn a_double_click_on_a_divider_that_has_not_moved_says_so() {
        let mut app = mouse_app();
        let facts = split_facts();
        let at = at(0);
        app.on_mouse(mouse_press(facts.left_column - 1, 5), no_metrics(), None, at);
        app.on_mouse(
            mouse_press(facts.left_column - 1, 5),
            no_metrics(),
            None,
            at + chrono::Duration::milliseconds(100),
        );
        assert_eq!(app.notice.as_deref(), Some("panes are already at their default sizes"));
    }

    #[test]
    fn three_presses_are_a_double_click_and_then_a_single_one() {
        let mut app = mouse_app();
        let facts = split_facts();
        let at = at(0);
        let column = facts.left_column - 1;
        app.on_mouse(mouse_press(column, 5), no_metrics(), None, at);
        app.on_mouse(mouse_press(column, 5), no_metrics(), None, at + chrono::Duration::milliseconds(100));
        app.panes = PaneSizes { left_column: Some(56), ..PaneSizes::default() };
        app.on_mouse(mouse_press(column, 5), no_metrics(), None, at + chrono::Duration::milliseconds(200));
        assert_eq!(app.panes.left_column, Some(56), "the third press is a fresh single one");
        assert!(app.drag.is_some());
    }

    #[test]
    fn a_mouse_event_does_nothing_while_a_prompt_is_up() {
        let mut app = mouse_app();
        let facts = split_facts();
        app.set_notice("something gold".to_string());
        app.quit_refusal = Some(vec!["Storm".to_string()]);
        app.on_mouse(mouse_press(facts.left_column - 1, 5), no_metrics(), None, at(0));
        assert!(app.drag.is_none());
        assert_eq!(app.notice.as_deref(), Some("something gold"), "a modal's own text survives");
    }

    fn some_metrics() -> Metrics {
        let pane = PaneMetrics { content_lines: 200, viewport_lines: 8, inner_width: 38 };
        Metrics { fleet: pane, work: pane, session: pane }
    }

    #[test]
    fn the_wheel_over_an_unfocused_pane_scrolls_it_and_leaves_focus_alone() {
        let mut app = mouse_app();
        let facts = split_facts();
        app.set_focus(PaneFocus::Fleet);
        app.on_mouse(wheel(false, facts.session.x + 5, facts.session.y + 2), some_metrics(), None, at(0));
        assert_eq!(app.session.scroll, WHEEL_LINES);
        assert_eq!(app.focus, PaneFocus::Fleet, "the wheel never moves focus");

        app.on_mouse(wheel(true, facts.session.x + 5, facts.session.y + 2), some_metrics(), None, at(0));
        assert_eq!(app.session.scroll, 0);
    }

    /// Over a live session the wheel scrolls back through what it kept, as PgUp does, rather
    /// than the offset a live pane is never drawn at.
    #[test]
    fn the_wheel_over_a_live_session_asks_for_its_history() {
        let mut app = mouse_app();
        let facts = split_facts();
        app.set_session_view(SessionView::Live { lines: vec![], cursor: (0, 0), back: 0 });
        app.on_mouse(wheel(true, facts.session.x + 5, facts.session.y + 2), some_metrics(), None, at(0));
        app.on_mouse(wheel(true, facts.session.x + 5, facts.session.y + 2), some_metrics(), None, at(0));
        app.on_mouse(wheel(false, facts.session.x + 5, facts.session.y + 2), some_metrics(), None, at(0));

        assert_eq!(app.session.take_nudge(), WHEEL_LINES as isize, "back is up the page");
        assert_eq!(app.session.take_nudge(), 0, "and taken once");
    }

    #[test]
    fn the_wheel_over_fleet_moves_the_selection_one_row() {
        let mut app = mouse_app();
        let facts = split_facts();
        app.finish_refresh(Ok(vec![row("Xavier"), row("Beast"), row("Storm")]), at(0));
        app.set_focus(PaneFocus::Session);
        app.on_mouse(wheel(false, 5, facts.fleet.y + 2), some_metrics(), None, at(0));
        assert_eq!(app.selected.as_deref(), Some("Beast"), "one row per notch, not three");
        assert_eq!(app.focus, PaneFocus::Session);

        app.on_mouse(wheel(true, 5, facts.fleet.y + 2), some_metrics(), None, at(0));
        assert_eq!(app.selected.as_deref(), Some("Xavier"));
    }

    #[test]
    fn the_wheel_over_work_moves_the_cursor_one_row() {
        let mut app = mouse_app();
        let facts = split_facts();
        app.set_focus(PaneFocus::Fleet);
        app.finish_sweep_refresh(
            Ok(vec![judged("unassign"), judged("recheck"), judged("epic")]),
            at(0),
        );
        assert_eq!(app.work_cursor, Some(WorkCursor::Finding("unassign:cb-a".into())));
        app.on_mouse(wheel(false, 5, facts.work.y + 2), some_metrics(), None, at(0));
        assert_eq!(app.work_cursor, Some(WorkCursor::Finding("recheck:cb-b".into())));
        assert_eq!(app.focus, PaneFocus::Fleet, "still no focus change");
        app.on_mouse(wheel(true, 5, facts.work.y + 2), some_metrics(), None, at(0));
        assert_eq!(app.work_cursor, Some(WorkCursor::Finding("unassign:cb-a".into())));
    }

    #[test]
    fn the_wheel_over_work_scrolls_the_pane_when_there_is_no_cursor_to_move() {
        let mut app = mouse_app();
        let facts = split_facts();
        app.on_mouse(wheel(false, 5, facts.work.y + 2), some_metrics(), None, at(0));
        assert_eq!(app.work.scroll, 1, "the fallback the Work arms of `on_key` have");
        app.on_mouse(wheel(true, 5, facts.work.y + 2), some_metrics(), None, at(0));
        assert_eq!(app.work.scroll, 0);
    }

    #[test]
    fn the_wheel_over_a_divider_does_nothing() {
        let mut app = mouse_app();
        let facts = split_facts();
        app.on_mouse(wheel(false, facts.left_column - 1, 5), some_metrics(), None, at(0));
        assert_eq!(app.work.scroll, 0);
        assert_eq!(app.session.scroll, 0);
        assert_eq!(app.panes, PaneSizes::default());
    }

    #[test]
    fn a_pointer_that_only_moves_clears_no_notice() {
        let mut app = mouse_app();
        app.set_notice("left column 56 cells".to_string());
        let moved = MouseEvent { kind: MouseEventKind::Moved, ..mouse_press(5, 5) };
        app.on_mouse(moved, some_metrics(), None, at(0));
        assert_eq!(app.notice.as_deref(), Some("left column 56 cells"));

        // And neither does a button this view does not act on.
        let right = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            ..mouse_press(5, 5)
        };
        app.on_mouse(right, some_metrics(), None, at(0));
        assert_eq!(app.notice.as_deref(), Some("left column 56 cells"));
    }

    #[test]
    fn a_chord_moves_one_divider_by_one_cell_or_row() {
        let out = resize_action(
            Resize::Wider,
            PaneSizes::default(),
            PaneFocus::Fleet,
            split_facts(),
        );
        assert_eq!(out.sizes.left_column, Some(41));
        assert_eq!(out.notice.as_deref(), Some("left column 41 cells"));

        let out =
            resize_action(Resize::Taller, PaneSizes::default(), PaneFocus::Work, split_facts());
        assert_eq!(out.sizes.split_fleet_rows, Some(11));
        assert_eq!(out.notice.as_deref(), Some("Fleet 11 rows"));
    }

    #[test]
    fn a_chord_at_the_floor_moves_nothing_and_says_so() {
        let facts = LayoutFacts { left_column: crate::ui::MIN_PANE_COLUMNS, ..split_facts() };
        let sizes = PaneSizes { left_column: Some(crate::ui::MIN_PANE_COLUMNS), ..Default::default() };
        let out = resize_action(Resize::Narrower, sizes, PaneFocus::Fleet, facts);
        assert_eq!(out.sizes, sizes, "nothing moved");
        assert_eq!(out.notice.as_deref(), Some("left column is as narrow as it goes"));

        let facts = LayoutFacts { fleet_rows: crate::ui::MIN_PANE_ROWS, ..split_facts() };
        let out = resize_action(Resize::Shorter, PaneSizes::default(), PaneFocus::Fleet, facts);
        assert_eq!(out.sizes, PaneSizes::default());
        assert_eq!(out.notice.as_deref(), Some("Fleet is as short as it goes"));
    }

    #[test]
    fn a_chord_at_the_ceiling_moves_nothing_and_says_so() {
        // 120 wide: the left column may reach `120 - MIN_PANE_COLUMNS`.
        let ceiling = 120 - crate::ui::MIN_PANE_COLUMNS;
        let facts = LayoutFacts { left_column: ceiling, ..split_facts() };
        let out = resize_action(Resize::Wider, PaneSizes::default(), PaneFocus::Fleet, facts);
        assert_eq!(out.sizes, PaneSizes::default());
        assert_eq!(out.notice.as_deref(), Some("left column is as wide as it goes"));

        // 29 rows in the column: Fleet may reach `29 - MIN_PANE_ROWS`.
        let tallest = 29 - crate::ui::MIN_PANE_ROWS;
        let facts = LayoutFacts { fleet_rows: tallest, ..split_facts() };
        let out = resize_action(Resize::Taller, PaneSizes::default(), PaneFocus::Fleet, facts);
        assert_eq!(out.sizes, PaneSizes::default());
        assert_eq!(out.notice.as_deref(), Some("Fleet is as tall as it goes"));
    }

    #[test]
    fn widening_says_there_is_nothing_to_widen_while_the_panes_are_stacked() {
        for resize in [Resize::Narrower, Resize::Wider] {
            let out =
                resize_action(resize, PaneSizes::default(), PaneFocus::Fleet, stacked_facts());
            assert_eq!(out.sizes, PaneSizes::default());
            assert_eq!(
                out.notice.as_deref(),
                Some("nothing to widen while the panes are stacked")
            );
        }
    }

    #[test]
    fn stacked_chords_move_the_divider_below_the_focused_pane() {
        let out =
            resize_action(Resize::Taller, PaneSizes::default(), PaneFocus::Fleet, stacked_facts());
        assert_eq!(out.sizes.stacked_fleet_rows, Some(10));
        assert_eq!(out.sizes.stacked_work_rows, None);
        assert_eq!(out.notice.as_deref(), Some("Fleet 10 rows"));

        let out =
            resize_action(Resize::Shorter, PaneSizes::default(), PaneFocus::Work, stacked_facts());
        assert_eq!(out.sizes.stacked_work_rows, Some(7));
        assert_eq!(out.sizes.stacked_fleet_rows, None);
        assert_eq!(out.notice.as_deref(), Some("Work 7 rows"));
    }

    #[test]
    fn from_session_focus_while_stacked_there_is_nothing_below_to_move() {
        for resize in [Resize::Shorter, Resize::Taller] {
            let out =
                resize_action(resize, PaneSizes::default(), PaneFocus::Session, stacked_facts());
            assert_eq!(out.sizes, PaneSizes::default());
            assert_eq!(out.notice.as_deref(), Some("nothing below Session to move"));
        }
    }

    #[test]
    fn focus_does_not_choose_a_divider_in_the_split_layout() {
        // Fleet sits over Work in one column and Session beside them, so there is exactly one
        // horizontal divider and one vertical one whatever holds the keyboard.
        for focus in [PaneFocus::Fleet, PaneFocus::Work, PaneFocus::Session] {
            let out = resize_action(Resize::Taller, PaneSizes::default(), focus, split_facts());
            assert_eq!(out.sizes.split_fleet_rows, Some(11), "from {focus:?}");
            let out = resize_action(Resize::Narrower, PaneSizes::default(), focus, split_facts());
            assert_eq!(out.sizes.left_column, Some(39), "from {focus:?}");
        }
    }

    #[test]
    fn reset_says_so_when_no_divider_has_moved() {
        let out =
            resize_action(Resize::Reset, PaneSizes::default(), PaneFocus::Fleet, split_facts());
        assert_eq!(out.sizes, PaneSizes::default());
        assert_eq!(out.notice.as_deref(), Some("panes are already at their default sizes"));
    }

    #[test]
    fn reset_puts_every_divider_back() {
        let sizes = PaneSizes {
            left_column: Some(56),
            split_fleet_rows: Some(16),
            stacked_fleet_rows: Some(9),
            stacked_work_rows: Some(8),
        };
        let out = resize_action(Resize::Reset, sizes, PaneFocus::Fleet, split_facts());
        assert_eq!(out.sizes, PaneSizes::default());
        assert_eq!(out.notice.as_deref(), Some("panes back to their default sizes"));
    }

    #[test]
    fn a_chord_decides_nothing_while_the_screen_is_too_small() {
        let sizes = PaneSizes { left_column: Some(56), ..Default::default() };
        for resize in
            [Resize::Narrower, Resize::Wider, Resize::Shorter, Resize::Taller, Resize::Reset]
        {
            let out = resize_action(resize, sizes, PaneFocus::Fleet, LayoutFacts::default());
            assert_eq!(out.sizes, sizes, "{resize:?} changed nothing");
            assert_eq!(out.notice, None, "{resize:?} said nothing");
        }
    }

    fn chord(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::SHIFT)
    }

    fn ctrl(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::CONTROL)
    }

    #[test]
    fn view_keys_are_the_pane_keys_and_the_five_resize_chords() {
        for code in [KeyCode::Left, KeyCode::Right, KeyCode::Up, KeyCode::Down, KeyCode::Home] {
            assert!(is_view_key(chord(code)), "Shift-{code:?} moves a divider");
            assert!(!is_view_key(key(code)), "a plain {code:?} is the pane's own");
            assert!(
                !is_view_key(ctrl(code)),
                "Ctrl-{code:?} is nobody's now and reaches a hosted agent"
            );
            assert!(
                !is_view_key(KeyEvent::new(code, KeyModifiers::CONTROL | KeyModifiers::SHIFT)),
                "Ctrl-Shift-{code:?} carries a second modifier and is not a resize"
            );
            assert!(
                !is_view_key(KeyEvent::new(code, KeyModifiers::ALT)),
                "Alt-{code:?} still reaches a hosted agent"
            );
        }
        for code in [KeyCode::F(1), KeyCode::F(2), KeyCode::F(3)] {
            assert!(is_view_key(key(code)), "{code:?} moves focus");
        }
        assert!(!is_view_key(key(KeyCode::Tab)), "`Tab` is the agent's");
        assert!(!is_view_key(key(KeyCode::BackTab)), "`Shift-Tab` is the agent's");
        assert!(is_view_key(key(KeyCode::F(4))), "F4 opens Team decisions (cb-zeih.1)");
        for code in [KeyCode::F(5), KeyCode::Char('x'), KeyCode::Char('D')] {
            assert!(!is_view_key(key(code)), "{code:?} is the agent's");
            assert!(!is_view_key(chord(code)), "and so is Shift-{code:?}");
        }
    }

    fn rule_change(fingerprint: &str, kind: &str, pr: u64) -> crate::team_decisions::Change {
        crate::team_decisions::parse_change(&format!(
            r#"{{"fingerprint":"{fingerprint}","kind":"{kind}","pr":{pr},"head":"h","bead":"cb-x","files":[".cerebro/security.md"],"diff":"+x","lines":1,"at":"2026-12-01T10:00:00Z"}}"#
        ))
        .unwrap()
    }

    fn with_rule_queue(changes: Vec<crate::team_decisions::Change>) -> App {
        let mut app = App::new();
        app.focus = PaneFocus::Fleet;
        assert!(app.begin_decisions_refresh(Instant::now()));
        app.finish_decisions_refresh(Ok(crate::team_decisions::derive(changes, &[])), at(0));
        app
    }

    fn shift(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::SHIFT)
    }

    #[test]
    fn d_opens_team_decisions_and_esc_comes_back_to_the_same_place() {
        let mut app = with_rule_queue(vec![rule_change("a", "rules", 1)]);
        app.on_key(key(KeyCode::Down), 10, at(0));
        let before = (app.focus, app.selected.clone());
        assert_eq!(app.on_key(shift('D'), 10, at(0)), AppAction::RefreshDecisions, "opening reads the queue at once");
        assert!(app.decisions.open);
        assert!(!app.decisions.from_session);
        assert_eq!(app.on_decisions_key(key(KeyCode::Char('q'))), AppAction::None);
        assert!(!app.quit, "q is the screen's while it is open");
        app.on_decisions_key(key(KeyCode::Esc));
        assert!(!app.decisions.open);
        assert_eq!((app.focus, app.selected.clone()), before);
    }

    #[test]
    fn approving_a_rule_change_asks_for_the_decision_to_be_recorded() {
        let mut app = with_rule_queue(vec![rule_change("a", "rules", 1)]);
        app.on_key(key(KeyCode::F(4)), 10, at(0));
        assert!(app.decisions.open, "F4 opens it from any focus");
        app.on_decisions_key(key(KeyCode::Enter));
        assert_eq!(
            app.on_decisions_key(key(KeyCode::Char('a'))),
            AppAction::RecordDecision {
                fingerprint: "a".into(),
                verdict: crate::team_decisions::Verdict::Approved
            }
        );
        assert_eq!(app.on_decisions_key(key(KeyCode::Char('g'))), AppAction::RefreshDecisions);
    }

    #[test]
    fn the_open_screen_takes_the_keyboard_from_a_live_session() {
        let mut app = App::new();
        app.focus = PaneFocus::Session;
        app.session.view = SessionView::Live {
            lines: Vec::new(),
            cursor: (0, 0),
            back: 0,
        };
        assert!(app.session_has_keyboard());
        app.on_key(key(KeyCode::F(4)), 10, at(0));
        assert!(app.decisions.from_session);
        assert!(!app.session_has_keyboard(), "keys go to the screen while it is open");
        app.on_decisions_key(key(KeyCode::Esc));
        assert!(app.session_has_keyboard(), "Esc gives the keyboard back to the session");
    }

    #[test]
    fn the_rule_queue_has_its_own_cadence() {
        let mut app = App::new();
        let now = Instant::now();
        assert!(app.decisions_due(now));
        assert!(app.begin_decisions_refresh(now));
        assert!(!app.begin_decisions_refresh(now), "one read in flight");
        app.finish_decisions_refresh(Ok(Default::default()), at(0));
        assert!(!app.decisions_due(now));
        assert!(app.decisions_due(now + DECISIONS_REFRESH_INTERVAL));
    }

    fn seeded(focus: PaneFocus) -> App {
        let mut app = App::new();
        app.focus = focus;
        app.note_layout(split_facts());
        app
    }

    #[test]
    fn shift_arrows_resize_from_every_focus() {
        for focus in [PaneFocus::Fleet, PaneFocus::Work, PaneFocus::Session] {
            let mut app = seeded(focus);
            assert_eq!(app.on_key(chord(KeyCode::Right), 10, at(0)), AppAction::None);
            assert_eq!(app.panes.left_column, Some(41), "from {focus:?}");
            assert_eq!(app.notice.as_deref(), Some("left column 41 cells"));

            let mut app = seeded(focus);
            app.on_key(chord(KeyCode::Down), 10, at(0));
            assert_eq!(app.panes.split_fleet_rows, Some(11), "from {focus:?}");
        }
    }

    #[test]
    fn shift_home_puts_every_divider_back() {
        let mut app = seeded(PaneFocus::Fleet);
        app.on_key(chord(KeyCode::Right), 10, at(0));
        app.on_key(chord(KeyCode::Down), 10, at(0));
        assert!(!app.panes.is_default(), "two dividers moved");

        app.on_key(chord(KeyCode::Home), 10, at(0));
        assert!(app.panes.is_default());
        assert_eq!(app.notice.as_deref(), Some("panes back to their default sizes"));
    }

    /// The plain-arrow arms of `on_key` gate on focus and not on modifiers, so the resize arm has
    /// to sit before the match - and must not swallow the scroll keys on its way past.
    #[test]
    fn a_plain_arrow_still_scrolls_its_own_pane() {
        let mut app = seeded(PaneFocus::Session);
        app.session.scroll = 4;
        app.on_key(key(KeyCode::Up), 10, at(0));
        assert_eq!(app.session.scroll, 3, "the plain arrow scrolled");
        assert!(app.panes.is_default(), "and moved no divider");
    }

    /// The set held back from a hosted agent is exactly the set that moves focus.
    #[test]
    fn pane_keys_are_f1_to_f3() {
        for code in [KeyCode::F(1), KeyCode::F(2), KeyCode::F(3)] {
            assert!(is_pane_key(code), "{code:?} moves focus");
        }
        assert!(!is_pane_key(KeyCode::Tab), "`Tab` is the agent's");
        assert!(!is_pane_key(KeyCode::BackTab), "`Shift-Tab` is the agent's");
        for code in [KeyCode::F(4), KeyCode::Char('x'), KeyCode::Enter, KeyCode::Up] {
            assert!(!is_pane_key(code), "{code:?} does not move focus");
        }
    }

    /// F1/F2/F3 land on their named pane whatever the focus was.
    #[test]
    fn f1_f2_f3_focus_fleet_work_and_session_from_any_focus() {
        for start in [PaneFocus::Fleet, PaneFocus::Work, PaneFocus::Session] {
            for (n, expected) in
                [(1, PaneFocus::Fleet), (2, PaneFocus::Work), (3, PaneFocus::Session)]
            {
                let mut app = App::new();
                app.focus = start;
                assert_eq!(app.on_key(key(KeyCode::F(n)), 10, at(0)), AppAction::None);
                assert_eq!(app.focus, expected, "F{n} from {start:?}");
            }
            // And a function key that names no pane falls through to the default arm: `on_key`
            // acts on exactly the set `is_pane_key` withholds, which is what the invariant on
            // `from_function_key` claims.
            for n in [0, 5, 12] {
                let mut app = App::new();
                app.focus = start;
                assert_eq!(app.on_key(key(KeyCode::F(n)), 10, at(0)), AppAction::None);
                assert_eq!(app.focus, start, "F{n} names no pane and moves no focus");
            }
        }
    }

    /// The key for the focused pane is a silent no-op, and F3 is `Tab`-shaped: it keeps a pinned
    /// bead, unlike `Enter` under Fleet focus.
    #[test]
    fn a_function_key_for_the_focused_pane_changes_nothing() {
        let mut app = document_app();
        cursor_on_first_bead(&mut app);
        app.on_key(key(KeyCode::Enter), 10, at(0));
        app.focus = PaneFocus::Work;
        app.work.scroll = 4;
        app.session.scroll = 7;
        app.fleet.scroll = 2;
        app.selected = Some("Storm".to_string());

        assert_eq!(app.on_key(key(KeyCode::F(2)), 10, at(0)), AppAction::None);
        assert_eq!(app.focus, PaneFocus::Work);
        assert_eq!(app.work.scroll, 4);
        assert_eq!(app.session.scroll, 7);
        assert_eq!(app.fleet.scroll, 2);
        assert_eq!(app.selected.as_deref(), Some("Storm"));
        assert!(app.bead_detail().is_some(), "the no-op keeps the pinned bead");
        assert!(app.notice.is_none(), "the no-op reports nothing");

        assert_eq!(app.on_key(key(KeyCode::F(3)), 10, at(0)), AppAction::None);
        assert_eq!(app.focus, PaneFocus::Session);
        assert!(app.bead_detail().is_some(), "F3 is Tab-shaped and keeps the pinned bead");
    }

    /// Arrow and page keys act on the focused pane alone; the boundary clamps within it and never
    /// transfers focus. Under Fleet they move the SELECTION, not that pane's raw offset.
    #[test]
    fn scroll_keys_move_only_the_focused_pane() {
        let mut app = App::new();
        app.on_key(key(KeyCode::Tab), 10, at(0));
        assert_eq!(app.focus, PaneFocus::Work);
        app.on_key(key(KeyCode::PageDown), 6, at(0));
        assert_eq!(app.work.scroll, 6, "the page moves by the focused pane's own viewport");
        assert_eq!(app.fleet.scroll, 0, "the fleet offset is untouched while work is focused");
        assert_eq!(app.session.scroll, 0, "and so is the session's");

        app.on_key(key(KeyCode::Up), 10, at(0));
        assert_eq!(app.work.scroll, 5);

        app.on_key(key(KeyCode::Tab), 10, at(0));
        assert_eq!(app.focus, PaneFocus::Session);
        app.on_key(key(KeyCode::PageDown), 4, at(0));
        assert_eq!(app.session.scroll, 4, "the session pane has its own offset");
        assert_eq!(app.work.scroll, 5, "and work is untouched now that session is focused");
        app.on_key(key(KeyCode::PageUp), 100, at(0));
        assert_eq!(app.session.scroll, 0, "the top is a floor for the session pane too");
        assert_eq!(app.work.scroll, 5);
    }

    /// Under Fleet focus the arrows move the selection, and the pane scrolls by the least that
    /// keeps the selected row's own DOCUMENT line visible.
    #[test]
    fn arrows_move_the_selection_and_scroll_the_fleet_to_follow_it() {
        let mut app = App::new();
        let names = ["A", "B", "C", "D", "E", "F", "G", "H"];
        app.finish_refresh(Ok(names.iter().map(|n| row(n)).collect()), at(0));
        assert_eq!(app.selected.as_deref(), Some("A"));
        assert_eq!(app.fleet.scroll, 0);

        // Three lines of viewport: the heading plus rows A and B are visible at scroll 0, so the
        // selection can reach row B (document line 2) before anything has to move.
        for _ in 0..5 {
            app.on_key(key(KeyCode::Down), 3, at(0));
        }
        assert_eq!(app.selected.as_deref(), Some("F"), "five rows down from A");
        // F is at index 5, document line 6; the least scroll showing line 6 in a 3-line viewport
        // is 4.
        assert_eq!(app.fleet.scroll, 4);
        assert_eq!(app.work.scroll, 0, "the work pane never moves for a fleet key");

        for _ in 0..5 {
            app.on_key(key(KeyCode::Up), 3, at(0));
        }
        assert_eq!(app.selected.as_deref(), Some("A"));
        assert_eq!(app.fleet.scroll, 0, "coming back to the top scrolls back to it");

        // The ends saturate rather than wrapping.
        app.on_key(key(KeyCode::Up), 3, at(0));
        assert_eq!(app.selected.as_deref(), Some("A"));
        app.on_key(key(KeyCode::PageDown), 3, at(0));
        assert_eq!(app.selected.as_deref(), Some("D"), "a page is a viewport of rows");
        app.on_key(key(KeyCode::PageDown), 100, at(0));
        assert_eq!(app.selected.as_deref(), Some("H"), "and it stops at the last row");
        app.on_key(key(KeyCode::PageUp), 100, at(0));
        assert_eq!(app.selected.as_deref(), Some("A"));
    }

    /// With no rows at all there is nothing to select and nothing to move.
    #[test]
    fn selection_keys_do_nothing_without_a_fleet() {
        let mut app = App::new();
        assert_eq!(app.on_key(key(KeyCode::Down), 10, at(0)), AppAction::None);
        assert_eq!(app.selected, None);
        assert_eq!(app.fleet.scroll, 0);
    }

    /// A viewport of one line - what the 40x12 floor gives the Fleet pane in the stacked layout -
    /// must still show the selected ROW rather than the heading above it.
    #[test]
    fn a_one_line_viewport_shows_the_row_and_not_the_heading() {
        let mut app = App::new();
        app.finish_refresh(
            Ok(["A", "B", "C"].iter().map(|n| row(n)).collect()),
            at(0),
        );
        assert_eq!(app.selected.as_deref(), Some("A"));

        // Row A is document line 1, and one visible line can hold the heading or the row, not
        // both: it must be the row.
        app.on_key(key(KeyCode::Down), 1, at(0));
        assert_eq!(app.selected.as_deref(), Some("B"));
        assert_eq!(app.fleet.scroll, 2, "row B, alone, is what the one line shows");
        app.on_key(key(KeyCode::Up), 1, at(0));
        assert_eq!(app.selected.as_deref(), Some("A"));
        assert_eq!(app.fleet.scroll, 1, "and coming back shows row A rather than the heading");
    }

    /// A stale pane's body opens with its retained error and a blank line, so following the
    /// table's own line number would leave the selected row two rows below the fold.
    #[test]
    fn the_follow_scroll_counts_a_stale_panes_own_prefix() {
        let names: Vec<FleetRow> = ["A", "B", "C", "D", "E", "F", "G", "H"]
            .iter()
            .map(|n| row(n))
            .collect();

        let mut fresh = App::new();
        fresh.finish_refresh(Ok(names.clone()), at(0));
        let mut stale = App::new();
        stale.finish_refresh(Ok(names.clone()), at(0));
        stale.finish_refresh(Err(failure()), at(5));
        assert_eq!(stale.selected.as_deref(), Some("A"), "the failure kept the selection");
        // Read the two panes' first-row lines from the bodies themselves rather than from a
        // literal: that is what the constant this replaced always meant.
        let stale_first = body_line_of_row(&fleet_body(&stale.fleet.content), 0).unwrap();
        let fresh_first = body_line_of_row(&fleet_body(&fresh.fleet.content), 0).unwrap();

        for _ in 0..5 {
            fresh.on_key(key(KeyCode::Down), 3, at(0));
            stale.on_key(key(KeyCode::Down), 3, at(0));
        }
        assert_eq!(fresh.selected.as_deref(), stale.selected.as_deref());
        assert_eq!(
            stale.fleet.scroll,
            fresh.fleet.scroll + (stale_first - fresh_first),
            "the stale pane scrolls past its own error and blank line as well"
        );

        // And back up. The fresh pane snaps to the top and brings its heading with it, because
        // three visible lines can hold both. The stale pane's first row is document line 3, so
        // three lines cannot also hold the error, the blank and the heading - least movement puts
        // the row at the top and shows none of them, which is the right trade.
        for _ in 0..5 {
            fresh.on_key(key(KeyCode::Up), 3, at(0));
            stale.on_key(key(KeyCode::Up), 3, at(0));
        }
        assert_eq!(fresh.selected.as_deref(), Some("A"));
        assert_eq!(stale.selected.as_deref(), Some("A"));
        assert_eq!(fresh.fleet.scroll, 0);
        assert_eq!(
            stale.fleet.scroll, stale_first,
            "three visible lines cannot hold the error, the blank, the heading AND the row, so \
             the row is what they show"
        );
    }

    /// Each pane's offset survives a refresh that returns the same content, and each clamps
    /// against its own geometry alone - what a third pane makes easiest to break.
    #[test]
    fn each_pane_preserves_and_clamps_its_own_scroll() {
        let mut app = App::new();
        app.finish_refresh(Ok((0..20).map(|i| row(&format!("A{i}"))).collect()), at(0));
        app.finish_work_refresh(Ok(buckets(&["cb-1", "cb-2"])), at(0));
        app.fleet.scroll = 12;
        app.work.scroll = 3;
        app.session.scroll = 2;

        // Same-sized content: every offset is exactly where it was.
        app.fleet.clamp_scroll(24, 10);
        app.work.clamp_scroll(10, 5);
        app.session.clamp_scroll(6, 3);
        assert_eq!(app.fleet.scroll, 12);
        assert_eq!(app.work.scroll, 3);
        assert_eq!(app.session.scroll, 2);

        // A refresh of either pane that returns the same content does not touch any offset.
        app.finish_refresh(Ok((0..20).map(|i| row(&format!("A{i}"))).collect()), at(5));
        assert_eq!(app.fleet.scroll, 12);
        app.finish_work_refresh(Ok(buckets(&["cb-1", "cb-2"])), at(5));
        assert_eq!(app.work.scroll, 3);
        assert_eq!(app.session.scroll, 2);

        // Only a shorter pane's own content pulls its own offset back, and only as far as its own
        // last full viewport - no other pane's offset moves with it.
        app.finish_work_refresh(Ok(WorkBuckets::default()), at(10));
        app.work.clamp_scroll(2, 10);
        assert_eq!(app.work.scroll, 0);
        assert_eq!(app.fleet.scroll, 12, "the fleet offset is untouched by the work pane shrinking");
        assert_eq!(app.session.scroll, 2, "and so is the session's");

        app.fleet.scroll = 40;
        app.finish_refresh(Ok(vec![row("Xavier")]), at(10));
        app.fleet.clamp_scroll(30, 10);
        assert_eq!(app.fleet.scroll, 20);
        assert_eq!(app.work.scroll, 0, "and the work offset is untouched by the fleet clamping");
        assert_eq!(app.session.scroll, 2);

        // The session's own clamp reaches nothing but the session.
        app.session.clamp_scroll(1, 3);
        assert_eq!(app.session.scroll, 0);
        assert_eq!(app.fleet.scroll, 20);
    }

    #[test]
    fn a_key_press_clears_the_notice() {
        let mut app = App::new();
        app.notice = Some("Storm is no longer on the roster.".into());
        app.on_key(key(KeyCode::Tab), 10, at(0));
        assert_eq!(app.notice, None);

        // A key RELEASE is not a key press, and clears nothing.
        app.notice = Some("Storm is no longer on the roster.".into());
        let mut release = key(KeyCode::Down);
        release.kind = KeyEventKind::Release;
        app.on_key(release, 10, at(0));
        assert!(app.notice.is_some());
    }

    /// The notice slot has had one colour since it existed; a failed release is a fault rather
    /// than news (cb-kcs.5.2, cb-10d.4).
    #[test]
    fn an_error_notice_is_urgent_and_a_plain_one_is_not() {
        let mut app = App::new();
        assert_ne!(app.notice_tone, NoticeTone::Urgent, "nothing is urgent before anything is said");
        app.set_error_notice("Could not remove Rogue's copy for cb-4xz: exit status 2".into());
        assert_eq!(app.notice.as_deref(), Some("Could not remove Rogue's copy for cb-4xz: exit status 2"));
        assert_eq!(app.notice_tone, NoticeTone::Urgent);
        // A plain notice after an urgent one is not urgent: a stale colour is a worse lie than a
        // stale line.
        app.set_notice("Cerebro was asked to rank 2 unranked beads.".into());
        assert_ne!(app.notice_tone, NoticeTone::Urgent);
    }

    fn bd_path() -> &'static std::path::Path {
        std::path::Path::new("/usr/local/bin/bd")
    }

    fn priority_write(id: &str, from: Option<u8>, to: u8) -> WriteRequest {
        WriteRequest::Priority { id: id.into(), from, to, undo: false }
    }

    fn ran(id: &str, from: Option<u8>, to: u8, undo: bool, text: &str) -> WriteAnswer {
        WriteAnswer::Priority {
            id: id.into(),
            from,
            to,
            undo,
            outcome: crate::lifecycle::PriorityOutcome::Ran { text: text.into() },
        }
    }

    fn refused(id: &str, from: Option<u8>, to: u8, undo: bool) -> WriteAnswer {
        WriteAnswer::Priority {
            id: id.into(),
            from,
            to,
            undo,
            outcome: crate::lifecycle::PriorityOutcome::Failed {
                text: format!("bd would not set {id} to P{to}"),
            },
        }
    }

    #[test]
    fn a_write_in_flight_says_so_and_a_late_answer_replaces_it() {
        let mut app = App::new();
        let request = priority_write("cb-x", Some(2), 0);
        app.begin_write(&request, bd_path());
        assert_eq!(app.notice.as_deref(), Some("cb-x: P2 \u{2192} P0\u{2026}"));
        assert_eq!(app.notice_tone, NoticeTone::Pending);
        assert_eq!((app.writes_requested, app.writes_answered), (1, 0));

        let action = app.finish_write(ran("cb-x", Some(2), 0, false, "cb-x: P2 \u{2192} P0"));
        assert_eq!(action, AppAction::RefreshWork);
        assert_eq!(app.notice.as_deref(), Some("cb-x: P2 \u{2192} P0"));
        assert_eq!(app.notice_tone, NoticeTone::News);
        assert_eq!((app.writes_requested, app.writes_answered), (1, 1));
    }

    /// An older write's success must not take the header from the dim line of a write still
    /// running: the screen would say the work is over while it is not.
    #[test]
    fn an_older_answer_does_not_take_the_header_from_a_newer_write() {
        let mut app = App::new();
        app.begin_write(&priority_write("cb-a", Some(2), 0), bd_path());
        app.begin_write(&priority_write("cb-b", Some(3), 1), bd_path());
        assert_eq!(app.notice.as_deref(), Some("cb-b: P3 \u{2192} P1\u{2026}"));

        app.finish_write(ran("cb-a", Some(2), 0, false, "cb-a: P2 \u{2192} P0"));
        assert_eq!(app.notice.as_deref(), Some("cb-b: P3 \u{2192} P1\u{2026}"));
        assert_eq!(app.notice_tone, NoticeTone::Pending);

        app.finish_write(ran("cb-b", Some(3), 1, false, "cb-b: P3 \u{2192} P1"));
        assert_eq!(app.notice.as_deref(), Some("cb-b: P3 \u{2192} P1"));
        assert_eq!(app.notice_tone, NoticeTone::News);
    }

    #[test]
    fn a_failed_write_takes_the_header_whatever_else_is_running() {
        let mut app = App::new();
        app.begin_write(&priority_write("cb-a", Some(2), 0), bd_path());
        app.begin_write(&priority_write("cb-b", Some(3), 1), bd_path());

        let action = app.finish_write(refused("cb-a", Some(2), 0, false));
        assert_eq!(action, AppAction::None, "a refused write asks for no refresh");
        assert_eq!(app.notice.as_deref(), Some("bd would not set cb-a to P0"));
        assert_eq!(app.notice_tone, NoticeTone::Urgent, "no failure is swallowed");
    }

    fn release_answer(outcome: crate::lifecycle::ReleaseOutcome) -> WriteAnswer {
        WriteAnswer::Release {
            name: "Rogue".into(),
            bead: "cb-x".into(),
            cause: crate::lifecycle::GiveBack::DidNotStart,
            outcome,
        }
    }

    #[test]
    fn a_give_back_that_went_back_says_the_agreed_line() {
        let mut app = App::new();
        app.queue_release("Rogue", "cb-x", crate::lifecycle::GiveBack::DidNotStart);
        let request = app.take_outbox().pop().expect("the release was queued");
        app.begin_write(&request, bd_path());
        let text = crate::lifecycle::GiveBack::DidNotStart.notice("Rogue", "cb-x");
        let action = app.finish_write(release_answer(crate::lifecycle::ReleaseOutcome::Returned {
            text: text.clone(),
        }));
        assert_eq!(action, AppAction::RefreshWork);
        assert_eq!(app.notice.as_deref(), Some(text.as_str()));
        assert_eq!(app.notice_tone, NoticeTone::News);
        assert!(app.releasing.is_empty());
    }

    #[test]
    fn a_give_back_that_found_it_elsewhere_says_nothing() {
        let mut app = App::new();
        app.set_notice("before".into());
        app.queue_release("Rogue", "cb-x", crate::lifecycle::GiveBack::DidNotStart);
        let request = app.take_outbox().pop().unwrap();
        app.begin_write(&request, bd_path());
        let action = app.finish_write(release_answer(crate::lifecycle::ReleaseOutcome::Elsewhere));
        assert_eq!(action, AppAction::None);
        assert_eq!(app.notice.as_deref(), Some("before"));
        assert!(app.releasing.is_empty());
    }

    /// cb-10d.2.2: a planning session that ended still holding its bead is given it back without
    /// a word - nothing went wrong from the navigator's side.
    #[test]
    fn an_ended_give_back_says_nothing() {
        let mut app = App::new();
        app.set_notice("before".into());
        app.queue_release("Iceman", "cb-x", crate::lifecycle::GiveBack::Ended);
        let request = app.take_outbox().pop().unwrap();
        app.begin_write(&request, bd_path());
        let action = app.finish_write(WriteAnswer::Release {
            name: "Iceman".into(),
            bead: "cb-x".into(),
            cause: crate::lifecycle::GiveBack::Ended,
            outcome: crate::lifecycle::ReleaseOutcome::Returned { text: String::new() },
        });
        assert_eq!(action, AppAction::RefreshWork);
        assert_eq!(app.notice.as_deref(), Some("before"));
        assert!(app.releasing.is_empty());
    }

    /// cb-10d.4: a red release or tidy line is said once, then again only after ten minutes while
    /// the same one stays broken; a different key is said at once, and a success forgets the key.
    #[test]
    fn a_red_line_is_said_once_in_ten_minutes_per_key() {
        let mut app = App::with_supervision(SupervisionMode::Supervising);
        let t0 = Utc::now();
        let secs = chrono::Duration::seconds;
        app.complain("release:Rogue:cb-x", "one".into(), t0);
        assert_eq!(app.notice.as_deref(), Some("one"));
        assert_eq!(app.notice_tone, NoticeTone::Urgent);
        app.notice = None;
        app.complain("release:Rogue:cb-x", "one".into(), t0 + secs(599));
        assert_eq!(app.notice, None, "inside ten minutes");
        app.complain("tidy:cb-y", "two".into(), t0 + secs(1));
        assert_eq!(app.notice.as_deref(), Some("two"), "another key is said at once");
        app.notice = None;
        app.complain("release:Rogue:cb-x", "one".into(), t0 + secs(600));
        assert_eq!(app.notice.as_deref(), Some("one"), "ten minutes on");
        app.notice = None;
        app.settle_complaint("release:Rogue:cb-x");
        app.complain("release:Rogue:cb-x", "one".into(), t0 + secs(601));
        assert_eq!(app.notice.as_deref(), Some("one"), "a settled key is said at once");
    }

    #[test]
    fn a_read_only_view_says_no_red_line() {
        let mut app = App::new();
        app.set_supervision(SupervisionMode::ReadOnly(crate::supervisor::ReadOnlyReason::OwnedBy));
        app.complain("release:Rogue:cb-x", "one".into(), Utc::now());
        assert_eq!(app.notice, None);
    }

    fn ended_release(outcome: crate::lifecycle::ReleaseOutcome) -> (App, AppAction) {
        let mut app = App::new();
        app.set_notice("before".into());
        app.queue_release("Rogue", "cb-x", crate::lifecycle::GiveBack::Ended);
        let request = app.take_outbox().pop().unwrap();
        app.begin_write(&request, bd_path());
        let action = app.finish_write(WriteAnswer::Release {
            name: "Rogue".into(),
            bead: "cb-x".into(),
            cause: crate::lifecycle::GiveBack::Ended,
            outcome,
        });
        (app, action)
    }

    /// cb-4yj4: only a give-back the board took is handed to the start ledger as the view's own
    /// write; one answered any other way leaves nothing that could swallow a later return.
    #[test]
    fn only_a_returned_give_back_is_noted_as_returned() {
        use crate::lifecycle::ReleaseOutcome;
        let (app, _) = ended_release(ReleaseOutcome::Returned { text: String::new() });
        assert_eq!(app.returned, vec![("Rogue".to_string(), "cb-x".to_string())]);
        for outcome in [
            ReleaseOutcome::Elsewhere,
            ReleaseOutcome::Closed,
            ReleaseOutcome::Kept { reason: "its work is not on main".into() },
            ReleaseOutcome::Retry,
            ReleaseOutcome::Running,
            ReleaseOutcome::Failed { text: "no".into() },
        ] {
            let label = format!("{outcome:?}");
            let (app, _) = ended_release(outcome);
            assert!(app.returned.is_empty(), "{label} is not a give-back the board took");
        }
    }

    #[test]
    fn a_kept_claim_is_remembered_and_says_nothing() {
        let (app, action) = ended_release(crate::lifecycle::ReleaseOutcome::Kept {
            reason: "its work is not on main".into(),
        });
        assert_eq!(action, AppAction::None);
        assert!(!app.releasing.contains_key("Rogue"));
        assert!(app.kept.contains(&("Rogue".to_string(), "cb-x".to_string())));
        assert_eq!(app.notice.as_deref(), Some("before"));
    }

    #[test]
    fn a_closed_claim_refreshes_the_work_and_says_nothing() {
        let (app, action) = ended_release(crate::lifecycle::ReleaseOutcome::Closed);
        assert_eq!(action, AppAction::RefreshWork);
        assert!(app.releasing.is_empty());
        assert_eq!(app.notice.as_deref(), Some("before"));
    }

    #[test]
    fn a_failed_release_leaves_the_notice_to_the_loop() {
        let (app, action) = ended_release(crate::lifecycle::ReleaseOutcome::Failed {
            text: crate::lifecycle::release_failure("Rogue", "cb-x"),
        });
        assert_eq!(action, AppAction::None);
        assert!(app.releasing.contains_key("Rogue"), "still spoken for");
        assert_eq!(app.notice.as_deref(), Some("before"));
    }

    #[test]
    fn an_undeliverable_release_says_the_agreed_line() {
        let request = WriteRequest::Release {
            name: "Rogue".into(),
            bead: "cb-x".into(),
            cause: crate::lifecycle::GiveBack::Ended,
        };
        assert_eq!(
            WriteAnswer::undeliverable(&request).text(),
            crate::lifecycle::release_failure("Rogue", "cb-x")
        );
    }

    #[test]
    fn a_failed_give_back_keeps_its_bead_spoken_for_and_retries_after_a_minute() {
        let mut app = App::new();
        let now = Utc::now();
        app.queue_release("Rogue", "cb-x", crate::lifecycle::GiveBack::DidNotStart);
        assert!(!app.may_release("Rogue", now), "a release still running is not asked again");
        let request = app.take_outbox().pop().unwrap();
        app.begin_write(&request, bd_path());
        app.finish_write(release_answer(crate::lifecycle::ReleaseOutcome::Failed {
            text: crate::lifecycle::release_failure("Rogue", "cb-x"),
        }));
        assert_eq!(app.notice, None, "the loop says a refused release, through complain (cb-10d.4)");
        app.note_release_failed("Rogue", now);
        assert_eq!(app.releasing["Rogue"].bead, "cb-x");
        assert!(!app.may_release("Rogue", now + chrono::Duration::seconds(59)));
        assert!(app.may_release("Rogue", now + chrono::Duration::seconds(60)));
    }

    #[test]
    fn a_give_back_shows_no_provisional_line() {
        let mut app = App::new();
        app.set_notice("before".into());
        app.queue_release("Rogue", "cb-x", crate::lifecycle::GiveBack::Stopped);
        let request = app.take_outbox().pop().unwrap();
        app.begin_write(&request, bd_path());
        assert_eq!(app.notice.as_deref(), Some("before"));
        assert_eq!(app.notice_tone, NoticeTone::News);
        assert_eq!((app.writes_requested, app.writes_answered), (1, 0));
    }

    /// The entry exists from the KEYSTROKE, not from the answer: `u` pressed half a second after
    /// a digit must undo that digit.
    #[test]
    fn an_undo_entry_exists_from_the_keystroke_and_a_refusal_revokes_it() {
        let mut app = App::new();
        app.begin_write(&priority_write("cb-a", Some(2), 0), bd_path());
        assert_eq!(app.last_priority_change, Some(("cb-a".to_string(), Some(2))));

        // A refusal for another bead leaves it where it is.
        app.finish_write(refused("cb-b", Some(3), 1, false));
        assert_eq!(app.last_priority_change, Some(("cb-a".to_string(), Some(2))));

        // A refusal for this one revokes it: the write never happened.
        app.finish_write(refused("cb-a", Some(2), 0, false));
        assert_eq!(app.last_priority_change, None);
    }

    #[test]
    fn an_undo_that_wrote_spends_the_entry_and_one_that_failed_does_not() {
        let mut app = App::new();
        app.begin_write(&priority_write("cb-a", Some(2), 0), bd_path());
        let undo = WriteRequest::Priority {
            id: "cb-a".into(),
            from: None,
            to: 2,
            undo: true,
        };
        app.begin_write(&undo, bd_path());
        assert_eq!(
            app.last_priority_change,
            Some(("cb-a".to_string(), Some(2))),
            "an undo leaves no entry of its own"
        );

        // A refused undo leaves the rescue in place, to be reached for a second time.
        app.finish_write(refused("cb-a", None, 2, true));
        assert_eq!(app.last_priority_change, Some(("cb-a".to_string(), Some(2))));

        app.begin_write(&undo, bd_path());
        app.finish_write(ran("cb-a", None, 2, true, "cb-a: back to P2"));
        assert_eq!(app.last_priority_change, None, "u is one step, spent by using it");
    }

    /// A write worker that dies with a write in flight must not leave the view permanently wrong:
    /// the counters would never meet again, so no later write could take the header, the dim line
    /// could never be cleared, and the overlay entry would outlive the session (found in review).
    #[test]
    fn a_write_worker_that_dies_mid_write_is_recovered_from() {
        let mut app = App::new();
        let mut bead = test_bead("cb-x", Some(2));
        bead.labels = vec!["planned".into()];
        app.finish_work_refresh(Ok(crate::model::partition_beads(vec![bead])), at(0));
        app.begin_write(&priority_write("cb-x", Some(2), 0), bd_path());

        app.abandon_outstanding_writes();
        assert_eq!(app.writes_answered, app.writes_requested, "the counters meet again");
        assert_eq!(
            app.notice.as_deref(),
            Some("the write worker has stopped \u{2014} nothing was written")
        );
        assert_eq!(app.notice_tone, NoticeTone::Urgent, "and a keystroke can clear it");
        assert!(app.pending_priority.is_empty(), "the row falls back to the board");
        assert_eq!(app.last_priority_change, None, "there is nothing to undo");

        // A later write still takes the header: the newest-write rule works again.
        app.begin_write(&priority_write("cb-y", Some(3), 1), bd_path());
        app.finish_write(ran("cb-y", Some(3), 1, false, "cb-y: P3 \u{2192} P1"));
        assert_eq!(app.notice.as_deref(), Some("cb-y: P3 \u{2192} P1"));

        // And it is a no-op when nothing is outstanding.
        let before = app.notice.clone();
        app.abandon_outstanding_writes();
        assert_eq!(app.notice, before);
    }

    /// The row must change on the frame the key was pressed, not when the write answers - and the
    /// NEXT keystroke must compute from it, or two quick nudges both read the board's old number
    /// and write the same value twice (found in review, cb-21g).
    #[test]
    fn a_reranked_bead_changes_on_the_keystroke_and_the_next_key_computes_from_it() {
        let mut app = App::new();
        let mut bead = test_bead("cb-x", Some(2));
        bead.labels = vec!["planned".into()];
        app.finish_work_refresh(Ok(crate::model::partition_beads(vec![bead])), at(0));

        app.begin_write(&priority_write("cb-x", Some(2), 1), bd_path());
        let planned = &app.work.content.value().expect("a read that succeeded").planned;
        assert_eq!(planned[0].priority, Some(1), "the row changes on that frame");

        // And a second nudge reads the requested value rather than the board's.
        let held = app.work.content.value().expect("held").planned[0].priority;
        assert_eq!(
            crate::lifecycle::priority_action("cb-x", held, crate::lifecycle::Requested::Nudge(-1)),
            crate::lifecycle::PriorityAction::Write { to: 0 }
        );
    }

    /// A bead reranked but not yet settled shows the number it was ASKED to have, in the row and
    /// in `sorted_by_priority`'s order - the navigator declined seeing it flick back (round one).
    ///
    /// The buckets come through `model::partition_beads` rather than being built by hand: a rule
    /// exercised only against invented inputs can still be wrong about every real one.
    #[test]
    fn a_reranked_bead_does_not_revert_when_a_board_read_lands() {
        let mut app = App::new();
        app.begin_write(&priority_write("cb-x", Some(2), 0), bd_path());

        let mut low = test_bead("cb-a", Some(1));
        low.labels = vec!["planned".into()];
        let mut reranked = test_bead("cb-x", Some(2));
        reranked.labels = vec!["planned".into()];
        let buckets = crate::model::partition_beads(vec![low, reranked]);
        app.finish_work_refresh(Ok(buckets), at(0));

        let planned = &app.work.content.value().expect("a read that succeeded").planned;
        let x = planned.iter().find(|b| b.id == "cb-x").expect("cb-x is planned");
        assert_eq!(x.priority, Some(0), "the row shows what it was asked to have");
        assert_eq!(
            sorted_by_priority(planned).first().map(|b| b.id.as_str()),
            Some("cb-x"),
            "and it sorts where P0 sorts"
        );
    }

    /// cb-1nuk: a bead raised from P3 to P2 is the next one a session is given - for a producer, a
    /// bugfixer and a UX agent alike - from the keystroke on, and still after a board read that
    /// was already in flight lands with the old order. Before the fix the row said P2 while every
    /// start took the queue in the order the last read gave, so the next producers took P3 beads.
    #[test]
    fn a_raised_bead_is_the_next_one_handed_out_before_the_board_is_read_again() {
        use crate::model::Candidate;
        let ready = |id: &str, label: &str| {
            let mut bead = test_bead(id, Some(3));
            bead.labels = vec![label.into()];
            bead
        };
        let p3 = |ids: &[&str]| ids.iter().map(|id| Candidate::new(*id, Some(3))).collect::<Vec<_>>();
        let board = || {
            let mut buckets = crate::model::partition_beads(vec![
                ready("cb-a", "ux:agreed"),
                ready("cb-b", "ux:agreed"),
                ready("cb-c", "ux:agreed"),
                ready("cb-f1", "bugfix"),
                ready("cb-f2", "bugfix"),
                ready("cb-u1", "ux:needed"),
                ready("cb-u2", "ux:needed"),
            ]);
            buckets.assignable = p3(&["cb-a", "cb-b", "cb-c"]);
            buckets.bugfixable = p3(&["cb-f1", "cb-f2"]);
            buckets.candidates.insert("ux".into(), p3(&["cb-u1", "cb-u2"]));
            buckets
        };
        let firsts = |app: &App| {
            let buckets = app.work.content.value().expect("a read that succeeded");
            (
                buckets.assignable[0].id.clone(),
                buckets.bugfixable[0].id.clone(),
                buckets.candidates["ux"][0].id.clone(),
            )
        };
        let raised = || ("cb-c".to_string(), "cb-f2".to_string(), "cb-u2".to_string());

        let mut app = App::new();
        app.finish_work_refresh(Ok(board()), at(0));
        app.begin_work_refresh(Instant::now(), at(1)); // a read already in flight
        for id in ["cb-c", "cb-f2", "cb-u2"] {
            app.begin_write(&priority_write(id, Some(3), 2), bd_path());
        }
        assert_eq!(firsts(&app), raised(), "the queues reorder on the keystroke");

        for id in ["cb-c", "cb-f2", "cb-u2"] {
            app.finish_write(ran(id, Some(3), 2, false, ""));
        }
        app.finish_work_refresh(Ok(board()), at(2)); // it saw the board before the write
        assert_eq!(firsts(&app), raised(), "a read that saw the old priority does not undo it");
        assert_eq!(app.work.content.value().unwrap().assignable[0].priority, Some(2));
    }

    #[test]
    fn a_board_read_that_began_after_the_write_settled_drops_the_overlay() {
        // Settled BEFORE the read was asked for: that read saw the new value, so the entry goes.
        let mut app = App::new();
        app.begin_write(&priority_write("cb-x", Some(2), 0), bd_path());
        app.finish_write(ran("cb-x", Some(2), 0, false, "cb-x: P2 \u{2192} P0"));
        app.begin_work_refresh(Instant::now(), at(0));
        let mut fresh = test_bead("cb-x", Some(0));
        fresh.labels = vec!["planned".into()];
        app.finish_work_refresh(Ok(crate::model::partition_beads(vec![fresh])), at(0));
        assert!(app.pending_priority.is_empty(), "a read that saw it settles it");

        // The other order: the read was already in flight when the key was pressed, so it may not
        // drop the entry, and the row still shows the new value.
        let mut app = App::new();
        app.begin_work_refresh(Instant::now(), at(0));
        app.begin_write(&priority_write("cb-x", Some(2), 0), bd_path());
        app.finish_write(ran("cb-x", Some(2), 0, false, "cb-x: P2 \u{2192} P0"));
        let mut stale = test_bead("cb-x", Some(2));
        stale.labels = vec!["planned".into()];
        app.finish_work_refresh(Ok(crate::model::partition_beads(vec![stale])), at(0));
        assert_eq!(
            app.pending_priority.get("cb-x"),
            Some(&PendingPriority { to: 0, settled: true })
        );
        let planned = &app.work.content.value().expect("a read that succeeded").planned;
        assert_eq!(planned[0].priority, Some(0));
    }

    #[test]
    fn a_refused_write_lets_the_row_fall_back_to_the_board() {
        let mut app = App::new();
        app.begin_write(&priority_write("cb-x", Some(2), 0), bd_path());
        app.finish_write(refused("cb-x", Some(2), 0, false));
        assert!(app.pending_priority.is_empty(), "a failure leaves no ghost");

        let mut bead = test_bead("cb-x", Some(2));
        bead.labels = vec!["planned".into()];
        app.finish_work_refresh(Ok(crate::model::partition_beads(vec![bead])), at(0));
        let planned = &app.work.content.value().expect("a read that succeeded").planned;
        assert_eq!(planned[0].priority, Some(2));
    }

    #[test]
    fn a_newer_write_on_one_bead_replaces_the_older_overlay_entry_and_an_older_answer_is_ignored() {
        let mut app = App::new();
        app.begin_write(&priority_write("cb-x", Some(2), 0), bd_path());
        app.begin_write(&priority_write("cb-x", Some(0), 3), bd_path());
        assert_eq!(
            app.pending_priority.get("cb-x"),
            Some(&PendingPriority { to: 3, settled: false }),
            "newest wins on screen"
        );

        // The FIRST write's answer is stale: it must neither settle nor remove the newer entry.
        app.finish_write(ran("cb-x", Some(2), 0, false, "cb-x: P2 \u{2192} P0"));
        assert_eq!(
            app.pending_priority.get("cb-x"),
            Some(&PendingPriority { to: 3, settled: false })
        );
        app.finish_write(refused("cb-x", Some(2), 0, false));
        assert_eq!(
            app.pending_priority.get("cb-x"),
            Some(&PendingPriority { to: 3, settled: false }),
            "a stale refusal removes nobody's entry but its own"
        );
    }

    #[test]
    fn a_failed_board_read_drops_no_overlay_entry() {
        let mut app = App::new();
        app.begin_write(&priority_write("cb-x", Some(2), 0), bd_path());
        app.finish_write(ran("cb-x", Some(2), 0, false, "cb-x: P2 \u{2192} P0"));
        app.begin_work_refresh(Instant::now(), at(0));
        app.finish_work_refresh(
            Err(ReadError::Spawn { source: "bd".into(), message: "no".into() }),
            at(0),
        );
        assert_eq!(
            app.pending_priority.get("cb-x"),
            Some(&PendingPriority { to: 0, settled: true }),
            "a read that saw nothing settles nothing"
        );
    }

    /// The four dim lines a write shows from the keystroke until it answers, verbatim (cb-21g,
    /// approved round two): the same words as the finished sentence, with a trailing ellipsis.
    #[test]
    fn a_write_request_says_what_it_is_doing() {
        let bd = std::path::Path::new("/usr/local/bin/bd");
        let digit = WriteRequest::Priority {
            id: "cb-21g".into(),
            from: Some(2),
            to: 0,
            undo: false,
        };
        assert_eq!(digit.pending_text(bd), "cb-21g: P2 \u{2192} P0\u{2026}");
        let no_priority = WriteRequest::Priority {
            id: "cb-21g".into(),
            from: None,
            to: 0,
            undo: false,
        };
        assert_eq!(no_priority.pending_text(bd), "cb-21g: P? \u{2192} P0\u{2026}");
        let undo = WriteRequest::Priority {
            id: "cb-21g".into(),
            from: None,
            to: 2,
            undo: true,
        };
        assert_eq!(undo.pending_text(bd), "cb-21g: back to P2\u{2026}");
        let finding = WriteRequest::Finding {
            finding: crate::sweeps::Finding::Recheck { id: "cb-9f2".into(), priority: Some(2) },
        };
        assert_eq!(
            finding.pending_text(bd),
            "running /usr/local/bin/bd set-state cb-9f2 verdict=stale --reason verdict formed against a commit main has moved past\u{2026}"
        );
    }

    /// A write that could never be sent names the worker, not `bd` - which never ran.
    #[test]
    fn a_write_answer_carries_its_own_request() {
        let request = WriteRequest::Priority {
            id: "cb-21g".into(),
            from: Some(2),
            to: 0,
            undo: false,
        };
        let answer = WriteAnswer::undeliverable(&request);
        assert!(answer.failed());
        assert_eq!(answer.text(), "the write worker has stopped \u{2014} nothing was written");
        match &answer {
            WriteAnswer::Priority { id, to, .. } => {
                assert_eq!((id.as_str(), *to), ("cb-21g", 0));
            }
            other => panic!("a priority request answers as a priority write: {other:?}"),
        }
        let finding = WriteRequest::Finding {
            finding: crate::sweeps::Finding::Recheck { id: "cb-9f2".into(), priority: Some(2) },
        };
        assert!(WriteAnswer::undeliverable(&finding).failed());
    }

    /// A dim line that says a board write is running must stay true while the write is running:
    /// clearing it on the next keystroke would make the screen briefly say nothing is happening
    /// while something is (cb-21g, the navigator's choice in round two).
    #[test]
    fn a_pending_notice_survives_a_keystroke() {
        let mut app = App::new();
        app.set_pending_notice("cb-x: P2 \u{2192} P0\u{2026}".into());
        assert_eq!(app.notice_tone, NoticeTone::Pending);
        app.on_key(key(KeyCode::Down), 10, at(0));
        assert_eq!(app.notice.as_deref(), Some("cb-x: P2 \u{2192} P0\u{2026}"));
        assert_eq!(app.notice_tone, NoticeTone::Pending);

        // Every other tone goes on the next key, exactly as it always has.
        app.set_notice("cb-x: P2 \u{2192} P0".into());
        app.on_key(key(KeyCode::Down), 10, at(0));
        assert_eq!(app.notice, None);
    }

    #[test]
    fn a_key_clears_the_colour_with_the_notice() {
        let mut app = App::new();
        app.set_error_notice("Could not remove Rogue's copy for cb-4xz: exit status 2".into());
        app.on_key(key(KeyCode::Tab), 10, at(0));
        assert_eq!(app.notice, None);
        assert_ne!(app.notice_tone, NoticeTone::Urgent);
    }

    /// When the board was ASKED, not when it answered. The triage guard proves the figures
    /// postdate the agent's transition, and arrival is later - an arrival-based age is smaller and
    /// would pass the guard in cases the rule refuses.
    #[test]
    fn the_work_request_time_is_when_it_was_asked() {
        let mut app = App::new();
        assert_eq!(app.work_requested_at(), None, "before the board has been asked");
        let asked = Utc::now();
        assert!(app.begin_work_refresh(Instant::now(), asked));
        let answered = asked + chrono::Duration::seconds(4);
        app.finish_work_refresh(Ok(WorkBuckets::default()), answered);
        assert_eq!(app.work_requested_at(), Some(asked), "the earlier of the two");
    }

    /// The request time is promoted WITH the value and never ahead of it
    /// (`cerebro--beads-read-at`'s own rule, `emacs/cerebro.el:5588-5596`).
    ///
    /// A `Stale` pane still hands its last good buckets to `triage_tell`, so a request time
    /// stamped by a read that then FAILED would pair old ids with a young age - and the triage
    /// guard, which exists to prove the figures postdate the agent's transition, would pass on a
    /// set Cerebro had already ranked.
    #[test]
    fn a_failed_work_read_does_not_move_the_request_time() {
        let mut app = App::new();
        let asked = Utc::now();
        assert!(app.begin_work_refresh(Instant::now(), asked));
        app.finish_work_refresh(Ok(WorkBuckets::default()), asked);

        let asked_again = asked + chrono::Duration::seconds(30);
        assert!(app.begin_work_refresh(Instant::now(), asked_again));
        app.finish_work_refresh(
            Err(ReadError::Spawn { source: "bd".into(), message: "no".into() }),
            asked_again,
        );

        assert_eq!(
            app.work_requested_at(),
            Some(asked),
            "the age belongs to the read that produced the ids still held"
        );
    }

    /// A notice set on a successful fleet read must not inherit the previous line's colour.
    #[test]
    fn a_selection_notice_is_never_left_red() {
        let mut app = App::new();
        app.finish_refresh(Ok(vec![row("Storm"), row("Cyclops")]), Utc::now());
        app.selected = Some("Storm".into());
        app.set_error_notice("Could not remove Rogue's copy for cb-4xz: exit status 2".into());

        app.finish_refresh(Ok(vec![row("Cyclops")]), Utc::now());

        assert!(app.notice.as_deref().is_some_and(|n| n.contains("no longer on the roster")));
        assert_ne!(app.notice_tone, NoticeTone::Urgent, "a roster change is news, not a fault");
    }

    #[test]
    fn focused_viewport_is_the_focused_panes_own_and_never_zero() {
        let mut app = App::new();
        let metrics = Metrics {
            fleet: PaneMetrics { content_lines: 30, viewport_lines: 8, inner_width: 38 },
            work: PaneMetrics { content_lines: 12, viewport_lines: 0, inner_width: 38 },
            session: PaneMetrics { content_lines: 4, viewport_lines: 3, inner_width: 58 },
        };
        assert_eq!(app.focused_viewport(metrics), 8, "Fleet is focused by default");

        app.focus = PaneFocus::Work;
        assert_eq!(
            app.focused_viewport(metrics), 1,
            "a pane with no visible rows still yields at least one page line"
        );

        app.focus = PaneFocus::Session;
        assert_eq!(app.focused_viewport(metrics), 3, "the session pane reports its own");
    }

    /// The selection is a name, never an index: a roster that shrinks under the navigator must
    /// not silently come to mean a different agent.
    #[test]
    fn a_lost_selection_moves_to_a_surviving_row_and_says_so() {
        let mut app = App::new();
        app.finish_refresh(
            Ok(vec![
                row("Xavier"),
                row("Beast"),
                row("Storm"),
                row("Cyclops"),
            ]),
            at(0),
        );
        assert_eq!(app.selected.as_deref(), Some("Xavier"), "the first read selects row 0");
        assert_eq!(app.notice, None, "and says nothing about it");

        app.selected = Some("Storm".into());
        app.finish_refresh(
            Ok(vec![
                row("Xavier"),
                row("Beast"),
                row("Cyclops"),
            ]),
            at(5),
        );
        assert_eq!(app.selected.as_deref(), Some("Cyclops"), "the old index, clamped into range");
        assert_eq!(
            app.notice.as_deref(),
            Some("Storm is no longer on the roster. Selected Cyclops."),
        );
    }

    #[test]
    fn a_surviving_selection_that_moved_keeps_its_row_silently() {
        let mut app = App::new();
        app.finish_refresh(
            Ok(vec![
                row("Xavier"),
                row("Storm"),
            ]),
            at(0),
        );
        app.selected = Some("Storm".into());
        app.finish_refresh(
            Ok(vec![
                row("Storm"),
                row("Beast"),
                row("Xavier"),
            ]),
            at(5),
        );
        assert_eq!(app.selected.as_deref(), Some("Storm"));
        assert_eq!(app.selected_index(), Some(0), "the index is re-derived, never stored");
        assert_eq!(app.notice, None);
    }

    #[test]
    fn an_emptied_fleet_leaves_nothing_selected() {
        let mut app = App::new();
        app.finish_refresh(Ok(vec![row("Storm")]), at(0));
        app.finish_refresh(Ok(vec![]), at(5));
        assert_eq!(app.selected, None);
        assert_eq!(app.notice.as_deref(), Some("Storm is no longer on the roster."));
    }

    /// A five-second `ps` hiccup must never silently reselect an agent: `reconcile_selection`
    /// is called from the `Ok` path alone.
    #[test]
    fn a_failed_refresh_never_moves_the_selection() {
        let mut app = App::new();
        app.finish_refresh(
            Ok(vec![
                row("Xavier"),
                row("Storm"),
            ]),
            at(0),
        );
        app.selected = Some("Storm".into());
        app.finish_refresh(Err(failure()), at(5));
        assert_eq!(app.selected.as_deref(), Some("Storm"));
        assert_eq!(app.notice, None);
    }

    #[test]
    fn quit_keys_all_exit() {
        for code in [KeyCode::Char('q'), KeyCode::Esc] {
            let mut app = App::new();
            assert_eq!(app.on_key(key(code), 10, at(0)), AppAction::Quit);
            assert!(app.quit, "{code:?} sets quit immediately");
        }
        let mut app = App::new();
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(app.on_key(ctrl_c, 10, at(0)), AppAction::Quit);
        assert!(app.quit);

        // A plain `c' is not Ctrl-C, and nothing else quits.
        let mut app = App::new();
        assert_eq!(app.on_key(key(KeyCode::Char('c')), 10, at(0)), AppAction::None);
        assert_eq!(app.on_key(key(KeyCode::Char('x')), 10, at(0)), AppAction::None);
        assert!(!app.quit);
    }

    #[test]
    fn g_requests_both_readers() {
        let mut app = App::new();
        let start = Instant::now();
        assert_eq!(app.on_key(key(KeyCode::Char('g')), 10, at(0)), AppAction::RefreshAll);
        assert!(app.begin_refresh(start));
        assert!(app.begin_work_refresh(start, Utc::now()));

        // A manual refresh restarts both cadences rather than leaving a tick due immediately
        // after it.
        assert_eq!(app.on_tick(start + Duration::from_millis(1)), AppAction::None);
    }

    /// `g` is a request per pane, not one request for the pair: a fleet read in flight must not
    /// swallow the retry the navigator pressed `g` for.
    #[test]
    fn g_starts_the_idle_reader_when_the_other_is_busy() {
        let mut app = App::new();
        let start = Instant::now();
        assert!(app.begin_refresh(start), "the fleet is already reading");

        assert_eq!(app.on_key(key(KeyCode::Char('g')), 10, at(0)), AppAction::RefreshAll);
        assert!(app.begin_work_refresh(start, Utc::now()), "the idle pane still starts");
    }

    // --- the gh pane (cb-kcs.4.3) --------------------------------------------------------------

    #[test]
    fn a_gh_answer_follows_the_last_read() {
        let mut app = App::default();
        assert_eq!(app.gh_answer(), GhAnswer::Unanswered, "before the first request");

        let snapshot = GhSnapshot { me: Some("navigator".into()), ..GhSnapshot::default() };
        app.finish_gh_refresh(Ok(snapshot.clone()), at(1));
        assert_eq!(app.gh_answer(), GhAnswer::Answered(snapshot.clone()));

        // A failure is `Failed` to a trigger even with an earlier answer held.
        app.finish_gh_refresh(Err(bd_failure()), at(2));
        assert_eq!(app.gh_answer(), GhAnswer::Failed);

        app.finish_gh_refresh(Ok(snapshot.clone()), at(3));
        assert_eq!(app.gh_answer(), GhAnswer::Answered(snapshot));

        let mut fresh = App::default();
        fresh.finish_gh_refresh(Err(bd_failure()), at(1));
        assert_eq!(fresh.gh_answer(), GhAnswer::Failed, "a failure with nothing to keep");
    }

    #[test]
    fn gh_has_its_own_ten_minute_clock() {
        let mut app = App::default();
        let start = Instant::now();
        assert!(app.gh_due(start), "never asked");
        assert!(app.begin_gh_refresh(start));
        assert!(!app.gh_due(start + GH_REFRESH_INTERVAL - Duration::from_secs(1)));
        assert!(app.gh_due(start + GH_REFRESH_INTERVAL));
        // The five-second tick never carries it.
        assert!(!app.gh_due(start + FLEET_REFRESH_INTERVAL));
    }

    fn dead(name: &str) -> FleetRow {
        FleetRow { state: RowState::Dead, ..row(name) }
    }

    /// A session that DIED is promised a retry on the backoff, so its row stays `Standby`; a
    /// launcher refusal and a give-up are not, and stay `Dead` (cb-ccl).
    #[test]
    fn a_crash_returns_to_standby_and_a_refusal_does_not() {
        let mut app = App::new();
        app.armed = ["Storm", "Rogue", "Xavier"].into_iter().map(String::from).collect();
        app.set_exits(
            [
                ("Storm".to_string(), LastExit::Code(137)),
                ("Rogue".to_string(), LastExit::Refused),
                ("Xavier".to_string(), LastExit::GaveUp { failures: 5 }),
            ]
            .into_iter()
            .collect(),
        );
        assert_eq!(
            app.parked_names(),
            ["Rogue".to_string(), "Xavier".to_string()].into_iter().collect()
        );

        app.finish_refresh(Ok(vec![dead("Storm"), dead("Rogue"), dead("Xavier")]), at(0));
        let states: Vec<RowState> = app.fleet_rows().iter().map(|r| r.state.clone()).collect();
        assert_eq!(states, vec![RowState::Standby, RowState::Dead, RowState::Dead]);
        assert_eq!(app.standby_names(), ["Storm".to_string()].into_iter().collect());
    }

    #[test]
    fn reapplying_standby_changes_neither_freshness_nor_read_at() {
        let mut app = App::new();
        app.armed = ["Storm"].into_iter().map(String::from).collect();
        app.finish_refresh(Ok(vec![dead("Storm")]), at(0));
        assert_eq!(app.fleet_rows()[0].state, RowState::Standby);

        // The give-up happens inside the loop, where no refresh can be asked for: the row must
        // stop promising a retry in the same frame.
        app.set_exits(
            [("Storm".to_string(), LastExit::GaveUp { failures: 5 })].into_iter().collect(),
        );
        app.armed.remove("Storm");
        app.reapply_standby();
        assert_eq!(app.fleet_rows()[0].state, RowState::Dead);
        assert!(
            matches!(app.fleet.content, PaneContent::Fresh { read_at, .. } if read_at == at(0)),
            "not a refresh: neither freshness nor read_at moves"
        );

        // And it is not a read: a pane with nothing in it is left exactly as it was.
        let mut empty = App::new();
        empty.reapply_standby();
        assert!(matches!(empty.fleet.content, PaneContent::Loading));
        empty.finish_refresh(
            Err(ReadError::Spawn { source: "ps".into(), message: "no".into() }),
            at(5),
        );
        empty.reapply_standby();
        assert!(matches!(empty.fleet.content, PaneContent::Unavailable { .. }));
    }

    /// History has its own five-minute clock and its own in-flight slot, exactly as the sweeps
    /// and `gh` do: a thirty-second `jq` walk behind a five-second fleet read is the one thing
    /// independent panes must not do.
    #[test]
    fn the_history_cadence_is_its_own() {
        let mut app = App::default();
        let start = Instant::now();
        assert!(app.history_due(start), "nothing has been asked yet");
        assert!(app.begin_history_refresh(start));
        assert!(!app.begin_history_refresh(start), "a refusal reaches the caller");
        // A work or fleet read in flight says nothing about History, and the reverse.
        assert!(app.begin_work_refresh(start, Utc::now()));
        assert!(app.begin_refresh(start));
        app.finish_history_refresh(Ok(Vec::new()), at(0));
        assert!(!app.history_due(start + Duration::from_secs(299)));
        assert!(app.history_due(start + HISTORY_REFRESH_INTERVAL));
    }

    // --- the whole Work document, the widened cursor and `Enter` (cb-kcs.5.4) ----------------

    fn test_bead(id: &str, priority: Option<u8>) -> Bead {
        Bead {
            id: id.to_string(),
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

    fn history(agent: &str, open: f64, median: Option<f64>) -> HistoryRow {
        HistoryRow {
            agent: agent.to_string(),
            state: "working".into(),
            open_min: Some(open),
            median_min: median,
            ..HistoryRow::default()
        }
    }

    /// Two findings, two claimed beads, five empty sections, a section of twelve, and three
    /// History rows - and every drawn line named.
    fn document_app() -> App {
        let mut app = App::default();
        app.finish_sweep_refresh(Ok(vec![judged("unassign"), judged("recheck")]), at(0));
        app.finish_work_refresh(
            Ok(WorkBuckets {
                claimed: vec![test_bead("cb-a", Some(1)), test_bead("cb-b", Some(0))],
                unplanned: (1..=12).map(|n| test_bead(&format!("cb-{n:02}"), Some(4))).collect(),
                ..WorkBuckets::default()
            }),
            at(0),
        );
        app.finish_history_refresh(
            Ok(vec![
                history("Cyclops", 2.4, Some(21.9)),
                history("Psylocke", 536.6, Some(2.2)),
                // Not running: no line, and not counted.
                HistoryRow { open_min: None, ..history("Beast", 0.0, Some(3.0)) },
            ]),
            at(0),
        );
        app
    }

    #[test]
    fn the_body_names_every_line_of_the_work_pane() {
        let app = document_app();
        let body = work_body(&app, at(0));
        let shape: Vec<String> = body
            .iter()
            .map(|line| match line {
                WorkBodyLine::SweepHeader { count, .. } => format!("sweep-header {count}"),
                WorkBodyLine::Finding { key, .. } => format!("finding {key}"),
                WorkBodyLine::Blank => "blank".into(),
                WorkBodyLine::Notice(n) => format!("notice {n:?}"),
                WorkBodyLine::SectionHeader { title, count } => format!("header {title} {count}"),
                WorkBodyLine::Bead { bead, .. } => format!("bead {}", bead.id),
                WorkBodyLine::Empty => "(none)".into(),
                WorkBodyLine::More { section, hidden, expanded } => {
                    format!("more {section} {hidden} {expanded}")
                }
                WorkBodyLine::HistoryHeader { count, failed } => {
                    format!("history-header {count} {failed}")
                }
                WorkBodyLine::HistoryRow { text, long } => format!("history {text} {long}"),
                WorkBodyLine::HealthHeader { count, failed } => {
                    format!("health-header {count} {failed}")
                }
                WorkBodyLine::HealthRow { text, tone } => format!("health {text} {tone:?}"),
                WorkBodyLine::GiveRow { candidate, .. } => format!("give {}", candidate.name),
                WorkBodyLine::ReviewHeader { count } => format!("review-header {count:?}"),
                WorkBodyLine::ReviewLine { text, tone } => format!("review {text} {tone:?}"),
                WorkBodyLine::ReviewActions { open_new, approve, send_back } => {
                    format!("review-actions {open_new} {approve} {send_back}")
                }
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                "sweep-header 2",
                "finding unassign:cb-a",
                "finding recheck:cb-b",
                "blank",
                // The navigator's reviews first (cb-zeih.6): drawn even when there are none.
                "review-header Some(0)",
                "review Nothing needs your review. Dim",
                "blank",
                // The queues, in the order work moves in read backwards. `Ready to produce` is not
                // among them: it is empty here, and empty is the one section that is hidden.
                "header Claimed 2",
                // P0 before P1: the section's own order, which the document owns now.
                "bead cb-b",
                "bead cb-a",
                "blank",
                "header Planned, unclaimed 0",
                "(none)",
                "blank",
                "header Being planned 0",
                "(none)",
                "blank",
                "header Unplanned 12",
                "bead cb-01",
                "bead cb-02",
                "bead cb-03",
                "bead cb-04",
                "bead cb-05",
                "bead cb-06",
                "bead cb-07",
                "bead cb-08",
                "more Unplanned 4 false",
                "blank",
                "header Waiting on you 0",
                "(none)",
                "blank",
                "header Merged, unverified 0",
                "(none)",
                // History last, after `Merged, unverified` - the `M-x cerebro` order.
                "blank",
                "history-header 2 false",
                "history   Cyclops working 2m false",
                "history   Psylocke working 537m - long, median 2m true",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>(),
            "{shape:#?}"
        );
    }

    /// A section with nothing hidden is never expandable, so no `More` row is drawn for it and
    /// `expanded` naming it changes nothing.
    #[test]
    fn a_section_with_nothing_hidden_has_no_more_row() {
        let mut app = App::default();
        app.expanded.insert("Claimed");
        app.finish_work_refresh(
            Ok(WorkBuckets {
                claimed: (1..=8).map(|n| test_bead(&format!("cb-{n}"), Some(1))).collect(),
                ..WorkBuckets::default()
            }),
            at(0),
        );
        assert!(
            !work_body(&app, at(0))
                .iter()
                .any(|line| matches!(line, WorkBodyLine::More { .. })),
            "eight rows are all of them"
        );
    }

    #[test]
    fn the_work_cursor_moves_over_findings_beads_and_more() {
        let mut app = document_app();
        app.focus = PaneFocus::Work;
        // From the first frame it is on the first selectable row, with nothing pressed.
        assert_eq!(app.work_cursor, Some(WorkCursor::Finding("unassign:cb-a".into())));

        let mut seen = vec![app.work_cursor.clone().unwrap()];
        for _ in 0..13 {
            app.on_key(key(KeyCode::Down), 10, at(0));
            seen.push(app.work_cursor.clone().unwrap());
        }
        assert_eq!(
            seen,
            vec![
                WorkCursor::Finding("unassign:cb-a".into()),
                WorkCursor::Finding("recheck:cb-b".into()),
                // Straight onto the bead rows: no header, blank or `(none)` in between.
                WorkCursor::Bead("cb-b".into()),
                WorkCursor::Bead("cb-a".into()),
                WorkCursor::Bead("cb-01".into()),
                WorkCursor::Bead("cb-02".into()),
                WorkCursor::Bead("cb-03".into()),
                WorkCursor::Bead("cb-04".into()),
                WorkCursor::Bead("cb-05".into()),
                WorkCursor::Bead("cb-06".into()),
                WorkCursor::Bead("cb-07".into()),
                WorkCursor::Bead("cb-08".into()),
                WorkCursor::More("Unplanned"),
                // Clamped: History rows are never selectable, so this is the last row there is.
                WorkCursor::More("Unplanned"),
            ]
        );

        // And clamped at the top, too.
        for _ in 0..40 {
            app.on_key(key(KeyCode::Up), 10, at(0));
        }
        assert_eq!(app.work_cursor, Some(WorkCursor::Finding("unassign:cb-a".into())));
        // PgDn moves a viewport of selectable rows.
        app.on_key(key(KeyCode::PageDown), 5, at(0));
        assert_eq!(app.work_cursor_index(at(0)), Some(5));
    }

    /// A cursor whose row is gone takes the selectable row at its index, clamped - and says
    /// nothing about it.
    #[test]
    fn a_cursor_whose_bead_is_gone_takes_the_row_at_its_index() {
        let mut app = App::default();
        app.focus = PaneFocus::Work;
        app.finish_work_refresh(
            Ok(WorkBuckets {
                claimed: vec![test_bead("cb-a", Some(1)), test_bead("cb-b", Some(2))],
                ..WorkBuckets::default()
            }),
            at(0),
        );
        app.on_key(key(KeyCode::Down), 10, at(0));
        assert_eq!(app.work_cursor, Some(WorkCursor::Bead("cb-b".into())));

        // cb-b is closed and gone; the row at index 1 is now cb-c.
        app.finish_work_refresh(
            Ok(WorkBuckets {
                claimed: vec![test_bead("cb-a", Some(1)), test_bead("cb-c", Some(3))],
                ..WorkBuckets::default()
            }),
            at(30),
        );
        assert_eq!(app.work_cursor, Some(WorkCursor::Bead("cb-c".into())));
        assert_eq!(app.notice, None, "a refresh is not news");
    }

    /// `Enter` under Fleet focus is "Tab twice" in one key: it lands on the selected agent's
    /// Session pane whenever that pane is holding anything at all.
    #[test]
    fn enter_under_fleet_focuses_a_session_that_exists() {
        let views = vec![
            SessionView::Live { lines: vec![], cursor: (0, 0), back: 0 },
            SessionView::Starting,
            SessionView::Ended { lines: Arc::new(vec![]), at: at(0) },
            SessionView::Refused { lines: Arc::new(vec![]), at: at(0) },
        ];
        for view in views {
            let mut app = App::new();
            app.focus = PaneFocus::Fleet;
            app.selected = Some("Xavier".to_string());
            app.set_session_view(view);

            assert_eq!(app.on_key(key(KeyCode::Enter), 10, at(0)), AppAction::None);
            assert_eq!(app.focus, PaneFocus::Session);
            assert_eq!(app.selected.as_deref(), Some("Xavier"));
            assert_eq!(app.notice, None);
        }
    }

    /// An empty pane refuses, in gold, and says whose - the same sentence whether or not this
    /// view supervises, since moving focus is not a supervised act.
    #[test]
    fn enter_under_fleet_refuses_an_empty_session_pane() {
        let mut app = App::new();
        app.focus = PaneFocus::Fleet;
        app.selected = Some("Rogue".to_string());
        app.set_session_view(SessionView::None);

        assert_eq!(app.on_key(key(KeyCode::Enter), 10, at(0)), AppAction::None);
        assert_eq!(app.focus, PaneFocus::Fleet);
        assert_eq!(app.notice.as_deref(), Some("Rogue has no session"));
        assert_ne!(app.notice_tone, NoticeTone::Urgent, "news, not a fault");

        app.set_supervision(SupervisionMode::Supervising);
        app.on_key(key(KeyCode::Enter), 10, at(0));
        assert_eq!(app.notice.as_deref(), Some("Rogue has no session"));

        // Nothing selected is silent, exactly as `s`/`f`/`k` are with no row.
        app.selected = None;
        app.on_key(key(KeyCode::Enter), 10, at(0));
        assert_eq!(app.focus, PaneFocus::Fleet);
        assert_eq!(app.notice, None);
    }

    /// A bead of type `epic` that reaches ANY section is childless by construction, since
    /// `model::partition_beads` skipped every parented one - so the row says `epic`, which is the
    /// only thing distinguishing "wants splitting" from "wants planning" at a glance. The
    /// Waiting-on-you section's age wins that same column: `epic 3h` is two facts in a column
    /// sized for one (cb-hzl).
    #[test]
    fn a_childless_epic_row_is_marked_and_a_paused_one_keeps_its_age() {
        let mut epic = test_bead("cb-lone", Some(2));
        epic.issue_type = "epic".into();
        let mut paused_epic = test_bead("cb-parked", Some(2));
        paused_epic.issue_type = "epic".into();
        paused_epic.metadata = serde_json::json!({ "paused_at": "2026-01-01T00:00:00Z" });

        let mut app = App::default();
        app.finish_work_refresh(
            Ok(WorkBuckets {
                unplanned: vec![epic, test_bead("cb-ord", Some(2))],
                paused: vec![paused_epic],
                ..WorkBuckets::default()
            }),
            at(0),
        );

        let body = work_body(&app, at(3600));
        let suffix_of = |id: &str| -> Option<String> {
            body.iter().find_map(|l| match l {
                WorkBodyLine::Bead { bead, suffix, .. } if bead.id == id => Some(suffix.clone()),
                _ => None,
            })
            .expect("the row is drawn")
        };
        assert_eq!(suffix_of("cb-lone").as_deref(), Some("epic"));
        assert_eq!(suffix_of("cb-ord"), None, "an ordinary bead's row ends with neither");
        let parked = suffix_of("cb-parked").expect("the paused row keeps a suffix");
        assert_ne!(parked, "epic", "the age wins the Waiting-on-you column");
        assert!(!parked.is_empty());
    }

    /// A plan waiting for review says how to open it; an approved one nobody has taken yet says
    /// it is ready to build (cb-zeih.7).
    #[test]
    fn a_plan_row_says_it_opens_or_that_it_is_approved() {
        let mut waiting = test_bead("cb-wait", Some(2));
        waiting.labels = vec!["ux:agreed".into(), "planned".into(), "plan:review".into()];
        let mut approved = test_bead("cb-ok", Some(2));
        approved.labels = vec!["ux:agreed".into(), "planned".into(), "plan:approved".into()];
        let mut app = App::default();
        app.finish_work_refresh(
            Ok(WorkBuckets { paused: vec![waiting], planned: vec![approved], ..WorkBuckets::default() }),
            at(0),
        );
        let body = work_body(&app, at(3600));
        let suffix_of = |id: &str| {
            body.iter()
                .find_map(|l| match l {
                    WorkBodyLine::Bead { bead, suffix, .. } if bead.id == id => Some(suffix.clone()),
                    _ => None,
                })
                .expect("the row is drawn")
        };
        assert_eq!(suffix_of("cb-wait").as_deref(), Some("Enter Open plan"));
        assert_eq!(suffix_of("cb-ok").as_deref(), Some("Plan approved — ready to build"));
    }

    fn plan_review_app() -> App {
        let mut waiting = test_bead("cb-wait", Some(2));
        waiting.labels = vec!["ux:agreed".into(), "planned".into(), "plan:review".into()];
        let mut app = App::default();
        app.finish_work_refresh(
            Ok(WorkBuckets { paused: vec![waiting], ..WorkBuckets::default() }),
            at(0),
        );
        app.focus = PaneFocus::Work;
        app.work_cursor = Some(WorkCursor::Bead("cb-wait".into()));
        app
    }

    fn plan_fields(design: &str) -> BeadDetailFields {
        BeadDetailFields { description: None, design: Some(design.into()) }
    }

    #[test]
    fn enter_on_a_waiting_plan_opens_its_review_and_reads_it() {
        let mut app = plan_review_app();
        assert_eq!(app.on_key(key(KeyCode::Enter), 10, at(0)), AppAction::ReadPlan);
        let review = app.plan_review.as_ref().expect("the page is open");
        assert_eq!(review.id, "cb-wait");
        assert_eq!(review.body, crate::plan_review::PlanBody::Loading);
        assert!(app.bead_detail().is_none(), "the plan replaces the detail pin, not joins it");

        let now = Instant::now();
        assert_eq!(app.begin_plan_read(now).as_deref(), Some("cb-wait"));
        assert_eq!(app.begin_plan_read(now), None, "one read at a time");
        app.finish_plan_read("cb-other", Ok(plan_fields("nope")));
        assert!(app.begin_plan_read(now).is_none(), "another bead's answer settles nothing");
        app.finish_plan_read("cb-wait", Ok(plan_fields("## Context\nWhy.")));
        assert_eq!(app.plan_review.as_ref().unwrap().shown(), Some("## Context\nWhy."));

        assert!(!app.plan_recheck_due(now), "read a moment ago");
        let later = now + crate::plan_review::RECHECK_INTERVAL;
        assert!(app.plan_recheck_due(later));
        assert_eq!(app.begin_plan_read(later).as_deref(), Some("cb-wait"));
        app.finish_plan_read("cb-wait", Ok(plan_fields("## Context\nChanged.")));
        let review = app.plan_review.as_ref().unwrap();
        assert!(review.changed, "a re-read with other wording pauses the decision");
        assert_eq!(review.shown(), Some("## Context\nWhy."), "the older text stays on screen");
    }

    #[test]
    fn enter_on_any_other_bead_still_opens_its_detail() {
        let mut app = plan_review_app();
        app.work.content.value_mut().unwrap().paused[0].labels.retain(|l| l != "plan:review");
        assert_eq!(app.on_key(key(KeyCode::Enter), 10, at(0)), AppAction::ReadBead);
        assert!(app.plan_review.is_none());
    }

    #[test]
    fn a_decision_is_one_write_and_its_answer_closes_the_page_on_the_same_row() {
        use crate::plan_review::PlanOutcome;
        let mut app = plan_review_app();
        app.on_key(key(KeyCode::Enter), 10, at(0));
        app.begin_plan_read(Instant::now());
        app.finish_plan_read("cb-wait", Ok(plan_fields("plan")));
        app.on_plan_review_key(key(KeyCode::Char('a')));
        app.on_plan_review_key(key(KeyCode::Tab));
        let action = app.on_plan_review_key(key(KeyCode::Enter));
        let request = WriteRequest::Plan { id: "cb-wait".into(), shown: "plan".into(), amended: None };
        assert_eq!(action, AppAction::Write(request.clone()));
        app.begin_write(&request, std::path::Path::new("bd"));
        assert!(app.notice.is_none(), "the page says it is saving; the header does not");

        // Refused as changed: the page stays, paused.
        let answer = |outcome| WriteAnswer::Plan { id: "cb-wait".into(), outcome };
        assert_eq!(app.finish_write(answer(PlanOutcome::Changed)), AppAction::None);
        assert!(app.plan_review.as_ref().is_some_and(|r| r.changed));

        // A failure is said on the page, never in the header.
        app.plan_review.as_mut().unwrap().saving = true;
        app.begin_write(&request, std::path::Path::new("bd"));
        app.finish_write(answer(PlanOutcome::Failed { message: "bd refused".into() }));
        assert_eq!(app.plan_review.as_ref().unwrap().error.as_deref(), Some("bd refused"));
        assert!(app.notice.is_none());

        // An amendment closes it, says so, and leaves the cursor on the row it opened from.
        app.begin_write(&request, std::path::Path::new("bd"));
        assert_eq!(app.finish_write(answer(PlanOutcome::Amended)), AppAction::RefreshWork);
        assert!(app.plan_review.is_none());
        assert_eq!(app.notice.as_deref(), Some(crate::plan_review::AMENDMENT_SAVED));
        assert_eq!(app.work_cursor, Some(WorkCursor::Bead("cb-wait".into())));
        assert_eq!(app.focus, PaneFocus::Work);
    }

    #[test]
    fn esc_on_the_page_returns_to_the_row_that_opened_it() {
        let mut app = plan_review_app();
        app.on_key(key(KeyCode::Enter), 10, at(0));
        assert_eq!(app.on_plan_review_key(key(KeyCode::Esc)), AppAction::None);
        assert!(app.plan_review.is_none());
        assert_eq!(app.work_cursor, Some(WorkCursor::Bead("cb-wait".into())));
        assert_eq!(app.focus, PaneFocus::Work);
        assert!(!app.plan_recheck_due(Instant::now()), "nothing to re-read once it is closed");
    }

    /// The page covers the screen, so the mouse never reaches the work list hidden beneath it:
    /// the row that opened the page is still the one selected when it closes.
    #[test]
    fn the_mouse_never_reaches_the_work_list_behind_the_plan_page() {
        let mut app = plan_review_app();
        app.note_layout(split_facts());
        app.on_key(key(KeyCode::Enter), 10, at(0));
        let (cursor, focus) = (app.work_cursor.clone(), app.focus);
        for event in [wheel(false, 30, 30), wheel(true, 30, 30), mouse_press(1, 1), mouse_press(30, 30)] {
            assert_eq!(app.on_mouse(event, no_metrics(), None, at(0)), AppAction::None);
        }
        assert!(app.plan_review.is_some());
        assert_eq!((app.work_cursor.clone(), app.focus), (cursor, focus));

        app.finish_plan_read("cb-wait", Ok(plan_fields("1\n2\n3\n4\n5\n6")));
        let review = app.plan_review.as_mut().expect("the page is open");
        review.note_geometry(6, 2);
        app.on_mouse(wheel(false, 30, 30), no_metrics(), None, at(0));
        assert_eq!(app.plan_review.as_ref().map(|r| r.scroll), Some(1), "the wheel scrolls the plan");

        app.on_plan_review_key(key(KeyCode::Char('m')));
        let cursor_before = app.plan_review.as_ref().and_then(|r| r.editor.clone());
        app.on_mouse(wheel(false, 30, 30), no_metrics(), None, at(0));
        assert_eq!(
            app.plan_review.as_ref().and_then(|r| r.editor.clone()),
            cursor_before,
            "the wheel never moves the amendment's cursor"
        );
    }

    /// The cb-lz5 queue sits between `Being planned` and `Unplanned`, and behaves like every
    /// other bead section once it is drawn at all.
    #[test]
    fn work_body_draws_the_ux_agreed_section_between_being_planned_and_unplanned() {
        let mut app = App::default();
        app.finish_work_refresh(
            Ok(WorkBuckets {
                ux_agreed: vec![test_bead("cb-agreed", Some(2))],
                ..WorkBuckets::default()
            }),
            at(0),
        );
        let body = work_body(&app, at(0));
        let index_of = |want: &str| {
            body.iter()
                .position(|l| matches!(l, WorkBodyLine::SectionHeader { title, .. } if *title == want))
                .unwrap_or_else(|| panic!("the {want} header is drawn"))
        };
        let agreed = index_of(UX_AGREED_SECTION);
        assert!(index_of("Being planned") < agreed);
        assert!(agreed < index_of("Unplanned"));
        assert!(matches!(
            body[agreed],
            WorkBodyLine::SectionHeader { title: UX_AGREED_SECTION, count: 1 }
        ));
        let row = body
            .iter()
            .position(|l| matches!(l, WorkBodyLine::Bead { bead, .. } if bead.id == "cb-agreed"))
            .expect("the bead's own row is drawn");
        assert!(agreed < row && row < index_of("Unplanned"));
    }

    /// The one section hidden rather than shown as `(none)` - and the other six still say it,
    /// which is the half that catches a fix applied too broadly.
    #[test]
    fn an_empty_ux_agreed_section_is_not_drawn_at_all() {
        let mut app = App::default();
        app.finish_work_refresh(Ok(WorkBuckets::default()), at(0));
        let body = work_body(&app, at(0));
        assert!(
            !body.iter().any(
                |l| matches!(l, WorkBodyLine::SectionHeader { title, .. } if *title == UX_AGREED_SECTION)
            ),
            "an empty UX queue draws no header at all"
        );
        let unplanned = body
            .iter()
            .position(|l| matches!(l, WorkBodyLine::SectionHeader { title: "Unplanned", count: 0 }))
            .expect("Unplanned still draws its own header");
        assert_eq!(body[unplanned + 1], WorkBodyLine::Empty);
    }

    /// A bead on Psylocke's second-look list is drawn under its own header, between Waiting on
    /// you and Merged, and never under Ready to produce; the header is hidden while the list is
    /// empty, like the producer queue (cb-wf24).
    #[test]
    fn work_body_draws_a_second_look_section_and_hides_it_when_empty() {
        let mut app = App::default();
        app.finish_work_refresh(
            Ok(WorkBuckets {
                second_look_beads: vec![test_bead("cb-again", Some(0))],
                ..WorkBuckets::default()
            }),
            at(0),
        );
        let body = work_body(&app, at(0));
        let index_of = |want: &str| {
            body.iter()
                .position(|l| matches!(l, WorkBodyLine::SectionHeader { title, .. } if *title == want))
                .unwrap_or_else(|| panic!("the {want} header is drawn"))
        };
        let second = index_of(SECOND_LOOK_SECTION);
        assert!(index_of("Waiting on you") < second);
        assert!(second < index_of("Merged, unverified"));
        assert!(matches!(
            body[second],
            WorkBodyLine::SectionHeader { title: SECOND_LOOK_SECTION, count: 1 }
        ));
        let row = body
            .iter()
            .position(|l| matches!(l, WorkBodyLine::Bead { bead, .. } if bead.id == "cb-again"))
            .expect("the bead's own row is drawn");
        assert!(second < row && row < index_of("Merged, unverified"));
        assert!(
            !body.iter().any(
                |l| matches!(l, WorkBodyLine::SectionHeader { title, .. } if *title == UX_AGREED_SECTION)
            ),
            "a second-look bead is not a producer's"
        );

        let mut app = App::default();
        app.finish_work_refresh(Ok(WorkBuckets::default()), at(0));
        let body = work_body(&app, at(0));
        assert!(
            !body.iter().any(
                |l| matches!(l, WorkBodyLine::SectionHeader { title, .. } if *title == SECOND_LOOK_SECTION)
            ),
            "an empty second-look list draws no header"
        );
    }

    /// Without the new bucket in `apply_pending_priority`, a keystroke on one of its rows leaves
    /// the old priority on screen until a board read lands.
    #[test]
    fn a_pending_priority_shows_on_a_ux_agreed_row() {
        let mut app = App::default();
        app.finish_work_refresh(
            Ok(WorkBuckets {
                ux_agreed: vec![test_bead("cb-agreed", Some(3))],
                ..WorkBuckets::default()
            }),
            at(0),
        );
        app.begin_write(&priority_write("cb-agreed", Some(3), 0), bd_path());
        let body = work_body(&app, at(0));
        let priority = body
            .iter()
            .find_map(|l| match l {
                WorkBodyLine::Bead { bead, .. } if bead.id == "cb-agreed" => Some(bead.priority),
                _ => None,
            })
            .expect("the row is drawn");
        assert_eq!(priority, Some(0));
    }

    #[test]
    fn planned_unclaimed_rows_carry_ready_or_waiting_tone() {
        let mut app = App::default();
        app.finish_work_refresh(
            Ok(WorkBuckets {
                planned: vec![test_bead("cb-ready", Some(2)), test_bead("cb-wait", Some(2))],
                assignable: vec![crate::model::Candidate::new("cb-ready", Some(2))],
                ..WorkBuckets::default()
            }),
            at(0),
        );

        let body = work_body(&app, at(0));
        let tone_of = |id: &str| {
            body.iter()
                .find_map(|line| match line {
                    WorkBodyLine::Bead { bead, tone, .. } if bead.id == id => Some(*tone),
                    _ => None,
                })
                .expect("the row is drawn")
        };
        assert_eq!(tone_of("cb-ready"), Some(WorkBeadTone::Ready));
        assert_eq!(tone_of("cb-wait"), Some(WorkBeadTone::Waiting));
    }

    #[test]
    fn enter_opens_and_closes_one_section() {
        let mut app = document_app();
        app.focus = PaneFocus::Work;
        for _ in 0..12 {
            app.on_key(key(KeyCode::Down), 10, at(0));
        }
        assert_eq!(app.work_cursor, Some(WorkCursor::More("Unplanned")));

        app.on_key(key(KeyCode::Enter), 10, at(0));
        let body = work_body(&app, at(0));
        assert_eq!(
            body.iter().filter(|l| matches!(l, WorkBodyLine::Bead { .. })).count(),
            14,
            "all twelve of the open section, plus the two claimed"
        );
        assert!(body.iter().any(|l| matches!(
            l,
            WorkBodyLine::More { section: "Unplanned", hidden: 4, expanded: true }
        )));

        // It survives a work refresh: a rerank of fifteen beads must not be interrupted by the
        // section shutting under the cursor.
        app.finish_work_refresh(
            Ok(WorkBuckets {
                unplanned: (1..=12).map(|n| test_bead(&format!("cb-{n:02}"), Some(4))).collect(),
                ..WorkBuckets::default()
            }),
            at(30),
        );
        assert!(app.expanded.contains("Unplanned"));

        // And `Enter` again folds it.
        app.work_cursor = Some(WorkCursor::More("Unplanned"));
        app.on_key(key(KeyCode::Enter), 10, at(30));
        assert!(!app.expanded.contains("Unplanned"));
    }

    /// History and the stale footer carry no cursor by the navigator's own choice, so a cursor
    /// clamped at the last bead row would put every line below it under a floor the pane could
    /// never scroll past - which is half of what this bead delivers, invisible on any real board.
    /// At the end of the cursor's run the keys go back to scrolling the pane.
    #[test]
    fn the_pane_scrolls_past_the_last_selectable_row_to_reach_history() {
        let mut app = document_app();
        app.focus = PaneFocus::Work;
        let lines = work_body(&app, at(0)).len();
        let viewport = 6;

        // Walk the cursor to the last selectable row, and past it.
        for _ in 0..40 {
            app.on_key(key(KeyCode::Down), viewport, at(0));
        }
        assert_eq!(app.work_cursor, Some(WorkCursor::More("Unplanned")));
        assert!(
            app.work.scroll + viewport >= lines,
            "the last line of the document — a History row — is on screen: \
             scroll {} + {viewport} of {lines}",
            app.work.scroll
        );

        // And back up again: the pane follows the keys the whole way.
        for _ in 0..40 {
            app.on_key(key(KeyCode::Up), viewport, at(0));
        }
        assert_eq!(app.work_cursor, Some(WorkCursor::Finding("unassign:cb-a".into())));
        assert_eq!(app.work.scroll, 0);
    }

    /// The least that keeps the new line visible, in both directions: a move onto a row already
    /// on screen leaves the pane where it was.
    #[test]
    fn a_cursor_move_within_the_viewport_does_not_move_the_pane() {
        let mut app = document_app();
        app.focus = PaneFocus::Work;
        for _ in 0..12 {
            app.on_key(key(KeyCode::Down), 6, at(0));
        }
        let scrolled = app.work.scroll;
        assert!(scrolled > 0, "the fixture must have scrolled, or this proves nothing");
        app.on_key(key(KeyCode::Up), 6, at(0));
        assert_eq!(app.work.scroll, scrolled, "the row above is already on screen");
    }

    /// A cursor naming a row that has gone is not a cursor at index 0: `Up` must re-seat it
    /// rather than reading as "already at the top" and leaving it stale for ever. Reachable from
    /// the keyboard with no refresh at all — collapse the section the cursor is standing in.
    #[test]
    fn up_reseats_a_cursor_whose_row_has_gone() {
        let mut app = document_app();
        app.focus = PaneFocus::Work;
        app.expanded.insert("Unplanned");
        // A bead only the OPEN section shows.
        app.work_cursor = Some(WorkCursor::Bead("cb-12".into()));
        assert!(app.work_cursor_index(at(0)).is_some(), "it is a target while the section is open");

        app.expanded.remove("Unplanned");
        assert_eq!(app.work_cursor_index(at(0)), None, "and gone once it is folded");

        app.on_key(key(KeyCode::Up), 10, at(0));
        assert_eq!(
            app.work_cursor,
            Some(WorkCursor::Finding("unassign:cb-a".into())),
            "Up put it back on a real row"
        );
    }

    // --- the pinned bead's document (cb-41r) --------------------------------------------------

    fn detail_bead() -> Bead {
        Bead {
            id: "cb-41r".into(),
            title: "Enter on a bead opens it".into(),
            status: "open".into(),
            issue_type: "feature".into(),
            labels: Vec::new(),
            priority: Some(2),
            updated_at: Some(
                DateTime::parse_from_rfc3339("2026-09-03T14:02:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            assignee: None,
            metadata: serde_json::Value::Null,
            external_ref: None,
        }
    }

    fn pinned(bead: Bead, body: DetailBody) -> BeadDetail {
        BeadDetail { bead, body }
    }

    #[test]
    fn bead_body_opens_with_the_title_then_the_fields() {
        let body = bead_body(&pinned(detail_bead(), DetailBody::Reading), 60);
        assert_eq!(body[0], BeadBodyLine::Title("Enter on a bead opens it".into()));
        assert_eq!(body[1], BeadBodyLine::Blank);
        assert_eq!(
            body[2],
            BeadBodyLine::Fields("open · feature · P2 · updated 14:02".into())
        );
        assert_eq!(body[3], BeadBodyLine::Blank);
        assert_eq!(body[4], BeadBodyLine::Dim("Reading cb-41r…".into()));
        assert_eq!(body.len(), 5, "a read in flight stops there");
    }

    #[test]
    fn the_fields_line_drops_what_the_bead_has_not_got() {
        let mut bead = detail_bead();
        assert_eq!(fields_line(&bead), "open · feature · P2 · updated 14:02");
        bead.labels = vec!["planned".into(), "human".into()];
        bead.assignee = Some("Rogue".into());
        bead.external_ref = Some("gh-212".into());
        assert_eq!(
            fields_line(&bead),
            "open · feature · P2 · planned,human · Rogue · gh-212 · updated 14:02"
        );
    }

    #[test]
    fn a_bead_with_no_priority_has_no_p_in_its_title() {
        let mut bead = detail_bead();
        assert_eq!(bead_title(&bead), "P2 feature");
        bead.priority = None;
        assert_eq!(bead_title(&bead), "feature");
    }

    #[test]
    fn a_long_body_line_wraps_at_the_pane_width() {
        let paragraph = "word ".repeat(40);
        let paragraph = paragraph.trim_end().to_string();
        let fields = crate::model::BeadDetailFields {
            description: Some(paragraph.clone()),
            design: None,
        };
        let body = bead_body(&pinned(detail_bead(), DetailBody::Ready(fields)), 40);
        let texts: Vec<String> = body
            .iter()
            .filter_map(|line| match line {
                BeadBodyLine::Body { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(texts.len() > 1, "a 200-cell paragraph wraps at 40");
        for text in &texts {
            assert!(
                UnicodeWidthStr::width(text.as_str()) <= 40,
                "line wider than the pane: {text:?}"
            );
        }
        assert_eq!(texts.join(" "), paragraph);
    }

    #[test]
    fn only_the_first_piece_of_a_wrapped_heading_is_a_heading() {
        let heading = format!("# {}", "long ".repeat(20).trim_end());
        let lines = body_lines(&heading, 30);
        assert!(lines.len() > 1);
        assert!(matches!(lines[0], BeadBodyLine::Body { heading: true, .. }));
        for line in &lines[1..] {
            assert!(matches!(line, BeadBodyLine::Body { heading: false, .. }));
        }
    }

    #[test]
    fn a_blank_line_inside_a_field_survives() {
        let lines = body_lines("one\n\ntwo", 40);
        assert_eq!(
            lines,
            vec![
                BeadBodyLine::Body { text: "one".into(), heading: false },
                BeadBodyLine::Body { text: String::new(), heading: false },
                BeadBodyLine::Body { text: "two".into(), heading: false },
            ]
        );
    }

    #[test]
    fn an_empty_bead_says_so() {
        let body = bead_body(
            &pinned(detail_bead(), DetailBody::Ready(crate::model::BeadDetailFields::default())),
            60,
        );
        assert_eq!(body[4], BeadBodyLine::Dim("No description.".into()));
        assert_eq!(body[5], BeadBodyLine::Blank);
        assert_eq!(body[6], BeadBodyLine::Dim("No design.".into()));
    }

    #[test]
    fn a_failed_read_is_one_red_line_and_a_retry() {
        let body = bead_body(
            &pinned(detail_bead(), DetailBody::Failed("bd: exit 2, no such bead".into())),
            60,
        );
        assert_eq!(body[4], BeadBodyLine::Error("bd show cb-41r failed".into()));
        assert_eq!(body[5], BeadBodyLine::Dim("Press g to retry.".into()));
        let drawn = format!("{body:?}");
        assert!(
            !drawn.contains("no such bead"),
            "the cause is for errors.jsonl alone: {drawn}"
        );
    }

    // --- `Enter` on a bead row, and what does and does not drop it (cb-41r) --------------------

    /// Walk the Work cursor to the first row of KIND, and return the app there.
    fn cursor_on_first_bead(app: &mut App) -> String {
        app.focus = PaneFocus::Work;
        for _ in 0..30 {
            if let Some(WorkCursor::Bead(id)) = app.work_cursor.clone() {
                return id;
            }
            app.on_key(key(KeyCode::Down), 10, at(0));
        }
        panic!("no bead row under the cursor");
    }

    #[test]
    fn enter_on_a_bead_row_pins_it_and_focuses_the_session_pane() {
        let mut app = document_app();
        let id = cursor_on_first_bead(&mut app);
        app.session.scroll = 9;

        assert_eq!(app.on_key(key(KeyCode::Enter), 10, at(0)), AppAction::ReadBead);
        let detail = app.bead_detail().expect("a bead is pinned");
        assert_eq!(detail.bead.id, id);
        assert_eq!(detail.body, DetailBody::Reading);
        assert_eq!(app.focus, PaneFocus::Session);
        assert_eq!(app.session.scroll, 0, "a bead opens at its top");
    }

    #[test]
    fn enter_on_the_same_bead_row_unpins_it_and_leaves_focus_on_work() {
        let mut app = document_app();
        cursor_on_first_bead(&mut app);
        app.on_key(key(KeyCode::Enter), 10, at(0));
        app.focus = PaneFocus::Work;

        assert_eq!(app.on_key(key(KeyCode::Enter), 10, at(0)), AppAction::None);
        assert_eq!(app.pin, None);
        assert_eq!(app.focus, PaneFocus::Work);
    }

    #[test]
    fn enter_on_a_different_bead_row_replaces_it_and_focuses_the_pane() {
        let mut app = document_app();
        let first = cursor_on_first_bead(&mut app);
        app.on_key(key(KeyCode::Enter), 10, at(0));
        app.focus = PaneFocus::Work;
        app.on_key(key(KeyCode::Down), 10, at(0));
        let Some(WorkCursor::Bead(second)) = app.work_cursor.clone() else {
            panic!("the next row is a bead");
        };
        assert_ne!(first, second);

        assert_eq!(app.on_key(key(KeyCode::Enter), 10, at(0)), AppAction::ReadBead);
        assert_eq!(app.bead_detail().unwrap().bead.id, second);
        assert_eq!(app.focus, PaneFocus::Session);
    }

    #[test]
    fn enter_on_a_finding_does_nothing() {
        let mut app = document_app();
        app.focus = PaneFocus::Work;
        assert!(matches!(app.work_cursor, Some(WorkCursor::Finding(_))));

        assert_eq!(app.on_key(key(KeyCode::Enter), 10, at(0)), AppAction::None);
        assert_eq!(app.pin, None);
        assert_eq!(app.focus, PaneFocus::Work);
        assert_eq!(app.notice, None, "silently, the navigator's choice");
    }

    #[test]
    fn enter_on_a_more_row_still_opens_the_section() {
        let mut app = document_app();
        app.focus = PaneFocus::Work;
        for _ in 0..12 {
            app.on_key(key(KeyCode::Down), 10, at(0));
        }
        assert_eq!(app.work_cursor, Some(WorkCursor::More("Unplanned")));

        app.on_key(key(KeyCode::Enter), 10, at(0));
        assert!(app.expanded.contains("Unplanned"));
        assert_eq!(app.pin, None, "a `+N more` row pins nothing");
    }

    #[test]
    fn a_pinned_bead_never_gives_the_child_the_keyboard() {
        let mut app = document_app();
        app.selected = Some("Rogue".into());
        app.focus = PaneFocus::Session;
        app.set_session_view(SessionView::Live {
            lines: Vec::new(),
            cursor: (0, 0),
            back: 0,
        });
        assert!(app.session_has_keyboard());

        app.pin = Some(SessionPin::Bead(BeadDetail {
            bead: detail_bead(),
            body: DetailBody::Reading,
        }));
        assert!(!app.session_has_keyboard());
    }

    #[test]
    fn a_live_view_does_not_reset_a_pinned_beads_scroll() {
        let mut app = document_app();
        app.pin = Some(SessionPin::Bead(BeadDetail {
            bead: detail_bead(),
            body: DetailBody::Reading,
        }));
        app.session.scroll = 7;
        app.set_session_view(SessionView::Live {
            lines: Vec::new(),
            cursor: (0, 0),
            back: 0,
        });
        assert_eq!(app.session.scroll, 7, "the bead can be scrolled while an agent is live");

        app.pin = None;
        app.set_session_view(SessionView::Live {
            lines: Vec::new(),
            cursor: (0, 0),
            back: 0,
        });
        assert_eq!(app.session.scroll, 0);
    }

    #[test]
    fn enter_under_fleet_focus_drops_the_pinned_bead() {
        let mut app = document_app();
        app.focus = PaneFocus::Fleet;
        app.selected = Some("Rogue".into());
        app.set_session_view(SessionView::Live {
            lines: Vec::new(),
            cursor: (0, 0),
            back: 0,
        });
        app.pin = Some(SessionPin::Bead(BeadDetail {
            bead: detail_bead(),
            body: DetailBody::Reading,
        }));

        app.on_key(key(KeyCode::Enter), 10, at(0));
        assert_eq!(app.focus, PaneFocus::Session);
        assert_eq!(app.pin, None);
    }

    #[test]
    fn enter_under_fleet_focus_that_refuses_keeps_the_pinned_bead() {
        let mut app = document_app();
        app.focus = PaneFocus::Fleet;
        app.selected = Some("Rogue".into());
        app.pin = Some(SessionPin::Bead(BeadDetail {
            bead: detail_bead(),
            body: DetailBody::Reading,
        }));
        app.set_session_view(SessionView::None);

        app.on_key(key(KeyCode::Enter), 10, at(0));
        assert_eq!(app.notice.as_deref(), Some("Rogue has no session"));
        assert_eq!(app.focus, PaneFocus::Fleet);
        assert!(app.bead_detail().is_some(), "a refusal does not steal the bead");
    }

    #[test]
    fn a_finished_read_fills_the_pinned_bead() {
        let mut app = App::default();
        app.pin = Some(SessionPin::Bead(BeadDetail {
            bead: detail_bead(),
            body: DetailBody::Reading,
        }));
        app.finish_bead_read(
            "cb-41r",
            Ok(crate::model::BeadDetailFields {
                description: Some("d".into()),
                design: Some("g".into()),
            }),
        );
        assert!(matches!(
            app.bead_detail().unwrap().body,
            DetailBody::Ready(_)
        ));
    }

    #[test]
    fn a_read_that_answers_after_it_was_unpinned_is_dropped() {
        let mut app = App::default();
        app.pin = None;
        app.finish_bead_read("cb-41r", Ok(crate::model::BeadDetailFields::default()));
        assert_eq!(app.pin, None);
    }

    #[test]
    fn a_read_for_a_different_bead_is_dropped() {
        let mut app = App::default();
        app.pin = Some(SessionPin::Bead(BeadDetail {
            bead: detail_bead(),
            body: DetailBody::Reading,
        }));
        app.finish_bead_read("cb-other", Ok(crate::model::BeadDetailFields::default()));
        assert_eq!(app.bead_detail().unwrap().body, DetailBody::Reading);
    }

    #[test]
    fn a_failed_read_keeps_its_cause_for_the_log() {
        let mut app = App::default();
        app.pin = Some(SessionPin::Bead(BeadDetail {
            bead: detail_bead(),
            body: DetailBody::Reading,
        }));
        app.finish_bead_read(
            "cb-41r",
            Err(ReadError::Invalid { source: "bd".into(), message: "boom".into() }),
        );
        assert!(matches!(
            app.bead_detail().unwrap().body,
            DetailBody::Failed(ref cause) if cause.contains("boom")
        ));
    }

    #[test]
    fn g_asks_for_the_pinned_bead_again_from_the_top() {
        let mut app = App::default();
        assert_eq!(app.restart_bead_read(), None, "g with nothing pinned asks nothing");
        app.pin = Some(SessionPin::Bead(BeadDetail {
            bead: detail_bead(),
            body: DetailBody::Ready(crate::model::BeadDetailFields::default()),
        }));
        assert_eq!(app.restart_bead_read().as_deref(), Some("cb-41r"));
        assert_eq!(app.bead_detail().unwrap().body, DetailBody::Reading);
    }

    /// Indentation is what a design field is made of - nested bullets and code blocks - and a
    /// `split(' ')` wrapper dropped every leading empty token, making `  - b` a sibling of the
    /// bullet above it.
    #[test]
    fn an_indented_body_line_keeps_its_indentation() {
        let lines = body_lines("```\n    let x = 1;\n- a\n  - b\n```", 40);
        let texts: Vec<String> = lines
            .iter()
            .map(|line| match line {
                BeadBodyLine::Body { text, .. } => text.clone(),
                other => panic!("not a body line: {other:?}"),
            })
            .collect();
        assert_eq!(texts, vec!["```", "    let x = 1;", "- a", "  - b", "```"]);
    }

    #[test]
    fn an_indented_line_that_wraps_keeps_the_indent_on_its_first_piece() {
        let lines = wrap_cells("    a bb ccc dddd", 8);
        assert_eq!(lines.first().map(String::as_str), Some("    a bb"));
        for line in &lines {
            assert!(UnicodeWidthStr::width(line.as_str()) <= 8, "{line:?}");
        }
    }

    #[test]
    fn dropping_a_pinned_bead_returns_the_session_pane_to_the_top() {
        let mut app = document_app();
        cursor_on_first_bead(&mut app);
        app.on_key(key(KeyCode::Enter), 10, at(0));
        app.session.scroll = 7;

        app.drop_pin();
        assert!(app.bead_detail().is_none());
        assert_eq!(app.session.scroll, 0);
    }

    #[test]
    fn unpinning_from_the_work_row_returns_the_session_pane_to_the_top() {
        let mut app = document_app();
        cursor_on_first_bead(&mut app);
        app.on_key(key(KeyCode::Enter), 10, at(0));
        app.session.scroll = 7;
        app.focus = PaneFocus::Work;

        app.on_key(key(KeyCode::Enter), 10, at(0));
        assert!(app.bead_detail().is_none());
        assert_eq!(app.session.scroll, 0);
        assert_eq!(app.focus, PaneFocus::Work);
    }

    /// Pin a bead over a scrolled pane, ready for a focus change. Leaves focus on Session,
    /// which is where `Enter` on a Work row puts it.
    fn pinned_and_scrolled() -> App {
        let mut app = document_app();
        cursor_on_first_bead(&mut app);
        app.on_key(key(KeyCode::Enter), 10, at(0));
        app.session.scroll = 7;
        app.notice = None;
        app
    }

    #[test]
    fn tab_to_fleet_drops_the_pinned_bead() {
        let mut app = pinned_and_scrolled();
        app.on_key(key(KeyCode::Tab), 10, at(0));
        assert_eq!(app.focus, PaneFocus::Fleet);
        assert!(app.bead_detail().is_none());
        assert_eq!(app.session.scroll, 0);
        assert!(app.notice.is_none(), "the pane changing is the feedback");
    }

    #[test]
    fn shift_tab_leaves_a_pinned_bead_where_it_is() {
        let mut app = pinned_and_scrolled();
        assert_eq!(app.focus, PaneFocus::Session);
        app.on_key(key(KeyCode::BackTab), 10, at(0));
        assert_eq!(app.focus, PaneFocus::Session);
        assert!(app.bead_detail().is_some());
        assert_eq!(app.session.scroll, 7);
    }

    #[test]
    fn f1_drops_the_pinned_bead() {
        let mut app = pinned_and_scrolled();
        app.on_key(key(KeyCode::F(1)), 10, at(0));
        assert_eq!(app.focus, PaneFocus::Fleet);
        assert!(app.bead_detail().is_none());
        assert_eq!(app.session.scroll, 0);
        assert!(app.notice.is_none());
    }

    #[test]
    fn f2_and_f3_and_a_tab_that_misses_fleet_keep_the_pinned_bead() {
        let mut app = pinned_and_scrolled();

        app.on_key(key(KeyCode::F(2)), 10, at(0));
        assert_eq!(app.focus, PaneFocus::Work);
        assert!(app.bead_detail().is_some());

        app.on_key(key(KeyCode::F(3)), 10, at(0));
        assert_eq!(app.focus, PaneFocus::Session);
        assert!(app.bead_detail().is_some());

        app.focus = PaneFocus::Work;
        app.on_key(key(KeyCode::Tab), 10, at(0));
        assert_eq!(app.focus, PaneFocus::Session);
        assert!(app.bead_detail().is_some());
    }

    // --- fleet health (cb-xhu.4.2) ---------------------------------------------------------------

    /// A `Fresh` health pane holding the approved mockup's own report.
    fn health_app() -> App {
        let mut app = App::default();
        app.begin_health_refresh(Instant::now());
        app.finish_health_refresh(Ok(model::mockup_report()), at(0));
        app
    }

    fn health_error() -> ReadError {
        ReadError::Invalid { source: "fleet-health".into(), message: "nope".into() }
    }

    #[test]
    fn the_health_cadence_is_its_own() {
        let mut app = App::default();
        let start = Instant::now();
        assert!(app.health_due(start), "nothing has been asked yet");
        assert!(app.begin_health_refresh(start));
        assert!(!app.begin_health_refresh(start), "a refusal reaches the caller");
        // A work, fleet or History read in flight says nothing about Health, and the reverse.
        assert!(app.begin_work_refresh(start, Utc::now()));
        assert!(app.begin_refresh(start));
        assert!(app.begin_history_refresh(start));
        app.finish_health_refresh(Ok(FleetHealth::default()), at(0));
        assert!(!app.health_due(start + Duration::from_secs(299)));
        assert!(app.health_due(start + HEALTH_REFRESH_INTERVAL));
    }

    /// The shape of the Work document's Health section, above everything else.
    fn work_shape(app: &App) -> Vec<String> {
        work_body(app, at(0))
            .iter()
            .map(|line| match line {
                WorkBodyLine::HealthHeader { count, failed } => {
                    format!("health-header {count} {failed}")
                }
                WorkBodyLine::HealthRow { text, tone } => format!("health {text} {tone:?}"),
                WorkBodyLine::SweepHeader { count, .. } => format!("sweep-header {count}"),
                WorkBodyLine::Blank => "blank".into(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn health_is_the_work_panes_first_section() {
        let mut app = document_app();
        app.begin_health_refresh(Instant::now());
        app.finish_health_refresh(Ok(model::mockup_report()), at(0));

        let shape = work_shape(&app);
        assert_eq!(
            &shape[..6],
            &[
                "health-header 4 false".to_string(),
                "health Psylocke asking 74m — cb-5kk Alert".to_string(),
                "health Xavier started 15× in 24h Warn".to_string(),
                "health Cyclops started 9× in 24h Warn".to_string(),
                "health Storm: 5 of 8 passes held no bead Warn".to_string(),
                "blank".to_string(),
            ],
            "{shape:?}"
        );
        assert_eq!(shape[6], "sweep-header 2", "Sweeps follows it: {shape:?}");
    }

    #[test]
    fn a_health_row_is_never_selectable() {
        let mut app = document_app();
        app.begin_health_refresh(Instant::now());
        app.finish_health_refresh(Ok(model::mockup_report()), at(0));

        for line in work_body(&app, at(0)) {
            if matches!(
                line,
                WorkBodyLine::HealthHeader { .. } | WorkBodyLine::HealthRow { .. }
            ) {
                assert_eq!(line.cursor(), None, "{line:?}");
            }
        }
        // The cursor still starts on the first selectable row, which is the first sweep finding.
        assert_eq!(
            work_body(&app, at(0)).iter().find_map(WorkBodyLine::cursor),
            Some(WorkCursor::Finding("unassign:cb-a".into()))
        );
    }

    #[test]
    fn no_health_findings_draws_no_health_section() {
        let mut app = document_app();
        app.begin_health_refresh(Instant::now());
        // A real report with nothing worth interrupting for: every flag clear.
        app.finish_health_refresh(
            Ok(FleetHealth {
                since: "2026-09-03T13:20:00Z".into(),
                until: "2026-09-04T13:20:00Z".into(),
                starts: vec![model::HealthStarts {
                    agent: "Storm".into(),
                    count: 3,
                    over: false,
                }],
                ..FleetHealth::default()
            }),
            at(0),
        );
        assert_eq!(work_shape(&app)[0], "sweep-header 2");
    }

    /// A machine that has never run the fleet has no logs, and `fleet-health` exits non-zero
    /// there. Ordinary, not news - so it must not draw the same header a failure with rows does.
    #[test]
    fn a_first_health_failure_draws_no_health_section() {
        let mut app = document_app();
        app.begin_health_refresh(Instant::now());
        app.finish_health_refresh(Err(health_error()), at(0));
        assert!(matches!(app.health.content, PaneContent::Unavailable { .. }));
        assert_eq!(work_shape(&app)[0], "sweep-header 2");
    }

    #[test]
    fn a_failed_health_read_with_rows_names_the_script() {
        let mut app = document_app();
        app.begin_health_refresh(Instant::now());
        app.finish_health_refresh(Ok(model::mockup_report()), at(0));
        app.begin_health_refresh(Instant::now());
        app.finish_health_refresh(Err(health_error()), at(60));
        assert_eq!(work_shape(&app)[0], "health-header 4 true");
    }

    // --- the pinned report -----------------------------------------------------------------------

    #[test]
    fn the_pinned_health_report_is_the_agreed_document() {
        let row = |text: &str, tone: Option<HealthTone>| HealthBodyLine::Row {
            text: text.into(),
            tone,
        };
        assert_eq!(
            health_body(&health_app().health),
            vec![
                HealthBodyLine::Title("Fleet health — last 24h".into()),
                HealthBodyLine::Window(
                    "2026-09-03T13:20:00Z → 2026-09-04T13:20:00Z".into()
                ),
                HealthBodyLine::Blank,
                HealthBodyLine::Section {
                    title: "Starts per name".into(),
                    note: Some("ceiling 8".into()),
                },
                row("  Xavier      15", Some(HealthTone::Alert)),
                row("  Cyclops      9", Some(HealthTone::Alert)),
                row("  Storm        8", None),
                row("  Beast        7", None),
                row("  Wolverine    4", None),
                row("  Psylocke     3", None),
                row("  Forge        3", None),
                row("  Rogue        2", None),
                row("  Cerebro      2", None),
                row("  Moira        1", None),
                HealthBodyLine::Blank,
                HealthBodyLine::Section {
                    title: "Passes that held no bead".into(),
                    note: None,
                },
                row("  Storm      5 of 8", Some(HealthTone::Warn)),
                row("  Cyclops    3 of 9", None),
                row("  Wolverine  2 of 4", None),
                row("  Rogue      1 of 2", None),
                row("  Beast      1 of 7", None),
                HealthBodyLine::Dim(
                    "  not counted (these roles hold no bead): Cerebro, Forge, Moira".into()
                ),
                HealthBodyLine::Blank,
                HealthBodyLine::Section {
                    title: "Running now".into(),
                    note: Some("long > 60m".into()),
                },
                row("  Psylocke   asking/verify     74m  cb-5kk", Some(HealthTone::Alert)),
                row("  Cyclops    working/build     17m  cb-2e9", None),
                row("  Storm      working/build     16m  cb-cz7", None),
                HealthBodyLine::Blank,
                HealthBodyLine::Section {
                    title: "Disarmed or given up on".into(),
                    note: None,
                },
                HealthBodyLine::Dim("  nothing in the window".into()),
            ]
        );
    }

    #[test]
    fn an_empty_health_section_says_nothing_in_the_window() {
        let mut app = App::default();
        app.begin_health_refresh(Instant::now());
        app.finish_health_refresh(
            Ok(FleetHealth {
                since: "2026-09-03T13:20:00Z".into(),
                until: "2026-09-04T13:20:00Z".into(),
                ..FleetHealth::default()
            }),
            at(0),
        );
        let body = health_body(&app.health);
        let nothing = body
            .iter()
            .filter(|line| {
                matches!(line, HealthBodyLine::Dim(text) if text == "  nothing in the window")
            })
            .count();
        assert_eq!(nothing, 4, "all four sections use the same words: {body:?}");
    }

    /// A role that holds no bead is never a row and never a finding — it is named once, on one
    /// trailing line, so a Forge with three no-op passes cannot read as a fault.
    #[test]
    fn roles_that_hold_no_bead_are_named_on_one_trailing_line() {
        let body = health_body(&health_app().health);
        let named: Vec<&HealthBodyLine> = body
            .iter()
            .filter(|line| matches!(line, HealthBodyLine::Dim(text) if text.contains("not counted")))
            .collect();
        assert_eq!(
            named,
            vec![&HealthBodyLine::Dim(
                "  not counted (these roles hold no bead): Cerebro, Forge, Moira".into()
            )],
            "sorted ascending, once"
        );
        for line in &body {
            if let HealthBodyLine::Row { text, .. } = line {
                assert!(!text.contains("Forge      3 of 3"), "Forge is not a passes row: {text:?}");
            }
        }
    }

    #[test]
    fn a_health_report_that_has_never_answered_says_it_is_reading() {
        assert_eq!(
            health_body(&App::default().health),
            vec![HealthBodyLine::Dim("Reading fleet health…".into())]
        );
    }

    #[test]
    fn a_stale_health_report_keeps_its_rows_under_a_red_line() {
        let mut app = health_app();
        app.begin_health_refresh(Instant::now());
        app.finish_health_refresh(Err(health_error()), at(60));
        let body = health_body(&app.health);
        assert_eq!(body[0], HealthBodyLine::Error("fleet-health failed".into()));
        assert_eq!(body[1], HealthBodyLine::Blank);
        assert_eq!(body[2], HealthBodyLine::Title("Fleet health — last 24h".into()));
        assert_eq!(
            body[body.len() - 1],
            HealthBodyLine::Dim("The last successful health report remains visible.".into())
        );
        assert_eq!(body[body.len() - 2], HealthBodyLine::Blank);
    }

    #[test]
    fn an_unavailable_health_report_offers_g() {
        let mut app = App::default();
        app.begin_health_refresh(Instant::now());
        app.finish_health_refresh(Err(health_error()), at(0));
        assert_eq!(
            health_body(&app.health),
            vec![
                HealthBodyLine::Error("fleet-health failed".into()),
                HealthBodyLine::Dim("Press g to retry.".into()),
            ]
        );
    }

    /// A `ts` that will not parse renders as the raw string: a writer that changed shape should
    /// be visible, not hidden behind a placeholder.
    #[test]
    fn a_disarm_row_carries_its_clock_its_name_and_its_detail() {
        let mut app = App::default();
        app.begin_health_refresh(Instant::now());
        app.finish_health_refresh(
            Ok(FleetHealth {
                since: "2026-09-03T13:20:00Z".into(),
                until: "2026-09-04T13:20:00Z".into(),
                disarmed: vec![
                    model::HealthDisarmed {
                        ts: "2026-09-04T09:02:11Z".into(),
                        event: "give-up".into(),
                        agent: Some("Xavier".into()),
                        detail: "5 starts produced no pass".into(),
                    },
                    model::HealthDisarmed {
                        ts: "not a time".into(),
                        event: "disarm-all".into(),
                        agent: None,
                        detail: "every name".into(),
                    },
                ],
                ..FleetHealth::default()
            }),
            at(0),
        );
        let rows: Vec<String> = health_body(&app.health)
            .into_iter()
            .filter_map(|line| match line {
                HealthBodyLine::Row { text, tone: None } if text.contains("produced")
                    || text.contains("every name") =>
                {
                    Some(text)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                "  09:02 Xavier     5 starts produced no pass".to_string(),
                "  not a time -          every name".to_string(),
            ]
        );
    }

    // --- the `h` key -----------------------------------------------------------------------------

    fn press(app: &mut App, code: KeyCode) {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE), 10, at(86_400));
    }

    #[test]
    fn a_pinned_health_report_never_gives_the_child_the_keyboard() {
        let mut app = document_app();
        app.selected = Some("Rogue".into());
        app.focus = PaneFocus::Session;
        app.set_session_view(SessionView::Live {
            lines: Vec::new(),
            cursor: (0, 0),
            back: 0,
        });
        assert!(app.session_has_keyboard());

        app.pin = Some(SessionPin::Health);
        assert!(!app.session_has_keyboard());
    }

    #[test]
    fn h_pins_the_health_report_and_moves_focus_to_the_session_pane() {
        for focus in [PaneFocus::Fleet, PaneFocus::Work, PaneFocus::Session] {
            let mut app = health_app();
            app.focus = focus;
            app.session.scroll = 7;
            press(&mut app, KeyCode::Char('h'));
            assert!(app.health_pinned(), "from {focus:?}");
            assert_eq!(app.focus, PaneFocus::Session, "from {focus:?}");
            assert_eq!(app.session.scroll, 0, "the report opens at its top");
        }
    }

    #[test]
    fn h_again_unpins_and_leaves_focus_alone() {
        let mut app = health_app();
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.focus, PaneFocus::Session);

        press(&mut app, KeyCode::Char('h'));
        assert!(!app.health_pinned());
        assert_eq!(app.pin, None);
        assert_eq!(app.focus, PaneFocus::Session, "unpinning leaves focus where it is");
    }

    /// `h` while the reader has never answered still pins: there is always something true to say
    /// about it, so it is never refused the way `Enter` under Fleet refuses an empty pane.
    #[test]
    fn h_pins_a_report_that_has_never_answered() {
        let mut app = App::default();
        press(&mut app, KeyCode::Char('h'));
        assert!(app.health_pinned());
        assert_eq!(
            health_body(&app.health),
            vec![HealthBodyLine::Dim("Reading fleet health…".into())]
        );
    }

    #[test]
    fn h_replaces_a_pinned_bead_and_enter_replaces_the_report() {
        let mut app = document_app();
        app.begin_health_refresh(Instant::now());
        app.finish_health_refresh(Ok(model::mockup_report()), at(0));
        app.focus = PaneFocus::Work;
        while !matches!(app.work_cursor, Some(WorkCursor::Bead(_))) {
            press(&mut app, KeyCode::Down);
        }
        press(&mut app, KeyCode::Enter);
        let pinned = app.bead_detail().expect("a bead is pinned").bead.id.clone();

        press(&mut app, KeyCode::Char('h'));
        assert!(app.health_pinned(), "`h` replaces the pinned bead");
        assert_eq!(app.bead_detail(), None, "one tenant, by construction");

        // And back again: `Enter` on the same row replaces the report with the bead.
        app.focus = PaneFocus::Work;
        press(&mut app, KeyCode::Enter);
        assert!(!app.health_pinned());
        assert_eq!(app.bead_detail().map(|d| d.bead.id.clone()), Some(pinned));
    }

    #[test]
    fn arriving_at_fleet_drops_the_pinned_health_report() {
        for (label, keys) in [
            ("Tab", vec![KeyCode::Tab]),
            ("F1", vec![KeyCode::F(1)]),
        ] {
            let mut app = health_app();
            press(&mut app, KeyCode::Char('h'));
            assert!(app.health_pinned(), "{label}");
            for key in keys {
                app.on_key(KeyEvent::new(key, KeyModifiers::NONE), 10, at(86_400));
            }
            assert_eq!(app.focus, PaneFocus::Fleet, "{label}");
            assert!(!app.health_pinned(), "{label} drops the pinned report (cb-lor)");
        }
    }

    #[test]
    fn f2_and_f3_leave_the_pinned_health_report_alone() {
        for key in [KeyCode::F(2), KeyCode::F(3)] {
            let mut app = health_app();
            press(&mut app, KeyCode::Char('h'));
            app.on_key(KeyEvent::new(key, KeyModifiers::NONE), 10, at(86_400));
            assert!(app.health_pinned(), "{key:?} leaves it pinned");
        }
    }

    // --- cb-10d.5: the give key --------------------------------------------------------------

    fn give_row(name: &str, role: &str, state: RowState, bead: Option<&str>) -> FleetRow {
        FleetRow { role: role.into(), state, bead: bead.map(Into::into), ..row(name) }
    }

    fn give_bead(id: &str, labels: &[&str], assignee: Option<&str>) -> Bead {
        crate::model::Bead {
            id: id.into(),
            title: "t".into(),
            status: "open".into(),
            issue_type: "feature".into(),
            labels: labels.iter().map(|l| l.to_string()).collect(),
            priority: Some(1),
            updated_at: None,
            assignee: assignee.map(Into::into),
            metadata: serde_json::Value::Null,
            external_ref: None,
        }
    }

    fn give_rows() -> Vec<FleetRow> {
        vec![
            give_row("Rogue", "producer", RowState::Dead, None),
            give_row("Storm", "producer", RowState::Dead, None),
            give_row("Cyclops", "producer", RowState::Working, Some("cb-9su")),
            give_row("Xavier", "ux", RowState::Dead, None),
        ]
    }

    fn set_fleet(app: &mut App, rows: Vec<FleetRow>) {
        app.fleet.refreshing = false;
        app.begin_refresh(Instant::now());
        app.finish_refresh(Ok(rows), at(0));
    }

    fn set_work(app: &mut App, planned: Vec<Bead>) {
        app.work.refreshing = false;
        app.begin_work_refresh(Instant::now(), at(0));
        app.finish_work_refresh(Ok(WorkBuckets { planned, ..WorkBuckets::default() }), at(0));
    }

    /// Rogue, Storm and Xavier on standby, Cyclops working; cb-44b and cb-55c planned, the Work
    /// cursor on cb-44b.
    fn give_app() -> App {
        let mut app = App::new();
        for name in ["Rogue", "Storm", "Xavier"] {
            app.armed.insert(name.to_string());
        }
        set_fleet(&mut app, give_rows());
        set_work(&mut app, vec![give_bead("cb-44b", &["ux:agreed"], None), give_bead("cb-55c", &["ux:agreed"], None)]);
        app.focus = PaneFocus::Work;
        app.work_cursor = Some(WorkCursor::Bead("cb-44b".into()));
        app
    }

    fn give_answer(outcome: crate::lifecycle::GiveOutcome) -> WriteAnswer {
        WriteAnswer::Give { name: "Rogue".into(), bead: "cb-44b".into(), outcome }
    }

    fn row_state(app: &App, name: &str) -> RowState {
        app.fleet_rows().iter().find(|r| r.name == name).unwrap().state.clone()
    }

    #[test]
    fn a_give_that_answered_draws_the_row_starting() {
        let mut app = give_app();
        assert_eq!(row_state(&app, "Rogue"), RowState::Standby);
        let request = WriteRequest::Give { name: "Rogue".into(), bead: "cb-44b".into() };
        app.begin_write(&request, bd_path());
        let action = app.finish_write(give_answer(crate::lifecycle::GiveOutcome::Ran {
            text: "Gave cb-44b to Rogue".into(),
        }));
        assert_eq!(action, AppAction::RefreshAll);
        assert_eq!(app.notice.as_deref(), Some("Gave cb-44b to Rogue"));
        assert_eq!(app.notice_tone, NoticeTone::News);
        assert_eq!(app.given.get("Rogue").map(String::as_str), Some("cb-44b"));
        assert_eq!(row_state(&app, "Rogue"), RowState::Starting);
    }

    #[test]
    fn a_give_whose_push_failed_is_red_and_still_given() {
        let mut app = give_app();
        let text = crate::give::unpushed("cb-44b", "Rogue");
        app.finish_write(give_answer(crate::lifecycle::GiveOutcome::Pushed { text: text.clone() }));
        assert_eq!(app.notice.as_deref(), Some(text.as_str()));
        assert_eq!(app.notice_tone, NoticeTone::Urgent);
        assert_eq!(app.given.get("Rogue").map(String::as_str), Some("cb-44b"));
    }

    #[test]
    fn a_refused_give_is_red_and_records_nothing() {
        let mut app = give_app();
        let action = app.finish_write(give_answer(crate::lifecycle::GiveOutcome::Failed {
            text: "bd would not give cb-44b to Rogue".into(),
        }));
        assert_eq!(action, AppAction::None);
        assert_eq!(app.notice.as_deref(), Some("bd would not give cb-44b to Rogue"));
        assert_eq!(app.notice_tone, NoticeTone::Urgent);
        assert!(app.given.is_empty());
    }

    #[test]
    fn a_give_in_flight_shows_the_dim_line() {
        let mut app = App::new();
        app.begin_write(&WriteRequest::Give { name: "Rogue".into(), bead: "cb-44b".into() }, bd_path());
        assert_eq!(app.notice.as_deref(), Some("Giving cb-44b to Rogue\u{2026}"));
        assert_eq!(app.notice_tone, NoticeTone::Pending);
    }

    #[test]
    fn a_given_bead_is_spoken_for() {
        let mut app = App::new();
        app.given.insert("Rogue".into(), "cb-44b".into());
        assert!(app.spoken_for().contains("cb-44b"));
    }

    #[test]
    fn a_given_entry_goes_when_the_start_is_seen() {
        let mut app = give_app();
        app.given.insert("Rogue".into(), "cb-44b".into());
        app.handed.insert("Rogue".into(), "cb-44b".into());
        app.prune_given();
        assert!(app.given.is_empty(), "handed");

        let mut app = give_app();
        app.given.insert("Rogue".into(), "cb-44b".into());
        app.releasing.insert(
            "Rogue".into(),
            crate::model::Releasing {
                bead: "cb-44b".into(),
                failed_at: None,
                cause: crate::lifecycle::GiveBack::DidNotStart,
            },
        );
        app.prune_given();
        assert!(app.given.is_empty(), "releasing");

        let mut app = give_app();
        app.given.insert("Rogue".into(), "cb-44b".into());
        let mut rows = give_rows();
        rows[0].state = RowState::Working;
        set_fleet(&mut app, rows);
        assert!(app.given.is_empty(), "the row reports working");
    }

    #[test]
    fn a_given_entry_goes_when_a_later_board_read_shows_it_unassigned() {
        let unassigned = || vec![give_bead("cb-44b", &["ux:agreed"], None)];
        // A read asked for BEFORE the give answered keeps it.
        let mut app = give_app();
        app.work.refreshing = false;
        app.begin_work_refresh(Instant::now(), at(0));
        app.given.insert("Rogue".into(), "cb-44b".into());
        app.finish_work_refresh(Ok(WorkBuckets { planned: unassigned(), ..WorkBuckets::default() }), at(0));
        assert!(app.given.contains_key("Rogue"), "an older read keeps it");
        // A read asked for AFTER drops it.
        set_work(&mut app, unassigned());
        assert!(app.given.is_empty(), "a later read that shows it unassigned drops it");
        // ... unless the bead is assigned to that agent.
        app.given.insert("Rogue".into(), "cb-44b".into());
        set_work(&mut app, vec![give_bead("cb-44b", &["ux:agreed"], Some("Rogue"))]);
        assert!(app.given.contains_key("Rogue"), "assigned to Rogue keeps it");
    }

    #[test]
    fn a_opens_the_list_beneath_the_bead_and_keeps_the_work_cursor() {
        let mut app = give_app();
        app.open_give(20, at(0));
        assert_eq!(app.give, Some(GivePicker { bead: "cb-44b".into(), cursor: "Rogue".into() }));
        assert_eq!(app.work_cursor, Some(WorkCursor::Bead("cb-44b".into())));
        let body = work_body(&app, at(0));
        let bead_line = body
            .iter()
            .position(|l| matches!(l, WorkBodyLine::Bead { bead, .. } if bead.id == "cb-44b"))
            .unwrap();
        let rows: Vec<usize> = body
            .iter()
            .enumerate()
            .filter(|(_, l)| matches!(l, WorkBodyLine::GiveRow { .. }))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(rows, (bead_line + 1..bead_line + 5).collect::<Vec<_>>());
        assert!(rows.iter().all(|&i| body[i].cursor().is_none()));
    }

    #[test]
    fn a_refuses_off_a_bead() {
        let mut app = give_app();
        app.work_cursor = None;
        app.open_give(20, at(0));
        assert_eq!(app.notice.as_deref(), Some("Put the cursor on a piece of work first"));
        assert!(app.give.is_none());
        app.work_cursor = Some(WorkCursor::Finding("unassign:cb-a".into()));
        app.open_give(20, at(0));
        assert!(app.give.is_none());
    }

    #[test]
    fn enter_gives_closes_and_asks_for_the_write() {
        let mut app = give_app();
        app.open_give(20, at(0));
        let action = app.choose_give(bd_path(), 20, at(0));
        assert_eq!(
            action,
            AppAction::Write(WriteRequest::Give { name: "Rogue".into(), bead: "cb-44b".into() })
        );
        assert!(app.give.is_none());
        assert_eq!(app.notice_tone, NoticeTone::Pending);
    }

    #[test]
    fn closing_keeps_a_running_writes_dim_line() {
        let mut app = give_app();
        app.set_pending_notice("Giving cb-1 to Storm\u{2026}".into());
        app.open_give(20, at(0));
        app.close_give();
        assert!(app.give.is_none());
        assert_eq!(app.notice.as_deref(), Some("Giving cb-1 to Storm\u{2026}"));
    }

    #[test]
    fn a_click_closes_the_list_and_does_nothing_else() {
        let mut app = give_app();
        app.open_give(20, at(0));
        let moved = MouseEvent { kind: MouseEventKind::Moved, ..mouse_press(1, 1) };
        assert_eq!(app.on_mouse(moved, no_metrics(), None, at(0)), AppAction::None);
        assert!(app.give.is_some(), "a motion leaves it open");
        let selected = app.selected.clone();
        assert_eq!(app.on_mouse(mouse_press(1, 1), no_metrics(), None, at(0)), AppAction::None);
        assert!(app.give.is_none());
        assert_eq!(app.focus, PaneFocus::Work);
        assert_eq!(app.selected, selected);
    }

    #[test]
    fn the_list_follows_the_fleet() {
        let mut app = give_app();
        app.open_give(20, at(0));
        let mut rows = give_rows();
        rows[0].state = RowState::Working;
        rows[0].bead = Some("cb-1".into());
        set_fleet(&mut app, rows.clone());
        app.revalidate_give(20, at(0));
        assert_eq!(app.give.as_ref().map(|p| p.cursor.as_str()), Some("Storm"));

        rows[1].state = RowState::Working;
        rows[1].bead = Some("cb-2".into());
        set_fleet(&mut app, rows);
        app.revalidate_give(20, at(0));
        assert!(app.give.is_none());
        assert_eq!(app.notice.as_deref(), Some("Nobody can take cb-44b right now"));

        let mut app = give_app();
        app.open_give(20, at(0));
        set_work(&mut app, vec![give_bead("cb-44b", &["ux:agreed"], Some("Storm"))]);
        app.revalidate_give(20, at(0));
        assert!(app.give.is_none());
        assert_eq!(app.notice.as_deref(), Some("cb-44b is already with Storm"));
    }

    #[test]
    fn the_list_survives_a_work_refresh() {
        let mut app = give_app();
        app.open_give(20, at(0));
        app.step_give(1, 20, at(0));
        set_work(&mut app, vec![give_bead("cb-44b", &["ux:agreed"], None), give_bead("cb-55c", &["ux:agreed"], None)]);
        app.revalidate_give(20, at(0));
        assert_eq!(app.give, Some(GivePicker { bead: "cb-44b".into(), cursor: "Storm".into() }));
    }

    #[test]
    fn the_list_row_under_the_cursor_is_kept_on_screen() {
        let mut app = App::new();
        let names: Vec<String> = (0..20).map(|i| format!("Imp{i:02}")).collect();
        for name in &names {
            app.armed.insert(name.clone());
        }
        set_fleet(
            &mut app,
            names.iter().map(|n| give_row(n, "producer", RowState::Dead, None)).collect(),
        );
        set_work(&mut app, vec![give_bead("cb-44b", &["ux:agreed"], None)]);
        app.focus = PaneFocus::Work;
        app.work_cursor = Some(WorkCursor::Bead("cb-44b".into()));
        app.open_give(8, at(0));
        for _ in 0..19 {
            app.step_give(1, 8, at(0));
            let line = app.give_cursor_line(at(0)).unwrap();
            assert!(
                (app.work.scroll..app.work.scroll + 8).contains(&line),
                "line {line} scroll {}",
                app.work.scroll
            );
        }
        assert_eq!(app.give.as_ref().unwrap().cursor, "Imp19");
    }
}
