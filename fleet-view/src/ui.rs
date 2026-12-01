//! The read-only fleet screen, drawn from `App` and an injected `now` and from nothing else.
//!
//! No function here reads a file, runs a program or asks the clock: two draws of one `App` at one
//! `now` produce the same bytes, which is what makes the `TestBackend` cases below assertions
//! about the screen rather than about the machine they run on.
//!
//! Fleet and Work are two independent, bordered widgets stacked one above the other - each has its
//! own title, its own focus and border style, and its own scroll offset carried on its own `Pane`.
//! There is no longer a single scrollable document behind them: `App::on_key` moves only the
//! focused pane, and this module lays each pane out, renders it, and reports its own geometry back
//! through `metrics` so the event loop can page and clamp each one independently.
//!
//! The row vocabulary is `emacs/cerebro.el`'s, deliberately unchanged (`cerebro--glyph`,
//! `cerebro--elapsed`, `cerebro--state-label`, `cerebro--entry`): a navigator reading this screen
//! beside `M-x cerebro` must not have to learn a second set of glyphs, and a difference between
//! the two would read as a difference in the fleet. A signal this module draws is one some
//! reader actually supplies: the `standby` row from what this view armed, and the stop-flag mark
//! (cb-44b) from `App::flagged`, which the event loop fills. Nothing here is inferred from the
//! rows alone, because inventing a signal would show supervisor intent as observed fact - and
//! where the two views deliberately differ, as they do on a flagged `standby` row, the rule and
//! its reason live in `flag_shows_for`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::lifecycle::LastExit;
use crate::supervisor::{ReadOnlyReason, SupervisionMode};
use crate::app::{
    self, App, CopySelection, CopySnapshot, FleetBodyLine, LayoutFacts, Metrics, Pane, PaneContent,
    PaneFocus, PaneMetrics, PaneSizes,
};
use crate::lifecycle;
use crate::model::{Bead, FleetRow, HealthTone, RowState};
#[cfg(test)]
use crate::model::WorkBuckets;
use crate::session::SessionView;

/// The floor the whole screen needs. Below it the screen says so and shows nothing else: half a
/// row of a fleet is worse than a sentence saying the window is too small.
pub const MIN_COLUMNS: u16 = 40;
pub const MIN_ROWS: u16 = 12;

/// At and above this width the Role and For columns are shown; below it only Agent, State and
/// Bead survive, which is what the navigator chose over squeezing five columns into forty.
pub const WIDE_COLUMNS: u16 = 64;

/// At or above this width the screen splits into a fixed-width left column and a session pane;
/// below it all three panes stack. The navigator chose 100 so the session never gets fewer than
/// sixty cells beside the fleet, and so a 110-cell half-screen stays split.
pub const SPLIT_COLUMNS: u16 = 100;

/// The left column's width when the screen is split - Fleet and Work in their narrow columns, and
/// every remaining cell to the session.
pub const LEFT_COLUMN: u16 = 40;

/// The left column's starting width on a window with room to spare, in outer cells: enough for
/// every roster role to be whole and the standby sentences nearly so (cb-hjf).
pub const WIDE_LEFT_COLUMN: u16 = 52;

/// The window width at which the left column starts `WIDE_LEFT_COLUMN` rather than `LEFT_COLUMN`.
/// 52 + 2 borders + 80: agents print to eighty columns, so the session pane keeps eighty inner
/// cells or the wider list is not taken at all.
pub const WIDE_LEFT_COLUMN_SCREEN: u16 = 134;

/// The left column's width when the navigator has not set one. THE one place that rule lives, so
/// `split`, `fleet_width` and `app::reset_notice` cannot disagree about the default.
///
/// It picks the STARTING width only: an override is still the navigator's and survives every
/// resize, and `Shift-Home` hands the width back to this rule by clearing it.
pub fn default_left_column(screen_width: u16) -> u16 {
    if screen_width >= WIDE_LEFT_COLUMN_SCREEN {
        WIDE_LEFT_COLUMN
    } else {
        LEFT_COLUMN
    }
}

/// The narrowest a pane may be made, in outer cells: two borders and enough body for a truncated
/// bead line. The navigator saw this floor in the mockup (cb-bch.1).
pub const MIN_PANE_COLUMNS: u16 = 24;

/// The shortest a pane may be made, in outer rows: two borders and one body row. This is the `3`
/// the two existing caps in `split` already use, given a name.
pub const MIN_PANE_ROWS: u16 = 3;

/// The left column's outer width, clamped so both it and Session keep `MIN_PANE_COLUMNS`.
///
/// Each ceiling here ends `.max(MIN_…)`, and that is load-bearing rather than defensive: on a
/// screen at the `MIN_COLUMNS`/`MIN_ROWS` floor the ceiling arithmetic lands BELOW the floor, and
/// `u16::clamp` panics when `min > max` - which would take the whole view down on the smallest
/// terminal, where it is least recoverable.
pub fn clamp_left_column(requested: u16, screen_width: u16) -> u16 {
    let ceiling = screen_width.saturating_sub(MIN_PANE_COLUMNS).max(MIN_PANE_COLUMNS);
    requested.clamp(MIN_PANE_COLUMNS, ceiling)
}

/// Fleet's outer height in the split layout, clamped so Work keeps `MIN_PANE_ROWS`.
pub fn clamp_split_fleet(requested: u16, column_height: u16) -> u16 {
    let ceiling = column_height.saturating_sub(MIN_PANE_ROWS).max(MIN_PANE_ROWS);
    requested.clamp(MIN_PANE_ROWS, ceiling)
}

/// Fleet's outer height in the stacked layout, clamped so Work AND Session each keep
/// `MIN_PANE_ROWS`.
pub fn clamp_stacked_fleet(requested: u16, available_height: u16) -> u16 {
    let ceiling = available_height.saturating_sub(2 * MIN_PANE_ROWS).max(MIN_PANE_ROWS);
    requested.clamp(MIN_PANE_ROWS, ceiling)
}

/// Work's outer height in the stacked layout given Fleet's, clamped so Session keeps
/// `MIN_PANE_ROWS`.
///
/// Fleet's height is taken CLAMPED and subtracted first, which is what makes growing Fleet take
/// rows from Work and leave Session alone (the navigator's own reading order: Session is the pane
/// they are usually looking at).
pub fn clamp_stacked_work(requested: u16, available_height: u16, fleet_outer: u16) -> u16 {
    let ceiling = available_height
        .saturating_sub(fleet_outer)
        .saturating_sub(MIN_PANE_ROWS)
        .max(MIN_PANE_ROWS);
    requested.clamp(MIN_PANE_ROWS, ceiling)
}

/// The header's first span: what this process is allowed to do with the checkout (cb-kcs.1).
///
/// The navigator chose the header line as the WHOLE of the TUI's ownership surface, over a third
/// bordered pane and over an unfocusable strip: ownership must not take a Tab stop or rows from
/// Fleet and Work.
///
/// **Four spellings, and these are all of them** — agreed at cb-abs's design stage, em dash and
/// all. With one window there is nothing to declare, so no spelling names a second implementation
/// or a declaration that could not be read: a project whose `project.conf` still carries a
/// `fleet_supervisor` line is not read at all and nothing is said about it. A fifth spelling
/// appearing here is a design change, not a refactor.
///
/// The detail behind `could not take charge` — which endpoint, which other checkout, which record
/// was malformed — goes to stderr when the screen exits and never into the header: an absolute
/// path in a status line is unreadable at any width.
pub fn supervision_title(mode: &SupervisionMode) -> String {
    match mode {
        SupervisionMode::Supervising => "Cerebro — supervising".to_string(),
        // Not holding it yet, and nothing has failed: the half-second before the first acquire.
        SupervisionMode::ReadOnly(ReadOnlyReason::NotOwned) => "Cerebro — starting".to_string(),
        SupervisionMode::ReadOnly(ReadOnlyReason::OwnedBy) => {
            "Cerebro — read-only; another window is driving this fleet".to_string()
        }
        SupervisionMode::ReadOnly(ReadOnlyReason::LockError(_)) => {
            "Cerebro — read-only; this window could not take charge of the fleet".to_string()
        }
    }
}

/// How many beads each Work section shows before it says `+N more` - the panel's own
/// `cerebro-beads-per-section`, and for the same reason: an unplanned backlog is unbounded, and
/// without a cap the two sections worth reading are pushed off the bottom by the third.
pub const WORK_ROWS_PER_SECTION: usize = 8;

const AGENT_FLOOR: usize = 14;
const ROLE_FLOOR: usize = 13;
const STATE_FLOOR: usize = 12;
const BEAD_FLOOR: usize = 10;

const GREEN: Color = Color::Green;
const GOLD: Color = Color::Yellow;
const BLUE: Color = Color::Blue;
const RED: Color = Color::Red;

/// The selected row's background. `DarkGray` rather than an RGB colour: the fleet view runs in
/// whatever terminal the navigator has, and every state colour on the row must stay legible on
/// it. Reversed video was the alternative and loses the row's own green/gold/red entirely.
const SELECTED_BG: Color = Color::DarkGray;

fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

/// True when AREA is below the floor the whole screen needs - the one frame `main`'s clamp must
/// skip entirely rather than run against, because a too-small frame's own metrics are the zeros
/// `draw_too_small` implies, and clamping either pane's real offset against a borrowed zero would
/// silently reset it the moment the terminal happens to dip below the floor and come back.
pub fn too_small(area: Rect) -> bool {
    area.width < MIN_COLUMNS || area.height < MIN_ROWS
}

/// The geometry one draw of APP at NOW in AREA would produce, one `PaneMetrics` per widget.
///
/// This calls the same `split` and `pane_geometry` helpers `draw` renders from, so a page size, a
/// clamp and a range cue can never be computed from three different geometries.
pub fn metrics(app: &App, now: DateTime<Utc>, area: Rect) -> Metrics {
    if too_small(area) {
        return Metrics {
            fleet: PaneMetrics { content_lines: 0, viewport_lines: 0, inner_width: 0 },
            work: PaneMetrics { content_lines: 0, viewport_lines: 0, inner_width: 0 },
            session: PaneMetrics { content_lines: 0, viewport_lines: 0, inner_width: 0 },
        };
    }
    let fleet_lines = displayed_fleet_document(app, now, fleet_width(area));
    let (_, fleet_rect, work_rect, session_rect) =
        split(area, fleet_lines.len(), work_content_lines(app, now, area), app.panes);
    let work_inner_width = (work_rect.width as usize).saturating_sub(2);
    let work_lines = displayed_work_document(app, now, work_inner_width);
    let session_lines =
        displayed_session_document(app, (session_rect.width as usize).saturating_sub(2));
    let (fleet_viewport, _) = pane_geometry(fleet_rect, fleet_lines.len());
    let (work_viewport, _) = pane_geometry(work_rect, work_lines.len());
    let (session_viewport, _) = pane_geometry(session_rect, session_lines.len());
    Metrics {
        fleet: PaneMetrics {
            content_lines: fleet_lines.len(),
            viewport_lines: fleet_viewport,
            inner_width: inner_width(fleet_rect),
        },
        work: PaneMetrics {
            content_lines: work_lines.len(),
            viewport_lines: work_viewport,
            inner_width: work_inner_width,
        },
        session: PaneMetrics {
            content_lines: session_lines.len(),
            viewport_lines: session_viewport,
            inner_width: inner_width(session_rect),
        },
    }
}

/// What one draw of APP at NOW in AREA would lay out, for `App::note_layout`.
///
/// It calls the same `split` `draw` and `metrics` call, so a chord and a drawn border cannot come
/// from two pieces of arithmetic. It builds the fleet body a third time per tick, which is the
/// same trade `work_content_lines`' own comment records and is measured against a 200ms poll over
/// a roster of a few dozen rows.
pub fn layout_facts(app: &App, now: DateTime<Utc>, area: Rect) -> LayoutFacts {
    if too_small(area) {
        // `usable: false`, exactly as `metrics` returns zeroed `PaneMetrics` here: there is no
        // layout to move a divider in, and a stale one would be worse than none.
        return LayoutFacts::default();
    }
    let fleet_lines = displayed_fleet_document(app, now, fleet_width(area));
    let (_, fleet, work, session) =
        split(area, fleet_lines.len(), work_content_lines(app, now, area), app.panes);
    LayoutFacts {
        usable: true,
        split: area.width >= SPLIT_COLUMNS,
        width: area.width,
        available: area.height.saturating_sub(1),
        left_column: fleet.width,
        fleet_rows: fleet.height,
        work_rows: work.height,
        fleet,
        work,
        session,
    }
}

/// Build the copy snapshot for a plain left press over a pane's visible text body in copy mode.
pub fn copy_snapshot_for_event(
    app: &App,
    now: DateTime<Utc>,
    area: Rect,
    event: MouseEvent,
) -> Option<CopySnapshot> {
    if !app.copy_mode
        || event.kind != MouseEventKind::Down(MouseButton::Left)
        || !event.modifiers.is_empty()
        || app.quit_refusal.is_some()
        || app.confirm.is_some()
        || too_small(area)
    {
        return None;
    }
    let facts = layout_facts(app, now, area);
    let pane = match mouse_target(event.column, event.row, facts) {
        MouseTarget::Pane(pane) => pane,
        MouseTarget::Divider(_, _) | MouseTarget::Nothing => return None,
    };
    let (outer, document, pane_scroll) = match pane {
        PaneFocus::Fleet => (
            facts.fleet,
            displayed_fleet_document(app, now, fleet_width(area)).into_owned(),
            app.fleet.scroll,
        ),
        PaneFocus::Work => (
            facts.work,
            displayed_work_document(app, now, inner_width(facts.work)).into_owned(),
            app.work.scroll,
        ),
        PaneFocus::Session => (
            facts.session,
            displayed_session_document(app, inner_width(facts.session)).into_owned(),
            app.session.scroll,
        ),
    };
    let retained_scroll = app
        .copy
        .as_ref()
        .filter(|copy| copy.source() == pane)
        .map(|copy| copy.snapshot.scroll);
    let (viewport_lines, _) = pane_geometry(outer, document.len());
    let inner = Block::default().borders(Borders::ALL).inner(outer);
    let body = Rect { height: viewport_lines as u16, ..inner };
    if body.width == 0
        || body.height == 0
        || !body.contains(Position { x: event.column, y: event.row })
    {
        return None;
    }
    let scroll = retained_scroll
        .unwrap_or(pane_scroll)
        .min(document.len().saturating_sub(viewport_lines));
    let line = scroll + usize::from(event.row.saturating_sub(body.y));
    let Some(line) = document.get(line) else {
        return None;
    };
    if app::copy_width(line) == 0 {
        return None;
    }
    Some(CopySnapshot { pane, body, document, scroll, viewport_lines })
}

/// Which divider a drag moves. One variant per `PaneSizes` field, so a divider maps to exactly
/// one stored override and a reset cannot clear the wrong one.
///
/// `LeftColumn` and `SplitFleet` exist only in the split layout; `StackedFleet` and `StackedWork`
/// only in the stacked one. `mouse_target` is what decides which are on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Divider {
    LeftColumn,
    SplitFleet,
    StackedFleet,
    StackedWork,
}

/// What lies under the pointer at (COLUMN, ROW).
///
/// Dividers win over panes: a divider cell IS a pane's border cell, and a press on it must start a
/// drag rather than move focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseTarget {
    /// A divider, and which of its two adjacent cells was grabbed: 0 for the upper/left cell, 1
    /// for the lower/right one. The grab offset is what keeps the grabbed cell under the pointer
    /// for the whole drag, so the divider never jumps on the first press.
    Divider(Divider, u16),
    /// Inside this pane's outer rect, border included, and not on a divider.
    Pane(PaneFocus),
    /// The header row, a gap, or any position at all while the frame is too small: nothing.
    Nothing,
}

/// The ONE place a screen position becomes a divider or a pane. Pure over FACTS.
///
/// The order of the rules is load-bearing: the vertical divider is tested before the horizontal
/// one, so the cell where the two cross belongs to the divider that spans the whole height, which
/// is the one a pointer in that corner is aiming at.
pub fn mouse_target(column: u16, row: u16, facts: LayoutFacts) -> MouseTarget {
    if !facts.usable {
        return MouseTarget::Nothing;
    }
    // Saturating, like every other subtraction in this bead: a zero-height rect is unreachable
    // while `usable` is true, and is one clamp change away from being a panic in the draw path.
    let bottom = |rect: Rect| rect.bottom().saturating_sub(1);

    if facts.split {
        let spans = row >= facts.fleet.y && row <= bottom(facts.session);
        if spans && facts.left_column >= 1 {
            if column == facts.left_column - 1 {
                return MouseTarget::Divider(Divider::LeftColumn, 0);
            }
            if column == facts.left_column {
                return MouseTarget::Divider(Divider::LeftColumn, 1);
            }
        }
        if column < facts.left_column.saturating_sub(1) {
            if row == bottom(facts.fleet) {
                return MouseTarget::Divider(Divider::SplitFleet, 0);
            }
            if row == facts.work.y {
                return MouseTarget::Divider(Divider::SplitFleet, 1);
            }
        }
    } else {
        if row == bottom(facts.fleet) {
            return MouseTarget::Divider(Divider::StackedFleet, 0);
        }
        if row == facts.work.y {
            return MouseTarget::Divider(Divider::StackedFleet, 1);
        }
        if row == bottom(facts.work) {
            return MouseTarget::Divider(Divider::StackedWork, 0);
        }
        if row == facts.session.y {
            return MouseTarget::Divider(Divider::StackedWork, 1);
        }
    }

    let point = Position::new(column, row);
    for (rect, pane) in [
        (facts.fleet, PaneFocus::Fleet),
        (facts.work, PaneFocus::Work),
        (facts.session, PaneFocus::Session),
    ] {
        if rect.contains(point) {
            return MouseTarget::Pane(pane);
        }
    }
    MouseTarget::Nothing
}

/// A pane's inner width in cells: its own width less the two border columns.
fn inner_width(outer: Rect) -> usize {
    (outer.width as usize).saturating_sub(2)
}

/// Split AREA into the one-line header, the Fleet, Work and Session rects.
///
/// At `SPLIT_COLUMNS` or wider: a `LEFT_COLUMN`-wide column holding Fleet over Work by the
/// existing rule - Fleet's natural outer height capped at half the column, Work taking the rest -
/// and the Session pane taking the remaining width at the column's full height.
///
/// Below it: three stacked panes. Fleet takes its natural outer height capped at a third of the
/// available height, then Work takes its natural outer height capped at half of what is left, and
/// Session takes the remainder. Both caps are floored at three outer rows, so every pane keeps at
/// least one inner row at the 40x12 minimum.
fn split(
    area: Rect,
    fleet_content_lines: usize,
    work_content_lines: usize,
    sizes: PaneSizes,
) -> (Rect, Rect, Rect, Rect) {
    let rows = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).split(area);
    let header = rows[0];
    let available = rows[1];
    let fleet_natural = fleet_content_lines + 2;

    if area.width >= SPLIT_COLUMNS {
        // The override is the navigator's; the fixed `LEFT_COLUMN` is what the layout would have
        // had. Either way it goes through the same clamp `resize_action` asks, so a chord and a
        // drawn border can never disagree about where the divider may go.
        let left_width =
            clamp_left_column(sizes.left_column.unwrap_or_else(|| default_left_column(area.width)), area.width);
        let columns =
            Layout::horizontal([Constraint::Length(left_width), Constraint::Min(0)]).split(available);
        let left = columns[0];
        let cap = ((left.height as usize) / 2).max(MIN_PANE_ROWS as usize);
        let natural = fleet_natural.min(cap) as u16;
        let fleet_outer =
            clamp_split_fleet(sizes.split_fleet_rows.unwrap_or(natural), left.height);
        let stacked =
            Layout::vertical([Constraint::Length(fleet_outer), Constraint::Min(0)]).split(left);
        return (header, stacked[0], stacked[1], columns[1]);
    }

    let height = available.height as usize;
    let natural_fleet = fleet_natural.min((height / 3).max(MIN_PANE_ROWS as usize)) as u16;
    let fleet_outer =
        clamp_stacked_fleet(sizes.stacked_fleet_rows.unwrap_or(natural_fleet), available.height);
    let remaining = height.saturating_sub(fleet_outer as usize);
    let natural_work =
        (work_content_lines + 2).min((remaining / 2).max(MIN_PANE_ROWS as usize)).min(remaining) as u16;
    // Work is clamped AFTER Fleet and against Fleet's clamped height, which is what makes growing
    // Fleet take rows from Work and leave Session alone.
    let work_outer = clamp_stacked_work(
        sizes.stacked_work_rows.unwrap_or(natural_work),
        available.height,
        fleet_outer,
    );
    let panes = Layout::vertical([
        Constraint::Length(fleet_outer),
        Constraint::Length(work_outer),
        Constraint::Min(0),
    ])
    .split(available);
    (header, panes[0], panes[1], panes[2])
}

/// How many lines the Work pane's body will come to, for the one caller that needs it before
/// `split` has said how wide that pane is.
///
/// Only the stacked layout reads it - the split layout gives Work every row Fleet does not want,
/// whatever its body comes to - so this builds nothing at all on a wide screen. In the stacked
/// layout the pane is the screen's own width, so there is no probe and no guess: the width passed
/// here is the width the body will be built at.
///
/// It does mean a narrow terminal builds the Work body twice per `draw` and twice per `metrics`.
/// That is deliberate and measured against the alternative: threading one build through both
/// would make `split` take the lines rather than derive them, and the panes refresh on a
/// five-second and a thirty-second clock over a roster and a board of a few dozen rows.
fn work_content_lines(app: &App, now: DateTime<Utc>, area: Rect) -> usize {
    if area.width >= SPLIT_COLUMNS {
        return 0;
    }
    displayed_work_document(app, now, (area.width as usize).saturating_sub(2)).len()
}

fn current_fleet_document(app: &App, now: DateTime<Utc>, width: u16) -> Vec<Line<'static>> {
    fleet_document(app, now, width, app.selected_index())
}

fn displayed_fleet_document(
    app: &App,
    now: DateTime<Utc>,
    width: u16,
) -> Cow<'_, [Line<'static>]> {
    app.copy
        .as_ref()
        .filter(|copy| copy.source() == PaneFocus::Fleet)
        .map(|copy| Cow::Borrowed(copy.snapshot.document.as_slice()))
        .unwrap_or_else(|| Cow::Owned(current_fleet_document(app, now, width)))
}

fn current_work_document(app: &App, now: DateTime<Utc>, width: usize) -> Vec<Line<'static>> {
    work_document(app, now, width)
}

fn displayed_work_document(
    app: &App,
    now: DateTime<Utc>,
    width: usize,
) -> Cow<'_, [Line<'static>]> {
    app.copy
        .as_ref()
        .filter(|copy| copy.source() == PaneFocus::Work)
        .map(|copy| Cow::Borrowed(copy.snapshot.document.as_slice()))
        .unwrap_or_else(|| Cow::Owned(current_work_document(app, now, width)))
}

fn current_session_document(app: &App, width: usize) -> Vec<Line<'static>> {
    session_document(app, width).into_owned()
}

fn displayed_session_document(app: &App, width: usize) -> Cow<'_, [Line<'static>]> {
    app.copy
        .as_ref()
        .filter(|copy| copy.source() == PaneFocus::Session)
        .map(|copy| Cow::Borrowed(copy.snapshot.document.as_slice()))
        .unwrap_or_else(|| Cow::Owned(current_session_document(app, width)))
}

/// How wide the Fleet pane will be, before `split` runs - `default_left_column` when AREA is at
/// least `SPLIT_COLUMNS` wide, AREA's own width otherwise.
///
/// It exists because `draw` and `metrics` both need the fleet body before the split, and the
/// screen's width stopped being the Fleet pane's width the moment a third pane appeared beside
/// it. Safe to compute first: the fleet body's LINE COUNT does not depend on width, only its
/// column layout does.
fn fleet_width(area: Rect) -> u16 {
    if area.width >= SPLIT_COLUMNS {
        default_left_column(area.width)
    } else {
        area.width
    }
}

/// OUTER's visible body-line count and whether its content is long enough to need the range cue,
/// from OUTER's own height and TOTAL_LINES alone.
///
/// A clipped pane gives up its inner rectangle's last row to the cue, so its viewport is one
/// shorter than an unclipped pane of the same size would show. Below two inner rows there is no
/// row to spare for a cue at all, so the pane is never treated as clipped - the 40x12 floor
/// guarantees at least two inner rows once a pane has been through `split`, but this stays
/// defensive rather than relying on that.
fn pane_geometry(outer: Rect, total_lines: usize) -> (usize, bool) {
    let inner_height = outer.height.saturating_sub(2) as usize;
    if inner_height < 2 {
        (inner_height, false)
    } else if total_lines > inner_height {
        (inner_height - 1, true)
    } else {
        (inner_height, false)
    }
}

/// Render APP at NOW into FRAME.
pub fn draw(frame: &mut Frame<'_>, app: &App, now: DateTime<Utc>) {
    let area = frame.area();
    if too_small(area) {
        draw_too_small(frame, area);
        return;
    }
    // The quit refusal takes the whole screen, header included: it is the one thing here that
    // stops the navigator leaving, and it must not look like the smallest confirmation on the
    // screen (Q4). It does not scroll, and the three panes behind it keep their own offsets.
    if let Some(live) = &app.quit_refusal {
        let header = Rect { height: 1, ..area };
        let body = Rect { y: area.y + 1, height: area.height - 1, ..area };
        frame.render_widget(Paragraph::new(header_line(app, header.width)), header);
        render_alert_pane(
            frame,
            body,
            Line::from(Span::styled(
                lifecycle::quit_refusal_title(live.len()),
                Style::default().fg(RED).add_modifier(Modifier::BOLD),
            )),
            &lifecycle::quit_refusal_lines(live),
        );
        return;
    }
    if let Some(review) = &app.plan_review {
        draw_plan_review(frame, area, review);
        return;
    }
    if app.decisions.open {
        let header = Rect { height: 1, ..area };
        let body = Rect { y: area.y + 1, height: area.height - 1, ..area };
        frame.render_widget(Paragraph::new(decisions_header(app, header.width)), header);
        draw_decisions(frame, body, app, now);
        return;
    }
    let current_fleet_lines = displayed_fleet_document(app, now, fleet_width(area));
    let (header, fleet_rect, work_rect, session_rect) =
        split(area, current_fleet_lines.len(), work_content_lines(app, now, area), app.panes);
    frame.render_widget(Paragraph::new(header_line(app, header.width)), header);

    let fleet_selection = app
        .copy
        .as_ref()
        .filter(|copy| copy.source() == PaneFocus::Fleet);
    let fleet_lines = fleet_selection
        .map(|copy| copy.snapshot.document.as_slice())
        .unwrap_or(current_fleet_lines.as_ref());
    let fleet_scroll = fleet_selection
        .map(|copy| copy.snapshot.scroll)
        .unwrap_or(app.fleet.scroll);
    let fleet_count = app.fleet.content.value().map(|rows| rows.len());
    let fleet_title = pane_title(&app.fleet, "Fleet", failed(&app.work), fleet_count);
    render_pane(
        frame,
        fleet_rect,
        Line::from(Span::styled(
            fleet_title,
            title_style(&app.fleet, app.focus == PaneFocus::Fleet),
        )),
        app.focus == PaneFocus::Fleet,
        &fleet_lines,
        fleet_scroll,
        fleet_selection,
    );

    let work_inner_width = (work_rect.width as usize).saturating_sub(2);
    let current_work_lines = displayed_work_document(app, now, work_inner_width);
    let work_selection = app
        .copy
        .as_ref()
        .filter(|copy| copy.source() == PaneFocus::Work);
    let work_lines = work_selection
        .map(|copy| copy.snapshot.document.as_slice())
        .unwrap_or(current_work_lines.as_ref());
    let work_scroll = work_selection
        .map(|copy| copy.snapshot.scroll)
        .unwrap_or(app.work.scroll);
    let work_title = pane_title(&app.work, "Work", failed(&app.fleet), None);
    render_pane(
        frame,
        work_rect,
        Line::from(Span::styled(work_title, title_style(&app.work, app.focus == PaneFocus::Work))),
        app.focus == PaneFocus::Work,
        &work_lines,
        work_scroll,
        work_selection,
    );

    let session_focused = app.focus == PaneFocus::Session;
    let current_session_lines =
        displayed_session_document(app, (session_rect.width as usize).saturating_sub(2));
    let session_selection = app
        .copy
        .as_ref()
        .filter(|copy| copy.source() == PaneFocus::Session);
    let session_lines = session_selection
        .map(|copy| copy.snapshot.document.as_slice())
        .unwrap_or(current_session_lines.as_ref());
    let session_scroll = session_selection
        .map(|copy| copy.snapshot.scroll)
        .unwrap_or(app.session.scroll);
    // RED is this screen's spelling for a thing that went wrong, and a refused launch is the one
    // Session state that is one.
    let session_border =
        matches!(app.session.view, SessionView::Refused { .. }).then_some(RED);
    render_bordered_pane(
        frame,
        session_rect,
        session_title(app, session_focused),
        session_focused,
        session_border,
        &session_lines,
        session_scroll,
        session_selection,
    );

    // The child's cursor, and only while the pane has the keyboard - the navigator's choice (Q2)
    // over painting a second, dim block into an unfocused pane. It stays deterministic: the
    // position came from `App`, materialised before the frame.
    if app.session_has_keyboard() {
        if let SessionView::Live { cursor: (row, col), back: 0, .. } = &app.session.view {
            let inner = Rect {
                x: session_rect.x + 1,
                y: session_rect.y + 1,
                width: session_rect.width.saturating_sub(2),
                height: session_rect.height.saturating_sub(2),
            };
            // A child that has just been resized can report a position outside the pane for a
            // moment, and a cursor drawn over somebody else's border is worse than none.
            if *row < inner.height && *col < inner.width {
                frame.set_cursor_position(Position { x: inner.x + col, y: inner.y + row });
            }
        }
    }
}

/// A pane that reports a FAILURE: red border, no focus, no scrolling.
///
/// Its two users are the quit refusal and a refused launch, and neither is focusable.
fn render_alert_pane(
    frame: &mut Frame<'_>,
    outer: Rect,
    title: Line<'static>,
    lines: &[Line<'static>],
) {
    render_bordered_pane(frame, outer, title, false, Some(RED), lines, 0, None);
}

/// One widget: its border (focus only), its title (status colour, bold only while focused), its
/// scrolled body, and - when its content outgrows its inner height - the reserved range-cue row.
///
/// LINES is the pane's whole body, already built for this frame's width, and is BORROWED: the
/// retained transcript is up to ten thousand lines and is handed to this function every frame.
/// SCROLL is that pane's own offset. TITLE carries its own styling - two spans for the Session
/// pane, the title in its own style and then the dim hint, and one for Fleet and Work. Borders
/// carry focus alone: an unfocused pane is always the ordinary thin, dim border whatever its title
/// reports, and a focused pane is always the thick, bright-blue one - status colour is the title's
/// own signal, not the border's, so a focused stale/unavailable pane keeps its gold/red title
/// behind a blue border rather than losing that colour to focus.
fn render_pane(
    frame: &mut Frame<'_>,
    outer: Rect,
    title: Line<'static>,
    focused: bool,
    lines: &[Line<'static>],
    scroll: usize,
    selection: Option<&CopySelection>,
) {
    render_bordered_pane(frame, outer, title, focused, None, lines, scroll, selection);
}

fn copy_highlight_line(
    line: &Line<'static>,
    line_number: usize,
    selection: &CopySelection,
) -> Line<'static> {
    let mut spans = Vec::new();
    let mut pending_text = String::new();
    let mut pending_style = None;
    let mut column = 0;
    let flush = |spans: &mut Vec<Span<'static>>,
                 text: &mut String,
                 style: &mut Option<Style>| {
        if !text.is_empty() {
            spans.push(Span::styled(std::mem::take(text), style.unwrap_or_default()));
        }
        *style = None;
    };
    for span in &line.spans {
        for character in span.content.chars() {
            let selected = selection.cell_selected(line_number, column);
            let style = if selected {
                span.style.bg(Color::DarkGray)
            } else {
                span.style
            };
            if pending_style != Some(style) {
                flush(&mut spans, &mut pending_text, &mut pending_style);
                pending_style = Some(style);
            }
            pending_text.push(character);
            column = column.saturating_add(character.to_string().width());
        }
    }
    flush(&mut spans, &mut pending_text, &mut pending_style);
    let mut output = Line::from(spans).style(line.style);
    if let Some(alignment) = line.alignment {
        output = output.alignment(alignment);
    }
    output
}

/// `render_pane`, with the border colour given rather than derived from focus. RED is this
/// screen's one spelling for a thing that went wrong, and the two panes that use it - the quit
/// refusal and a refused launch - are not focusable.
#[allow(clippy::too_many_arguments)]
fn render_bordered_pane(
    frame: &mut Frame<'_>,
    outer: Rect,
    title: Line<'static>,
    focused: bool,
    border: Option<Color>,
    lines: &[Line<'static>],
    scroll: usize,
    selection: Option<&CopySelection>,
) {
    let (border_type, border_style) = match border {
        Some(color) => (BorderType::Plain, Style::default().fg(color)),
        None if focused => (BorderType::Thick, Style::default().fg(BLUE)),
        None => (BorderType::Plain, dim()),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(border_style)
        .title(title);
    let inner = block.inner(outer);
    frame.render_widget(block, outer);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let total = lines.len();
    let (viewport_lines, clipped) = pane_geometry(outer, total);
    let body_height = viewport_lines as u16;
    let clamped_scroll = scroll.min(total.saturating_sub(viewport_lines));
    let body_rect = Rect { height: body_height, ..inner };
    // The visible window alone, rather than the whole document with `Paragraph::scroll`: nothing
    // here sets `.wrap`, so a `Paragraph` neither reflows nor re-splits lines and the rendering is
    // identical - but a pane now pays for its viewport rather than for its document, which is what
    // makes a ten-thousand-line retained transcript free to draw.
    let last = (clamped_scroll + viewport_lines).min(total);
    let visible = lines[clamped_scroll..last]
        .iter()
        .enumerate()
        .map(|(offset, line)| {
            selection
                .map(|selection| copy_highlight_line(line, clamped_scroll + offset, selection))
                .unwrap_or_else(|| line.clone())
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(visible), body_rect);
    if clipped {
        let first = clamped_scroll + 1;
        let last = (clamped_scroll + viewport_lines).min(total);
        let cue_rect = Rect { y: inner.y + body_height, height: 1, ..inner };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(format!("Rows {first}–{last} of {total}"), dim()))),
            cue_rect,
        );
    }
}

/// Below the floor the screen is replaced, not cropped: the heading and these seven lines are the
/// whole screen, and the quit keys are named because a navigator who cannot resize still has to
/// get out.
fn draw_too_small(frame: &mut Frame<'_>, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title("Terminal too small");
    let text = vec![
        Line::from("Cerebro needs at least"),
        Line::from(format!("{MIN_COLUMNS} columns x {MIN_ROWS} rows.")),
        Line::from(""),
        Line::from(format!("Current size: {} x {}.", area.width, area.height)),
        Line::from(""),
        Line::from("Resize the terminal,"),
        Line::from("or press q/Esc/Ctrl-C to quit."),
    ];
    frame.render_widget(
        Paragraph::new(text)
            .style(Style::default().fg(GOLD))
            .block(block),
        area,
    );
}

/// `HH:MM:SS`, in UTC, because `now` is: a rendered clock that depended on the machine's zone
/// would make this renderer impure in the one way its tests could not see.
fn clock(at: DateTime<Utc>) -> String {
    at.format("%H:%M:%S").to_string()
}

fn pane_color<T>(pane: &Pane<T>) -> Color {
    match &pane.content {
        PaneContent::Stale { .. } => GOLD,
        PaneContent::Unavailable { .. } => RED,
        _ => BLUE,
    }
}

/// True when this pane has nothing current to show - the condition its healthy peer answers by
/// putting its own last refresh time in its title, so a navigator reading past a failure can see
/// how current the surviving half is.
fn failed<T>(pane: &Pane<T>) -> bool {
    matches!(
        pane.content,
        PaneContent::Stale { .. } | PaneContent::Unavailable { .. }
    )
}

/// One pane's title text. NAME is `Fleet` or `Work`; COUNT is the number a fresh pane carries
/// beside its name, and `None` for Work, whose section headers each carry one already.
fn pane_title<T>(pane: &Pane<T>, name: &str, peer_failed: bool, count: Option<usize>) -> String {
    match &pane.content {
        PaneContent::Loading => name.to_string(),
        PaneContent::Fresh { read_at, .. } => {
            if peer_failed {
                format!("{name} — refreshed {}", clock(*read_at))
            } else {
                match count {
                    Some(count) => format!("{name} {count}"),
                    None => name.to_string(),
                }
            }
        }
        PaneContent::Stale { failed_at, .. } => {
            format!("{name} — stale since {}", clock(*failed_at))
        }
        PaneContent::Unavailable { .. } => format!("{name} unavailable"),
    }
}

/// A pane's title style: status colour always wins over focus, because source health is what the
/// title exists to report. A healthy pane is bold blue only while focused and the ordinary dim
/// style otherwise; a stale or unavailable pane keeps its gold/red colour whether focused or not,
/// gaining only the bold weight focus already gives every title.
fn title_style<T>(pane: &Pane<T>, focused: bool) -> Style {
    if failed(pane) {
        let style = Style::default().fg(pane_color(pane));
        if focused { style.add_modifier(Modifier::BOLD) } else { style }
    } else if focused {
        Style::default().fg(BLUE).add_modifier(Modifier::BOLD)
    } else {
        dim()
    }
}

/// The newest failure on the screen, and whether the pane that suffered it still has something
/// worth reading.
///
/// One headline for two panes, decided while planning cb-vyp.3: the pane titles and bodies
/// already say which source failed, and naming a pane up here wraps the line sooner than the
/// approved header allows. So the header answers the only question it can answer in one clause -
/// how recently something went wrong.
fn newest_failure(app: &App) -> Option<(DateTime<Utc>, bool)> {
    fn of<T>(content: &PaneContent<T>) -> Option<(DateTime<Utc>, bool)> {
        match content {
            PaneContent::Stale { failed_at, .. } => Some((*failed_at, true)),
            PaneContent::Unavailable { failed_at, .. } => Some((*failed_at, false)),
            _ => None,
        }
    }
    let fleet = of(&app.fleet.content);
    let work = of(&app.work.content);
    match (fleet, work) {
        (Some(fleet), Some(work)) => Some(if work.0 > fleet.0 { work } else { fleet }),
        (some, None) | (None, some) => some,
    }
}

/// The lifecycle keys this mode offers, or `None` in read-only - where the header is exactly what
/// it has always been.
///
/// One function so the two hint strings cannot disagree about what they are measuring.
fn lifecycle_hint(mode: &SupervisionMode) -> Option<&'static str> {
    match mode {
        SupervisionMode::Supervising => Some("s/f/k start·finish·kill"),
        SupervisionMode::ReadOnly(_) => None,
    }
}

/// What a hint clause gives way to when the line will not fit.
///
/// Ranks are dropped WHOLE: every clause of the lowest rank present goes at once, then the next.
/// That is what keeps this behaviour-preserving (cb-51u) — the three literal format strings it
/// replaces dropped in exactly these groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum HintRank {
    /// A clause offered on every screen whatever is on it, and therefore paid for on every
    /// screen. The first thing to go, and it goes ALONE: the ordinary hundred-column screen has
    /// very little slack - `the_ordinary_screen_has_one_cell_of_slack_at_a_hundred_columns` is
    /// where that number is pinned - so an unconditional clause at any higher rank drops a
    /// whole tier of hints the navigator asked by name to keep
    /// (`the_ordinary_screen_keeps_every_hint_at_a_hundred_columns`).
    Optional,
    /// Moving around the screen. The second thing to go: a navigator can find `Tab` and the arrow
    /// keys by pressing them.
    Movement,
    /// Keys that act on what the cursor is on, and `x`. Shown only while their key acts on
    /// something, so they are already conditional; they give way second.
    Cursor,
    /// The keys that change the fleet, and the two a navigator cannot guess from the screen.
    /// Never dropped: a terminal too narrow for these truncates, exactly as it always has.
    Kept,
}

/// One clause of the hint line: the text as drawn, without its leading `" | "`, and its rank.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HintClause {
    text: &'static str,
    rank: HintRank,
}

/// What a clause costs the line beyond its own text.
///
/// It LEADS each clause rather than joining pairs, which is how `fit_hints` has always built the
/// string. That is load-bearing for the arithmetic: because every drawn piece begins with it, the
/// width of the concatenation is the plain sum of the pieces' widths, with no off-by-one for the
/// joins. A future change that put a separator BETWEEN clauses instead would silently make
/// `tier_width` disagree with the string `fit_hints` builds.
const HINT_SEPARATOR: &str = " | ";

/// The width the hint budget is measured against.
///
/// Deliberately its own constant and NOT [`SPLIT_COLUMNS`], which is also 100 today: that one is
/// where the screen splits into a left column and a session pane. The two agreeing is a
/// coincidence, not a fact either should inherit from the other.
///
/// `#[cfg(test)]` because nothing in the drawn path reads it: `fit_hints` is given the terminal's
/// actual width, and this is the width the GUARDS measure against. It is production's number all
/// the same - a plan fixing a clause literal reads it here - and not compiling it into the binary
/// is how that stays true rather than becoming a constant nobody reads.
#[cfg(test)]
const HINT_BUDGET_COLUMNS: usize = 100;

impl HintClause {
    /// The cells this clause costs when it is drawn, its leading separator included.
    ///
    /// Cells and not chars or bytes: `⇧`, `←`, `→` and `·` all appear in clause texts, and what
    /// the budget is about is what the terminal draws.
    fn width(&self) -> usize {
        HINT_SEPARATOR.width() + self.text.width()
    }
}

/// The cells the clauses at or above `floor` cost together, separators included.
fn tier_width(clauses: &[HintClause], floor: HintRank) -> usize {
    clauses
        .iter()
        .filter(|clause| clause.rank >= floor)
        .map(HintClause::width)
        .sum()
}

/// The floor [`fit_hints`] settles on for `clauses` beside `used` cells at `width`.
///
/// The lowest of `Optional`, `Movement`, `Cursor` whose join fits, and `Kept` when none of them
/// does. `fit_hints` is this plus the join, so the fitter and anything that measures the budget
/// can never disagree about which tier a screen gets.
fn hint_floor(clauses: &[HintClause], used: usize, width: usize) -> HintRank {
    for floor in [HintRank::Optional, HintRank::Movement, HintRank::Cursor] {
        if used + tier_width(clauses, floor) <= width {
            return floor;
        }
    }
    HintRank::Kept
}

/// The hint string that fits `width` cells beside the `used` cells already drawn.
///
/// Drops the lowest rank present, whole, and tries again. `HintRank::Kept` is never dropped, so a
/// terminal narrower than those clauses truncates - which is what it has always done.
///
/// The leading `" | "` belongs to each clause: `header_line` pushes this as a span with no
/// separator of its own.
fn fit_hints(clauses: &[HintClause], used: usize, width: usize) -> String {
    let floor = hint_floor(clauses, used, width);
    clauses
        .iter()
        .filter(|clause| clause.rank >= floor)
        .map(|clause| format!("{HINT_SEPARATOR}{}", clause.text))
        .collect()
}

/// Every clause this screen offers, in the order they are drawn.
///
/// The order is the drawn string, and it is the order the literal format strings this replaces
/// had: the lifecycle clause between the movement hints and `x act`. Adding a hint is one row
/// here plus a rank, never a width decision (cb-51u) - and
/// `no_screen_loses_a_required_hint_tier_at_its_own_width` is what says whether the row you added
/// fits, naming the clause and the overspend if it does not.
fn hint_clauses(app: &App) -> Vec<HintClause> {
    let mut clauses = vec![
        HintClause { text: "Tab/F1-F3 pane", rank: HintRank::Movement },
        HintClause { text: "↑/↓/PgUp/PgDn move", rank: HintRank::Movement },
    ];
    if let Some(text) = lifecycle_hint(&app.supervision) {
        clauses.push(HintClause { text, rank: HintRank::Kept });
    }
    // Whatever `lifecycle_hint` returned, including `None` on a read-only view: acting on a sweep
    // finding writes to the shared board, which is deliberately outside the supervision lease.
    // Only while there IS a finding - on the ordinary day the hint is exactly what it was.
    if !app.work_findings().is_empty() {
        clauses.push(HintClause { text: "x act", rank: HintRank::Cursor });
    }
    // UNCONDITIONAL, unlike every clause around it: the Health section is hidden on a healthy
    // fleet, so the header hint alone would leave `h` undiscoverable exactly when the fleet is
    // fine - and `h` always does something, pinning whatever the pane holds including
    // `Reading fleet health…`. Outside the supervision lease, as `x` is: it reads logs and
    // decides nothing.
    //
    // `Optional` and not the `Cursor` rank cb-xhu.4.2's plan named: the ordinary hundred-column
    // screen has ONE cell of slack, so an unconditional clause at `Cursor` - or at `Movement` -
    // drops the whole movement tier with it, which
    // `the_ordinary_screen_keeps_every_hint_at_a_hundred_columns` exists to forbid by the
    // navigator's own request. `Optional` keeps the plan's stated intent (it gives way before
    // the keys a navigator cannot guess) and costs no existing hint anything: it is dropped
    // first and alone, so the key is offered wherever there is room and nowhere it would push
    // something else off.
    // cb-10d.5: at `h health`'s rank and for its reason, and only while `a` acts on the row.
    if matches!(app.work_cursor, Some(app::WorkCursor::Bead(_))) {
        clauses.push(HintClause { text: "a give", rank: HintRank::Optional });
    }
    clauses.push(HintClause { text: "h health", rank: HintRank::Optional });
    // cb-zeih.1: offered while something waits, beside the count it opens; on an ordinary day it
    // costs the header nothing.
    if decisions_count(app).is_some() {
        clauses.push(HintClause { text: "D open decisions", rank: HintRank::Cursor });
    }
    // cb-bch.1, at the same `Optional` rank as `h health` above and for the same reason: the
    // ordinary hundred-column screen has about one cell of slack, so an unconditional clause at
    // any higher rank drops a whole tier of hints the navigator asked by name to keep. It is
    // unconditional because the chords always do something, and outside the supervision lease
    // because moving a divider changes this screen and nothing else.
    clauses.push(HintClause { text: "⇧←→ size", rank: HintRank::Optional });
    // The two clauses of cb-kcs.5.4, by the same rule and for the same reason: both write to the
    // shared board rather than to this checkout's sessions, so both are shown on a read-only
    // view. Each only while the cursor is on a row that key acts on. cb-41r's `Enter bead` rides
    // beside the priority keys by the same rule.
    match &app.work_cursor {
        Some(app::WorkCursor::Bead(_)) => {
            clauses.push(HintClause { text: "0-4/+/-/u priority", rank: HintRank::Cursor });
            clauses.push(HintClause { text: "Enter bead", rank: HintRank::Cursor });
        }
        Some(app::WorkCursor::More(_)) => {
            clauses.push(HintClause { text: "Enter show all", rank: HintRank::Cursor })
        }
        _ => {}
    }
    // cb-d31, by the same rule as `x act` and the priority keys above: a clause is shown only
    // while its key acts on what is under the cursor. Fleet focus alone - Work's own `Enter` is a
    // different key on a different row and carries its own clause.
    if app.focus == PaneFocus::Fleet && app.session_reachable() {
        clauses.push(HintClause { text: "Enter session", rank: HintRank::Cursor });
    }
    clauses.push(HintClause {
        text: if failed(&app.fleet) || failed(&app.work) { "g retry" } else { "g refresh" },
        rank: HintRank::Kept,
    });
    clauses.push(HintClause { text: "q/Esc/Ctrl-C quit", rank: HintRank::Kept });
    clauses
}

/// The one status line: the title, what is happening right now, and the keys.
///
/// `refreshing...` wins over a retained failure: a navigator looking at a stale pane most wants
/// to know that recovery is already under way, and the pane's own title keeps saying it is
/// stale. `g retry` rather than `g refresh` until BOTH panes are fresh - the key is the same, and
/// what it is for has changed.
fn header_line(app: &App, width: u16) -> Line<'static> {
    // A live session that holds the keyboard replaces the header entirely - the navigator's
    // choice, over keeping a hint line that advertises `q`, `g` and the arrows while none of them
    // reach this screen. Everything else the header carries applies whenever one does not.
    if app.session_has_keyboard() {
        let name = app.selected.clone().unwrap_or_else(|| "The session".to_string());
        return Line::from(Span::raw(format!(
            "{name} has the keyboard | F1 Fleet, F2 Work, F3 Session, F4 Team decisions"
        )));
    }
    let mut spans = header_state_spans(app);
    // The hints give way before the state does, by rank and whole (`fit_hints`). Ownership made
    // the title up to twenty-eight cells longer (cb-kcs.1), which pushed `q/Esc/Ctrl-C quit` off a
    // hundred-column screen entirely - and a hint the terminal has cut in half is worse than a
    // shorter hint that fits. What is left when it shortens is the two keys a navigator cannot
    // guess from the screen: refresh and quit.
    //
    // `used` is summed AFTER every state span is pushed: the notice, the confirmation prompt and
    // the live count all cost width.
    let used: usize = spans.iter().map(|span| span.content.width()).sum();
    spans.push(Span::styled(fit_hints(&hint_clauses(app), used, width as usize), dim()));
    Line::from(spans)
}

/// The header's title and state spans - everything drawn before the hints, and exactly the spans
/// `header_line` sums `used` from.
///
/// Its own function so a test can measure a screen's budget through the code the header actually
/// uses, rather than through a second sum that would drift from it.
fn header_state_spans(app: &App) -> Vec<Span<'static>> {
    let mut spans = vec![Span::raw(supervision_title(&app.supervision))];
    // The persistent count beside the queue (cb-zeih.1): there while anything waits, never an
    // interruption.
    if let Some(count) = decisions_count(app) {
        spans.push(Span::styled(format!(" | Team decisions · {count}"), Style::default().fg(GOLD)));
    }
    // A notice takes the place `refreshing...` or a failure would have had: it is transient, gone
    // on the next keystroke, while a stale pane goes on saying so in its own title anyway. The
    // quit refusal and the kill confirmation come first because both own the keyboard while they
    // are up, and what the keyboard is doing outranks how fresh a pane is.
    if app.quit_refusal.is_some() {
        spans.push(Span::styled(" | quit refused", Style::default().fg(RED)));
    } else if let Some(prompt) = &app.confirm {
        // WHICHEVER prompt is up, through the enum's own `text` - never one variant by name.
        // `Prompt::Kill` was matched here by name until cb-kcs.5.1, so cb-kcs.4.1's disarm
        // confirmation was built and never drawn: a destructive question the navigator could not
        // see, answered by their next keystroke (cb-4cn).
        spans.push(Span::styled(format!(" | {}", prompt.text()), Style::default().fg(GOLD)));
    } else if let Some(picker) = &app.give {
        // The give list owns the keyboard while it is open, as a prompt does (cb-10d.5).
        spans.push(Span::styled(
            format!(" | {}", crate::give::header(&picker.bead)),
            Style::default().fg(GOLD),
        ));
    } else if let Some(notice) = &app.notice {
        // Gold for news, red for a fault: a failed release is a fault rather than something the
        // view did (cb-kcs.5.2, cb-10d.4, the navigator's choice).
        // Gold for news, red for a fault, dim for a board write still running (cb-21g).
        let style = match app.notice_tone {
            app::NoticeTone::News => Style::default().fg(GOLD),
            app::NoticeTone::Urgent => Style::default().fg(RED),
            app::NoticeTone::Pending => dim(),
        };
        spans.push(Span::styled(format!(" | {notice}"), style));
    } else if app.fleet.refreshing || app.work.refreshing {
        spans.push(Span::styled(" | refreshing...", dim()));
    } else if let Some((failed_at, stale)) = newest_failure(app) {
        let (text, color) = if stale {
            (format!(" | stale — refresh failed at {}", clock(failed_at)), GOLD)
        } else {
            (format!(" | refresh failed at {}", clock(failed_at)), RED)
        };
        spans.push(Span::styled(text, Style::default().fg(color)));
    }
    spans
}

/// A title style for a widget that has no reader behind it: bold blue when focused, dim
/// otherwise - the same two spellings `title_style` gives a healthy pane.
fn plain_title_style(focused: bool) -> Style {
    if focused {
        Style::default().fg(BLUE).add_modifier(Modifier::BOLD)
    } else {
        dim()
    }
}

/// The Session pane's title, and the dim hint after it.
///
/// The hint is fixed per session state and never varies with which pane happens to be focused -
/// the navigator's choice (Q9), over the approved mockup's own varying spelling:
///
/// | View                     | Title                     | Hint                          |
/// |--------------------------|---------------------------|-------------------------------|
/// | Live/Starting, unfocused | `<Name> — <phase> <bead>` | `[Tab to focus]`              |
/// | Live/Starting, focused   | `<Name> — <phase> <bead>` | `[F1/F2/F3 leave]`            |
/// | Ended                    | `<Name> — ended HH:MM`    | `[retained until next start]` |
/// | None                     | `<Name>`, or `Session`    | none                          |
///
/// The live title's tail comes from the selected fleet row and nothing else (Q7): phase and bead
/// when the row has both, phase alone when it has no bead, and the bare name when it has neither
/// - so the title and the row two panes away can never disagree.
fn session_title(app: &App, focused: bool) -> Line<'static> {
    let name = app.selected.clone().unwrap_or_else(|| "Session".to_string());
    let style = plain_title_style(focused);
    // A pin is what the pane is drawing, whatever the session behind it is doing.
    // `Fleet health` and not the mockup's `Session — fleet health`: the pinned bead replaces the
    // title entirely, and one pin pattern is better than two.
    if app.health_pinned() {
        return Line::from(vec![
            Span::styled("Fleet health".to_string(), style),
            Span::styled(
                format!(" {}", if focused { "[Tab leaves]" } else { "[Tab to focus]" }),
                dim(),
            ),
        ]);
    }
    if let Some(detail) = app.bead_detail() {
        return Line::from(vec![
            Span::styled(
                format!("{} — {}", detail.bead.id, app::bead_title(&detail.bead)),
                style,
            ),
            Span::styled(
                format!(" {}", if focused { "[Tab leaves]" } else { "[Tab to focus]" }),
                dim(),
            ),
        ]);
    }
    let (title, hint) = match &app.session.view {
        SessionView::None => (name, None),
        SessionView::Live { .. } | SessionView::Starting => (
            if starting_row(app, &name) {
                format!("{name} — starting")
            } else {
                live_title(app, &name)
            },
            match &app.session.view {
                SessionView::Live { back, .. } if *back > 0 => Some(format!("[{back} lines back, PgDn returns]")),
                _ => Some(if focused { "[F1/F2/F3 leave]" } else { "[Tab to focus]" }.to_string()),
            },
        ),
        SessionView::Ended { at, .. } => (
            // A standby row and its pane use one word for one agent (Q1 of cb-kcs.4.1).
            if standby_row(app, &name) {
                format!("{name} — standby")
            } else {
                format!("{name} — ended {}", at.format("%H:%M"))
            },
            Some("[retained until next start]".to_string()),
        ),
        // No hint: the body's own last line says what to press, and the red title is the report.
        SessionView::Refused { at, .. } => {
            return Line::from(Span::styled(
                format!("{name} — launch refused {}", at.format("%H:%M")),
                Style::default().fg(RED).add_modifier(Modifier::BOLD),
            ));
        }
    };
    let mut spans = vec![Span::styled(title, style)];
    if let Some(hint) = hint {
        spans.push(Span::styled(format!(" {hint}"), dim()));
    }
    Line::from(spans)
}

/// Is NAME's fleet row on standby?
fn standby_row(app: &App, name: &str) -> bool {
    app.fleet
        .content
        .value()
        .and_then(|rows| rows.iter().find(|row| row.name == name))
        .is_some_and(|row| row.state == RowState::Standby)
}

/// Is NAME's fleet row starting - handed a bead, session not reported (cb-10d.1)?
fn starting_row(app: &App, name: &str) -> bool {
    app.fleet
        .content
        .value()
        .and_then(|rows| rows.iter().find(|row| row.name == name))
        .is_some_and(|row| row.state == RowState::Starting)
}

/// `<Name> — <phase> <bead>`, `<Name> — <phase>`, or `<Name>`, from the selected fleet row.
fn live_title(app: &App, name: &str) -> String {
    let row = app
        .fleet
        .content
        .value()
        .and_then(|rows| rows.iter().find(|row| row.name == name));
    match row.and_then(|row| row.phase.as_deref()) {
        Some(phase) => match row.and_then(|row| row.bead.as_deref()) {
            Some(bead) => format!("{name} — {phase} {bead}"),
            None => format!("{name} — {phase}"),
        },
        None => name.to_string(),
    }
}

/// The Session pane's body.
///
/// `Live` and `Ended` are BORROWED from the view `SessionHost::sync` already materialised - this
/// module builds no terminal screen of its own, which is what keeps it pure, and it must not copy
/// a ten-thousand-line transcript once a frame either. `Starting` is one dim line, and the three
/// bodies below are what `SessionView::None` still produces; both are built here, hence the `Cow`.
///
/// Read-only wins over everything else: a view that does not supervise cannot host a session
/// whatever is selected, and offering `s` there would be a key that does nothing. The wording
/// names nobody deliberately (the navigator's choice) - naming Emacs would need a second spelling
/// for the case where another Ratatui process holds the lease.
fn session_document(app: &App, width: usize) -> std::borrow::Cow<'_, [Line<'static>]> {
    let line = |text: &str| Line::from(Span::styled(text.to_string(), dim()));
    // The pinned bead, wrapped in `app::bead_body` - never by a `.wrap` here, which
    // `render_bordered_pane` deliberately does not set.
    // The pinned health report, built at its natural width and truncated to cells here - never
    // wrapped, because these are columns and a wrapped column is unreadable.
    if app.health_pinned() {
        return std::borrow::Cow::Owned(
            app::health_body(&app.health)
                .into_iter()
                .map(|body_line| match body_line {
                    app::HealthBodyLine::Title(text) => Line::from(Span::styled(
                        truncate_cells(&text, width),
                        Style::default().add_modifier(Modifier::BOLD),
                    )),
                    app::HealthBodyLine::Window(text) | app::HealthBodyLine::Dim(text) => {
                        Line::from(Span::styled(truncate_cells(&text, width), dim()))
                    }
                    app::HealthBodyLine::Blank => Line::from(Span::raw(String::new())),
                    app::HealthBodyLine::Section { title, note } => {
                        // Truncated like every other variant, and measured across BOTH spans:
                        // the note rides on the same row, so a title fitted alone would still
                        // push the pane border off it.
                        let mut spans = vec![Span::styled(
                            truncate_cells(&title, width),
                            Style::default().add_modifier(Modifier::BOLD),
                        )];
                        if let Some(note) = note {
                            let room = width.saturating_sub(title.width());
                            let note = truncate_cells(&format!("  {note}"), room);
                            if !note.is_empty() {
                                spans.push(Span::styled(note, dim()));
                            }
                        }
                        Line::from(spans)
                    }
                    app::HealthBodyLine::Row { text, tone } => Line::from(Span::styled(
                        truncate_cells(&text, width),
                        tone.map(health_tone_style).unwrap_or_default(),
                    )),
                    app::HealthBodyLine::Error(text) => Line::from(Span::styled(
                        truncate_cells(&text, width),
                        Style::default().fg(RED),
                    )),
                })
                .collect::<Vec<_>>(),
        );
    }
    if let Some(detail) = app.bead_detail() {
        return std::borrow::Cow::Owned(
            app::bead_body(detail, width)
                .into_iter()
                .map(|body_line| match body_line {
                    app::BeadBodyLine::Title(text) => Line::from(Span::styled(
                        text,
                        Style::default().add_modifier(Modifier::BOLD),
                    )),
                    app::BeadBodyLine::Fields(text) | app::BeadBodyLine::Dim(text) => {
                        Line::from(Span::styled(text, dim()))
                    }
                    app::BeadBodyLine::Blank => Line::from(Span::raw(String::new())),
                    app::BeadBodyLine::Body { text, heading: true } => Line::from(Span::styled(
                        text,
                        Style::default().add_modifier(Modifier::BOLD),
                    )),
                    app::BeadBodyLine::Body { text, heading: false } => {
                        Line::from(Span::raw(text))
                    }
                    app::BeadBodyLine::Error(text) => {
                        Line::from(Span::styled(text, Style::default().fg(RED)))
                    }
                })
                .collect::<Vec<_>>(),
        );
    }
    match &app.session.view {
        SessionView::Live { lines, .. } => return std::borrow::Cow::Borrowed(lines),
        SessionView::Ended { lines, .. } => return std::borrow::Cow::Borrowed(lines.as_slice()),
        // Built when the refusal was recorded, prefix already dropped and closing line appended.
        SessionView::Refused { lines, .. } => return std::borrow::Cow::Borrowed(lines.as_slice()),
        SessionView::Starting => {
            let name = app.selected.clone().unwrap_or_else(|| "the session".to_string());
            let text = match app.handed.get(&name) {
                Some(bead) => format!("Starting {name} on {bead}…"),
                None => format!("Starting {name}…"),
            };
            return std::borrow::Cow::Owned(vec![line(&text)]);
        }
        SessionView::None => {}
    }
    if !app.supervision.may_supervise() {
        return std::borrow::Cow::Owned(vec![
            line("Sessions are hosted by the view that supervises this"),
            line("checkout. This one does not."),
        ]);
    }
    std::borrow::Cow::Owned(match &app.selected {
        Some(name) => vec![
            line("No live session."),
            line(""),
            line(&format!("Press s to start {name}.")),
            line("The last completed pass is not available."),
        ],
        // The fleet is empty, loading, or unavailable - and a failed read must keep saying so in
        // the Fleet pane rather than reading as "nothing is wrong" here.
        None => vec![line("No agent selected.")],
    })
}

/// The Fleet pane's body. SELECTED is the index of the highlighted row, when there is one and it
/// is in these rows.
///
/// The shape is `app::fleet_body`'s and this function keeps none of its own: it maps that list
/// one `Line` per element, so the renderer and `App::move_selection` cannot disagree about where
/// a row sits.
fn fleet_document(
    app: &App,
    now: DateTime<Utc>,
    width: u16,
    selected: Option<usize>,
) -> Vec<Line<'static>> {
    let body = crate::app::fleet_body(&app.fleet.content);
    let empty: Vec<FleetRow> = Vec::new();
    let rows = app.fleet.content.value().unwrap_or(&empty);
    let columns = columns(rows, width, &app.standby_labels, &app.exits, &app.flagged, now, &app.handed);
    let inner_width = (width as usize).saturating_sub(2);
    body.iter()
        .map(|entry| {
            fleet_body_line(
                entry,
                rows,
                &columns,
                inner_width,
                now,
                selected,
                &app.exits,
                &app.standby_labels,
                &app.flagged,
                &app.handed,
            )
        })
        .collect()
}

/// One body line, drawn. Every styling decision the Fleet pane makes lives here; every decision
/// about WHICH lines there are lives in `app::fleet_body`.
fn fleet_body_line(
    entry: &FleetBodyLine,
    rows: &[FleetRow],
    columns: &Columns,
    inner_width: usize,
    now: DateTime<Utc>,
    selected: Option<usize>,
    exits: &BTreeMap<String, LastExit>,
    standby_labels: &BTreeMap<String, String>,
    flagged: &BTreeSet<String>,
    handed: &BTreeMap<String, String>,
) -> Line<'static> {
    match entry {
        FleetBodyLine::Loading => Line::from(Span::styled("Loading fleet...", dim())),
        FleetBodyLine::RetainedError(error) => {
            Line::from(Span::styled(error.clone(), Style::default().fg(GOLD)))
        }
        FleetBodyLine::Failure(error) => {
            Line::from(Span::styled(error.clone(), Style::default().fg(RED)))
        }
        FleetBodyLine::Blank => Line::from(""),
        FleetBodyLine::NoSnapshot => Line::from("No fleet snapshot is available."),
        FleetBodyLine::Retry => Line::from("Press g to retry."),
        FleetBodyLine::StaleTrailer => Line::from(Span::styled(
            "The last successful fleet snapshot remains visible.",
            dim(),
        )),
        FleetBodyLine::Heading => heading(columns),
        FleetBodyLine::Row(index) => {
            let row = &rows[*index];
            let mut line = row_line(
                row,
                now,
                columns,
                exits.get(&row.name).copied(),
                (row.state == RowState::Standby)
                    .then(|| standby_labels.get(&row.name).map(String::as_str))
                    .flatten(),
                flagged.contains(&row.name),
                handed.get(&row.name).map(String::as_str),
            );
            if selected == Some(*index) {
                // Padded across the pane's whole inner width so the highlight is a band rather
                // than a ragged one. A Line-level style sits BENEATH each span's own, so the row
                // keeps its green/gold/red - which reversed video would have taken away.
                let used: usize = line.spans.iter().map(|span| span.content.width()).sum();
                let gap = inner_width.saturating_sub(used);
                if gap > 0 {
                    line.spans.push(Span::raw(pad_cells("", gap)));
                }
                line = line.style(Style::default().bg(SELECTED_BG));
            }
            line
        }
        // A malformed state file gets its parser's own words, on its own line, rather than a
        // pane-wide failure: one unreadable file must not hide eighteen readable rows.
        FleetBodyLine::Diagnostic(index) => Line::from(vec![
            Span::raw("  "),
            Span::styled(
                rows[*index]
                    .diagnostic
                    .clone()
                    .expect("a Diagnostic line is only emitted for a row that has one"),
                Style::default().fg(RED),
            ),
        ]),
    }
}

/// The Work pane's whole body: the Sweeps section, the seven queues, then History.
///
/// One arm per `app::WorkBodyLine`, and no structure of its own: `app::work_body` is the one
/// owner of what this pane contains, so the row the cursor is on and the row that is drawn cannot
/// come from two different pieces of arithmetic.
fn work_document(app: &App, now: DateTime<Utc>, width: usize) -> Vec<Line<'static>> {
    let findings = app.work_findings();
    let body = app::work_body(app, now);
    let mut lines = Vec::new();
    for entry in &body {
        let selected = app.work_cursor.is_some() && entry.cursor() == app.work_cursor;
        lines.push(match entry {
            app::WorkBodyLine::SweepHeader { count, error } => {
                let mut spans = vec![Span::styled(
                    format!("Sweeps {count}"),
                    Style::default().add_modifier(Modifier::BOLD),
                )];
                // The count is on the header exactly as every other section's is - conspicuous
                // directly above `Claimed 2`, where the bare word Emacs writes is not.
                if let Some(error) = error {
                    spans.push(Span::styled(format!("  {error}"), Style::default().fg(RED)));
                }
                Line::from(spans)
            }
            app::WorkBodyLine::Finding { index, .. } => {
                let judged = &findings[*index];
                let mut style = Style::default();
                // A stranded P0 is gold, and that is the whole of the escalation: no new colour,
                // no glyph, no popup.
                if judged.finding.urgent() {
                    style = style.fg(GOLD);
                }
                if selected {
                    style = style.bg(SELECTED_BG);
                }
                // Cells, not chars: a label carrying a wide glyph cut by `chars` would push the
                // pane border off the row.
                Line::from(Span::styled(
                    format!("  {}", truncate_cells(&judged.label, width.saturating_sub(2))),
                    style,
                ))
            }
            app::WorkBodyLine::Blank => Line::from(""),
            app::WorkBodyLine::Notice(notice) => match notice {
                app::WorkNotice::Loading => Line::from(Span::styled("Loading work...", dim())),
                app::WorkNotice::Stale(error) => {
                    Line::from(Span::styled(error.clone(), Style::default().fg(GOLD)))
                }
                app::WorkNotice::StaleFooter => Line::from(Span::styled(
                    "The last successful work snapshot remains visible.",
                    dim(),
                )),
                app::WorkNotice::Unavailable(error) => {
                    Line::from(Span::styled(error.clone(), Style::default().fg(RED)))
                }
                app::WorkNotice::NoSnapshot => Line::from("No work snapshot is available."),
                app::WorkNotice::Retry => Line::from("Press g to retry."),
            },
            app::WorkBodyLine::SectionHeader { title, count } => Line::from(Span::styled(
                format!("{title} {count}"),
                Style::default().add_modifier(Modifier::BOLD),
            )),
            app::WorkBodyLine::Bead { bead, suffix, tone } => {
                let line = work_row(bead, width, suffix.as_deref());
                let mut style = match tone {
                    Some(app::WorkBeadTone::Ready) => Style::default().fg(GREEN),
                    Some(app::WorkBeadTone::Waiting) => Style::default().fg(GOLD),
                    None => Style::default(),
                };
                if selected {
                    style = style.bg(SELECTED_BG);
                }
                line.style(style)
            }
            app::WorkBodyLine::Empty => Line::from(Span::styled("  (none)", dim())),
            app::WorkBodyLine::GiveRow { candidate, name_width, selected } => {
                let indent = "    ";
                let text = format!(
                    "{}{}",
                    if *selected { "\u{2192} " } else { "  " },
                    crate::give::row_text(candidate, *name_width)
                );
                let text = truncate_cells(&text, width.saturating_sub(indent.len()));
                let mut style = if candidate.standing == crate::give::Standing::Free {
                    Style::default()
                } else {
                    dim()
                };
                if *selected {
                    style = style.bg(SELECTED_BG);
                }
                Line::from(vec![Span::raw(indent), Span::styled(text, style)])
            }
            app::WorkBodyLine::More { hidden, expanded, .. } => {
                // `Enter` is advertised only under the cursor: always saying it is eight cells of
                // noise on every frame, and never saying it means nobody finds it.
                let text = match (expanded, selected) {
                    (true, _) => format!("  all {} shown — Enter", hidden + app::WORK_ROWS_PER_SECTION),
                    (false, true) => format!("  +{hidden} more — Enter"),
                    (false, false) => format!("  +{hidden} more"),
                };
                let mut style = dim();
                if selected {
                    style = style.bg(SELECTED_BG);
                }
                Line::from(Span::styled(text, style))
            }
            app::WorkBodyLine::HistoryHeader { count, failed } => {
                let mut spans = vec![Span::styled(
                    format!("History {count}"),
                    Style::default().add_modifier(Modifier::BOLD),
                )];
                // The one place History differs from Sweeps: rows hours old would read as
                // current, so the script is named in red beside the header while they are kept.
                if *failed {
                    spans.push(Span::styled("  fleet-history failed", Style::default().fg(RED)));
                }
                Line::from(spans)
            }
            app::WorkBodyLine::HistoryRow { text, long } => {
                let style = if *long { Style::default().fg(GOLD) } else { Style::default() };
                Line::from(Span::styled(truncate_cells(text, width), style))
            }
            app::WorkBodyLine::HealthHeader { count, failed } => {
                let mut spans = vec![Span::styled(
                    format!("Health {count}"),
                    Style::default().add_modifier(Modifier::BOLD),
                )];
                // History's rule: rows hours old would read as current, so the script is named
                // in red beside the header while they are kept.
                if *failed {
                    spans.push(Span::styled("  fleet-health failed", Style::default().fg(RED)));
                }
                // The approved mockup's own hint, two cells after the header text rather than
                // right-aligned - where Sweeps and History already put their notes.
                spans.push(Span::styled("  h report", dim()));
                Line::from(spans)
            }
            // Never a selected background: a Health row is not selectable.
            app::WorkBodyLine::HealthRow { text, tone } => Line::from(Span::styled(
                format!("  {}", truncate_cells(text, width.saturating_sub(2))),
                health_tone_style(*tone),
            )),
            app::WorkBodyLine::ReviewHeader { count } => Line::from(Span::styled(
                match count {
                    Some(count) => format!("{}  {count}", crate::review::SECTION),
                    None => crate::review::SECTION.to_string(),
                },
                Style::default().add_modifier(Modifier::BOLD),
            )),
            app::WorkBodyLine::ReviewLine { text, tone } => {
                let (indent, style) = match tone {
                    app::ReviewTone::Detail => (REVIEW_INDENT, Style::default()),
                    app::ReviewTone::Dim => (REVIEW_INDENT, dim()),
                    app::ReviewTone::Error => (REVIEW_INDENT, Style::default().fg(RED)),
                    app::ReviewTone::Good => (REVIEW_INDENT, Style::default().fg(GREEN)),
                    app::ReviewTone::Keys => (REVIEW_INDENT, Style::default().fg(GOLD)),
                    app::ReviewTone::Comment => (COMMENT_INDENT, Style::default()),
                };
                let room = width.saturating_sub(indent.len());
                // The comment keeps its END in view, where the cursor is, and so does the version
                // line, whose new version is its last word; anything else keeps its start.
                let text = if matches!(tone, app::ReviewTone::Comment | app::ReviewTone::Detail) {
                    tail_cells(text, room)
                } else {
                    truncate_cells(text, room)
                };
                Line::from(vec![Span::raw(indent), Span::styled(text, style)])
            }
            app::WorkBodyLine::ReviewActions { open_new, approve, send_back } => {
                let room = width.saturating_sub(REVIEW_INDENT.len());
                Line::from(vec![
                    Span::raw(REVIEW_INDENT),
                    Span::styled(review_actions(*open_new, *approve, *send_back, room), Style::default().fg(GOLD)),
                ])
            }
        });
    }
    lines
}

/// Where a review's own lines start: under its row's title rather than its id.
const REVIEW_INDENT: &str = "    ";
/// The comment being written, one step further in than the line that names it.
const COMMENT_INDENT: &str = "      ";

/// The selected review's keys in ROOM cells: the agreed words where they fit, then shorter
/// spellings of the same keys, so a narrow pane shortens the hint and never drops a key.
fn review_actions(open_new: bool, approve: bool, send_back: bool, room: usize) -> String {
    use crate::review::{APPROVE, OPEN, OPEN_NEW, SEND_BACK};
    let tiers: [[(&str, bool); 3]; 3] = [
        [(if open_new { OPEN_NEW } else { OPEN }, true), (APPROVE, approve), (SEND_BACK, send_back)],
        [(if open_new { "o new evidence" } else { "o evidence" }, true), (APPROVE, approve), ("r back", send_back)],
        [("o", true), ("v", approve), ("r", send_back)],
    ];
    let mut last = String::new();
    for (index, tier) in tiers.iter().enumerate() {
        let gap = if index == 0 { "   " } else { " \u{b7} " };
        let words: Vec<&str> = tier.iter().filter(|(_, shown)| *shown).map(|(word, _)| *word).collect();
        last = words.join(gap);
        if last.width() <= room {
            return last;
        }
    }
    truncate_cells(&last, room)
}

/// TEXT's last cells, at most ROOM of them, with an ellipsis where its start was cut.
fn tail_cells(text: &str, room: usize) -> String {
    if text.width() <= room {
        return text.to_string();
    }
    if room == 0 {
        return String::new();
    }
    let mut kept: Vec<char> = Vec::new();
    let mut used = 1;
    for c in text.chars().rev() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w > room {
            break;
        }
        used += w;
        kept.push(c);
    }
    std::iter::once('\u{2026}').chain(kept.into_iter().rev()).collect()
}

/// The colour one Health tone reads in. `model.rs` owns the words; this owns the colour.
fn health_tone_style(tone: HealthTone) -> Style {
    match tone {
        HealthTone::Alert => Style::default().fg(RED),
        HealthTone::Warn => Style::default().fg(GOLD),
    }
}

/// One bead row, fitted to WIDTH terminal cells.
///
/// `  cb-123  P1 Some title`, exactly as `cerebro--bead-line` builds it. A bead whose last
/// verification failed replaces the two-space indent with `↻ ` - two cells either way, so the id
/// and title columns of the ordinary rows beside it do not move.
///
/// Only the title is ever cut: the prefix is what makes the rows a column, and a truncated id
/// would be worse than a truncated title in every case. SUFFIX, when given, is right-aligned
/// after two separating spaces and takes its room before the title does.
fn work_row(bead: &Bead, width: usize, suffix: Option<&str>) -> Line<'static> {
    let reopened = bead.labels.iter().any(|l| l == "verification:failed");
    let priority = bead
        .priority
        .map(|p| p.to_string())
        .unwrap_or_else(|| "?".to_string());
    let prefix = format!(
        "{}{} P{priority} ",
        if reopened { "↻ " } else { "  " },
        pad_cells(&bead.id, 7),
    );
    let reserved = suffix.map(|s| s.width() + 2).unwrap_or(0);
    let room = width
        .saturating_sub(prefix.width() + reserved)
        .max(8);
    let title = truncate_cells(&bead.title, room);
    match suffix {
        Some(suffix) => {
            let gap = room.saturating_sub(title.width());
            Line::from(format!("{prefix}{title}{}  {suffix}", " ".repeat(gap)))
        }
        None => Line::from(format!("{prefix}{title}")),
    }
}

/// TEXT padded to WIDTH terminal cells, never cut: a bead id is a key, not a label.
fn pad_cells(text: &str, width: usize) -> String {
    let used = text.width();
    if used >= width {
        return text.to_string();
    }
    format!("{text}{}", " ".repeat(width - used))
}

/// TEXT cut to WIDTH terminal CELLS, ending in the Unicode ellipsis when something was removed.
///
/// Cells rather than bytes or `char`s: a title carrying a wide glyph would otherwise overflow the
/// pane and push the border off the row, and a bytewise cut would split one in half.
fn truncate_cells(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut kept = String::new();
    let mut used = 0;
    for character in text.chars() {
        let cell = character.to_string().width();
        if used + cell > width - 1 {
            break;
        }
        kept.push(character);
        used += cell;
    }
    kept.push('…');
    kept
}

#[derive(Debug)]
struct Columns {
    agent: usize,
    role: usize,
    state: usize,
    bead: usize,
    wide: bool,
}

/// Column widths from the data, with this project's floors - the same rule
/// `cerebro--column-widths` follows, and for the same reason: a width is a fact about the roster
/// in front of the navigator, not a setting they should have to find.
/// The standby labels are passed in because they occupy the BEAD column too: `→ buffer<10` is
/// eleven cells and the column takes them, since it sizes to its widest entry and only falls back
/// to the floor when the pane cannot spare more.
fn columns(
    rows: &[FleetRow],
    width: u16,
    standby_labels: &BTreeMap<String, String>,
    exits: &BTreeMap<String, LastExit>,
    flagged: &BTreeSet<String>,
    now: DateTime<Utc>,
    handed: &BTreeMap<String, String>,
) -> Columns {
    // Before `natural_bead`: in a narrow pane the BEAD cell carries a stuck row's `stuck 11h30`,
    // eleven cells against `BEAD_FLOOR`, and the column must be sized for what it draws.
    let wide = width >= WIDE_COLUMNS;
    let longest = |values: Vec<usize>| values.into_iter().max().unwrap_or(0);
    let natural_agent = AGENT_FLOOR.max(2 + longest(rows.iter().map(|r| r.name.chars().count()).collect()));
    let natural_role = ROLE_FLOOR.max(1 + longest(rows.iter().map(|r| r.role.chars().count()).collect()));
    let natural_bead = BEAD_FLOOR.max(
        1 + longest(
            rows.iter()
                .map(|r| {
                    // The cell this row will actually SHOW, from the one function that decides
                    // it. `✗ 5 failed starts` is seventeen cells and `↻ retry in 30s, 2 failed`
                    // twenty-four, where a column measured from `FleetRow::bead` alone is ten.
                    bead_cell(
                        r,
                        exits.get(&r.name).copied(),
                        standby_labels.get(&r.name).map(String::as_str),
                        stuck_text(r, now, wide).as_deref(),
                        handed.get(&r.name).map(String::as_str),
                    )
                    .text()
                    .width()
                })
                .collect(),
        ),
    );
    let fixed = if wide { STATE_FLOOR + natural_role + 4 } else { STATE_FLOOR + 1 };
    let agent = natural_agent.min((width as usize).saturating_sub(fixed + natural_bead).max(AGENT_FLOOR));
    let bead = natural_bead.min((width as usize).saturating_sub(fixed + agent).max(BEAD_FLOOR));
    if !wide {
        // The role column is paid for out of slack, never out of content (cb-hjf): whatever
        // `AGENT_FLOOR` and `STATE_FLOOR` hold above the widest cell they actually draw, plus
        // whatever the row has left over, is the role column's whole budget. When that will not
        // buy a legible column, nothing is taken and the row is what it drew before this rule.
        // WIDTH is the pane's outer width; the row is drawn into its inner rectangle, so the
        // borders come off before anything is spent. The rule above it deliberately keeps the
        // outer width it has always used - only the cells this bead gives away are counted here.
        let (agent, state, bead, role) = narrow_role_budget(
            rows,
            (width as usize).saturating_sub(2),
            agent,
            STATE_FLOOR,
            bead,
            flagged,
        );
        return Columns { agent, role, state, bead, wide };
    }
    let role = natural_role.min((width as usize).saturating_sub(STATE_FLOOR + agent + bead + 4).max(ROLE_FLOOR));
    Columns {
        agent,
        role,
        state: STATE_FLOOR,
        bead,
        wide,
    }
}

/// The narrowest ROLE column worth drawing, in cells: two letters, an ellipsis and the gap.
/// Below it the column is dropped entirely and the row is exactly what it drew before cb-hjf.
const ROLE_MIN: usize = 4;

/// What the AGENT column actually needs for its content - the glyph, a space, the widest name and
/// one gap. `AGENT_FLOOR` sits above this on any ordinary roster, and the difference is part of
/// what pays for the ROLE column in a narrow pane.
fn narrow_agent_content(rows: &[FleetRow]) -> usize {
    3 + rows.iter().map(|r| r.name.chars().count()).max().unwrap_or(0)
}

/// What the STATE column actually needs - the widest cell it draws, and one gap.
///
/// It asks `state_cell_width`, which is what `state_spans` pads from, because a column sized from
/// anything else is a column sized for a cell the row does not draw. The ` ?`, ` ■` and ` ×N`
/// qualifications are part of that cell: `STATE_FLOOR` carries them today, so they are content
/// rather than slack, and spending them on the role clips the BEAD cell at the border - a bead id
/// cut with no ellipsis, which reads as a different and valid bead id (cb-hjf review, finding 1).
fn narrow_state_content(rows: &[FleetRow], flagged: &BTreeSet<String>) -> usize {
    1 + rows
        .iter()
        .map(|r| state_cell_width(r, flagged.contains(&r.name)))
        .max()
        .unwrap_or(0)
}

/// AGENT, STATE, BEAD and ROLE in a narrow pane, given the widths the pre-cb-hjf rule produced.
///
/// Pure over its arguments, and the one place the narrow role budget lives. Slack is taken
/// agent-first, then state, then the row's own spare cells - what the mockup draws, and what
/// keeps the name and the role adjacent. BEAD is never touched: the work cell is the one the
/// navigator reads for content rather than for shape.
fn narrow_role_budget(
    rows: &[FleetRow],
    inner_width: usize,
    agent: usize,
    state: usize,
    bead: usize,
    flagged: &BTreeSet<String>,
) -> (usize, usize, usize, usize) {
    // `ROLE_FLOOR` is deliberately not used here: it is thirteen, and a fleet of nothing but `ux`
    // agents must not be handed thirteen cells of a thirty-eight cell pane.
    let role_content = 1 + rows.iter().map(|r| r.role.chars().count()).max().unwrap_or(0);
    let spare = inner_width.saturating_sub(agent + state + bead);
    let agent_slack = agent.saturating_sub(narrow_agent_content(rows));
    let state_slack = state.saturating_sub(narrow_state_content(rows, flagged));
    let role = role_content.min(spare + agent_slack + state_slack);
    if role < ROLE_MIN {
        return (agent, state, bead, 0);
    }
    let from_agent = agent_slack.min(role);
    let from_state = state_slack.min(role - from_agent);
    (agent - from_agent, state - from_state, bead, role)
}

fn heading(columns: &Columns) -> Line<'static> {
    let mut text = String::from("  ");
    text.push_str(&pad("AGENT", columns.agent - 2));
    if columns.role > 0 {
        text.push_str(&pad("ROLE", columns.role));
    }
    text.push_str(&pad("STATE", columns.state));
    text.push_str(&pad("BEAD", columns.bead));
    if columns.wide {
        text.push_str("FOR");
    }
    Line::from(Span::styled(
        text.trim_end().to_string(),
        Style::default().add_modifier(Modifier::BOLD),
    ))
}

fn pad(text: &str, width: usize) -> String {
    let mut out = truncate(text, width);
    let used = out.chars().count();
    if used < width {
        out.push_str(&" ".repeat(width - used));
    }
    out
}

/// TEXT cut to WIDTH, ending in an ellipsis when something was removed - `cerebro--truncate`'s
/// rule, so a long bead id is visibly cut rather than pushing the rest of the row off the screen.
fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let kept: String = text.chars().take(width - 1).collect();
    format!("{kept}…")
}

/// The glyph and its colour, straight from `cerebro--glyph`.
///
/// STUCK first, so a stuck row is `✗` whatever else it is - a glyph of its own rather than
/// sharing `Invalid`'s `!`, which is the rule this vocabulary follows (cb-ykz.2).
fn glyph(state: &RowState, stuck: bool) -> Span<'static> {
    if stuck {
        return Span::styled("✗", Style::default().fg(RED));
    }
    match state {
        RowState::Working | RowState::Up => Span::styled("●", Style::default().fg(GREEN)),
        RowState::Asking => Span::styled("?", Style::default().fg(GOLD).add_modifier(Modifier::BOLD)),
        RowState::Waiting => Span::styled("◐", Style::default().fg(GOLD)),
        RowState::Idle => Span::styled("◆", Style::default().fg(BLUE)),
        RowState::Unknown(_) => Span::styled("●", Style::default().fg(GOLD)),
        RowState::Invalid => Span::styled("!", Style::default().fg(RED)),
        RowState::Dead => Span::styled("○", dim()),
        // Hollow rather than the filled diamond `Idle` gets, and blue rather than `Dead`'s grey:
        // somebody IS coming back, so it is not grey's "nobody is there", and nothing is running
        // here, where an idle agent has a session up with no bead.
        RowState::Standby => Span::styled("◌", Style::default().fg(BLUE)),
        // The standby glyph: handed a bead, session not running yet (cb-10d.1).
        RowState::Starting => Span::styled("◌", Style::default().fg(BLUE)),
    }
}

/// Which states show the stop-flag marker. `cerebro--in-flight-p`'s two, plus `Standby`.
///
/// `Working` and `Asking` because a bead is in flight for the flag to be waiting on; `Standby`
/// because that is a row this view would otherwise start, so the flag is doing something visible
/// on it (a flagged name is never started, whatever its trigger says). That third arm is a named
/// divergence from `M-x cerebro`, which shows the marker on the first two and puts the words
/// `■ told to finish` in a standby row's BEAD cell instead; here the BEAD cell is left exactly as
/// it was, so a backing-off row keeps saying how many starts had failed.
///
/// Every other state is bare, and truthfully rather than by omission: `Idle`, `Waiting` and
/// `Dead` have nothing in flight and nothing armed, and `Up` and `Unknown` cannot tell this view
/// whether a bead is in flight at all.
///
/// `Starting` shows it exactly as `Standby` does (cb-10d.1): `starting ■`.
fn flag_shows_for(state: &RowState) -> bool {
    matches!(
        state,
        RowState::Working | RowState::Asking | RowState::Standby | RowState::Starting
    )
}

/// The State column's word, from `cerebro--state-label`: a working agent shows its phase, an
/// `asking` one always shows `asking`, and a word this view does not know is shown verbatim
/// rather than translated into a lie.
fn state_label(row: &FleetRow) -> String {
    match &row.state {
        RowState::Unknown(raw) => truncate(raw, 10),
        RowState::Working => row.phase.clone().unwrap_or_else(|| "working".to_string()),
        RowState::Asking => "asking".to_string(),
        RowState::Waiting => "waiting".to_string(),
        RowState::Idle => "idle".to_string(),
        RowState::Up => "up".to_string(),
        RowState::Dead => "dead".to_string(),
        RowState::Standby => "standby".to_string(),
        RowState::Starting => "starting".to_string(),
        RowState::Invalid => "invalid".to_string(),
    }
}

/// `12m`, `1h03` or `2d` - `cerebro--elapsed`, to the character, including the empty string for a
/// time the state file did not give.
pub(crate) fn elapsed(since: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(since) = since else {
        return String::new();
    };
    elapsed_secs((now - since).num_seconds())
}

/// `elapsed`'s renderer, given the seconds directly: a stuck row already has its duration from
/// `lifecycle::stuck_for` and must not spell `8h49` a second way (cb-ykz.2).
pub(crate) fn elapsed_secs(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h{:02}", seconds / 3600, (seconds % 3600) / 60)
    } else {
        format!("{}d", seconds / 86_400)
    }
}

/// The For column: time on the bead and time in the phase, one space between them
/// (`cerebro--for-column`).
fn for_column(row: &FleetRow, now: DateTime<Utc>) -> String {
    let bead_time = elapsed(row.since, now);
    let phase_time = elapsed(row.phase_since, now);
    match (bead_time.is_empty(), phase_time.is_empty()) {
        (_, true) => bead_time,
        (true, false) => phase_time,
        (false, false) => format!("{bead_time} {phase_time}"),
    }
}

/// The BEAD cell's stuck text, and `None` unless this row is stuck AND the pane is narrow.
///
/// One function, so `columns` and `row_line` cannot disagree about whether the BEAD cell carries
/// it - which is what `bead_cell`'s own doc comment is about (cb-ykz.2).
fn stuck_text(row: &FleetRow, now: DateTime<Utc>, wide: bool) -> Option<String> {
    if wide {
        return None;
    }
    lifecycle::stuck_for(&row.state, row.turn_ended, now)
        .map(|stood| format!("stuck {}", elapsed_secs(stood)))
}

fn emphasized(style: Style, attention: bool) -> Style {
    if attention {
        style.add_modifier(Modifier::BOLD)
    } else {
        style
    }
}

/// The BEAD cell a row will show, and what it is - because `row_line` draws it and `columns`
/// sizes the column to it, and two copies of this rule are how a column comes to be sized for a
/// cell the row does not draw.
///
/// A row shows a bead, or a verdict, or a standby condition, and never two. WHICH is decided by
/// the state first, the way `cerebro--entry` decides it: a `Standby` row shows its condition or
/// its countdown even when it still carries an exit record, since cb-kcs.4.2 restates a silent
/// crash as `Standby` to be retried on the backoff and the countdown is what that row is there to
/// say. **A standby row with no condition at all falls back to the verdict**: `standby_label`
/// answers `None` for every role without a board trigger, and a `standby` roster row of one of
/// those that crashed would otherwise draw an empty cell - a failure made invisible, and one no
/// backoff will ever retry.
fn bead_cell<'a>(
    row: &'a FleetRow,
    exit: Option<LastExit>,
    standby_label: Option<&'a str>,
    stuck: Option<&'a str>,
    handed: Option<&'a str>,
) -> BeadCell {
    // First: a stuck row is `Working`, so it can hold neither a standby label nor an exit record,
    // and putting the arm here keeps that fact stated once. `Some` only in a narrow pane, where
    // there is no FOR column to carry the text (cb-ykz.2).
    if let Some(text) = stuck {
        return BeadCell::Stuck(text.to_string());
    }
    // A row handed a bead that has not reported names it, in blue (cb-10d.1).
    if row.state == RowState::Starting {
        return BeadCell::Starting(handed.unwrap_or_default().to_string());
    }
    if row.state == RowState::Standby {
        if let Some(label) = standby_label {
            return BeadCell::Standby(label.to_string());
        }
    }
    match exit {
        Some(exit) => BeadCell::Verdict(crate::lifecycle::verdict(exit)),
        // An `up` row shows the bead the view handed it until its state file names one.
        None => BeadCell::Bead(
            row.bead.clone().or_else(|| handed.map(str::to_string)).unwrap_or_default(),
        ),
    }
}

/// One of the things the BEAD column ever holds. The variant is the colour.
enum BeadCell {
    Bead(String),
    Verdict(String),
    Standby(String),
    /// The bead a starting row was handed (cb-10d.1).
    Starting(String),
    /// Only ever in a narrow pane, where there is no FOR column to carry it (cb-ykz.2).
    Stuck(String),
}

impl BeadCell {
    fn text(&self) -> &str {
        match self {
            BeadCell::Bead(text)
            | BeadCell::Verdict(text)
            | BeadCell::Standby(text)
            | BeadCell::Starting(text)
            | BeadCell::Stuck(text) => text,
        }
    }

    fn colour(&self) -> Style {
        match self {
            BeadCell::Bead(_) => Style::default(),
            BeadCell::Verdict(_) => Style::default().fg(RED),
            BeadCell::Standby(_) | BeadCell::Starting(_) => Style::default().fg(BLUE),
            BeadCell::Stuck(_) => Style::default().fg(RED),
        }
    }
}

fn row_line(
    row: &FleetRow,
    now: DateTime<Utc>,
    columns: &Columns,
    exit: Option<LastExit>,
    standby_label: Option<&str>,
    flagged: bool,
    handed: Option<&str>,
) -> Line<'static> {
    // Bold is the row-level signal, and it is spent on exactly one state: an agent waiting for an
    // answer from the navigator (`cerebro--wants-attention-p`).
    let attention = row.state == RowState::Asking;
    let invalid = row.state == RowState::Invalid;
    let name_style = if invalid {
        Style::default().fg(RED)
    } else {
        Style::default()
    };

    let stuck = lifecycle::stuck_for(&row.state, row.turn_ended, now);
    let mut spans = vec![glyph(&row.state, stuck.is_some()), Span::raw(" ")];
    spans.push(Span::styled(
        pad(&row.name, columns.agent - 2),
        emphasized(name_style, attention),
    ));
    if columns.role > 0 {
        // In a narrow pane one cell of the column is always the gap, so a cut `build…` never runs
        // into `standby`. The wide layout keeps `pad`'s own rule exactly as it was: its column is
        // sized from `1 + longest role` and only clamps to `ROLE_FLOOR` on a tight pane, where a
        // thirteen-character role ran whole before this bead and still does.
        let cell = if columns.wide {
            pad(&row.role, columns.role)
        } else {
            pad(&truncate(&row.role, columns.role - 1), columns.role)
        };
        spans.push(Span::styled(
            cell,
            // Faded at every width, the wide five-column screen included: the fade is a property
            // of the column, so the role reads as something to scan down rather than as news on
            // the row the navigator is looking at (cb-hjf).
            emphasized(dim(), attention),
        ));
    }
    spans.extend(state_spans(row, columns, invalid, attention, flagged));
    // The BEAD column carries a bead id or a verdict and never both: an agent with a bead in
    // flight is not one that has exited. The verdict is red on a row that is otherwise dim, and a
    // span of its own, so the selection band sits beneath it and the colour survives being
    // selected - the rule the state glyph already follows.
    // `bead_cell` is the one place the three are chosen between; a verdict and a standby
    // condition each get a span of their own so the selection band sits beneath the colour.
    let cell = bead_cell(row, exit, standby_label, stuck_text(row, now, columns.wide).as_deref(), handed);
    spans.push(Span::styled(
        pad(cell.text(), columns.bead),
        emphasized(cell.colour(), attention),
    ));
    if columns.wide {
        // How long the turn has been over, which is the number that decides whether to act and
        // the one the elapsed pair does not give (cb-ykz.2).
        let (text, style) = match stuck {
            Some(stood) => (
                format!("stuck {}", elapsed_secs(stood)),
                Style::default().fg(RED),
            ),
            None => (for_column(row, now), Style::default()),
        };
        spans.push(Span::styled(text, emphasized(style, attention)));
    }
    Line::from(spans)
}

/// How many cells the STATE cell will draw for ROW - the word and every qualification after it.
///
/// THE one place that arithmetic lives: `state_spans` pads from it, and `narrow_state_content`
/// sizes from it, so a column can never be sized for a cell the row does not draw. ` ■` is one
/// char and one cell (U+25A0 is East Asian ambiguous, which `unicode-width` counts as one), so
/// `chars().count()` and `.width()` agree throughout.
fn state_cell_width(row: &FleetRow, flagged: bool) -> usize {
    let mut used = state_label(row).chars().count();
    if row.diagnostic.is_some() && row.state != RowState::Invalid {
        used += 2;
    }
    if flagged && flag_shows_for(&row.state) {
        used += 2;
    }
    if row.sessions > 1 {
        used += format!(" ×{}", row.sessions).chars().count();
    }
    used
}

/// The State cell: the word, then the two qualifications Emacs shows in the same order - a dim
/// ` ?` when the pid names this agent but not this consumer's root, and a gold ` ×N` when more
/// than one session of the name is up (`cerebro--entry`).
fn state_spans(
    row: &FleetRow,
    columns: &Columns,
    invalid: bool,
    attention: bool,
    flagged: bool,
) -> Vec<Span<'static>> {
    let label = state_label(row);
    let unverified = row.diagnostic.is_some() && !invalid;
    let word_style = if invalid {
        Style::default().fg(RED)
    } else if row.state == RowState::Starting {
        Style::default().fg(BLUE)
    } else {
        Style::default()
    };

    let used = state_cell_width(row, flagged);
    let mut spans = vec![Span::styled(label, emphasized(word_style, attention))];
    if unverified {
        spans.push(Span::styled(" ?", dim()));
    }
    // The gold `■`: this agent was told to finish. Between the dim `?` and the gold `×N` because
    // the three answer different questions — `?` qualifies the state word, `■` is about the bead
    // in flight, `×N` about the sessions running it (`cerebro--entry`). One char and one cell:
    // U+25A0 is East Asian ambiguous, which `unicode-width` counts as one, so `chars().count()`
    // and `.width()` agree and this may follow the ` ?` branch's arithmetic exactly.
    if flagged && flag_shows_for(&row.state) {
        spans.push(Span::styled(" \u{25a0}", Style::default().fg(GOLD)));
    }
    if row.sessions > 1 {
        spans.push(Span::styled(format!(" ×{}", row.sessions), Style::default().fg(GOLD)));
    }
    let padding = columns.state.saturating_sub(used).max(1);
    spans.push(Span::raw(" ".repeat(padding)));
    spans
}

// --- Team decisions (cb-zeih.1) ---

/// Below this width the list and one change are never side by side: one opens at a time.
const DECISIONS_SIDE_BY_SIDE: u16 = 100;

/// The count the header carries beside the queue, while there is one to carry.
fn decisions_count(app: &App) -> Option<usize> {
    app.rule_queue.content.value().map(|queue| queue.count()).filter(|count| *count > 0)
}

fn clock_minutes(at: DateTime<Utc>) -> String {
    at.format("%H:%M").to_string()
}

/// When a decision was made: its time on the day it was made, else its date.
fn decided_when(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    if at.date_naive() == now.date_naive() {
        clock_minutes(at)
    } else {
        at.format("%Y-%m-%d").to_string()
    }
}

fn change_line(change: &crate::team_decisions::Change) -> String {
    let lines = if change.lines == 1 { "1 line".to_string() } else { format!("{} lines", change.lines) };
    if change.bead.is_empty() {
        format!("#{} · {lines}", change.pr)
    } else {
        format!("#{} · {} · {lines}", change.pr, change.bead)
    }
}

fn outcome(record: &crate::team_decisions::DecisionRecord, now: DateTime<Utc>) -> String {
    use crate::team_decisions::Verdict;
    let word = match record.verdict {
        Verdict::Approved => "Approved",
        Verdict::Requested(_) => "Change requested",
        Verdict::Seen => "Shared",
    };
    format!("{word} · {}", decided_when(record.at, now))
}

fn decisions_header(app: &App, width: u16) -> Line<'static> {
    use crate::team_decisions::ViewFocus;
    let view = &app.decisions;
    let esc = if view.from_session && view.focus == ViewFocus::List {
        "Esc return to the live session"
    } else {
        "Esc back"
    };
    let decidable = matches!(app.rule_queue.content, PaneContent::Fresh { .. })
        && view.decidable(app.rule_queue.content.value().unwrap_or(&Default::default()));
    let keys: Vec<&str> = match view.focus {
        ViewFocus::List => vec!["↑ ↓ choose", "Enter open", "v View all decisions", "g Try again", esc],
        ViewFocus::History => vec!["↑ ↓ choose", "Enter open", esc],
        ViewFocus::Detail if decidable => {
            vec!["↑ ↓ scroll", "a Approve rules", "c Ask for a change", esc]
        }
        ViewFocus::Detail => vec!["↑ ↓ scroll", esc],
        ViewFocus::Request => vec!["Enter Send request", "Esc Cancel"],
    };
    let mut spans = vec![Span::styled(
        format!("Team decisions · {}", app.rule_queue.content.value().map_or(0, |q| q.count())),
        Style::default().add_modifier(Modifier::BOLD),
    )];
    let used: usize = spans.iter().map(|span| span.content.width()).sum();
    let mut hints = String::new();
    for key in keys {
        let clause = format!("{HINT_SEPARATOR}{key}");
        if used + hints.width() + clause.width() > width as usize {
            break;
        }
        hints.push_str(&clause);
    }
    spans.push(Span::styled(hints, dim()));
    Line::from(spans)
}

fn bold_line(text: &str) -> Line<'static> {
    Line::from(Span::styled(text.to_string(), Style::default().add_modifier(Modifier::BOLD)))
}

/// The list side: the waiting changes in their two groups, the recent outcomes, and every state
/// the read can be in. Loading and a failed first read are never drawn as an empty queue.
fn decisions_list_lines(app: &App, now: DateTime<Utc>) -> Vec<Line<'static>> {
    use crate::team_decisions::{label, ViewFocus};
    let view = &app.decisions;
    let mut lines = Vec::new();
    if let Some(notice) = view.notice.filter(|_| view.focus != ViewFocus::Request) {
        let color = if notice == crate::team_decisions::Notice::SendFailed { RED } else { GREEN };
        lines.push(Line::from(Span::styled(notice.text().to_string(), Style::default().fg(color))));
        lines.push(Line::default());
    }
    let queue = match &app.rule_queue.content {
        PaneContent::Loading => {
            lines.push(Line::from(Span::styled("Loading changes…".to_string(), dim())));
            return lines;
        }
        PaneContent::Unavailable { .. } => {
            lines.push(Line::from(Span::styled("Couldn't load changes.".to_string(), Style::default().fg(RED))));
            lines.push(Line::from(Span::styled("Try again".to_string(), Style::default().fg(BLUE))));
            return lines;
        }
        PaneContent::Stale { value, read_at, .. } => {
            lines.push(Line::from(Span::styled(
                format!(
                    "Couldn't refresh these changes. Showing the last saved list from {}. Try again.",
                    clock_minutes(*read_at)
                ),
                Style::default().fg(GOLD),
            )));
            lines.push(Line::default());
            value
        }
        PaneContent::Fresh { value, .. } => value,
    };
    if view.focus == ViewFocus::History {
        lines.push(bold_line("View all decisions"));
        if queue.decided.is_empty() {
            lines.push(Line::from(Span::styled("No decisions yet.".to_string(), dim())));
        }
        let selected = view.history_selected_in(queue).map(|d| d.change.fingerprint.clone());
        for decided in &queue.decided {
            let mark = if Some(&decided.change.fingerprint) == selected.as_ref() { "› " } else { "  " };
            lines.push(Line::from(vec![
                Span::raw(format!("{mark}{}  #{}  ", label(&decided.change), decided.change.pr)),
                Span::styled(outcome(&decided.record, now), dim()),
            ]));
        }
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "Past decisions stay available after new changes arrive or the page is reopened.".to_string(),
            dim(),
        )));
        return lines;
    }
    lines.push(bold_line("Changes that need your attention"));
    if queue.count() == 0 {
        lines.push(Line::from("No changes need your decision."));
    }
    let selected = view.selected_in(queue).map(|c| c.fingerprint.clone());
    for (title, group, status) in [
        ("Rules needing your decision", &queue.rules, "Rule change · waiting for your decision"),
        ("Map updates", &queue.maps, "Map update · visible to the team"),
    ] {
        if group.is_empty() {
            continue;
        }
        lines.push(Line::default());
        lines.push(bold_line(title));
        for change in group {
            let chosen = Some(&change.fingerprint) == selected.as_ref();
            let style = if chosen { Style::default().fg(BLUE).add_modifier(Modifier::BOLD) } else { Style::default() };
            lines.push(Line::from(Span::styled(
                format!("{}{}", if chosen { "› " } else { "  " }, label(change)),
                style,
            )));
            lines.push(Line::from(Span::styled(format!("    {}", change_line(change)), dim())));
            lines.push(Line::from(Span::styled(format!("    {status}"), dim())));
        }
    }
    if !queue.decided.is_empty() {
        lines.push(Line::default());
        lines.push(bold_line("Recently decided"));
        for decided in queue.recent() {
            lines.push(Line::from(vec![
                Span::raw(format!("  {}  #{}  ", label(&decided.change), decided.change.pr)),
                Span::styled(outcome(&decided.record, now), dim()),
            ]));
        }
        lines.push(Line::from(Span::styled("View all decisions (v)".to_string(), Style::default().fg(BLUE))));
    }
    lines
}

/// One change: what it is, every changed line, and - while it waits and the list is fresh - the
/// two decisions, or the note box.
fn decisions_detail_lines(app: &App, now: DateTime<Utc>) -> Vec<Line<'static>> {
    use crate::team_decisions::{label, ChangeKind, Notice, Shown, ViewFocus};
    let view = &app.decisions;
    let empty = Default::default();
    let queue = app.rule_queue.content.value().unwrap_or(&empty);
    let Some(shown) = view.shown(queue) else {
        return vec![Line::from(Span::styled("Enter open".to_string(), dim()))];
    };
    let change = shown.change();
    let mut lines = vec![bold_line(&label(change)), Line::from(Span::styled(change_line(change), dim()))];
    lines.push(Line::from(Span::styled(
        match shown {
            Shown::Waiting(c) if c.kind == ChangeKind::Rules => "Rule change · waiting for your decision".to_string(),
            Shown::Waiting(_) => "Map update · visible to the team".to_string(),
            Shown::Decided(decided) => outcome(&decided.record, now),
        },
        dim(),
    )));
    if let Shown::Decided(crate::team_decisions::Decided {
        record: crate::team_decisions::DecisionRecord {
            verdict: crate::team_decisions::Verdict::Requested(reason), ..
        },
        ..
    }) = shown
    {
        lines.push(Line::from(format!("“{reason}”")));
    }
    lines.push(Line::default());
    lines.push(bold_line("What changed"));
    for line in change.diff.lines() {
        let style = match line.chars().next() {
            Some('+') if !line.starts_with("+++") => Style::default().fg(GREEN),
            Some('-') if !line.starts_with("---") => Style::default().fg(RED),
            _ => dim(),
        };
        lines.push(Line::from(Span::styled(line.to_string(), style)));
    }
    if !matches!(shown, Shown::Waiting(c) if c.kind == ChangeKind::Rules) {
        return lines;
    }
    lines.push(Line::default());
    lines.push(Line::from("Your decision applies to this exact change. New edits need a new decision."));
    if !matches!(app.rule_queue.content, PaneContent::Fresh { .. }) {
        lines.push(Line::from(Span::styled(
            "Decisions are unavailable until the list refreshes.".to_string(),
            Style::default().fg(GOLD),
        )));
        return lines;
    }
    if view.focus != ViewFocus::Request {
        lines.push(Line::from(vec![
            Span::styled("[a] Approve rules".to_string(), Style::default().fg(BLUE)),
            Span::raw("   "),
            Span::styled("[c] Ask for a change".to_string(), Style::default().fg(BLUE)),
        ]));
        return lines;
    }
    lines.push(Line::default());
    lines.push(bold_line("What should change?"));
    lines.push(if view.draft.is_empty() {
        Line::from(Span::styled("> Describe what needs to change".to_string(), dim()))
    } else {
        Line::from(format!("> {}", view.draft))
    });
    let failed = view.notice == Some(Notice::SendFailed);
    if failed {
        lines.push(Line::from(Span::styled(Notice::SendFailed.text().to_string(), Style::default().fg(RED))));
    }
    lines.push(Line::from(vec![
        Span::styled(
            if failed { "[Enter] Try again" } else { "[Enter] Send request" }.to_string(),
            Style::default().fg(BLUE),
        ),
        Span::raw("   "),
        Span::styled("[Esc] Cancel".to_string(), Style::default().fg(BLUE)),
    ]));
    lines
}

/// The plan review page's regions (cb-zeih.7): the heading, the bordered document, the lines
/// said above the actions, and the action bar, which stays on the last row however long the plan.
struct PlanRects {
    header: Rect,
    document: Rect,
    banner: Rect,
    actions: Rect,
}

fn plan_rects(area: Rect, review: &crate::plan_review::PlanReview) -> PlanRects {
    let banner_lines = 2 * u16::from(review.changed) + u16::from(review.error.is_some());
    let header = Rect { height: area.height.min(1), ..area };
    let actions = Rect { y: area.bottom().saturating_sub(1), height: area.height.min(1), ..area };
    let middle = area.height.saturating_sub(2);
    let banner_height = banner_lines.min(middle);
    let document = Rect { y: area.y + 1, height: middle - banner_height, ..area };
    let banner = Rect { y: document.bottom(), height: banner_height, ..area };
    PlanRects { header, document, banner, actions }
}

/// The document's own lines at WIDTH cells: the plan as written, wrapped and never rewritten, or
/// the state's two sentences.
fn plan_document_lines(review: &crate::plan_review::PlanReview, width: usize) -> Vec<Line<'static>> {
    use crate::plan_review::{self as plan, PlanBody};
    let state = |title: &str, body: &str| {
        vec![
            Line::from(Span::styled(title.to_string(), Style::default().add_modifier(Modifier::BOLD))),
            Line::from(""),
            Line::from(Span::styled(body.to_string(), dim())),
        ]
    };
    match &review.body {
        PlanBody::Loading => state(plan::LOADING_TITLE, plan::LOADING_BODY),
        PlanBody::Empty => state(plan::EMPTY_TITLE, plan::EMPTY_BODY),
        PlanBody::Failed => state(plan::FAILED_TITLE, plan::FAILED_BODY),
        PlanBody::Ready(text) => text
            .split('\n')
            .flat_map(|line| {
                let heading = line.starts_with('#');
                crate::app::wrap_cells(line, width).into_iter().map(move |row| {
                    if heading {
                        Line::from(Span::styled(row, Style::default().add_modifier(Modifier::BOLD)))
                    } else {
                        Line::from(row)
                    }
                })
            })
            .collect(),
    }
}

/// The open plan's document height and viewport, from the frame just drawn, for
/// `PlanReview::note_geometry`. `None` with no page open.
pub fn plan_review_metrics(app: &App, area: Rect) -> Option<(usize, usize)> {
    let review = app.plan_review.as_ref()?;
    let inner = plan_rects(area, review).document.inner(ratatui::layout::Margin::new(1, 1));
    let lines = plan_document_lines(review, usize::from(inner.width)).len();
    Some((lines, usize::from(inner.height)))
}

fn draw_plan_review(frame: &mut Frame<'_>, area: Rect, review: &crate::plan_review::PlanReview) {
    use crate::plan_review::{self as plan, EditorFocus, PageFocus, PlanBody};
    let rects = plan_rects(area, review);
    let mut heading = vec![Span::styled(
        plan::HEADING.to_string(),
        Style::default().add_modifier(Modifier::BOLD),
    )];
    heading.push(Span::styled(format!("  {} · {}", review.id, review.title), dim()));
    frame.render_widget(Paragraph::new(Line::from(heading)), rects.header);

    let block = |title: &str, focused: bool| {
        Block::default()
            .borders(Borders::ALL)
            .border_type(if focused { BorderType::Thick } else { BorderType::Plain })
            .border_style(if focused { Style::default().fg(BLUE) } else { dim() })
            .title(Line::from(Span::styled(format!(" {title} "), plain_title_style(focused))))
    };
    let button = |label: &str, focused: bool| {
        let style = if focused {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default().fg(BLUE)
        };
        Span::styled(format!(" {label} "), style)
    };
    let bar = |spans: Vec<Span<'static>>| {
        let mut line = Vec::new();
        for (n, span) in spans.into_iter().enumerate() {
            if n > 0 {
                line.push(Span::raw("  "));
            }
            line.push(span);
        }
        let paragraph = Paragraph::new(Line::from(line));
        if review.saving { paragraph.style(dim()) } else { paragraph }
    };

    if let Some(editor) = &review.editor {
        let inner = rects.document.inner(ratatui::layout::Margin::new(1, 1));
        let (rows, (row, col)) =
            plan::editor_rows(&editor.text, editor.cursor, usize::from(inner.width));
        let skip = row.saturating_sub(usize::from(inner.height).saturating_sub(1));
        let typing = editor.focus == EditorFocus::Text && review.dialog.is_none();
        let lines: Vec<Line<'static>> = rows
            .into_iter()
            .enumerate()
            .skip(skip)
            .take(usize::from(inner.height))
            .map(|(n, text)| {
                if !(typing && n == row) {
                    return Line::from(text);
                }
                // The cursor is a reversed cell, drawn rather than placed, so the frame stays pure.
                let split = text.char_indices().scan(0usize, |cells, (i, ch)| {
                    let at = *cells;
                    *cells += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                    Some((i, at))
                }).find(|(_, at)| *at >= col).map_or(text.len(), |(i, _)| i);
                let (before, rest) = text.split_at(split);
                let mut chars = rest.chars();
                let under = chars.next().map_or(" ".to_string(), String::from);
                Line::from(vec![
                    Span::raw(before.to_string()),
                    Span::styled(under, Style::default().add_modifier(Modifier::REVERSED)),
                    Span::raw(chars.as_str().to_string()),
                ])
            })
            .collect();
        frame.render_widget(
            Paragraph::new(lines).block(block(plan::AMEND_TITLE, typing)),
            rects.document,
        );
        frame.render_widget(
            bar(vec![
                button(plan::CANCEL, editor.focus == EditorFocus::Cancel),
                button(plan::SAVE_AMENDMENT, editor.focus == EditorFocus::Save),
            ]),
            rects.actions,
        );
    } else {
        let inner_width = rects.document.width.saturating_sub(2);
        let lines = plan_document_lines(review, usize::from(inner_width));
        let scroll = review.scroll.min(usize::from(u16::MAX)) as u16;
        frame.render_widget(
            Paragraph::new(lines)
                .scroll((scroll, 0))
                .block(block(&review.title, review.focus == PageFocus::Document)),
            rects.document,
        );
        let label = |control: PageFocus| match control {
            PageFocus::Approve => plan::ACTION_APPROVE,
            PageFocus::Amend => plan::ACTION_AMEND,
            PageFocus::Reload => plan::RELOAD_PLAN,
            PageFocus::TryAgain => plan::ACTION_RETRY,
            PageFocus::Return if review.changed || review.body == PlanBody::Empty => {
                plan::RETURN_TO_LIST
            }
            PageFocus::Return | PageFocus::Document => plan::ACTION_RETURN,
        };
        let spans = review
            .controls()
            .into_iter()
            .map(|control| button(label(control), review.focus == control))
            .collect();
        frame.render_widget(bar(spans), rects.actions);
    }

    let mut said = Vec::new();
    if review.changed {
        said.push(Line::from(Span::styled(
            plan::CHANGED_TITLE.to_string(),
            Style::default().fg(GOLD).add_modifier(Modifier::BOLD),
        )));
        said.push(Line::from(Span::styled(plan::CHANGED_BODY.to_string(), Style::default().fg(GOLD))));
    }
    if let Some(error) = &review.error {
        said.push(Line::from(Span::styled(
            format!("{}: {error}", plan::SAVE_FAILED),
            Style::default().fg(RED),
        )));
    }
    frame.render_widget(Paragraph::new(said), rects.banner);

    if let Some(dialog) = review.dialog {
        let (title, body, keep, act, acting) = match dialog {
            plan::Dialog::Approve { confirm } => {
                (plan::CONFIRM_TITLE, plan::CONFIRM_BODY, plan::KEEP_REVIEWING, plan::APPROVE_PLAN, confirm)
            }
            plan::Dialog::Leave { discard } => {
                (plan::LEAVE_TITLE, plan::LEAVE_BODY, plan::KEEP_EDITING, plan::DISCARD_CHANGES, discard)
            }
        };
        let width = area.width.saturating_sub(4).min(60);
        let height = area.height.min(7);
        let rect = Rect {
            x: area.x + (area.width - width) / 2,
            y: area.y + (area.height - height) / 2,
            width,
            height,
        };
        let lines = vec![
            Line::from(Span::styled(title.to_string(), Style::default().add_modifier(Modifier::BOLD))),
            Line::from(""),
            Line::from(body.to_string()),
            Line::from(""),
            Line::from(vec![button(keep, !acting), Span::raw("  "), button(act, acting)]),
        ];
        frame.render_widget(ratatui::widgets::Clear, rect);
        frame.render_widget(
            Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: false }).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Thick)
                    .border_style(Style::default().fg(BLUE)),
            ),
            rect,
        );
    }
}

fn draw_decisions(frame: &mut Frame<'_>, body: Rect, app: &App, now: DateTime<Utc>) {
    use crate::team_decisions::ViewFocus;
    use ratatui::widgets::Wrap;
    let view = &app.decisions;
    let detail_open = matches!(view.focus, ViewFocus::Detail | ViewFocus::Request);
    let title = |text: &str, focused: bool| {
        Line::from(Span::styled(format!(" {text} "), plain_title_style(focused)))
    };
    let block = |text: &str, focused: bool| {
        Block::default()
            .borders(Borders::ALL)
            .border_type(if focused { BorderType::Thick } else { BorderType::Plain })
            .border_style(if focused { Style::default().fg(BLUE) } else { dim() })
            .title(title(text, focused))
    };
    let list = Paragraph::new(decisions_list_lines(app, now))
        .wrap(Wrap { trim: false })
        .block(block("Team decisions", !detail_open));
    let detail = Paragraph::new(decisions_detail_lines(app, now))
        .wrap(Wrap { trim: false })
        .scroll((view.detail_scroll.min(u16::MAX as usize) as u16, 0))
        .block(block("Change", detail_open));
    if body.width < DECISIONS_SIDE_BY_SIDE {
        frame.render_widget(if detail_open { detail } else { list }, body);
        return;
    }
    let [left, right] =
        Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)]).areas(body);
    frame.render_widget(list, left);
    frame.render_widget(detail, right);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Prompt;
    use crate::model::AgentKind;
    use crate::readers::ReadError;
    use std::time::Instant;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::Terminal;

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_767_225_600 + seconds, 0).expect("a valid timestamp")
    }

    fn now() -> DateTime<Utc> {
        at(86_400)
    }

    fn row(name: &str, role: &str, state: RowState) -> FleetRow {
        FleetRow {
            name: name.into(),
            role: role.into(),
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

    fn working(name: &str, role: &str, phase: &str, bead: &str) -> FleetRow {
        FleetRow {
            phase: Some(phase.into()),
            bead: Some(bead.into()),
            since: Some(now() - chrono::Duration::minutes(18)),
            phase_since: Some(now() - chrono::Duration::minutes(18)),
            pid: Some(4242),
            sessions: 1,
            ..row(name, role, RowState::Working)
        }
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

    fn render(app: &App, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app, now())).unwrap();
        terminal.backend().buffer().clone()
    }

    fn plan_page(body: crate::plan_review::PlanBody) -> App {
        let mut review = crate::plan_review::PlanReview::open("cb-wait", "Plan approvals");
        review.body = body;
        let mut app = App::default();
        app.plan_review = Some(review);
        app
    }

    fn ready_page(text: &str) -> App {
        plan_page(crate::plan_review::PlanBody::Ready(text.into()))
    }

    fn page_key(app: &mut App, code: crossterm::event::KeyCode) {
        app.plan_review.as_mut().unwrap().on_key(crossterm::event::KeyEvent::from(code));
    }

    #[test]
    fn the_plan_page_shows_the_whole_plan_as_written_under_its_heading() {
        let plan = "## Context\nWhy it exists.\n\n## Increments\n1. First, with a `test`.";
        let screen = lines(&render(&ready_page(plan), 80, 20)).join("\n");
        assert!(screen.lines().next().unwrap().starts_with("Plan review  cb-wait · Plan approvals"));
        for line in plan.lines().filter(|l| !l.is_empty()) {
            assert!(screen.contains(line), "{line:?} drawn as written:\n{screen}");
        }
        let actions = screen.lines().last().unwrap();
        for word in ["A Approve", "M Amend", "Esc Return to work list"] {
            assert!(actions.contains(word), "{word:?} in the action bar: {actions:?}");
        }
        assert!(!screen.contains("Fleet"), "the page is the whole screen");
    }

    #[test]
    fn a_long_plan_scrolls_while_its_actions_stay_on_the_last_row() {
        let plan: String = (1..=60).map(|n| format!("line {n}\n")).collect();
        let mut app = ready_page(plan.trim_end());
        let area = Rect::new(0, 0, 60, 16);
        let (content, viewport) = plan_review_metrics(&app, area).unwrap();
        assert_eq!((content, viewport), (60, 12));
        page_key(&mut app, crossterm::event::KeyCode::End);
        app.plan_review.as_mut().unwrap().note_geometry(content, viewport);
        let screen = lines(&render(&app, 60, 16));
        assert!(screen.join("\n").contains("line 60"), "scrolled to the end");
        assert!(!screen.join("\n").contains("line 48 "), "and the top scrolled away");
        assert!(screen[15].contains("A Approve"), "the actions are still the last row");
    }

    #[test]
    fn each_state_says_its_own_words_and_offers_its_own_actions() {
        use crate::plan_review::PlanBody;
        let cases = [
            (PlanBody::Loading, ["Loading plan…", "The plan will appear here when it is ready."], "Esc Return to work list"),
            (PlanBody::Empty, ["No plan to review yet", "Your work is still here. Return to the work list and check again later."], "Return to work list"),
            (PlanBody::Failed, ["Couldn't open this plan", "Your work is still here. Try again, or return to the work list."], "R Try again"),
        ];
        for (body, words, action) in cases {
            let screen = lines(&render(&plan_page(body.clone()), 100, 14));
            let text = screen.join("\n");
            for word in words {
                assert!(text.contains(word), "{body:?}: {word:?}\n{text}");
            }
            assert!(screen[13].contains(action), "{body:?}: {action:?} in {:?}", screen[13]);
            assert!(!screen[13].contains("A Approve"), "{body:?} cannot be approved");
        }
    }

    #[test]
    fn a_changed_plan_says_so_and_offers_only_reload_and_return() {
        let mut app = ready_page("plan");
        app.plan_review.as_mut().unwrap().on_recheck(Ok(Some("other".into())));
        let screen = lines(&render(&app, 80, 14));
        let text = screen.join("\n");
        assert!(text.contains("This plan changed while you were reading."));
        assert!(text.contains("Reload it before approving or amending."));
        assert!(screen[13].contains("Reload plan") && screen[13].contains("Return to work list"));
        assert!(!screen[13].contains("A Approve") && !screen[13].contains("M Amend"));
    }

    #[test]
    fn the_approval_confirmation_and_a_failed_save_are_drawn_over_the_page() {
        let mut app = ready_page("plan");
        page_key(&mut app, crossterm::event::KeyCode::Char('a'));
        let text = lines(&render(&app, 80, 20)).join("\n");
        for word in ["Approve this plan?", "Whoever builds it can begin with these details.", "Keep reviewing", "Approve plan"] {
            assert!(text.contains(word), "{word:?}\n{text}");
        }
        page_key(&mut app, crossterm::event::KeyCode::Esc);
        app.plan_review.as_mut().unwrap().error = Some("bd refused".into());
        let text = lines(&render(&app, 80, 20)).join("\n");
        assert!(text.contains("Couldn't save the plan decision: bd refused"));
        assert!(!text.contains("Approve this plan?"), "Esc closed the confirmation");
    }

    #[test]
    fn the_amendment_is_edited_in_place_and_leaving_with_edits_asks_first() {
        use crossterm::event::KeyCode;
        let mut app = ready_page("## Context\nWhy.");
        page_key(&mut app, KeyCode::Char('m'));
        page_key(&mut app, KeyCode::Char('X'));
        let screen = lines(&render(&app, 60, 12));
        let text = screen.join("\n");
        assert!(text.contains("Amend plan"));
        assert!(text.contains("X## Context"), "the typed text is there:\n{text}");
        assert!(screen[11].contains("Cancel") && screen[11].contains("Save amendment"));
        page_key(&mut app, KeyCode::Esc);
        let text = lines(&render(&app, 60, 12)).join("\n");
        for word in ["Leave without saving?", "Your changes will be lost.", "Keep editing", "Discard changes"] {
            assert!(text.contains(word), "{word:?}\n{text}");
        }
    }

    fn mouse_press(column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn lines(buffer: &Buffer) -> Vec<String> {
        let area = buffer.area;
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| {
                        buffer
                            .cell((x, y))
                            .map(|c| c.symbol())
                            .unwrap_or(" ")
                            .to_string()
                    })
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn copy_snapshot_matches_the_fleet_body_and_excludes_its_border() {
        let mut app = populated();
        app.copy_mode = true;
        let area = Rect::new(0, 0, 120, 30);
        let facts = layout_facts(&app, now(), area);
        let body = Block::default().borders(Borders::ALL).inner(facts.fleet);
        let event = mouse_press(body.x, body.y);
        let snapshot =
            copy_snapshot_for_event(&app, now(), area, event).expect("body text starts a copy");

        assert_eq!(snapshot.pane, PaneFocus::Fleet);
        assert_eq!(snapshot.body.x, body.x);
        assert_eq!(snapshot.body.y, body.y);
        assert!(snapshot.document.iter().any(|line| line.width() > 0));
        assert!(
            copy_snapshot_for_event(
                &app,
                now(),
                area,
                mouse_press(facts.fleet.x, facts.fleet.y),
            )
            .is_none(),
            "the pane border is chrome"
        );
        assert!(
            copy_snapshot_for_event(
                &app,
                now(),
                area,
                mouse_press(facts.left_column - 1, facts.fleet.y + 1),
            )
            .is_none(),
            "the split divider is not pane text"
        );
    }

    #[test]
    fn replacement_copy_starts_at_the_retained_source_content_and_scroll() {
        let mut app = populated();
        app.copy_mode = true;
        app.finish_refresh(
            Ok((0..30)
                .map(|index| row(&format!("Agent-{index}"), "producer", RowState::Idle))
                .collect()),
            at(86_400),
        );
        let area = Rect::new(0, 0, 120, 30);
        let first = layout_facts(&app, now(), area);
        let body = Block::default().borders(Borders::ALL).inner(first.fleet);
        let press = mouse_press(body.x, body.y);
        let metrics = metrics(&app, now(), area);
        let snapshot =
            copy_snapshot_for_event(&app, now(), area, press).expect("first copy starts");
        app.on_mouse(press, metrics, Some(snapshot), now());
        app.copy.as_mut().expect("copy is retained").snapshot.scroll = 1;
        app.finish_refresh(
            Ok((0..30)
                .map(|index| row(&format!("Refreshed-{index}"), "producer", RowState::Idle))
                .collect()),
            at(86_401),
        );

        let replacement =
            copy_snapshot_for_event(&app, now(), area, press).expect("replacement starts");

        assert_eq!(
            replacement.scroll, 1,
            "a replacement uses the row currently shown by the retained source"
        );
        assert!(
            replacement.document.iter().any(|line| line.to_string().contains("Agent-")),
            "a replacement snapshots the retained source content"
        );
        app.on_mouse(press, metrics, Some(replacement), now());
        assert_eq!(app.copy.expect("replacement is retained").anchor.line, 1);
    }

    #[test]
    fn copy_highlight_is_limited_to_the_source_body_and_preserves_the_snapshot() {
        let mut app = populated();
        app.copy_mode = true;
        let area = Rect::new(0, 0, 120, 30);
        let facts = layout_facts(&app, now(), area);
        let body = Block::default().borders(Borders::ALL).inner(facts.fleet);
        let press = mouse_press(body.x, body.y);
        let snapshot =
            copy_snapshot_for_event(&app, now(), area, press).expect("body text starts a copy");
        let metrics = metrics(&app, now(), area);
        app.on_mouse(press, metrics, Some(snapshot), now());
        app.on_mouse(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: body.x + 2,
                row: body.y,
                modifiers: KeyModifiers::NONE,
            },
            metrics,
            None,
            now(),
        );

        let buffer = render(&app, 120, 30);
        let selected = buffer.cell((body.x + 1, body.y)).expect("selected cell");
        assert_eq!(selected.bg, Color::DarkGray);
        let border = buffer.cell((facts.fleet.x, body.y)).expect("border cell");
        assert_ne!(border.bg, Color::DarkGray);
        let retained = app.copy.as_ref().expect("copy remains visible");
        assert!(retained.snapshot.document.iter().any(|line| line.width() > 0));
    }

    /// Each pane's own border stripped off: a top border row becomes exactly the title text it
    /// carries, a bottom border row (which carries nothing) disappears, and every other row keeps
    /// its content with the left/right border cell taken off each end. The header row, which
    /// carries no border at all, passes through untouched. This is what makes the rest of this
    /// module's assertions read like the single scrollable document the screen used to be, even
    /// though Fleet and Work are now two independently bordered widgets.
    fn body(buffer: &Buffer) -> Vec<String> {
        lines(buffer)
            .into_iter()
            .filter_map(|line| {
                if line.starts_with(['└', '┗']) {
                    None
                } else if line.starts_with(['┌', '┏']) {
                    Some(border_title(&line))
                } else if line.starts_with(['│', '┃']) {
                    Some(strip_sides(&line))
                } else {
                    Some(line)
                }
            })
            .collect()
    }

    /// The title text a top border row carries: everything between the corner and the run of
    /// horizontal border glyphs that fills the rest of the row.
    fn border_title(line: &str) -> String {
        let stripped = line.trim_start_matches(['┌', '┏']);
        let end = stripped
            .find(['─', '━', '┐', '┓'])
            .unwrap_or(stripped.len());
        stripped[..end].to_string()
    }

    fn strip_sides(line: &str) -> String {
        line.trim_start_matches(['│', '┃'])
            .trim_end_matches(['│', '┃'])
            .trim_end()
            .to_string()
    }

    fn line_with<'a>(rendered: &'a [String], needle: &str) -> &'a String {
        rendered.iter().find(|line| line.contains(needle)).unwrap_or_else(|| {
            panic!("no line contains {needle:?}; screen was:\n{}", rendered.join("\n"))
        })
    }

    /// The index of the first rendered line containing NEEDLE, so an order can be asserted
    /// without a whitespace snapshot of the whole frame.
    fn index_of(rendered: &[String], needle: &str) -> usize {
        rendered
            .iter()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| {
                panic!("no line contains {needle:?}; screen was:\n{}", rendered.join("\n"))
            })
    }

    /// The header offers `Enter session` only while that key would act: Fleet focus, and a
    /// Session pane with something in it. The same rule `x act` and the priority clause follow.
    #[test]
    fn the_header_offers_enter_only_while_it_acts() {
        let mut app = supervising();
        app.focus = PaneFocus::Fleet;
        live(&mut app, &["a line"]);
        let rendered = lines(&render(&app, 160, 30));
        assert!(line_with(&rendered, "Tab/F1-F3 pane").contains("Enter session"));

        app.set_session_view(SessionView::None);
        let rendered = lines(&render(&app, 160, 30));
        assert!(!line_with(&rendered, "Tab/F1-F3 pane").contains("Enter session"));

        live(&mut app, &["a line"]);
        app.focus = PaneFocus::Work;
        let rendered = lines(&render(&app, 160, 30));
        let header = line_with(&rendered, "Tab/F1-F3 pane");
        assert!(!header.contains("Enter session"), "Work focus has its own Enter");

        // Moving focus is not a supervised act, so a read-only view offers it too.
        let mut app = populated();
        app.focus = PaneFocus::Fleet;
        live(&mut app, &["a line"]);
        let rendered = lines(&render(&app, 160, 30));
        assert!(line_with(&rendered, "Tab/F1-F3 pane").contains("Enter session"));
    }

    /// A row that is not running carries WHY in the BEAD column, in red - the navigator's choice
    /// (Q1, variant C): one line per agent at every width, so a nineteen-name roster still fits
    /// and a bad morning is a column you can read down, and a fleet where three things went wrong
    /// never looks identical to a fleet nobody started.
    #[test]
    fn a_dead_row_carries_its_verdict_in_the_bead_column() {
        for (width, height) in [(120u16, 24u16), (80, 30)] {
            let mut app = App::default();
            app.finish_refresh(
                Ok(vec![
                    row("Storm", "producer", RowState::Dead),
                    row("Rogue", "producer", RowState::Dead),
                    row("Gambit", "producer", RowState::Dead),
                ]),
                now(),
            );
            app.set_exits(
                [
                    ("Storm".to_string(), LastExit::Refused),
                    ("Rogue".to_string(), LastExit::Code(137)),
                ]
                .into_iter()
                .collect(),
            );
            app.selected = Some("Storm".to_string());

            let buffer = render(&app, width, height);
            let rendered = body(&buffer);
            assert!(
                line_with(&rendered, "Storm").contains("✗ refused"),
                "at {width}: {rendered:?}"
            );
            assert!(
                line_with(&rendered, "Rogue").contains("✗ code 137"),
                "at {width}: {rendered:?}"
            );
            // A name with no abnormal exit says nothing at all: a blank BEAD column is what
            // "nobody has started it" looks like, and that is the truth for this one.
            assert!(
                !line_with(&rendered, "Gambit").contains('✗'),
                "at {width}: {rendered:?}"
            );

            // Red, and its own span, so the selection band sits BENEATH it - the rule the state
            // glyph already follows.
            let verdict_cell = style_of(&buffer, "✗");
            assert_eq!(verdict_cell.fg, Some(RED), "at {width}");
            assert_eq!(
                verdict_cell.bg,
                Some(SELECTED_BG),
                "the selected row's verdict keeps its red under the band, at {width}"
            );
        }
    }

    /// The style of the first cell whose symbol is NEEDLE.
    fn style_of(buffer: &Buffer, needle: &str) -> Style {
        let area = buffer.area;
        for y in 0..area.height {
            for x in 0..area.width {
                if let Some(cell) = buffer.cell((x, y)) {
                    if cell.symbol() == needle {
                        return Style::default()
                            .fg(cell.fg)
                            .bg(cell.bg)
                            .add_modifier(cell.modifier);
                    }
                }
            }
        }
        panic!("no cell carries {needle:?}");
    }

    /// The style of the first cell of NEEDLE, wherever it is on the screen. Cell-for-character,
    /// which every string asserted here is.
    fn style_where(buffer: &Buffer, needle: &str) -> Style {
        let rendered = lines(buffer);
        let y = index_of(&rendered, needle) as u16;
        let x = rendered[y as usize]
            .char_indices()
            .position(|(index, _)| rendered[y as usize][index..].starts_with(needle))
            .expect("the needle is on that line") as u16;
        let cell = buffer.cell((x, y)).expect("a cell inside the frame");
        Style::default()
            .fg(cell.fg)
            .bg(cell.bg)
            .add_modifier(cell.modifier)
    }

    fn populated() -> App {
        let mut app = App::new();
        app.finish_refresh(
            Ok(vec![
                working("Xavier", "planner", "plan", "cb-kcs"),
                FleetRow {
                    since: Some(now() - chrono::Duration::minutes(4)),
                    ..row("Cerebro", "orchestrator", RowState::Asking)
                },
                row("Moira", "user-feedback", RowState::Idle),
                row("Psylocke", "verifier", RowState::Dead),
                FleetRow {
                    since: Some(now()),
                    ..row("Storm", "producer", RowState::Waiting)
                },
            ]),
            at(86_400),
        );
        app
    }

    fn bead(id: &str, priority: Option<u8>, title: &str) -> Bead {
        Bead {
            id: id.into(),
            title: title.into(),
            status: "open".into(),
            issue_type: "feature".into(),
            labels: vec![],
            priority,
            updated_at: None,
            assignee: None,
            metadata: serde_json::Value::Null,
            external_ref: None,
        }
    }

    fn work_app(buckets: WorkBuckets) -> App {
        let mut app = App::new();
        app.finish_work_refresh(Ok(buckets), at(86_400));
        app
    }

    /// `populated()`, but owning supervision - what a project declaring `fleet_supervisor tui`
    /// gets, and the only mode in which the Session pane offers to start anything.
    fn supervising() -> App {
        let mut app = populated();
        app.set_supervision(SupervisionMode::Supervising);
        app
    }

    /// Both panes populated with enough rows that each needs to scroll on its own - the fixture
    /// the pane-independence and range-cue cases share.
    fn both_populated() -> App {
        let mut app = populated();
        app.finish_work_refresh(
            Ok(WorkBuckets {
                claimed: vec![bead("cb-123", Some(1), "Preserve session output")],
                unplanned: (1..=10)
                    .map(|n| bead(&format!("cb-{n:03}"), Some(1), &format!("item {n}")))
                    .collect(),
                ..WorkBuckets::default()
            }),
            at(86_400),
        );
        app
    }


    /// A `Live` view of three lines, so no case has to build a parser.
    fn live(app: &mut App, texts: &[&str]) {
        app.set_session_view(SessionView::Live {
            lines: texts.iter().map(|text| Line::from(text.to_string())).collect(),
            cursor: (1, 3),
            back: 0,
        });
    }

    /// An `Ended` view long enough to need the range cue.
    fn ended(app: &mut App, count: usize) {
        app.set_session_view(SessionView::Ended {
            lines: std::sync::Arc::new(
                (1..=count).map(|n| Line::from(format!("retained {n}"))).collect(),
            ),
            at: at(56_520), // 15:42 UTC
        });
    }

    #[test]
    fn the_session_pane_draws_a_live_child() {
        let mut app = supervising();
        app.selected = Some("Xavier".to_string());
        live(&mut app, &["$ bd ready", "cb-kcs.2.2 claimed", "building"]);
        // `lines' rather than `body': in the split layout the Session pane's own border row is
        // drawn beside the Fleet pane's, and `body' keeps only the leftmost title.
        let rendered = lines(&render(&app, 120, 20));
        assert!(rendered.iter().any(|line| line.contains("cb-kcs.2.2 claimed")), "{rendered:?}");
        assert!(
            rendered.iter().any(|line| line.contains("Xavier — plan cb-kcs [Tab to focus]")),
            "{rendered:?}"
        );
    }

    #[test]
    fn a_starting_session_says_so() {
        let mut app = supervising();
        app.selected = Some("Xavier".to_string());
        app.set_session_view(SessionView::Starting);
        let buffer = render(&app, 120, 20);
        assert!(lines(&buffer).iter().any(|line| line.contains("Starting Xavier…")), "{:?}", lines(&buffer));
        // `style_where`, not `style_of`: the latter takes the first `S` anywhere on the buffer,
        // which was the header's hints until the supervising header's lifecycle keys pushed
        // that hint off a 120-column screen. The assertion always meant this line.
        assert!(style_where(&buffer, "Starting Xavier…").add_modifier.contains(Modifier::DIM));
    }

    // ---- cb-10d.1: the starting row ------------------------------------------------------------

    /// A supervising app whose one producer, Rogue, was handed cb-4xz and holds ROW_STATE.
    fn handed_app(row_state: RowState) -> App {
        let mut app = App::new();
        app.set_supervision(SupervisionMode::Supervising);
        app.handed.insert("Rogue".into(), "cb-4xz".into());
        app.finish_refresh(Ok(vec![row("Rogue", "producer", row_state)]), at(86_400));
        app.selected = Some("Rogue".to_string());
        app
    }

    /// The style of NEEDLE on the first rendered line containing LINE_NEEDLE.
    fn style_on_line(buffer: &Buffer, line_needle: &str, needle: &str) -> Style {
        let rendered = lines(buffer);
        let y = rendered
            .iter()
            .position(|line| line.contains(line_needle))
            .unwrap_or_else(|| panic!("no line holds {line_needle:?}: {rendered:#?}"));
        let line = &rendered[y];
        let x = line
            .char_indices()
            .position(|(index, _)| line[index..].starts_with(needle))
            .unwrap_or_else(|| panic!("{needle:?} is not on {line:?}")) as u16;
        let cell = buffer.cell((x, y as u16)).expect("a cell inside the frame");
        Style::default().fg(cell.fg).bg(cell.bg).add_modifier(cell.modifier)
    }

    #[test]
    fn a_starting_row_is_blue_and_names_its_bead() {
        let app = handed_app(RowState::Dead);
        assert_eq!(app.fleet_rows()[0].state, RowState::Starting);
        for (width, height) in [(100, 20), (80, 30)] {
            let buffer = render(&app, width, height);
            let rendered = lines(&buffer);
            let line = rendered
                .iter()
                .find(|line| line.contains("◌ Rogue"))
                .unwrap_or_else(|| panic!("{width}x{height}: {rendered:#?}"));
            let starting = line.find("starting").expect("the STATE cell");
            let bead = line.find("cb-4xz").expect("the BEAD cell");
            assert!(starting < bead, "{line}");
            for needle in ["◌", "starting", "cb-4xz"] {
                assert_eq!(
                    style_on_line(&buffer, "◌ Rogue", needle).fg,
                    Some(BLUE),
                    "{width}x{height}: {needle}"
                );
            }
        }
    }

    #[test]
    fn an_up_row_shows_the_bead_the_view_handed_it() {
        let app = handed_app(RowState::Up);
        let buffer = render(&app, 100, 20);
        let rendered = lines(&buffer);
        let line = rendered.iter().find(|line| line.contains("● Rogue")).expect("the row");
        assert!(line.contains("up") && line.contains("cb-4xz"), "{line}");
        assert_eq!(style_on_line(&buffer, "● Rogue", "cb-4xz").fg, Some(Color::Reset));
    }

    #[test]
    fn a_starting_session_names_its_bead() {
        let mut app = handed_app(RowState::Dead);
        app.set_session_view(SessionView::Starting);
        let buffer = render(&app, 120, 20);
        let rendered = lines(&buffer);
        assert!(rendered.iter().any(|line| line.contains("Rogue — starting")), "{rendered:#?}");
        assert!(style_where(&buffer, "Starting Rogue on cb-4xz…").add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn a_stop_flag_on_a_starting_row_shows_the_marker() {
        let mut app = handed_app(RowState::Dead);
        app.set_flagged(["Rogue".to_string()].into_iter().collect());
        let rendered = lines(&render(&app, 100, 20));
        assert!(
            rendered.iter().any(|line| line.contains("◌ Rogue") && line.contains("starting ■")),
            "{rendered:#?}"
        );
    }

    #[test]
    fn an_ended_pass_is_titled_by_its_time_and_scrolls() {
        let mut app = supervising();
        app.selected = Some("Xavier".to_string());
        ended(&mut app, 60);
        let rendered = lines(&render(&app, 120, 20));
        assert!(
            rendered.iter().any(|line| line.contains("Xavier — ended 15:42 [retained until next start]")),
            "{rendered:?}"
        );
        // Long enough that `render_pane` treats it like any other clipped body.
        assert!(rendered.iter().any(|line| line.contains("Rows 1–")), "{rendered:?}");
    }

    #[test]
    fn a_live_session_title_falls_back_through_phase_and_name() {
        let mut app = supervising();
        app.selected = Some("Xavier".to_string());
        live(&mut app, &["x"]);
        assert!(session_title(&app, false).to_string().starts_with("Xavier — plan cb-kcs"));

        // A phase and no bead.
        app.finish_refresh(
            Ok(vec![FleetRow { bead: None, ..working("Cerebro", "orchestrator", "triage", "cb-1") }]),
            at(86_400),
        );
        app.selected = Some("Cerebro".to_string());
        assert!(session_title(&app, false).to_string().starts_with("Cerebro — triage"));

        // Neither.
        app.finish_refresh(Ok(vec![row("Moira", "user-feedback", RowState::Working)]), at(86_400));
        app.selected = Some("Moira".to_string());
        assert!(session_title(&app, false).to_string().starts_with("Moira"));
        assert!(!session_title(&app, false).to_string().contains('—'));
    }

    #[test]
    fn the_session_pane_still_says_why_there_is_no_session() {
        // Read-only, which is what every consumer sees today.
        let rendered = lines(&render(&populated(), 120, 20));
        assert!(
            rendered.iter().any(|line| line.contains("Sessions are hosted by the view")),
            "{rendered:?}"
        );

        // Supervising, with a selection.
        let mut app = supervising();
        app.selected = Some("Xavier".to_string());
        let rendered = lines(&render(&app, 120, 20));
        assert!(rendered.iter().any(|line| line.contains("Press s to start Xavier.")), "{rendered:?}");

        // Supervising, with none.
        let mut app = supervising();
        app.selected = None;
        let rendered = lines(&render(&app, 120, 20));
        assert!(rendered.iter().any(|line| line.contains("No agent selected.")), "{rendered:?}");
    }


    // --- Team decisions (cb-zeih.1) ---

    fn rule(fingerprint: &str, kind: &str, pr: u64, minute: i64, diff: &str) -> crate::team_decisions::Change {
        let mut change = crate::team_decisions::parse_change(&format!(
            r#"{{"fingerprint":"{fingerprint}","kind":"{kind}","pr":{pr},"head":"h","bead":"cb-x","files":["{}"],"diff":"","lines":1,"at":"2026-01-01T10:00:00Z"}}"#,
            if kind == "map" { ".cerebro/architecture.md" } else { ".cerebro/security.md" }
        ))
        .unwrap();
        change.diff = diff.to_string();
        change.at = at(minute * 60);
        change
    }

    fn decisions_app(
        changes: Vec<crate::team_decisions::Change>,
        decisions: &[crate::team_decisions::DecisionRecord],
    ) -> App {
        let mut app = populated();
        assert!(app.begin_decisions_refresh(std::time::Instant::now()));
        app.finish_decisions_refresh(Ok(crate::team_decisions::derive(changes, decisions)), at(600));
        app
    }

    fn opened(mut app: App) -> App {
        app.decisions.open(false);
        app
    }

    fn screen(app: &App, width: u16) -> String {
        lines(&render(app, width, 30)).join("\n")
    }

    #[test]
    fn the_header_counts_what_waits_and_offers_d() {
        let app = decisions_app(vec![rule("a", "rules", 1, 1, "+x"), rule("b", "map", 2, 2, "+y")], &[]);
        let rendered = lines(&render(&app, 200, 20));
        assert!(rendered[0].contains("Team decisions · 2"), "{:?}", rendered[0]);
        assert!(rendered[0].contains("D open decisions"), "{:?}", rendered[0]);
        let quiet = decisions_app(vec![], &[]);
        assert!(!lines(&render(&quiet, 200, 20))[0].contains("Team decisions ·"));
    }

    #[test]
    fn the_queue_puts_rules_before_map_updates_newest_first() {
        let app = opened(decisions_app(
            vec![
                rule("m", "map", 1, 9, "+m"),
                rule("old", "rules", 2, 1, "+o"),
                rule("new", "rules", 3, 5, "+n"),
            ],
            &[],
        ));
        let text = screen(&app, 120);
        for words in [
            "Team decisions · 3",
            "Changes that need your attention",
            "Rule change · waiting for your decision",
            "Map update · visible to the team",
            "↑ ↓ choose",
            "Enter open",
            "Esc back",
        ] {
            assert!(text.contains(words), "{words}: {text}");
        }
        let at = |w: &str| text.find(w).unwrap_or_else(|| panic!("{w}: {text}"));
        assert!(at("Rules needing your decision") < at("#3"));
        assert!(at("#3") < at("#2"), "newest rules change first");
        assert!(at("#2") < at("Map updates"));
        assert!(at("Map updates") < at("#1"));
    }

    #[test]
    fn a_rule_change_shows_every_changed_line_and_the_two_decisions() {
        let diff: String = (0..40).map(|i| format!("+line {i}\n")).collect();
        let mut app = opened(decisions_app(vec![rule("a", "rules", 1, 1, &diff)], &[]));
        app.decisions.on_key(
            crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Enter),
            &app.rule_queue.content.clone(),
        );
        let text = screen(&app, 120);
        for words in [
            "What changed",
            "+line 0",
            "Approve rules",
            "Ask for a change",
            "Esc back",
        ] {
            assert!(text.contains(words), "{words}: {text}");
        }
        // Scrolled to the end, the last line and the exact-change sentence are there too.
        app.decisions.detail_scroll = 40;
        let text = screen(&app, 240);
        assert!(text.contains("+line 39"), "{text}");
        assert!(text.contains("Your decision applies to this exact change. New edits need a new decision."), "{text}");
    }

    #[test]
    fn asking_for_a_change_shows_the_note_box() {
        let mut app = opened(decisions_app(vec![rule("a", "rules", 1, 1, "+x")], &[]));
        let content = app.rule_queue.content.clone();
        for code in [crossterm::event::KeyCode::Enter, crossterm::event::KeyCode::Char('c')] {
            app.decisions.on_key(crossterm::event::KeyEvent::from(code), &content);
        }
        let text = screen(&app, 200);
        for words in ["What should change?", "Describe what needs to change", "Send request", "Cancel"] {
            assert!(text.contains(words), "{words}: {text}");
        }
        app.decisions.notice = Some(crate::team_decisions::Notice::SendFailed);
        app.decisions.draft = "tighten it".into();
        let text = screen(&app, 240);
        assert!(text.contains("Couldn't send your request. Nothing has changed. Try again."), "{text}");
        assert!(text.contains("tighten it"), "{text}");
        assert!(text.contains("Try again"), "{text}");
    }

    #[test]
    fn the_empty_queue_shows_recent_outcomes_and_the_way_to_the_rest() {
        use crate::team_decisions::{DecisionRecord, Verdict};
        let decided = DecisionRecord { at: at(700), fingerprint: "a".into(), verdict: Verdict::Approved };
        let mut app = opened(decisions_app(vec![rule("a", "rules", 1, 1, "+x")], &[decided]));
        app.decisions.notice = Some(crate::team_decisions::Notice::Approved);
        let text = screen(&app, 200);
        for words in [
            "Rules approved. This change can move ahead.",
            "No changes need your decision.",
            "Recently decided",
            "Approved · ",
            "View all decisions",
        ] {
            assert!(text.contains(words), "{words}: {text}");
        }
        app.decisions.focus = crate::team_decisions::ViewFocus::History;
        let text = screen(&app, 240);
        assert!(text.contains("Past decisions stay available after new changes arrive or the page is reopened."), "{text}");
        assert!(text.contains("Security rules"), "{text}");
    }

    #[test]
    fn loading_and_failure_are_never_an_empty_queue() {
        let mut app = opened(populated());
        let text = screen(&app, 120);
        assert!(text.contains("Loading changes…"), "{text}");
        assert!(!text.contains("No changes need your decision."), "{text}");

        assert!(app.begin_decisions_refresh(std::time::Instant::now()));
        app.finish_decisions_refresh(Err(bd_failure()), at(600));
        let text = screen(&app, 120);
        assert!(text.contains("Couldn't load changes."), "{text}");
        assert!(text.contains("Try again"), "{text}");
        assert!(!text.contains("No changes need your decision."), "{text}");
    }

    #[test]
    fn a_failed_refresh_keeps_the_saved_list_and_holds_decisions() {
        let mut app = opened(decisions_app(vec![rule("a", "rules", 1, 1, "+x")], &[]));
        assert!(app.begin_decisions_refresh(std::time::Instant::now()));
        app.finish_decisions_refresh(Err(bd_failure()), at(900));
        let content = app.rule_queue.content.clone();
        app.decisions.on_key(crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Enter), &content);
        let text = screen(&app, 240);
        let saved = clock_minutes(at(600));
        assert!(
            text.contains(&format!("Couldn't refresh these changes. Showing the last saved list from {saved}. Try again.")),
            "{text}"
        );
        assert!(text.contains("Decisions are unavailable until the list refreshes."), "{text}");
        assert!(text.contains("#1"), "{text}");
    }

    #[test]
    fn a_narrow_screen_shows_one_change_at_a_time() {
        let mut app = opened(decisions_app(vec![rule("a", "rules", 1, 1, "+x")], &[]));
        let content = app.rule_queue.content.clone();
        app.decisions.on_key(crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Enter), &content);
        let narrow = screen(&app, 80);
        assert!(narrow.contains("What changed"), "{narrow}");
        assert!(!narrow.contains("Rules needing your decision"), "{narrow}");
        let wide = screen(&app, 120);
        assert!(wide.contains("What changed") && wide.contains("Rules needing your decision"), "{wide}");
    }

    #[test]
    fn opened_from_a_live_session_esc_says_where_it_goes() {
        let mut app = opened(decisions_app(vec![], &[]));
        app.decisions.from_session = true;
        assert!(screen(&app, 120).contains("Esc return to the live session"));
    }

    #[test]
    fn a_focused_live_session_replaces_the_header() {
        let mut app = supervising();
        app.selected = Some("Xavier".to_string());
        app.focus = PaneFocus::Session;
        live(&mut app, &["building"]);
        let rendered = lines(&render(&app, 120, 20));
        assert_eq!(
            rendered[0],
            "Xavier has the keyboard | F1 Fleet, F2 Work, F3 Session, F4 Team decisions"
        );

        // Unfocused, the ordinary header is back untouched - ownership span, hints and all.
        app.focus = PaneFocus::Fleet;
        let rendered = lines(&render(&app, 120, 20));
        assert!(rendered[0].starts_with("Cerebro — supervising"), "{:?}", rendered[0]);
        assert!(rendered[0].contains("q/Esc/Ctrl-C quit"), "{:?}", rendered[0]);
    }

    #[test]
    fn a_focused_session_title_names_the_function_keys() {
        let mut app = supervising();
        app.selected = Some("Xavier".to_string());
        live(&mut app, &["building"]);

        app.focus = PaneFocus::Session;
        let rendered = lines(&render(&app, 120, 20));
        assert!(
            rendered.iter().any(|line| line.contains("[F1/F2/F3 leave]")),
            "{rendered:?}"
        );
        assert!(
            !rendered.iter().any(|line| line.contains("[Tab/Shift-Tab leave]")),
            "the old hint is gone"
        );
        assert!(
            !rendered.iter().any(|line| line.contains("[Tab leaves]")),
            "{rendered:?}"
        );

        app.focus = PaneFocus::Fleet;
        let rendered = lines(&render(&app, 120, 20));
        assert!(rendered.iter().any(|line| line.contains("[Tab to focus]")), "{rendered:?}");
    }

    /// Scrolled back, the pane says how far and how to return, and the child's cursor, which is
    /// on the screen below, is not drawn over a line it is not on.
    #[test]
    fn a_scrolled_back_session_says_so_and_draws_no_cursor() {
        let mut app = supervising();
        app.selected = Some("Xavier".to_string());
        app.focus = PaneFocus::Session;
        app.set_session_view(SessionView::Live {
            lines: vec![Line::from("one"), Line::from("two")],
            cursor: (1, 3),
            back: 20,
        });

        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        terminal.draw(|frame| draw(frame, &app, now())).unwrap();
        let cursor = terminal.get_cursor_position().unwrap();
        assert_ne!((cursor.x, cursor.y), (LEFT_COLUMN + 1 + 3, 1 + 1 + 1), "no cursor over history");
        let rendered = lines(&render(&app, 120, 20));
        assert!(rendered.iter().any(|line| line.contains("[20 lines back, PgDn returns]")), "{rendered:?}");
    }

    #[test]
    fn the_cursor_is_placed_only_while_the_session_has_the_keyboard() {
        let mut app = supervising();
        app.selected = Some("Xavier".to_string());
        live(&mut app, &["one", "two", "three"]);

        app.focus = PaneFocus::Session;
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        terminal.draw(|frame| draw(frame, &app, now())).unwrap();
        let focused = terminal.get_cursor_position().unwrap();
        // The session pane starts at column LEFT_COLUMN in the split layout, one row under the
        // header, and the view's cursor is (1, 3) inside it.
        assert_eq!((focused.x, focused.y), (LEFT_COLUMN + 1 + 3, 1 + 1 + 1));

        app.focus = PaneFocus::Fleet;
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        terminal.draw(|frame| draw(frame, &app, now())).unwrap();
        let unfocused = terminal.get_cursor_position().unwrap();
        assert_ne!(
            (unfocused.x, unfocused.y),
            (focused.x, focused.y),
            "an unfocused pane must not move the terminal cursor into the child"
        );
    }

    #[test]
    fn renders_the_approved_wide_fleet_screen() {
        let app = populated();
        let buffer = render(&app, 100, 20);
        let rendered = lines(&buffer);

        assert!(rendered[0].starts_with("Cerebro — starting"), "{:?}", rendered[0]);
        assert!(rendered[0].contains("g refresh"), "{:?}", rendered[0]);
        assert!(rendered[0].contains("q/Esc/Ctrl-C quit"), "{:?}", rendered[0]);
        assert!(!rendered[0].contains("refreshing..."), "nothing is in flight");
        assert!(line_with(&rendered, "Fleet 5").contains("Fleet 5"), "the pane counts its rows");

        // The screen is split: the fleet lives in a `LEFT_COLUMN`-wide column, so it shows the
        // narrow four-column table rather than the five-column one. The navigator chose that
        // (a fixed left column, the session taking the rest) over half and half, which would
        // have kept FOR at the cost of the session's width. ROLE is paid for out of the AGENT
        // and STATE floors' slack and is drawn at every width (cb-hjf).
        let heading = line_with(&rendered, "AGENT");
        for column in ["AGENT", "ROLE", "STATE", "BEAD"] {
            assert!(heading.contains(column), "the narrow heading shows {column}: {heading:?}");
        }
        assert!(!heading.contains("FOR"), "and not the wide one: {heading:?}");

        let xavier = line_with(&rendered, "● Xavier");
        assert!(xavier.contains("● Xavier"), "{xavier:?}");
        assert!(xavier.contains("plan "), "a working row shows its phase: {xavier:?}");
        assert!(xavier.contains("cb-kcs"), "{xavier:?}");

        let cerebro = line_with(&rendered, "? Cerebro");
        assert!(cerebro.contains("asking"), "{cerebro:?}");
        let moira = line_with(&rendered, "Moira");
        assert!(moira.contains("◆ Moira") && moira.contains("idle"), "{moira:?}");
        let psylocke = line_with(&rendered, "Psylocke");
        assert!(psylocke.contains("○ Psylocke") && psylocke.contains("dead"), "{psylocke:?}");
        let storm = line_with(&rendered, "Storm");
        assert!(storm.contains("◐ Storm") && storm.contains("waiting"), "{storm:?}");

        // The third pane is there, and it says why it holds no session.
        assert!(
            line_with(&rendered, "Sessions are hosted by").contains("supervises this"),
            "{rendered:?}"
        );

        // The glyph colours are the Emacs vocabulary, and `asking' is the one bold row.
        assert_eq!(style_of(&buffer, "●").fg, Some(GREEN));
        assert_eq!(style_of(&buffer, "◆").fg, Some(BLUE));
        assert_eq!(style_of(&buffer, "◐").fg, Some(GOLD));
        let asking = style_of(&buffer, "?");
        assert_eq!(asking.fg, Some(GOLD));
        assert!(asking.add_modifier.contains(Modifier::BOLD));

        // Two draws of one App at one `now' are byte-stable.
        assert_eq!(lines(&render(&app, 100, 20)), rendered);
    }

    #[test]
    fn loading_and_refreshing_are_explicit() {
        let app = App::new();
        let rendered = lines(&render(&app, 100, 20));
        assert!(line_with(&rendered, "Loading fleet...").contains("Loading fleet..."));
        assert!(!rendered[0].contains("refreshing..."), "nothing is in flight yet");
        assert!(line_with(&rendered, "Fleet").contains("Fleet"));

        let mut app = App::new();
        assert!(app.begin_refresh(Instant::now()));
        let rendered = lines(&render(&app, 100, 20));
        assert!(rendered[0].contains("refreshing..."), "a read in flight says so: {:?}", rendered[0]);

        // A refresh that has finished stops saying it.
        app.finish_refresh(Ok(vec![working("Xavier", "planner", "plan", "cb-kcs")]), at(86_400));
        let rendered = lines(&render(&app, 100, 20));
        assert!(!rendered[0].contains("refreshing..."), "{:?}", rendered[0]);
    }

    #[test]
    fn first_failure_is_unavailable_with_recovery_guidance() {
        let mut app = App::new();
        app.finish_refresh(Err(failure()), at(86_400 + 5));

        // Wide enough that the whole header - now carrying the focus/scroll hint too - is not
        // clipped before the failure clause and the retry key it drives.
        let rendered = lines(&render(&app, 99, 40));
        assert!(rendered[0].contains("refresh failed at 00:00:05"), "{:?}", rendered[0]);
        assert!(!rendered[0].contains("stale"), "there is nothing to be stale: {:?}", rendered[0]);
        // The `g retry` hint is asserted in `the_clauses_a_screen_offers_are_ranked` and in
        // `failure_keeps_the_retry_hint_while_the_peer_refreshes`; this test is about the pane.
        assert!(line_with(&rendered, "Fleet unavailable").contains("Fleet unavailable"));
        assert!(line_with(&rendered, "boom").contains("ps exited with status Some(3)"));
        assert!(line_with(&rendered, "No fleet snapshot is available.").contains("No fleet"));
        assert!(line_with(&rendered, "Press g to retry.").contains("Press g to retry."));
    }

    #[test]
    fn stale_fleet_keeps_rows_and_exact_error() {
        let mut app = populated();
        app.finish_refresh(Err(failure()), at(86_400 + 5));

        // Tall enough that Fleet's whole stale body - the error, the retained rows and the
        // trailing note - fits without being clipped; this test is about what is kept, not
        // about the range cue a shorter pane would need instead.
        let rendered = lines(&render(&app, 99, 60));
        assert!(rendered[0].contains("stale — refresh failed at 00:00:05"), "{:?}", rendered[0]);
        // The `g retry` hint is asserted in `the_clauses_a_screen_offers_are_ranked` and in
        // `failure_keeps_the_retry_hint_while_the_peer_refreshes`; this test is about the pane.
        assert!(line_with(&rendered, "stale since 00:00:05").contains("Fleet"));
        assert!(line_with(&rendered, "boom").contains("boom"), "the exact error is shown");
        assert!(line_with(&rendered, "Xavier").contains("● Xavier"), "the rows are retained");
        assert!(line_with(&rendered, "The last successful fleet snapshot remains visible.")
            .contains("remains visible."));
    }

    #[test]
    fn invalid_state_is_a_red_row_with_its_diagnostic() {
        let mut app = App::new();
        app.finish_refresh(
            Ok(vec![
                working("Xavier", "planner", "plan", "cb-kcs"),
                FleetRow {
                    diagnostic: Some("Beast.state.json: expected `,` at line 1 column 19".into()),
                    ..row("Beast", "planner", RowState::Invalid)
                },
            ]),
            at(86_400),
        );

        let buffer = render(&app, 99, 40);
        let rendered = lines(&buffer);
        let beast = line_with(&rendered, "! Beast");
        assert!(beast.contains("invalid"), "{beast:?}");
        assert!(!beast.contains("cb-"), "an invalid row carries no bead: {beast:?}");
        assert!(
            line_with(&rendered, "expected `,`").contains("  Beast.state.json"),
            "the parser's own words are on the next line, indented"
        );
        assert_eq!(style_of(&buffer, "!").fg, Some(RED));

        // Every other row is untouched: one bad file is one bad row.
        assert!(line_with(&rendered, "Xavier").contains("● Xavier"));
    }

    #[test]
    fn unverified_state_dims_only_the_question_mark() {
        let mut app = App::new();
        app.finish_refresh(
            Ok(vec![FleetRow {
                diagnostic: Some("pid 4242 names Beast but not this consumer's root".into()),
                ..working("Beast", "planner", "plan", "cb-kcs")
            }]),
            at(86_400),
        );

        let buffer = render(&app, 99, 40);
        let rendered = lines(&buffer);
        let beast = line_with(&rendered, "Beast");
        assert!(beast.contains("plan ?"), "the state word is qualified, not replaced: {beast:?}");
        assert!(beast.contains("cb-kcs"), "the row is kept whole: {beast:?}");
        assert!(
            !rendered.iter().any(|line| line.contains("not this consumer")),
            "an unverified pid is a mark, not a diagnostic line"
        );

        // The mark is dim; the phase word beside it is not, and the glyph stays green.
        assert!(style_of(&buffer, "?").add_modifier.contains(Modifier::DIM));
        assert_eq!(style_of(&buffer, "●").fg, Some(GREEN));
        // `style_where`, not `style_of`: the phase word this is about is on Beast's row, and a
        // whole-screen scan for one letter answers about whichever row happens to hold it first.
        assert!(!style_where(&buffer, "plan ").add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn a_flagged_working_row_carries_a_gold_marker() {
        let mut app = App::new();
        app.finish_refresh(
            Ok(vec![working("Cyclops", "producer", "build", "cb-21g")]),
            at(86_400),
        );
        app.flagged = ["Cyclops".to_string()].into_iter().collect();

        let buffer = render(&app, 99, 40);
        let rendered = lines(&buffer);
        let cyclops = line_with(&rendered, "Cyclops");
        assert!(
            cyclops.contains("build \u{25a0}"),
            "the marker follows the state word: {cyclops:?}"
        );
        assert_eq!(
            style_of(&buffer, "\u{25a0}").fg,
            Some(GOLD),
            "the marker is gold, as the navigator chose"
        );
        assert!(cyclops.contains("cb-21g"), "the row is kept whole: {cyclops:?}");
    }

    #[test]
    fn the_marker_shows_only_where_a_flag_can_be_waiting_on_something() {
        let mut app = App::new();
        app.finish_refresh(
            Ok(vec![
                working("Cyclops", "producer", "build", "cb-21g"),
                row("Psylocke", "verifier", RowState::Asking),
                row("Rogue", "producer", RowState::Idle),
                row("Storm", "producer", RowState::Waiting),
                row("Beast", "planner", RowState::Dead),
                row("Cypher", "reviewer", RowState::Up),
                row("Moira", "user-feedback", RowState::Unknown("reticulating".into())),
            ]),
            at(86_400),
        );
        app.flagged = ["Cyclops", "Psylocke", "Rogue", "Storm", "Beast", "Cypher", "Moira"]
            .iter()
            .map(|name| name.to_string())
            .collect();

        let rendered = lines(&render(&app, 99, 40));
        for name in ["Cyclops", "Psylocke"] {
            let line = line_with(&rendered, name);
            assert!(line.contains(" \u{25a0}"), "{name} has a bead in flight: {line:?}");
        }
        for name in ["Rogue", "Storm", "Beast", "Cypher", "Moira"] {
            let line = line_with(&rendered, name);
            assert!(
                !line.contains("\u{25a0}"),
                "{name} has nothing in flight for the flag to wait on: {line:?}"
            );
        }
    }

    #[test]
    fn a_flagged_standby_row_keeps_its_countdown() {
        let mut app = App::new();
        app.armed = ["Rogue"].into_iter().map(String::from).collect();
        app.finish_refresh(Ok(vec![row("Rogue", "producer", RowState::Dead)]), at(86_400));
        app.set_standby_labels(
            [("Rogue".to_string(), "\u{21bb} retry in 30s, 2 failed".to_string())]
                .into_iter()
                .collect(),
        );
        app.flagged = ["Rogue".to_string()].into_iter().collect();

        // Below `SPLIT_COLUMNS` the panes stack, so the Fleet pane is wide enough for the whole
        // standby condition rather than truncating it at the split.
        let buffer = render(&app, 99, 40);
        let rendered = body(&buffer);
        let line = line_with(&rendered, "Rogue");
        assert!(
            line.contains("standby \u{25a0}"),
            "a row this view would otherwise start says the flag took effect: {line:?}"
        );
        assert!(
            line.contains("\u{21bb} retry in 30s, 2 failed"),
            "the BEAD cell is left exactly as it was: {line:?}"
        );
    }

    #[test]
    fn all_three_state_qualifications_keep_their_order() {
        let mut app = App::new();
        app.finish_refresh(
            Ok(vec![FleetRow {
                diagnostic: Some("pid 4242 names Cyclops but not this consumer's root".into()),
                sessions: 2,
                ..working("Cyclops", "producer", "build", "cb-21g")
            }]),
            at(86_400),
        );
        app.flagged = ["Cyclops".to_string()].into_iter().collect();

        let rendered = lines(&render(&app, 99, 40));
        let line = line_with(&rendered, "Cyclops");
        assert!(
            line.contains("build ? \u{25a0} ×2"),
            "the state word, then the pid, the flag and the session count: {line:?}"
        );
    }

    #[test]
    fn duplicate_sessions_are_counted_on_the_row() {
        let mut app = App::new();
        app.finish_refresh(
            Ok(vec![FleetRow {
                sessions: 2,
                ..working("Cyclops", "producer", "build", "cb-123")
            }]),
            at(86_400),
        );
        let rendered = lines(&render(&app, 99, 40));
        assert!(line_with(&rendered, "Cyclops").contains("build ×2"));
    }

    #[test]
    fn narrow_screen_keeps_agent_state_and_bead() {
        let app = populated();
        let rendered = lines(&render(&app, 50, 20));

        let heading = line_with(&rendered, "AGENT");
        assert!(heading.contains("AGENT") && heading.contains("STATE") && heading.contains("BEAD"));
        assert!(heading.contains("ROLE"), "the role is shown at every width now: {heading:?}");
        assert!(!heading.contains("FOR"), "below 64 columns For is hidden: {heading:?}");

        let xavier = line_with(&rendered, "Xavier");
        assert!(xavier.contains("● Xavier"), "{xavier:?}");
        assert!(xavier.contains("plan"), "{xavier:?}");
        assert!(xavier.contains("cb-kcs"), "{xavier:?}");
        assert!(xavier.contains("planner"), "the Role column is drawn: {xavier:?}");
        assert!(!xavier.contains("18m"), "the For column is gone: {xavier:?}");

        // 64 is the boundary itself, and it is wide.
        let wide = lines(&render(&app, 64, 20));
        assert!(line_with(&wide, "AGENT").contains("ROLE"));
    }

    /// A roster of the shape the navigator actually watches, for the narrow column arithmetic.
    fn roster_rows() -> Vec<FleetRow> {
        vec![
            working("Wolverine", "producer", "build", "cb-hjf"),
            row("Cerebro", "orchestrator", RowState::Idle),
            row("Rogue", "planner", RowState::Standby),
            row("Jubilee", "ux", RowState::Idle),
        ]
    }

    #[test]
    fn the_role_column_is_paid_for_out_of_slack() {
        let rows = roster_rows();
        let narrow = columns(&rows, 38, &BTreeMap::new(), &BTreeMap::new(), &BTreeSet::new(), now(), &BTreeMap::new());

        assert!(!narrow.wide, "38 cells is the narrow layout");
        assert!(
            narrow.role >= ROLE_MIN,
            "the role is drawn in a 38-cell pane: {}",
            narrow.role
        );
        assert_eq!(
            narrow.bead,
            BEAD_FLOOR.max(1 + "cb-hjf".len()),
            "the work cell is never what pays for the role"
        );
        assert!(
            narrow.agent + narrow.role + narrow.state + narrow.bead <= 38,
            "{narrow:?} overflows a 38-cell pane"
        );
        assert!(
            narrow.agent >= 3 + "Wolverine".chars().count(),
            "the longest name still fits whole: {}",
            narrow.agent
        );
        assert!(
            narrow.state >= 1 + "standby".chars().count(),
            "the longest state word still fits whole: {}",
            narrow.state
        );
    }

    #[test]
    fn a_narrow_role_is_cut_with_an_ellipsis_and_keeps_its_gap() {
        let mut app = App::new();
        app.finish_refresh(Ok(roster_rows()), at(86_400));
        let rendered = lines(&render(&app, 100, 20));

        assert!(line_with(&rendered, "AGENT").contains("ROLE"));
        let wolverine = line_with(&rendered, "● Wolverine");
        assert!(
            wolverine.contains("producer  "),
            "the role is cut with an ellipsis, and one cell of the column is always the gap so it \
             never runs into the state word: {wolverine:?}"
        );
        let jubilee = line_with(&rendered, "◆ Jubilee");
        assert!(jubilee.contains("ux"), "a short role is whole: {jubilee:?}");
    }

    #[test]
    fn a_state_cell_carrying_its_suffixes_still_leaves_the_bead_whole() {
        // `■` is the everyday result of pressing `f`, and ` ×N` and ` ?` ride in the same cell.
        // None of them is slack, so none of them may be spent on the role: a bead id clipped at
        // the border reads as a different, valid bead id.
        let mut app = App::new();
        let mut wolverine = working("Wolverine", "producer", "working", "cb-hjf");
        wolverine.sessions = 2;
        wolverine.diagnostic = Some("not this consumer".into());
        app.finish_refresh(Ok(vec![wolverine, row("Rogue", "planner", RowState::Idle)]), at(86_400));
        app.flagged = ["Wolverine".to_string()].into_iter().collect();

        let rendered = lines(&render(&app, 100, 20));
        let line = line_with(&rendered, "● Wolverine");
        assert!(line.contains("cb-hjf"), "the bead id is whole: {line:?}");
        assert!(line.contains("×2"), "and so is the session count: {line:?}");
    }

    #[test]
    fn the_wide_role_column_never_clamps_below_the_word_it_draws() {
        // The wide branch keeps `pad`'s own rule and takes no gap out of its column, which is what
        // it did before this bead. The clipping the cold read asked about turns out to be
        // unreachable: `role` floors at `ROLE_FLOOR` and `natural_role` is `1 + longest`, and no
        // width in the wide range clamps it below that. This case says so rather than pretending
        // to pin a state the code cannot reach.
        let rows = vec![
            working("Wolverine", "user-feedback", "working", "cb-hjf-a-very-long-bead-id"),
            row("Rogue", "ux", RowState::Idle),
        ];
        let wanted = 1 + "user-feedback".chars().count();
        for width in WIDE_COLUMNS..=200 {
            let wide = columns(&rows, width, &BTreeMap::new(), &BTreeMap::new(), &BTreeSet::new(), now(), &BTreeMap::new());
            assert!(wide.wide);
            assert!(
                wide.role >= wanted,
                "at {width} the wide column is {} and would cut `user-feedback`",
                wide.role
            );
        }

        let mut app = App::new();
        app.finish_refresh(Ok(rows), at(86_400));
        let rendered = lines(&render(&app, 64, 20));
        let line = line_with(&rendered, "● Wolverine");
        assert!(line.contains("user-feedback "), "whole, and clear of the state word: {line:?}");
    }

    #[test]
    fn a_pane_too_narrow_for_a_role_is_exactly_todays_row() {
        // Names and state words that leave the two floors no slack at all to give away.
        let rows = vec![
            working("Wolverinexxx", "producer", "rebasing", "cb-hjf"),
            row("Nightcrawler", "orchestrator", RowState::Standby),
        ];
        let narrow = columns(&rows, 30, &BTreeMap::new(), &BTreeMap::new(), &BTreeSet::new(), now(), &BTreeMap::new());
        assert_eq!(narrow.role, 0, "the column is given up whole: {narrow:?}");

        let (agent, state, bead, role) =
            narrow_role_budget(&rows, 30, narrow.agent, narrow.state, narrow.bead, &BTreeSet::new());
        assert_eq!(role, 0);
        assert_eq!(
            (agent, state, bead),
            (narrow.agent, narrow.state, narrow.bead),
            "nothing else is shortened to keep the role on screen"
        );
    }

    #[test]
    fn the_left_column_starts_wider_on_a_window_that_can_spare_it() {
        assert_eq!(default_left_column(133), LEFT_COLUMN);
        assert_eq!(default_left_column(WIDE_LEFT_COLUMN_SCREEN), WIDE_LEFT_COLUMN);
        assert_eq!(default_left_column(200), WIDE_LEFT_COLUMN);

        let app = populated();
        assert_eq!(
            border_column(&lines(&render(&app, 133, 20))),
            LEFT_COLUMN as usize,
            "below the threshold the list starts where it always did"
        );
        assert_eq!(
            border_column(&lines(&render(&app, 140, 20))),
            WIDE_LEFT_COLUMN as usize,
            "on a window that can spare it the list starts wider"
        );
    }

    #[test]
    fn a_hand_set_left_column_survives_a_wider_window() {
        let mut app = populated();
        app.panes.left_column = Some(46);
        assert_eq!(
            border_column(&lines(&render(&app, 140, 20))),
            46,
            "a width the navigator set is theirs, whatever the window does"
        );
    }

    /// Where the Fleet pane's right-hand border sits, which is the left column's outer width:
    /// the second vertical rule on the heading line.
    fn border_column(rendered: &[String]) -> usize {
        line_with(rendered, "AGENT")
            .chars()
            .enumerate()
            .filter(|&(_, character)| character == '│' || character == '┃')
            .nth(1)
            .map(|(index, _)| index + 1)
            .expect("the fleet pane has a right border")
    }

    #[test]
    fn a_role_is_dimmer_than_the_name_beside_it() {
        let mut app = App::new();
        app.finish_refresh(Ok(roster_rows()), at(86_400));
        let buffer = render(&app, 100, 20);

        assert!(
            style_where(&buffer, "producer").add_modifier.contains(Modifier::DIM),
            "the role reads as a column to scan down, not as news on the row"
        );
        assert!(
            !style_where(&buffer, "Wolverine producer").add_modifier.contains(Modifier::DIM),
            "the name beside it is at full strength"
        );
    }

    #[test]
    fn an_unknown_role_word_is_shown_verbatim() {
        let mut app = App::new();
        app.finish_refresh(
            Ok(vec![row("Bishop", "timecop", RowState::Idle)]),
            at(86_400),
        );
        let rendered = lines(&render(&app, 100, 20));
        let bishop = line_with(&rendered, "◆ Bishop");
        assert!(bishop.contains("timecop"), "the roster's own word, verbatim: {bishop:?}");
    }

    #[test]
    fn tiny_screen_replaces_the_document() {
        let app = populated();
        for (width, height) in [(34, 9), (39, 20), (100, 11)] {
            let rendered = lines(&render(&app, width, height));
            let joined = rendered.join("\n");
            assert!(joined.contains("Terminal too small"), "{width}x{height}: {joined}");
            assert!(joined.contains("Cerebro needs at least"), "{width}x{height}");
            assert!(joined.contains("40 columns x 12 rows."), "{width}x{height}");
            assert!(
                joined.contains(&format!("Current size: {width} x {height}.")),
                "{width}x{height}: {joined}"
            );
            assert!(joined.contains("Resize the terminal,"), "{width}x{height}");
            assert!(joined.contains("or press q/Esc/Ctrl-C to quit."), "{width}x{height}");
            assert!(!joined.contains("Xavier"), "no partial rows below the floor: {joined}");
            assert!(!joined.contains("read-only"), "the screen is replaced, not added to");
        }

        // 40x12 is the floor itself, and it renders the fleet screen rather than the
        // replacement. Its own rows are below the fold at that size, so the heading is what
        // proves the pane is the fleet's.
        let rendered = lines(&render(&app, 40, 12));
        assert!(rendered[0].contains("Cerebro — starting"));
        assert!(line_with(&rendered, "AGENT").contains("AGENT"));
    }

    /// The four approved header spellings, and nothing else (cb-abs.2).
    ///
    /// The navigator chose the header line as the whole of the window's ownership surface, so this
    /// is where every ownership state has to be legible. A fifth spelling appearing here is a
    /// design change, not a refactor — and the enum has exactly four inhabited shapes, so the
    /// compiler is what proves there is no fifth to draw.
    #[test]
    fn the_header_names_every_supervision_state() {
        let cases = [
            (SupervisionMode::Supervising, "Cerebro — supervising"),
            (SupervisionMode::ReadOnly(ReadOnlyReason::NotOwned), "Cerebro — starting"),
            (
                SupervisionMode::ReadOnly(ReadOnlyReason::OwnedBy),
                "Cerebro — read-only; another window is driving this fleet",
            ),
            (
                SupervisionMode::ReadOnly(ReadOnlyReason::LockError(
                    "the supervision lease is held, but /some/very/long/path.json is malformed"
                        .into(),
                )),
                "Cerebro — read-only; this window could not take charge of the fleet",
            ),
        ];
        for (mode, expected) in cases {
            let mut app = populated();
            app.set_supervision(mode.clone());
            let rendered = lines(&render(&app, 120, 20));
            assert!(rendered[0].starts_with(expected), "{mode:?}: {:?}", rendered[0]);
            // Ownership lives on the header and NOWHERE else: no pane, no strip, no Tab stop.
            let below: String = rendered[1..].join("\n");
            assert!(!below.contains("supervision"), "{mode:?} leaked below the header: {below}");
            assert!(!below.contains("Ownership"), "{mode:?} added an Ownership pane: {below}");
        }
    }

    #[test]
    fn a_refused_launch_is_drawn_in_red() {
        let mut app = supervising();
        app.selected = Some("Rogue".to_string());
        app.set_session_view(SessionView::Refused {
            lines: std::sync::Arc::new(vec![
                Line::from(Span::styled(
                    "agents/producer.md is missing".to_string(),
                    Style::default().fg(RED),
                )),
                Line::from(""),
                Line::from(Span::styled("Press s to try again.".to_string(), dim())),
            ]),
            at: at(50_820),
        });
        let buffer = render(&app, 200, 20);
        let rendered = lines(&buffer);
        assert!(
            rendered.iter().any(|line| line.contains("Rogue — launch refused 14:07")),
            "{rendered:?}"
        );
        assert!(
            !rendered.iter().any(|line| line.contains("[Tab to focus]")),
            "a refused launch carries no hint: {rendered:?}"
        );
        assert!(
            rendered.iter().any(|line| line.contains("agents/producer.md is missing")),
            "{rendered:?}"
        );
        assert!(
            rendered.iter().any(|line| line.contains("Press s to try again.")),
            "{rendered:?}"
        );
        assert_eq!(style_where(&buffer, "Rogue — launch refused").fg, Some(RED));
    }

    #[test]
    fn a_kill_prompt_replaces_the_header_span_in_gold() {
        let mut app = supervising();
        app.confirm = Some(Prompt::Kill {
            name: "Cyclops".to_string(),
            text: "Kill Cyclops? Its bead cb-42k stays claimed.  y / n".to_string(),
        });
        let buffer = render(&app, 200, 20);
        let rendered = lines(&buffer);
        assert!(
            rendered[0].contains("| Kill Cyclops? Its bead cb-42k stays claimed.  y / n"),
            "{:?}",
            rendered[0]
        );
        assert_eq!(style_where(&buffer, "Kill Cyclops?").fg, Some(GOLD));
        assert!(!rendered[0].contains("refreshing"), "{:?}", rendered[0]);
    }

    #[test]
    fn the_quit_refusal_takes_the_whole_screen() {
        let mut app = supervising();
        app.refuse_quit(vec![
            "Xavier".to_string(),
            "Beast".to_string(),
            "Cyclops".to_string(),
        ]);
        let buffer = render(&app, 200, 20);
        let rendered = lines(&buffer);
        assert!(rendered[0].contains("| quit refused"), "{:?}", rendered[0]);
        assert_eq!(style_where(&buffer, "quit refused").fg, Some(RED));
        assert!(
            rendered.iter().any(|line| line.contains("3 live agents prevent exit")),
            "{rendered:?}"
        );
        assert!(
            rendered
                .iter()
                .any(|line| line.contains("Cerebro is supervising Xavier, Beast and Cyclops.")),
            "{rendered:?}"
        );
        assert!(
            rendered.iter().any(|line| line.contains("No agent was stopped. Any key returns.")),
            "{rendered:?}"
        );
        for pane in ["Fleet", "Work", "Session"] {
            assert!(
                !rendered.iter().any(|line| line.contains(pane)),
                "no {pane} pane behind the refusal: {rendered:?}"
            );
        }
    }

    #[test]
    fn one_live_agent_is_named_in_the_singular() {
        let mut app = supervising();
        app.refuse_quit(vec!["Cyclops".to_string()]);
        let rendered = lines(&render(&app, 200, 20));
        assert!(
            rendered.iter().any(|line| line.contains("1 live agent prevents exit")),
            "{rendered:?}"
        );
        assert!(
            rendered.iter().any(|line| line.contains("Cerebro is supervising Cyclops.")),
            "{rendered:?}"
        );
    }

    #[test]
    fn the_supervising_header_offers_the_lifecycle_keys() {
        let rendered = lines(&render(&supervising(), 200, 20));
        assert!(
            rendered[0].contains("s/f/k start·finish·kill"),
            "a supervising view offers its lifecycle keys: {:?}",
            rendered[0]
        );
    }

    /// The keys that change the fleet outlast the keys that move around it (Q7).
    #[test]
    fn the_lifecycle_keys_outlast_the_movement_hints() {
        let app = supervising();
        let used = supervision_title(&SupervisionMode::Supervising).width();
        let hints = fit_hints(&hint_clauses(&app), used, 100);
        assert!(hints.contains("s/f/k start·finish·kill"), "{hints:?}");
        assert!(hints.contains("g refresh"), "{hints:?}");
        assert!(hints.contains("q/Esc/Ctrl-C quit"), "{hints:?}");
        assert!(!hints.contains("Tab/F1-F3"), "the pane hint gave way: {hints:?}");
    }

    /// The read-only screen is exactly what it was: this is what proves the increment stayed put.
    #[test]
    fn a_read_only_header_offers_no_lifecycle_key() {
        let rendered = lines(&render(&populated(), 200, 20));
        assert!(!rendered[0].contains("s/f/k"), "{:?}", rendered[0]);
        assert!(!rendered[0].contains("finish"), "{:?}", rendered[0]);
    }

    #[test]
    fn the_resize_hint_rides_beside_h_health_at_the_optional_rank() {
        let rendered = lines(&render(&populated(), 160, 20));
        let health = rendered[0].find("h health").expect("the health clause");
        let size = rendered[0].find("⇧←→ size").expect("the resize clause");
        assert!(health < size, "beside it, and after it: {:?}", rendered[0]);
    }

    /// The screen every consumer sees today keeps every hint it had before this bead.
    ///
    /// This is the assertion the navigator asked for by name: ownership must not cost the default
    /// hundred-column screen its pane and scroll hints, because that is the only place either is
    /// discoverable.
    #[test]
    fn the_ordinary_screen_keeps_every_hint_at_a_hundred_columns() {
        let app = populated(); // App::new(): the frame before the lease is asked for
        let rendered = lines(&render(&app, 100, 20));
        assert!(rendered[0].starts_with("Cerebro — starting |"), "{:?}", rendered[0]);
        for hint in ["Tab/F1-F3 pane", "↑/↓/PgUp/PgDn move", "g refresh", "q/Esc/Ctrl-C quit"] {
            assert!(rendered[0].contains(hint), "the default screen keeps {hint}: {:?}", rendered[0]);
        }

        // A supervising sibling at the same width. It does NOT keep every hint - the lifecycle
        // keys cost more than the shorter title saves, and `the_lifecycle_keys_outlast_the_movement_hints`
        // is where that trade is asserted. What matters here is that the two keys a navigator
        // cannot guess from the screen survive it.
        let supervising = lines(&render(&supervising(), 100, 20));
        assert!(supervising[0].contains("s/f/k start·finish·kill"), "{:?}", supervising[0]);
        assert!(supervising[0].contains("g refresh"), "{:?}", supervising[0]);
        assert!(supervising[0].contains("q/Esc/Ctrl-C quit"), "{:?}", supervising[0]);
        // And the shortening actually happened on a REAL width: this is the one rendered
        // assertion that a hint is absent, so it is what proves `header_line` measures the drawn
        // title rather than passing a `used` of its own invention (cb-51u). The pure `fit_hints`
        // cases cannot see that: they compute `used` themselves.
        assert!(
            !supervising[0].contains("Tab/F1-F3"),
            "the fitter is applied against the drawn title's width: {:?}",
            supervising[0]
        );
    }

    /// When there IS something to say, the hints give way before the state does.
    ///
    /// A contested lease makes the title long enough to push `q/Esc/Ctrl-C quit` off a
    /// hundred-column screen. A hint the terminal has cut in half is worse than a shorter hint
    /// that fits, so the scroll and pane hints go first and the two keys a navigator cannot guess
    /// from the screen stay.
    /// cb-lmk: the pane walk and the way out of a session are one clause, so a narrowing window
    /// never shows `Tab` without `F1-F3`, or the other way round.
    #[test]
    fn the_pane_clause_is_one_piece_or_nothing() {
        let app = supervising();
        let used = supervision_title(&SupervisionMode::Supervising).width();
        let narrow = fit_hints(&hint_clauses(&app), used, 60);
        assert!(!narrow.contains("Tab"), "{narrow:?}");
        assert!(!narrow.contains("F1-F3"), "{narrow:?}");
        let wide = fit_hints(&hint_clauses(&app), used, 200);
        assert!(wide.contains("Tab/F1-F3 pane"), "{wide:?}");
    }

    #[test]
    fn a_long_ownership_title_shortens_the_hints_rather_than_losing_them() {
        let owned = SupervisionMode::ReadOnly(ReadOnlyReason::OwnedBy);
        let mut app = populated();
        app.set_supervision(owned.clone());
        let used = supervision_title(&owned).width();
        assert!(
            supervision_title(&owned).contains("another window is driving this fleet"),
            "the title this test is about"
        );

        let narrow = fit_hints(&hint_clauses(&app), used, 100);
        assert!(narrow.contains("g refresh"), "the refresh key survives: {narrow:?}");
        assert!(narrow.contains("q/Esc/Ctrl-C quit"), "the quit key survives: {narrow:?}");
        assert!(!narrow.contains("Tab/F1-F3"), "the pane hint gave way: {narrow:?}");

        // With room for everything, everything is shown.
        let wide = fit_hints(&hint_clauses(&app), used, 160);
        assert!(wide.contains("Tab/F1-F3 pane"), "{wide:?}");
        assert!(wide.contains("↑/↓/PgUp/PgDn move"), "{wide:?}");

        // A supervising sibling at two widths: the lifecycle keys survive both, and the movement
        // hints are what give way when they must.
        let supervising = supervising();
        let used = supervision_title(&SupervisionMode::Supervising).width();
        let narrow = fit_hints(&hint_clauses(&supervising), used, 60);
        assert!(narrow.contains("s/f/k start·finish·kill"), "{narrow:?}");
        assert!(!narrow.contains("Tab/F1-F3"), "{narrow:?}");
        let wide = fit_hints(&hint_clauses(&supervising), used, 200);
        assert!(wide.contains("Tab/F1-F3 pane"), "{wide:?}");
        assert!(wide.contains("s/f/k start·finish·kill"), "{wide:?}");
    }

    #[test]
    fn elapsed_matches_the_emacs_vocabulary() {
        let base = at(0);
        assert_eq!(elapsed(None, base), "");
        assert_eq!(elapsed(Some(base), base), "0m");
        assert_eq!(elapsed(Some(base - chrono::Duration::minutes(12)), base), "12m");
        assert_eq!(elapsed(Some(base - chrono::Duration::minutes(63)), base), "1h03");
        assert_eq!(elapsed(Some(base - chrono::Duration::hours(49)), base), "2d");
    }

    #[test]
    fn an_unknown_state_word_is_shown_verbatim_and_truncated() {
        let mut app = App::new();
        app.finish_refresh(
            Ok(vec![
                row("Beast", "planner", RowState::Unknown("perplexed".into())),
                row("Storm", "producer", RowState::Unknown("absolutely-baffled".into())),
            ]),
            at(86_400),
        );
        let buffer = render(&app, 99, 40);
        let rendered = lines(&buffer);
        assert!(line_with(&rendered, "Beast").contains("perplexed"));
        assert!(
            line_with(&rendered, "Storm").contains("absolutel…"),
            "a word longer than the column is cut with an ellipsis: {:?}",
            line_with(&rendered, "Storm")
        );
        // Gold, never the blue of `idle': a state this view does not understand is not "free".
        assert_eq!(style_of(&buffer, "●").fg, Some(GOLD));
    }

    // --- the two widgets, independently ------------------------------------------------------------

    #[test]
    fn fleet_and_work_render_as_separate_stacked_widgets() {
        let app = populated();
        let buffer = render(&app, 99, 60);
        let rendered = lines(&buffer);

        // Fleet is focused by default: a thick, bright-blue one-cell border and a bold blue title.
        let fleet_top = line_with(&rendered, "Fleet 5");
        assert!(fleet_top.starts_with('┏'), "the focused pane's border is thick: {fleet_top:?}");
        assert_eq!(style_where(&buffer, "┏").fg, Some(BLUE));
        assert_eq!(style_where(&buffer, "Fleet 5").fg, Some(BLUE));
        assert!(style_where(&buffer, "Fleet 5").add_modifier.contains(Modifier::BOLD));

        // Work is not focused: the ordinary thin, dim border and an undecorated dim title.
        let work_top = rendered
            .iter()
            .find(|line| line.starts_with(['┌', '┏']) && line.contains("Work"))
            .expect("Work's own top border");
        assert!(work_top.starts_with('┌'), "the unfocused pane's border stays thin: {work_top:?}");
        assert!(style_where(&buffer, "┌").add_modifier.contains(Modifier::DIM));
        assert!(
            !style_where(&buffer, "┌").add_modifier.contains(Modifier::BOLD),
            "the unfocused title is not bold"
        );

        // Each widget's own body content is unchanged.
        assert!(line_with(&rendered, "● Xavier").contains("● Xavier"));
        assert!(index_of(&rendered, "Work") > index_of(&rendered, "Fleet 5"), "Work sits below Fleet");

        // And the Session pane is a third widget of the same kind, below Work, with a plain
        // unfocused title of its own.
        assert_eq!(top_corners(&buffer).len(), 3, "{rendered:?}");
        assert!(
            index_of(&rendered, "Sessions are hosted by") > index_of(&rendered, "Work"),
            "Session sits below Work: {rendered:?}"
        );

        // Focusing it gives it the thick blue border and bold title, and takes them off Fleet.
        let mut focused = populated();
        focused.focus = PaneFocus::Session;
        let buffer = focused_buffer(&focused);
        // At the session pane's own origin, so this cannot accidentally read the fleet row of
        // the same name one line below.
        let (row, column) = top_corners(&buffer)[1];
        let title = buffer
            .cell((column + 1, row))
            .map(|c| Style::default().fg(c.fg).add_modifier(c.modifier))
            .expect("the session title's first cell");
        assert_eq!(title.fg, Some(BLUE), "the session title is focused");
        assert!(title.add_modifier.contains(Modifier::BOLD));
        assert!(
            !style_where(&buffer, "Fleet 5").add_modifier.contains(Modifier::BOLD),
            "and Fleet's is not"
        );
    }

    /// `render` at the wide split size, named for what the case beside it is asking about.
    fn focused_buffer(app: &App) -> Buffer {
        render(app, 120, 30)
    }

    /// Every top-left corner on the screen, as (row, column): one per bordered widget.
    fn top_corners(buffer: &Buffer) -> Vec<(u16, u16)> {
        let area = buffer.area;
        let mut found = Vec::new();
        for y in 0..area.height {
            for x in 0..area.width {
                if buffer
                    .cell((x, y))
                    .is_some_and(|c| matches!(c.symbol(), "┌" | "┏"))
                {
                    found.push((y, x));
                }
            }
        }
        found
    }

    /// The columns a top border row's corners sit in.
    fn corners_on_row(buffer: &Buffer, row: u16) -> Vec<u16> {
        (0..buffer.area.width)
            .filter(|&x| {
                buffer
                    .cell((x, row))
                    .is_some_and(|c| matches!(c.symbol(), "┌" | "┏" | "┐" | "┓"))
            })
            .collect()
    }

    /// At `SPLIT_COLUMNS` and wider the screen is a fixed left column of Fleet over Work, with
    /// the Session pane taking every remaining cell at the column's full height.
    /// The selected row is a band across the pane's whole inner width, and the row keeps its own
    /// state colour: a Line-level background sits beneath each span's own style.
    #[test]
    fn the_selected_row_is_highlighted_across_the_pane() {
        let app = populated();
        assert_eq!(app.selected.as_deref(), Some("Xavier"), "the first read selects row 0");
        let buffer = render(&app, 120, 30);
        let rendered = lines(&buffer);

        let selected_y = index_of(&rendered, "● Xavier") as u16;
        // Every cell of the pane's inner width, border to border.
        for x in 1..LEFT_COLUMN - 1 {
            assert_eq!(
                buffer.cell((x, selected_y)).map(|c| c.bg),
                Some(SELECTED_BG),
                "column {x} of the selected row is highlighted: {:?}",
                rendered[selected_y as usize]
            );
        }

        // No other fleet row is, and the row's own glyph colour survives the band.
        let other_y = index_of(&rendered, "? Cerebro") as u16;
        assert_eq!(buffer.cell((1, other_y)).map(|c| c.bg), Some(Color::Reset));
        assert_eq!(style_of(&buffer, "●").fg, Some(GREEN), "the glyph keeps its own colour");
    }

    /// The highlight lands on the line `app::fleet_body` names - the test that keeps the shape
    /// and the renderer from drifting apart.
    #[test]
    fn the_highlight_lands_on_the_line_the_body_names() {
        let rows = vec![
            row("Xavier", "planner", RowState::Idle),
            FleetRow {
                diagnostic: Some("bad json".into()),
                ..row("Beast", "planner", RowState::Invalid)
            },
            row("Storm", "producer", RowState::Idle),
        ];
        let mut app = App::new();
        app.finish_refresh(Ok(rows.clone()), at(86_400));
        app.selected = Some("Storm".into());

        let buffer = render(&app, 120, 30);
        let rendered = lines(&buffer);
        // The fleet pane's body starts one row below its top border.
        let body_top = top_corners(&buffer)[0].0 + 1;
        let expected = body_top
            + crate::app::body_line_of_row(&crate::app::fleet_body(&app.fleet.content), 2)
                .expect("the body names row 2") as u16;

        assert_eq!(
            buffer.cell((1, expected)).map(|c| c.bg),
            Some(SELECTED_BG),
            "the highlight is on the line the body names: {rendered:?}"
        );
        assert!(rendered[expected as usize].contains("Storm"), "{rendered:?}");
    }

    /// Every row `app::fleet_body` names is where this renderer actually draws it, fresh pane and
    /// stale pane alike. This is the case that keeps the one owner of the body's shape honest: the
    /// renderer maps that list, so a document of a different length or with a row elsewhere means
    /// the two have parted company.
    #[test]
    fn every_row_the_body_names_is_where_the_renderer_draws_it() {
        let rows = vec![
            row("Xavier", "planner", RowState::Idle),
            FleetRow {
                diagnostic: Some("bad json".into()),
                ..row("Beast", "planner", RowState::Invalid)
            },
            row("Storm", "producer", RowState::Idle),
        ];

        let mut fresh = App::new();
        fresh.finish_refresh(Ok(rows.clone()), at(0));
        let mut stale = App::new();
        stale.finish_refresh(Ok(rows.clone()), at(0));
        stale.finish_refresh(Err(failure()), at(5));

        for app in [&fresh, &stale] {
            let document = fleet_document(app, now(), 99, app.selected_index());
            let body = crate::app::fleet_body(&app.fleet.content);
            let flat: Vec<String> = document
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
                .collect();
            assert_eq!(document.len(), body.len(), "one line per body entry: {flat:?}");
            for (index, expected) in rows.iter().enumerate() {
                let line = crate::app::body_line_of_row(&body, index)
                    .expect("the body names every row of a table it drew");
                assert!(
                    flat[line].contains(&expected.name),
                    "row {index} ({}) is drawn on the line the body names: {flat:?}",
                    expected.name
                );
            }
        }
    }

    /// The Session pane's three shapes, verbatim.
    #[test]
    fn the_session_pane_says_why_there_is_no_session() {
        // Read-only wins over everything else, and names nobody.
        let app = populated();
        let rendered = lines(&render(&app, 120, 30));
        assert!(line_with(&rendered, "Sessions are hosted by")
            .contains("Sessions are hosted by the view that supervises this"));
        assert!(line_with(&rendered, "checkout. This one").contains("checkout. This one does not."));
        assert!(!rendered.join("\n").contains("Press s to start"), "no key that does not exist");

        // Supervising, with an agent selected: its name is the title, and the body offers `s`.
        let app = supervising();
        let buffer = render(&app, 120, 30);
        let rendered = lines(&buffer);
        let session_top = &rendered[top_corners(&buffer)[1].0 as usize];
        assert!(
            session_top.contains("┌Xavier"),
            "the pane is titled with the selected agent's name: {session_top:?}"
        );
        assert!(line_with(&rendered, "No live session.").contains("No live session."));
        assert!(line_with(&rendered, "Press s to start").contains("Press s to start Xavier."));
        assert!(line_with(&rendered, "The last completed pass")
            .contains("The last completed pass is not available."));

        // Supervising with nothing selected - a fleet that is loading, empty or unavailable.
        let mut app = App::with_supervision(SupervisionMode::Supervising);
        app.finish_refresh(Ok(vec![]), at(86_400));
        let buffer = render(&app, 120, 30);
        let rendered = lines(&buffer);
        assert!(line_with(&rendered, "No agent selected.").contains("No agent selected."));
        let session_top = &rendered[top_corners(&buffer)[1].0 as usize];
        assert!(
            session_top.contains("┌Session"),
            "with nothing selected the pane is titled Session: {session_top:?}"
        );
    }

    /// A notice takes the place of the refresh/stale span, in gold, and the hints still follow.
    #[test]
    fn a_notice_replaces_the_refresh_span_and_is_gold() {
        let mut app = populated();
        app.notice = Some("Storm is no longer on the roster. Selected Cyclops.".into());
        assert!(app.begin_refresh(Instant::now()));

        let buffer = render(&app, 160, 30);
        let rendered = lines(&buffer);
        assert!(rendered[0].contains("Storm is no longer on the roster."), "{:?}", rendered[0]);
        assert!(!rendered[0].contains("refreshing..."), "the notice wins: {:?}", rendered[0]);
        assert!(rendered[0].contains("q/Esc/Ctrl-C quit"), "the hints still follow");
        assert_eq!(style_where(&buffer, "Storm is no longer").fg, Some(GOLD));
    }

    /// A failed release is a fault rather than news, and the navigator chose red for it
    /// (cb-kcs.5.2, cb-10d.4).
    #[test]
    fn an_urgent_notice_is_red_and_an_ordinary_one_is_gold() {
        let mut app = populated();
        app.set_error_notice("Could not remove Rogue's copy for cb-4xz: exit status 2".into());
        let buffer = render(&app, 160, 30);
        assert!(lines(&buffer)[0].contains("Could not remove Rogue's copy for cb-4xz: exit status 2"));
        assert_eq!(style_where(&buffer, "Could not remove").fg, Some(RED));

        app.set_notice("Cerebro was asked to rank 2 unranked beads.".into());
        let buffer = render(&app, 160, 30);
        assert_eq!(style_where(&buffer, "Cerebro was asked").fg, Some(GOLD));
    }

    /// The third tone: a board write still running is dim rather than gold or red, so the line
    /// reads as provisional (cb-21g, approved round two).
    #[test]
    fn a_write_still_running_is_dim() {
        let mut app = populated();
        app.set_pending_notice("cb-x: P2 \u{2192} P0\u{2026}".into());
        let buffer = render(&app, 160, 30);
        assert!(lines(&buffer)[0].contains("cb-x: P2 \u{2192} P0\u{2026}"));
        let style = style_where(&buffer, "cb-x: P2");
        assert_ne!(style.fg, Some(GOLD), "not news");
        assert_ne!(style.fg, Some(RED), "and not a fault");
        assert!(
            style.add_modifier.contains(Modifier::DIM),
            "the write is still running: {style:?}"
        );
    }

    #[test]
    fn a_clamp_never_takes_a_pane_below_its_floor() {
        // The left column keeps `MIN_PANE_COLUMNS` for itself and leaves as many for Session.
        assert_eq!(clamp_left_column(1, 100), MIN_PANE_COLUMNS);
        assert_eq!(clamp_left_column(99, 100), 100 - MIN_PANE_COLUMNS);
        // A screen at the floor: the ceiling arithmetic falls below the floor, and `clamp`
        // panics when `min > max`. It must answer the floor rather than die.
        assert_eq!(clamp_left_column(40, 40), MIN_PANE_COLUMNS);
        assert_eq!(clamp_left_column(1, 0), MIN_PANE_COLUMNS);

        assert_eq!(clamp_split_fleet(1, 20), MIN_PANE_ROWS);
        assert_eq!(clamp_split_fleet(19, 20), 20 - MIN_PANE_ROWS);
        assert_eq!(clamp_split_fleet(5, 4), MIN_PANE_ROWS);

        // Stacked Fleet leaves room for BOTH Work and Session.
        assert_eq!(clamp_stacked_fleet(1, 30), MIN_PANE_ROWS);
        assert_eq!(clamp_stacked_fleet(29, 30), 30 - 2 * MIN_PANE_ROWS);
        assert_eq!(clamp_stacked_fleet(9, 6), MIN_PANE_ROWS);

        // Stacked Work leaves room for Session, given Fleet's height.
        assert_eq!(clamp_stacked_work(1, 30, 5), MIN_PANE_ROWS);
        assert_eq!(clamp_stacked_work(99, 30, 5), 30 - 5 - MIN_PANE_ROWS);
        assert_eq!(clamp_stacked_work(9, 10, 8), MIN_PANE_ROWS);
    }

    #[test]
    fn default_pane_sizes_reproduce_the_fixed_split() {
        // `PaneSizes::default()` must be exactly today's layout, split and stacked. The corners
        // asserted here are the ones the two existing layout cases already assert; what this adds
        // is that they still hold once `split` reads the sizes.
        let app = supervising();
        assert!(app.panes.is_default());

        let wide = render(&app, 120, 30);
        let fleet_row = top_corners(&wide)[0].0;
        assert_eq!(corners_on_row(&wide, fleet_row), vec![0, LEFT_COLUMN - 1, LEFT_COLUMN, 119]);

        let narrow = render(&app, 99, 30);
        for (row, column) in top_corners(&narrow) {
            assert_eq!(column, 0);
            assert_eq!(corners_on_row(&narrow, row), vec![0, 98]);
        }
    }

    #[test]
    fn an_overridden_left_column_moves_the_session_pane() {
        let mut app = supervising();
        app.panes.left_column = Some(56);
        let buffer = render(&app, 120, 30);
        let fleet_row = top_corners(&buffer)[0].0;
        assert_eq!(corners_on_row(&buffer, fleet_row), vec![0, 55, 56, 119]);
    }

    #[test]
    fn an_overridden_fleet_height_beats_the_natural_cap() {
        let mut app = App::new();
        app.finish_refresh(
            Ok(vec![
                row("A", "producer", RowState::Dead),
                row("B", "producer", RowState::Dead),
            ]),
            at(0),
        );
        app.panes.split_fleet_rows = Some(16);
        let buffer = render(&app, 100, 30);
        let corners = top_corners(&buffer);
        // Fleet opens on row 1 (below the header) and is sixteen outer rows, so Work's own top
        // border is at 1 + 16 - past the natural cap a two-row roster would have taken.
        assert_eq!(corners[0].0, 1);
        let work = corners.iter().filter(|(row, col)| *col == 0 && *row > 1).map(|c| c.0).min();
        assert_eq!(work, Some(1 + 16));
    }

    #[test]
    fn a_stored_size_too_big_for_the_screen_is_clamped_and_not_lost() {
        let mut app = supervising();
        app.panes.left_column = Some(90);
        // Too wide for a hundred-cell screen: Session keeps its floor.
        let narrow = render(&app, 100, 30);
        let narrow_row = top_corners(&narrow)[0].0;
        assert_eq!(
            corners_on_row(&narrow, narrow_row),
            vec![0, 100 - MIN_PANE_COLUMNS - 1, 100 - MIN_PANE_COLUMNS, 99]
        );
        // The same `App`, on a screen wide enough: the stored ninety is back, so nothing
        // overwrote it while the terminal was small.
        let wide = render(&app, 140, 30);
        let wide_row = top_corners(&wide)[0].0;
        assert_eq!(corners_on_row(&wide, wide_row), vec![0, 89, 90, 139]);
    }

    #[test]
    fn a_grown_fleet_takes_rows_from_work_and_leaves_session_alone() {
        // The clamp ORDER is what this pins: Work is clamped against Fleet's already-clamped
        // height, so the rows a grown Fleet takes come out of Work while Session keeps every row
        // it had. Work is given the whole column here so that its own ceiling is what binds -
        // below that ceiling Work is at its content height and it is Session, the remainder, that
        // gives way, which is the layout's existing rule and not something this bead changes.
        let mut app = supervising();
        app.panes.stacked_work_rows = Some(99);
        let before = top_corners(&render(&app, 99, 30));
        let session_height = 30 - before[2].0;
        let fleet_rows = before[1].0 - before[0].0;

        app.panes.stacked_fleet_rows = Some(fleet_rows + 4);
        let after = top_corners(&render(&app, 99, 30));
        assert_eq!(after[1].0, before[1].0 + 4, "the Fleet/Work divider moved down four rows");
        assert_eq!(
            after[2].0 - after[1].0,
            before[2].0 - before[1].0 - 4,
            "and Work lost exactly those four"
        );
        assert_eq!(30 - after[2].0, session_height, "Session kept every row it had");
    }

    #[test]
    fn layout_facts_report_the_rects_the_frame_was_drawn_from() {
        let app = supervising();

        let area = Rect::new(0, 0, 120, 30);
        let facts = layout_facts(&app, now(), area);
        assert!(facts.usable);
        assert!(facts.split);
        assert_eq!(facts.width, 120);
        assert_eq!(facts.available, 29);
        assert_eq!(facts.left_column, LEFT_COLUMN);
        // Taken from the same `split` the frame is drawn from, not from a second rule.
        let fleet_lines = fleet_document(&app, now(), fleet_width(area), app.selected_index());
        let (_, fleet, work, _) =
            split(area, fleet_lines.len(), work_content_lines(&app, now(), area), app.panes);
        assert_eq!(facts.fleet_rows, fleet.height);
        assert_eq!(facts.work_rows, work.height);

        let stacked = layout_facts(&app, now(), Rect::new(0, 0, 99, 30));
        assert!(stacked.usable);
        assert!(!stacked.split);
        assert_eq!(stacked.left_column, 99);

        assert_eq!(layout_facts(&app, now(), Rect::new(0, 0, 30, 10)), LayoutFacts::default());
    }

    #[test]
    fn layout_facts_carry_the_rects_the_frame_was_drawn_from() {
        let app = supervising();

        let area = Rect::new(0, 0, 120, 30);
        let facts = layout_facts(&app, now(), area);
        assert_eq!(facts.fleet.x, 0);
        assert_eq!(facts.session.x, facts.left_column);
        assert_eq!(facts.fleet.height, facts.fleet_rows);
        assert_eq!(facts.work.y, facts.fleet.y + facts.fleet.height);
        assert_eq!(facts.work.height, facts.work_rows);
        // The session pane takes the column height beside the two, in the split layout.
        assert_eq!(facts.session.y, facts.fleet.y);
        assert_eq!(facts.session.height, facts.fleet.height + facts.work.height);

        let stacked = layout_facts(&app, now(), Rect::new(0, 0, 99, 30));
        for rect in [stacked.fleet, stacked.work, stacked.session] {
            assert_eq!(rect.x, 0);
            assert_eq!(rect.width, 99, "every pane is full width while stacked");
        }
        assert_eq!(stacked.work.y, stacked.fleet.y + stacked.fleet.height);
        assert_eq!(stacked.session.y, stacked.work.y + stacked.work.height);

        let tiny = layout_facts(&app, now(), Rect::new(0, 0, 30, 10));
        assert!(!tiny.usable);
        assert_eq!(tiny.fleet, Rect::default());
        assert_eq!(tiny.work, Rect::default());
        assert_eq!(tiny.session, Rect::default());
    }

    #[test]
    fn a_press_on_the_vertical_divider_is_a_divider_and_not_a_pane() {
        let app = supervising();
        let facts = layout_facts(&app, now(), Rect::new(0, 0, 120, 30));
        assert_eq!(
            mouse_target(LEFT_COLUMN - 1, 5, facts),
            MouseTarget::Divider(Divider::LeftColumn, 0)
        );
        assert_eq!(
            mouse_target(LEFT_COLUMN, 5, facts),
            MouseTarget::Divider(Divider::LeftColumn, 1)
        );
    }

    #[test]
    fn a_press_inside_a_pane_names_that_pane() {
        let app = supervising();
        let facts = layout_facts(&app, now(), Rect::new(0, 0, 120, 30));
        assert_eq!(mouse_target(5, facts.fleet.y + 1, facts), MouseTarget::Pane(PaneFocus::Fleet));
        assert_eq!(mouse_target(5, facts.work.y + 1, facts), MouseTarget::Pane(PaneFocus::Work));
        assert_eq!(
            mouse_target(LEFT_COLUMN + 5, facts.session.y + 1, facts),
            MouseTarget::Pane(PaneFocus::Session)
        );
    }

    #[test]
    fn the_crossing_cell_belongs_to_the_vertical_divider() {
        let app = supervising();
        let facts = layout_facts(&app, now(), Rect::new(0, 0, 120, 30));
        let crossing_row = facts.fleet.y + facts.fleet.height - 1;
        assert_eq!(
            mouse_target(LEFT_COLUMN - 1, crossing_row, facts),
            MouseTarget::Divider(Divider::LeftColumn, 0),
            "the divider that spans the whole height wins the corner"
        );
        // One cell left of the crossing is the horizontal divider proper.
        assert_eq!(
            mouse_target(LEFT_COLUMN - 3, crossing_row, facts),
            MouseTarget::Divider(Divider::SplitFleet, 0)
        );
        assert_eq!(
            mouse_target(LEFT_COLUMN - 3, facts.work.y, facts),
            MouseTarget::Divider(Divider::SplitFleet, 1)
        );
    }

    #[test]
    fn the_stacked_layout_has_two_horizontal_dividers_and_no_vertical_one() {
        let app = supervising();
        let facts = layout_facts(&app, now(), Rect::new(0, 0, 99, 30));
        assert!(!facts.split);
        assert_eq!(
            mouse_target(5, facts.fleet.y + facts.fleet.height - 1, facts),
            MouseTarget::Divider(Divider::StackedFleet, 0)
        );
        assert_eq!(mouse_target(5, facts.work.y, facts), MouseTarget::Divider(Divider::StackedFleet, 1));
        assert_eq!(
            mouse_target(5, facts.work.y + facts.work.height - 1, facts),
            MouseTarget::Divider(Divider::StackedWork, 0)
        );
        assert_eq!(
            mouse_target(5, facts.session.y, facts),
            MouseTarget::Divider(Divider::StackedWork, 1)
        );
        // No vertical divider exists here: that column is inside a pane.
        assert_eq!(
            mouse_target(LEFT_COLUMN, facts.fleet.y + 1, facts),
            MouseTarget::Pane(PaneFocus::Fleet)
        );
    }

    #[test]
    fn the_header_row_is_nothing() {
        let app = supervising();
        for width in [120, 99] {
            let facts = layout_facts(&app, now(), Rect::new(0, 0, width, 30));
            assert_eq!(mouse_target(5, 0, facts), MouseTarget::Nothing, "at {width} cells");
        }
    }

    #[test]
    fn every_position_is_nothing_while_the_frame_is_too_small() {
        let app = supervising();
        let facts = layout_facts(&app, now(), Rect::new(0, 0, 30, 10));
        for (column, row) in [(0, 0), (5, 5), (29, 9)] {
            assert_eq!(mouse_target(column, row, facts), MouseTarget::Nothing);
        }
    }

    /// Render APP at 120x30 and tell it what that frame came to, then hand it the click.
    ///
    /// A hand-built `LayoutFacts` here would prove the arithmetic against itself rather than
    /// against the screen, which is the reader-contract discipline `emacs/cerebro.el`'s own
    /// section states and which cb-os4 paid for.
    fn seeded(app: &mut App) -> Rect {
        let area = Rect::new(0, 0, 120, 30);
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        terminal.draw(|frame| draw(frame, app, now())).unwrap();
        app.note_layout(layout_facts(app, now(), area));
        app.note_metrics(metrics(app, now(), area));
        area
    }

    fn click(app: &mut App, column: u16, row: u16) {
        let event = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        let m = metrics(app, now(), Rect::new(0, 0, 120, 30));
        app.on_mouse(event, m, None, now());
    }

    #[test]
    fn a_click_on_a_fleet_row_selects_that_agent_and_focuses_fleet() {
        let mut app = supervising();
        app.set_focus(PaneFocus::Session);
        seeded(&mut app);
        let facts = layout_facts(&app, now(), Rect::new(0, 0, 120, 30));
        // Inner row 0 is the column heading; inner row 1 is the first agent.
        let names: Vec<String> =
            app.fleet.content.value().unwrap().iter().map(|r| r.name.clone()).collect();
        click(&mut app, 5, facts.fleet.y + 1 + 3);
        assert_eq!(app.focus, PaneFocus::Fleet);
        assert_eq!(app.selected.as_deref(), Some(names[2].as_str()));
    }

    #[test]
    fn a_click_on_the_fleet_heading_focuses_and_selects_nothing() {
        let mut app = supervising();
        app.set_focus(PaneFocus::Session);
        seeded(&mut app);
        let facts = layout_facts(&app, now(), Rect::new(0, 0, 120, 30));
        let before = app.selected.clone();
        click(&mut app, 5, facts.fleet.y + 1);
        assert_eq!(app.focus, PaneFocus::Fleet);
        assert_eq!(app.selected, before);
    }

    #[test]
    fn a_click_on_a_selectable_work_row_moves_the_cursor_there() {
        let mut app = both_populated();
        app.set_supervision(SupervisionMode::Supervising);
        app.set_focus(PaneFocus::Fleet);
        seeded(&mut app);
        let facts = layout_facts(&app, now(), Rect::new(0, 0, 120, 30));
        let body = app::work_body(&app, now());
        let scroll = app.work.scroll;
        let (line, expected) = body
            .iter()
            .enumerate()
            .skip(scroll)
            .find_map(|(index, l)| l.cursor().map(|c| (index, c)))
            .expect("the Work pane has a selectable row");
        click(&mut app, 5, facts.work.y + 1 + (line - scroll) as u16);
        assert_eq!(app.focus, PaneFocus::Work);
        assert_eq!(app.work_cursor, Some(expected));
    }

    #[test]
    fn a_click_on_a_work_section_header_focuses_and_moves_no_cursor() {
        let mut app = both_populated();
        app.set_supervision(SupervisionMode::Supervising);
        app.set_focus(PaneFocus::Fleet);
        seeded(&mut app);
        let facts = layout_facts(&app, now(), Rect::new(0, 0, 120, 30));
        let body = app::work_body(&app, now());
        let scroll = app.work.scroll;
        let line = body
            .iter()
            .enumerate()
            .skip(scroll)
            .find_map(|(index, l)| l.cursor().is_none().then_some(index))
            .expect("the Work pane has an unselectable row");
        let before = app.work_cursor.clone();
        click(&mut app, 5, facts.work.y + 1 + (line - scroll) as u16);
        assert_eq!(app.focus, PaneFocus::Work);
        assert_eq!(app.work_cursor, before);
    }

    #[test]
    fn a_click_on_the_session_pane_focuses_it_even_when_it_is_empty() {
        let mut app = supervising();
        seeded(&mut app);
        let facts = layout_facts(&app, now(), Rect::new(0, 0, 120, 30));
        click(&mut app, facts.session.x + 5, facts.session.y + 2);
        assert_eq!(
            app.focus,
            PaneFocus::Session,
            "a click on a pane is Tab-shaped, not Enter-shaped: it never refuses"
        );
    }

    #[test]
    fn a_click_arriving_at_fleet_drops_a_pinned_bead() {
        let mut app = both_populated();
        app.set_supervision(SupervisionMode::Supervising);
        app.set_focus(PaneFocus::Work);
        app.pin = Some(app::SessionPin::Health);
        seeded(&mut app);
        let facts = layout_facts(&app, now(), Rect::new(0, 0, 120, 30));
        click(&mut app, 5, facts.fleet.y + 2);
        assert_eq!(app.focus, PaneFocus::Fleet);
        assert!(app.pin.is_none(), "arriving at Fleet drops the pin, whichever way it arrived");
    }

    #[test]
    fn a_click_on_the_range_cue_row_selects_nothing() {
        let mut app = both_populated();
        app.set_supervision(SupervisionMode::Supervising);
        app.set_focus(PaneFocus::Session);
        // A short Fleet pane, so the table is clipped and the pane has a range cue.
        app.panes.split_fleet_rows = Some(5);
        seeded(&mut app);
        let area = Rect::new(0, 0, 120, 30);
        let facts = layout_facts(&app, now(), area);
        let m = metrics(&app, now(), area);
        assert!(
            m.fleet.content_lines > m.fleet.viewport_lines,
            "this fixture's Fleet pane is clipped, so it has a cue row"
        );
        let before = app.selected.clone();
        // The cue takes the pane's LAST inner row, which is one past `viewport_lines`.
        click(&mut app, 5, facts.fleet.y + 1 + m.fleet.viewport_lines as u16);
        assert_eq!(app.focus, PaneFocus::Fleet);
        assert_eq!(app.selected, before, "the cue row is not a document line");
    }

    #[test]
    fn a_click_reads_the_same_scroll_the_frame_was_drawn_from() {
        let mut app = both_populated();
        app.set_supervision(SupervisionMode::Supervising);
        // A short Fleet pane, so the table is clipped and the pane has a range cue.
        app.panes.split_fleet_rows = Some(5);
        seeded(&mut app);
        let area = Rect::new(0, 0, 120, 30);
        let m = metrics(&app, now(), area);
        assert!(m.fleet.content_lines > m.fleet.viewport_lines);
        // A stored offset past its clamp: the renderer draws from the clamped one, and so must a
        // click, or it lands a row or more away from what the navigator saw.
        app.fleet.scroll = 9_000;
        let facts = layout_facts(&app, now(), area);
        let clamped = m.fleet.content_lines - m.fleet.viewport_lines;
        let body = app::fleet_body(&app.fleet.content);
        let names: Vec<String> =
            app.fleet.content.value().unwrap().iter().map(|r| r.name.clone()).collect();
        let expected = match body[clamped] {
            app::FleetBodyLine::Row(index) => names[index].clone(),
            ref other => panic!("this fixture's first drawn line is a row, not {other:?}"),
        };
        click(&mut app, 5, facts.fleet.y + 1);
        assert_eq!(app.selected.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn a_wide_screen_splits_into_a_left_column_and_a_session_pane() {
        let app = supervising();
        let buffer = render(&app, 120, 30);

        let corners = top_corners(&buffer);
        assert_eq!(corners.len(), 3, "three bordered widgets: {:?}", lines(&buffer));

        // Fleet and Session open on the same row; Fleet ends at the left column's last cell and
        // Session runs from the next one to the right edge.
        let (fleet_row, fleet_col) = corners[0];
        assert_eq!(fleet_col, 0);
        assert_eq!(corners[1], (fleet_row, LEFT_COLUMN), "Session opens beside Fleet");
        assert_eq!(corners_on_row(&buffer, fleet_row), vec![0, LEFT_COLUMN - 1, LEFT_COLUMN, 119]);

        // Work sits below Fleet, in the same left column and no wider.
        let (work_row, work_col) = corners[2];
        assert!(work_row > fleet_row);
        assert_eq!(work_col, 0);
        assert_eq!(corners_on_row(&buffer, work_row), vec![0, LEFT_COLUMN - 1]);

        // The Session pane spans the whole column height beside them: its own bottom border is
        // the screen's last row.
        let last = buffer.area.height - 1;
        assert_eq!(
            buffer.cell((LEFT_COLUMN, last)).map(|c| c.symbol()),
            Some("└"),
            "the session pane reaches the bottom: {:?}",
            lines(&buffer)[last as usize]
        );
    }

    #[test]
    fn a_screen_below_the_split_width_stacks_all_three_panes() {
        let app = supervising();
        let buffer = render(&app, 99, 30);
        let rendered = lines(&buffer);

        let corners = top_corners(&buffer);
        assert_eq!(corners.len(), 3, "three stacked widgets: {rendered:?}");
        for (row, column) in &corners {
            assert_eq!(*column, 0, "every stacked pane starts at the left edge");
            assert_eq!(corners_on_row(&buffer, *row), vec![0, 98], "and is full width");
        }
        assert!(corners[0].0 < corners[1].0 && corners[1].0 < corners[2].0);
        assert!(
            index_of(&rendered, "Fleet") < index_of(&rendered, "Work")
                && index_of(&rendered, "Work") < index_of(&rendered, "No live session."),
            "Fleet, Work, Session, in that order: {rendered:?}"
        );
    }

    #[test]
    fn fleet_natural_height_is_capped_at_half_the_screen() {
        let mut app = App::new();
        app.finish_refresh(
            Ok((0..30)
                .map(|i| row(&format!("A{i:02}"), "producer", RowState::Dead))
                .collect()),
            at(0),
        );
        // available = 30 - 1 = 29; half = 14 (floor); cap = max(3, 14) = 14. Fleet's body (a
        // heading plus 30 rows = 31 lines) is far past that, so Fleet is capped rather than
        // given its natural height.
        let rendered = lines(&render(&app, 100, 30));
        let work_top = rendered
            .iter()
            .position(|line| line.starts_with(['┌', '┏']) && line.contains("Work"))
            .expect("Work's own top border");
        assert_eq!(work_top, 1 + 14, "Fleet is capped at half the available height: {rendered:?}");
    }

    #[test]
    fn forty_by_twelve_gives_all_three_widgets_a_body() {
        let app = both_populated();
        let rendered = lines(&render(&app, 40, 12));

        // Below `SPLIT_COLUMNS` all three stack, and each keeps one inner row at the floor.
        let tops: Vec<usize> = (0..rendered.len())
            .filter(|&y| rendered[y].starts_with(['┌', '┏']))
            .collect();
        assert_eq!(tops.len(), 3, "three widgets at the floor: {rendered:?}");

        let m = metrics(&app, now(), Rect::new(0, 0, 40, 12));
        assert!(m.fleet.viewport_lines >= 1, "Fleet keeps at least one visible body row");
        assert!(m.work.viewport_lines >= 1, "Work keeps at least one visible body row");
        assert!(m.session.viewport_lines >= 1, "and so does Session");
    }

    #[test]
    fn each_clipped_widget_shows_its_visible_row_range() {
        let mut app = App::new();
        app.finish_refresh(
            Ok((0..30)
                .map(|i| row(&format!("A{i:02}"), "producer", RowState::Dead))
                .collect()),
            at(0),
        );
        // At 100x30: available = 29, cap = 14, Fleet's outer height is 14 (its 31-line body is
        // capped), so its inner height is 12 and its visible body is 11 once the cue row is
        // reserved. Total content is 31: a heading plus 30 rows.
        app.fleet.scroll = 0;
        let rendered = lines(&render(&app, 100, 30));
        assert!(line_with(&rendered, "Rows").contains("Rows 1–11 of 31"), "{rendered:?}");

        app.fleet.scroll = 10;
        let rendered = lines(&render(&app, 100, 30));
        assert!(line_with(&rendered, "Rows").contains("Rows 11–21 of 31"), "{rendered:?}");

        app.fleet.scroll = 20;
        let rendered = lines(&render(&app, 100, 30));
        assert!(line_with(&rendered, "Rows").contains("Rows 21–31 of 31"), "{rendered:?}");

        // Work's own cue is independent, and derived the same way from its own geometry.
        let app = work_app(WorkBuckets {
            unplanned: (1..=31)
                .map(|n| bead(&format!("cb-{n:03}"), Some(1), &format!("item {n}")))
                .collect(),
            ..WorkBuckets::default()
        });
        let rendered = body(&render(&app, 100, 20));
        let cue = rendered
            .iter()
            .find(|line| line.contains("Rows ") && line.contains(" of "))
            .expect("Work's own range cue");
        assert!(cue.starts_with("Rows 1–"), "{cue:?}");

        // The Session pane gets the same cue from the same helper, at no extra cost.
        let mut app = App::with_supervision(SupervisionMode::Supervising);
        app.finish_refresh(Ok(vec![row("Storm", "producer", RowState::Idle)]), at(0));
        let rendered = body(&render(&app, 99, 14));
        assert!(
            rendered.iter().any(|line| line.contains("Rows 1–2 of 4")),
            "the session body carries its own range cue: {rendered:?}"
        );

        // A retained pass is a document like any other, and gets the same cue from the same rule.
        let mut app = App::with_supervision(SupervisionMode::Supervising);
        app.finish_refresh(Ok(vec![row("Storm", "producer", RowState::Idle)]), at(0));
        app.selected = Some("Storm".to_string());
        ended(&mut app, 40);
        let rendered = lines(&render(&app, 99, 12));
        assert!(
            rendered.iter().any(|line| line.contains("Rows 1–") && line.contains(" of 40")),
            "the retained pass carries its own range cue: {rendered:?}"
        );
    }

    #[test]
    fn pane_offsets_scroll_only_their_own_bodies() {
        let mut app = both_populated();
        app.finish_refresh(
            Ok((0..30)
                .map(|i| row(&format!("A{i:02}"), "producer", RowState::Dead))
                .collect()),
            at(0),
        );

        // Stacked, so each pane is a full-width band and `body` reads as one document.
        let unscrolled = body(&render(&app, 99, 40));
        assert!(unscrolled.iter().any(|line| line.contains("○ A00")));
        assert!(!unscrolled.iter().any(|line| line.contains("○ A25")));

        app.fleet.scroll = 20;
        let fleet_scrolled = body(&render(&app, 99, 40));
        assert!(!fleet_scrolled.iter().any(|line| line.contains("○ A00")));
        assert!(fleet_scrolled.iter().any(|line| line.contains("○ A25")));
        // Scrolling Fleet alone never moves Work: its own section headers stay exactly where
        // they were.
        assert_eq!(
            index_of(&unscrolled, "Claimed 1") - index_of(&unscrolled, "Work"),
            index_of(&fleet_scrolled, "Claimed 1") - index_of(&fleet_scrolled, "Work"),
        );

        app.fleet.scroll = 0;
        app.work.scroll = 3;
        let work_scrolled = body(&render(&app, 99, 40));
        assert!(
            work_scrolled.iter().any(|line| line.contains("○ A00")),
            "Fleet is untouched while Work scrolls: {work_scrolled:?}"
        );
        assert_ne!(
            index_of(&unscrolled, "Claimed 1"),
            work_scrolled
                .iter()
                .position(|line| line.contains("Claimed 1"))
                .unwrap_or(usize::MAX),
            "Work's own body has moved under its own offset"
        );

        // And the Session pane's offset is its own third: moving it moves neither of the others.
        let mut app = App::with_supervision(SupervisionMode::Supervising);
        app.finish_refresh(Ok(vec![row("Storm", "producer", RowState::Idle)]), at(0));
        // Short enough that the session's own body is clipped and its offset has somewhere to go.
        let flat = body(&render(&app, 99, 12));
        assert!(flat.iter().any(|line| line.contains("No live session.")));
        app.session.scroll = 2;
        let scrolled = body(&render(&app, 99, 12));
        assert!(
            !scrolled.iter().any(|line| line.contains("No live session.")),
            "the session body scrolled under its own offset: {scrolled:?}"
        );
        assert!(
            scrolled.iter().any(|line| line.contains("Press s to start Storm.")),
            "{scrolled:?}"
        );
        assert!(
            scrolled.iter().any(|line| line.contains("AGENT")),
            "Fleet's own body did not move: {scrolled:?}"
        );
    }

    #[test]
    fn focused_failure_titles_keep_status_colors() {
        // Work, focused and stale: the title stays gold, never the focus blue, while its border
        // is still the thick one that marks it as focused.
        let mut app = populated();
        app.focus = PaneFocus::Work;
        app.finish_work_refresh(Ok(WorkBuckets::default()), at(86_400));
        app.finish_work_refresh(Err(bd_failure()), at(86_400 + 5));

        let buffer = render(&app, 100, 30);
        let rendered = lines(&buffer);
        let work_title_row = line_with(&rendered, "stale since 00:00:05");
        assert!(work_title_row.starts_with('┏'), "{work_title_row:?}");
        assert_eq!(style_where(&buffer, "stale since").fg, Some(GOLD));

        // Fleet, unfocused and healthy, is the ordinary dim style rather than blue.
        let fleet_title_row = rendered
            .iter()
            .find(|line| line.starts_with(['┌', '┏']) && line.contains("Fleet"))
            .expect("Fleet's own top border");
        assert!(fleet_title_row.starts_with('┌'), "{fleet_title_row:?}");
        assert!(style_where(&buffer, "Fleet").add_modifier.contains(Modifier::DIM));

        // Unavailable, focused, stays red the same way.
        let mut app = App::new();
        app.focus = PaneFocus::Work;
        app.finish_work_refresh(Err(bd_failure()), at(86_400));
        let buffer = render(&app, 100, 20);
        assert_eq!(style_where(&buffer, "Work unavailable").fg, Some(RED));
        let rendered = lines(&buffer);
        assert!(line_with(&rendered, "Work unavailable").starts_with('┏'));
    }

    // --- cb-vyp.3: the Work pane -----------------------------------------------------------------

    #[test]
    fn renders_every_drawn_work_section_in_lifecycle_order() {
        let app = work_app(WorkBuckets {
            claimed: vec![bead("cb-123", Some(1), "Preserve session output")],
            being_planned: vec![
                bead("cb-kcs", Some(1), "Ratatui supervises the fleet"),
                bead("cb-vyp", Some(1), "Standalone Ratatui fleet view"),
            ],
            paused: vec![bead("cb-9xy", Some(2), "Choose compact rows")],
            ..WorkBuckets::default()
        });
        let rendered = body(&render(&app, 99, 80));

        // The order work moves in, read backwards - and the Work pane is below the Fleet one.
        let order = [
            "Needs your review  0",
            "Claimed 1",
            "Planned, unclaimed 0",
            "Being planned 2",
            "Unplanned 0",
            "Waiting on you 1",
            "Merged, unverified 0",
        ];
        let mut previous = index_of(&rendered, "Work");
        for title in order {
            let index = index_of(&rendered, title);
            assert!(index > previous, "{title:?} is out of order: {rendered:?}");
            previous = index;
        }
        assert!(
            index_of(&rendered, "Work") > index_of(&rendered, "Loading fleet..."),
            "Work is rendered below Fleet"
        );

        assert!(line_with(&rendered, "cb-123").contains("  cb-123  P1 Preserve session output"));
        assert!(line_with(&rendered, "cb-kcs").contains("  cb-kcs  P1 Ratatui supervises the fleet"));
        assert_eq!(
            rendered[index_of(&rendered, "Planned, unclaimed 0") + 1],
            "  (none)",
            "an empty bucket says so rather than disappearing"
        );
        assert_eq!(rendered[index_of(&rendered, "Being planned 2") - 1], "");

        // The pane title carries no aggregate count: every header already has one.
        assert_eq!(rendered[index_of(&rendered, "Needs your review  0") - 1], "Work");
    }

    #[test]
    fn work_sections_count_all_rows_and_show_only_eight() {
        let app = work_app(WorkBuckets {
            unplanned: (1..=31)
                .map(|n| bead(&format!("cb-{n:03}"), Some(1), &format!("item {n}")))
                .collect(),
            ..WorkBuckets::default()
        });
        let rendered = body(&render(&app, 99, 120));

        assert!(line_with(&rendered, "Unplanned").contains("Unplanned 31"), "the FULL count");
        let first = index_of(&rendered, "Unplanned 31");
        let shown: Vec<&String> = rendered[first + 1..first + 9].iter().collect();
        assert_eq!(shown.len(), 8);
        assert!(shown[0].contains("cb-001"), "{shown:?}");
        assert!(shown[7].contains("cb-008"), "{shown:?}");
        assert_eq!(rendered[first + 9], "  +23 more");
        assert!(
            !rendered.iter().any(|line| line.contains("cb-009")),
            "the ninth row is behind the count, not on the screen"
        );

        // A section at exactly the cap says nothing extra.
        let app = work_app(WorkBuckets {
            unplanned: (1..=8)
                .map(|n| bead(&format!("cb-{n:03}"), Some(1), &format!("item {n}")))
                .collect(),
            ..WorkBuckets::default()
        });
        let rendered = body(&render(&app, 99, 120));
        assert!(!rendered.iter().any(|line| line.contains("more")), "{rendered:?}");
    }

    #[test]
    fn work_rows_sort_open_by_priority_then_id_and_merged_by_recency() {
        let dated = |id: &str, when: Option<&str>| Bead {
            updated_at: when.map(|w| {
                chrono::DateTime::parse_from_rfc3339(w).unwrap().with_timezone(&Utc)
            }),
            status: "closed".into(),
            ..bead(id, Some(1), &format!("{id} landed"))
        };
        let app = work_app(WorkBuckets {
            unplanned: vec![
                bead("cb-b", Some(2), "second"),
                bead("cb-d", None, "unranked"),
                bead("cb-a", Some(2), "first"),
                bead("cb-c", Some(0), "urgent"),
            ],
            merged: vec![
                dated("cb-old", Some("2026-01-01T00:00:00Z")),
                dated("cb-undated-b", None),
                dated("cb-new", Some("2026-02-01T00:00:00Z")),
                dated("cb-undated-a", None),
            ],
            ..WorkBuckets::default()
        });
        let rendered = body(&render(&app, 100, 60));

        let open = index_of(&rendered, "Unplanned 4");
        let ids: Vec<&str> = rendered[open + 1..open + 5]
            .iter()
            .map(|line| line.split_whitespace().next().unwrap())
            .collect();
        assert_eq!(ids, ["cb-c", "cb-a", "cb-b", "cb-d"], "priority, then id, unranked last");

        let merged = index_of(&rendered, "Merged, unverified 4");
        let ids: Vec<&str> = rendered[merged + 1..merged + 5]
            .iter()
            .map(|line| line.split_whitespace().next().unwrap())
            .collect();
        assert_eq!(
            ids,
            ["cb-new", "cb-old", "cb-undated-a", "cb-undated-b"],
            "newest first, undated last, id breaking the tie"
        );
    }

    #[test]
    fn a_review_row_keeps_its_actions_at_every_width() {
        let mut review = bead("cb-1", Some(2), &"Approve the long implementation ".repeat(3));
        review.status = "in_progress".into();
        review.labels = vec!["shipping".into(), "impl:review".into()];
        review.metadata = serde_json::json!({
            "ship_head": "b2c3d4e5f60718293a4b5c6d7e8f901234567890",
            "impl_approved": "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
            "impl_evidence": "yes",
        });
        let mut app = work_app(WorkBuckets { reviews: vec![review], ..WorkBuckets::default() });
        app.work_cursor = Some(crate::app::WorkCursor::Bead("cb-1".into()));

        let wide = body(&render(&app, 99, 60));
        assert_eq!(wide[index_of(&wide, "Needs your review")], "Needs your review  1");
        assert!(line_with(&wide, "Changed since approval")
            .ends_with("Changed since approval of a1b2c3d — review b2c3d4e"));
        assert_eq!(
            line_with(&wide, "v approve").trim(),
            "o open new evidence   v approve   r send back"
        );

        // Narrow: the title is cut, the actions shorten, and none of them is hidden.
        let narrow = body(&render(&app, 44, 60));
        let row = line_with(&narrow, "cb-1");
        assert!(row.contains('…') && row.ends_with("changed") && row.width() <= 42, "{row:?}");
        assert_eq!(line_with(&narrow, "a1b2c3d").trim(), "… approval of a1b2c3d — review b2c3d4e");
        assert_eq!(line_with(&narrow, "v approve").trim(), "o new evidence · v approve · r back");
        let tiny = body(&render(&app, 40, 60));
        assert!(tiny.iter().any(|line| line.trim() == "o · v · r"), "{tiny:?}");
    }

    #[test]
    fn work_rows_truncate_only_titles() {
        let app = work_app(WorkBuckets {
            unplanned: vec![
                bead("cb-verylongid", Some(1), "short"),
                bead("cb-001", Some(1), &"a very long title that cannot fit ".repeat(4)),
                bead("cb-002", Some(1), "四字熟語 とても長い題名 ばかり ならんで いる 行 です とても"),
            ],
            ..WorkBuckets::default()
        });
        let rendered = body(&render(&app, 60, 46));
        let inner = 60 - 2;

        let long = line_with(&rendered, "cb-001");
        assert!(long.ends_with('…'), "only the title is cut: {long:?}");
        assert!(long.width() <= inner, "the row fits the pane: {} in {long:?}", long.width());

        // A wide-glyph title is measured in terminal cells, never in bytes or `char's - asserted
        // on the row the renderer builds, because the test backend spreads a wide glyph over two
        // cells and a string read back out of it no longer measures what was drawn.
        let wide = work_row(
            &bead("cb-002", Some(1), "四字熟語 とても長い題名 ばかり ならんで いる 行 です とても"),
            inner,
            None,
        );
        let wide: String = wide.spans.iter().map(|span| span.content.as_ref()).collect();
        assert!(wide.ends_with('…'), "{wide:?}");
        assert!(wide.width() <= inner, "{} cells in {wide:?}", wide.width());
        assert!(rendered.iter().any(|line| line.contains("cb-002")), "and it is on the screen");

        // The prefix is never truncated, whatever it costs: an id is a key, not a label.
        let over = line_with(&rendered, "cb-verylongid");
        assert!(over.starts_with("  cb-verylongid P1 short"), "{over:?}");
    }

    #[test]
    fn planned_unclaimed_rows_are_colored_by_readiness() {
        let app = work_app(WorkBuckets {
            planned: vec![
                bead("cb-ready", Some(1), "can start now"),
                bead("cb-wait", Some(1), "blocked by dependency"),
            ],
            assignable: vec![crate::model::Candidate::new("cb-ready", Some(1))],
            ..WorkBuckets::default()
        });
        let buffer = render(&app, 99, 40);
        assert_eq!(
            style_on_line(&buffer, "cb-ready", "cb-ready").fg,
            Some(GREEN),
            "ready planned rows are green"
        );
        assert_eq!(
            style_on_line(&buffer, "cb-wait", "cb-wait").fg,
            Some(GOLD),
            "waiting planned rows are yellow"
        );
    }

    #[test]
    fn reopened_and_paused_rows_keep_their_markers_and_columns() {
        let reopened = Bead {
            labels: vec!["verification:failed".into()],
            ..bead("cb-777", Some(0), "came back")
        };
        let parked = |id: &str, minutes: Option<i64>| Bead {
            metadata: match minutes {
                Some(minutes) => serde_json::json!({
                    "paused_at": (now() - chrono::Duration::minutes(minutes)).to_rfc3339()
                }),
                None => serde_json::Value::Null,
            },
            ..bead(id, Some(2), "waiting for a person")
        };
        let app = work_app(WorkBuckets {
            unplanned: vec![reopened, bead("cb-888", Some(0), "arrived")],
            paused: vec![parked("cb-9xy", Some(123)), parked("cb-9zz", None)],
            ..WorkBuckets::default()
        });
        let rendered = body(&render(&app, 99, 80));

        let back = line_with(&rendered, "cb-777");
        let ordinary = line_with(&rendered, "cb-888");
        assert!(back.starts_with("↻ cb-777  P0 came back"), "{back:?}");
        assert!(ordinary.starts_with("  cb-888  P0 arrived"), "{ordinary:?}");
        let column = |line: &str, needle: &str| {
            line.char_indices()
                .position(|(index, _)| line[index..].starts_with(needle))
                .expect("the needle is on that line")
        };
        assert_eq!(
            column(back, "P0"),
            column(ordinary, "P0"),
            "the marker replaces the indent; it does not shift the columns"
        );

        // The paused age is right-aligned, in the fleet's own elapsed spelling, and an em dash
        // when the bead never said when it was parked.
        let aged = line_with(&rendered, "cb-9xy");
        assert!(aged.ends_with("2h03"), "{aged:?}");
        let undated = line_with(&rendered, "cb-9zz");
        assert!(undated.ends_with('—'), "{undated:?}");
        assert_eq!(aged.width(), undated.width(), "one column, whatever it says");
    }

    #[test]
    fn loading_work_is_visible_below_fleet() {
        let app = App::new();
        let rendered = body(&render(&app, 99, 40));
        assert_eq!(rendered[index_of(&rendered, "Loading work...")], "Loading work...");
        assert!(
            index_of(&rendered, "Loading work...") > index_of(&rendered, "Loading fleet..."),
            "{rendered:?}"
        );
        // The reviews open the pane (cb-zeih.6), loading on their own line.
        assert_eq!(rendered[index_of(&rendered, "Needs your review") - 1], "Work");
        assert_eq!(rendered[index_of(&rendered, "Needs your review") + 1], "    Loading reviews...");
        assert!(!rendered[0].contains("refreshing..."), "nothing is in flight yet");
    }

    #[test]
    fn stale_work_keeps_all_last_good_sections_and_exact_error() {
        let mut app = work_app(WorkBuckets {
            claimed: vec![bead("cb-123", Some(1), "Preserve session output")],
            ..WorkBuckets::default()
        });
        app.finish_work_refresh(Err(bd_failure()), at(86_400 + 5));

        let rendered = body(&render(&app, 99, 80));
        assert!(rendered[0].contains("stale — refresh failed at 00:00:05"), "{:?}", rendered[0]);
        // The `g retry` hint is asserted in `the_clauses_a_screen_offers_are_ranked` and in
        // `failure_keeps_the_retry_hint_while_the_peer_refreshes`; this test is about the pane.
        assert!(line_with(&rendered, "Work — stale since 00:00:05").contains("Work"));
        assert!(line_with(&rendered, "database is locked").contains("bd exited with status"));
        assert!(line_with(&rendered, "cb-123").contains("Preserve session output"));
        for title in [
            "Claimed 1",
            "Planned, unclaimed 0",
            "Being planned 0",
            "Unplanned 0",
            "Waiting on you 0",
            "Merged, unverified 0",
        ] {
            assert!(rendered.iter().any(|line| line.contains(title)), "{title} survived");
        }
        assert!(line_with(&rendered, "The last successful work snapshot remains visible.")
            .contains("remains visible."));
    }

    #[test]
    fn first_work_failure_is_unavailable_with_recovery_guidance() {
        let mut app = App::new();
        app.finish_work_refresh(Err(bd_failure()), at(86_400 + 5));

        let rendered = body(&render(&app, 99, 40));
        assert!(rendered[0].contains("refresh failed at 00:00:05"), "{:?}", rendered[0]);
        assert!(!rendered[0].contains("stale"), "there is nothing to be stale: {:?}", rendered[0]);
        // The `g retry` hint is asserted in `the_clauses_a_screen_offers_are_ranked` and in
        // `failure_keeps_the_retry_hint_while_the_peer_refreshes`; this test is about the pane.
        assert!(line_with(&rendered, "Work unavailable").contains("Work unavailable"));
        assert!(line_with(&rendered, "database is locked").contains("database is locked"));
        assert_eq!(rendered[index_of(&rendered, "No work snapshot is available.")],
                   "No work snapshot is available.");
        assert_eq!(rendered[index_of(&rendered, "Press g to retry.")], "Press g to retry.");
        assert!(
            !rendered.iter().any(|line| line.contains("Claimed")),
            "a first failure has no queues to keep"
        );
    }

    #[test]
    fn narrow_work_keeps_sections_counts_and_overflow() {
        let app = work_app(WorkBuckets {
            unplanned: (1..=31)
                .map(|n| bead(&format!("cb-{n:03}"), Some(1), "This title is cut at some point"))
                .collect(),
            ..WorkBuckets::default()
        });
        let rendered = body(&render(&app, 44, 66));

        assert!(line_with(&rendered, "Unplanned").contains("Unplanned 31"));
        assert_eq!(rendered[index_of(&rendered, "Unplanned 31") + 9], "  +23 more");
        for title in ["Claimed 0", "Planned, unclaimed 0", "Merged, unverified 0"] {
            assert!(rendered.iter().any(|line| line.contains(title)), "{title} at 44 columns");
        }
        let row = line_with(&rendered, "cb-001");
        assert!(row.ends_with('…'), "the title is cut, not the row: {row:?}");
        assert!(row.width() <= 42, "{} cells in {row:?}", row.width());
    }

    // --- the two panes together ------------------------------------------------------------------

    #[test]
    fn refreshing_header_wins_over_an_existing_pane_failure() {
        let mut app = populated();
        app.finish_work_refresh(Err(bd_failure()), at(86_400 + 5));
        assert!(app.begin_work_refresh(Instant::now(), Utc::now()), "the retry is under way");

        let rendered = body(&render(&app, 100, 30));
        assert!(rendered[0].contains("refreshing..."), "{:?}", rendered[0]);
        assert!(
            !rendered[0].contains("refresh failed at"),
            "active recovery is the headline, not the failure it is recovering from: {:?}",
            rendered[0]
        );
        // The pane still says what happened to it, which is where a failure belongs.
        assert!(line_with(&rendered, "Work unavailable").contains("Work unavailable"));
    }

    #[test]
    fn failure_keeps_the_retry_hint_while_the_peer_refreshes() {
        let mut app = populated();
        app.finish_work_refresh(Err(bd_failure()), at(86_400 + 5));
        assert!(app.begin_refresh(Instant::now()), "the FLEET is the one refreshing");

        let rendered = body(&render(&app, 100, 30));
        assert!(rendered[0].contains("refreshing..."), "{:?}", rendered[0]);
        assert!(
            rendered[0].contains("g retry"),
            "the key stays a retry until BOTH panes are fresh: {:?}",
            rendered[0]
        );

        // And it goes back to `g refresh' only when the failed pane recovers.
        app.finish_refresh(Ok(vec![working("Xavier", "planner", "plan", "cb-kcs")]), at(86_400 + 6));
        app.finish_work_refresh(Ok(WorkBuckets::default()), at(86_400 + 7));
        let rendered = body(&render(&app, 100, 30));
        assert!(rendered[0].contains("g refresh"), "{:?}", rendered[0]);
    }

    #[test]
    fn header_uses_the_newest_failure_when_both_panes_fail() {
        let mut app = App::new();
        app.finish_refresh(Err(failure()), at(86_400 + 5));
        app.finish_work_refresh(Err(bd_failure()), at(86_400 + 9));

        let rendered = body(&render(&app, 100, 30));
        assert!(rendered[0].contains("refresh failed at 00:00:09"), "{:?}", rendered[0]);
        assert!(!rendered[0].contains("00:00:05"), "the older failure is not the headline");
        // Neither pane is named up here - both bodies already say which source failed.
        assert!(!rendered[0].contains("Fleet") && !rendered[0].contains("Work"), "{:?}", rendered[0]);
        assert!(line_with(&rendered, "Fleet unavailable").contains("Fleet unavailable"));
        assert!(line_with(&rendered, "Work unavailable").contains("Work unavailable"));

        // A retained snapshot behind the newest failure is what makes it `stale'.
        let mut app = App::new();
        app.finish_refresh(Err(failure()), at(86_400 + 9));
        app.finish_work_refresh(Ok(WorkBuckets::default()), at(86_400));
        app.finish_work_refresh(Err(bd_failure()), at(86_400 + 11));
        let rendered = body(&render(&app, 100, 30));
        assert!(rendered[0].contains("stale — refresh failed at 00:00:11"), "{:?}", rendered[0]);
    }

    #[test]
    fn one_failed_pane_does_not_apply_failure_style_to_the_fresh_pane() {
        let mut app = populated();
        app.finish_work_refresh(Err(bd_failure()), at(86_400 + 5));

        let buffer = render(&app, 99, 60);
        let rendered = lines(&buffer);
        assert_eq!(style_where(&buffer, "Work unavailable").fg, Some(RED));
        assert_eq!(
            style_where(&buffer, "Fleet —").fg,
            Some(BLUE),
            "the healthy, focused pane keeps its own colour: {rendered:?}"
        );
        assert!(line_with(&rendered, "Xavier").contains("● Xavier"), "and its own rows");
        assert_eq!(style_where(&buffer, "● Xavier").fg, Some(GREEN));
    }

    #[test]
    fn healthy_peer_shows_its_last_refresh_time() {
        let mut app = App::new();
        app.finish_refresh(
            Ok(vec![working("Xavier", "planner", "plan", "cb-kcs")]),
            at(86_400 + 4),
        );
        app.finish_work_refresh(Err(bd_failure()), at(86_400 + 5));

        let rendered = body(&render(&app, 100, 30));
        assert!(
            line_with(&rendered, "Fleet — refreshed 00:00:04").contains("refreshed 00:00:04"),
            "{rendered:?}"
        );
        assert!(!rendered.iter().any(|line| line.contains("Fleet 1")), "not the count: {rendered:?}");

        // The other way round, and with the ordinary titles back once both are fresh.
        let mut app = App::new();
        app.finish_refresh(Err(failure()), at(86_400 + 5));
        app.finish_work_refresh(Ok(WorkBuckets::default()), at(86_400 + 4));
        let rendered = body(&render(&app, 100, 30));
        assert!(line_with(&rendered, "Work — refreshed 00:00:04").contains("refreshed 00:00:04"));

        app.finish_refresh(Ok(vec![working("Xavier", "planner", "plan", "cb-kcs")]), at(86_400 + 6));
        let rendered = body(&render(&app, 100, 30));
        assert!(line_with(&rendered, "Fleet 1").contains("Fleet 1"));
        assert_eq!(rendered[index_of(&rendered, "Needs your review  0") - 1], "Work");
    }

    #[test]
    fn tiny_screen_still_replaces_both_panes() {
        let mut app = populated();
        app.finish_work_refresh(
            Ok(WorkBuckets {
                claimed: vec![bead("cb-123", Some(1), "Preserve session output")],
                ..WorkBuckets::default()
            }),
            at(86_400),
        );

        for (width, height) in [(34, 9), (39, 20), (100, 11)] {
            let joined = body(&render(&app, width, height)).join("\n");
            assert!(joined.contains("Terminal too small"), "{width}x{height}: {joined}");
            assert!(!joined.contains("Xavier"), "no fleet rows below the floor: {joined}");
            assert!(!joined.contains("Claimed"), "and no work sections either: {joined}");
            assert!(!joined.contains("cb-123"), "{joined}");
        }

        // 40x12 is the floor itself, and all three panes are there rather than replaced. The
        // fleet's own rows are below its one inner row at that size (cb-kcs.2.1's three-pane
        // stack), so what is asserted here is that the screen is the fleet screen at all.
        let rendered = body(&render(&app, 40, 12));
        assert!(line_with(&rendered, "AGENT").contains("AGENT"));
        assert!(!rendered.join("\n").contains("Terminal too small"));
        let metrics = metrics(&app, now(), Rect::new(0, 0, 40, 12));
        assert!(
            metrics.work.content_lines > metrics.work.viewport_lines,
            "the work sections are below the fold, and scrolling is what reaches them"
        );
    }

    // --- the standby row (cb-kcs.4.1) -----------------------------------------------------------

    #[test]
    fn a_standby_row_is_a_blue_dotted_circle_and_its_condition() {
        let mut app = App::new();
        app.armed = ["Beast"].into_iter().map(String::from).collect();
        app.finish_refresh(
            Ok(vec![
                row("Beast", "planner", RowState::Dead),
                working("Xavier", "planner", "plan", "cb-kcs"),
            ]),
            at(86_400),
        );
        app.set_standby_labels(
            [("Beast".to_string(), "→ buffer<4".to_string())]
                .into_iter()
                .collect(),
        );
        app.selected = Some("Beast".to_string());

        let buffer = render(&app, 120, 24);
        let rendered = body(&buffer);
        let line = line_with(&rendered, "Beast");
        assert!(line.contains('◌'), "{rendered:?}");
        assert!(line.contains("standby"), "{rendered:?}");
        assert!(line.contains("→ buffer<4"), "{rendered:?}");

        let glyph = style_of(&buffer, "◌");
        assert_eq!(glyph.fg, Some(BLUE));
        let condition = style_where(&buffer, "→ buffer<4");
        assert_eq!(condition.fg, Some(BLUE));
        // Its own span, so the selection band sits beneath it and the colour survives.
        assert_eq!(condition.bg, Some(SELECTED_BG));
        assert_eq!(glyph.bg, Some(SELECTED_BG));
    }

    /// cb-m0c: `→ planned 10/10` is fifteen cells, well over `BEAD_FLOOR`. `natural_bead` sizes
    /// the column from the labels it will actually draw, and a truncated fraction would be the lie
    /// `→ planned 1`.
    ///
    /// Asserted at the two widths the note is drawn whole at: the stacked pane, and the split
    /// layout on a window at least `WIDE_LEFT_COLUMN_SCREEN` wide, where the left column is 52
    /// (cb-hjf). Between `SPLIT_COLUMNS` and that, the pane is 40 cells and the BEAD column takes
    /// 13 of them, so a thirteen-cell note truncates - the same narrow-pane budget that already
    /// cuts `↻ retry in 30s, 2 failed`. The navigator ranked that as its own question rather than
    /// this bead\'s (2026-09-09).
    #[test]
    fn a_ten_producer_fleet_reads_its_whole_stage_note() {
        let mut app = App::new();
        app.armed = ["Beast"].into_iter().map(String::from).collect();
        app.finish_refresh(Ok(vec![row("Beast", "planner", RowState::Dead)]), at(86_400));
        app.set_standby_labels(
            [("Beast".to_string(), "→ planned 10/10".to_string())]
                .into_iter()
                .collect(),
        );

        let stacked = body(&render(&app, 90, 24));
        assert!(line_with(&stacked, "Beast").contains("→ planned 10/10"), "{stacked:?}");

        // And the wide split layout, which is what a full-screen terminal draws.
        let split = body(&render(&app, 140, 24));
        assert!(line_with(&split, "Beast").contains("→ planned 10/10"), "{split:?}");

        // Between `SPLIT_COLUMNS` and `WIDE_LEFT_COLUMN_SCREEN` the note is cut. Asserted rather
        // than avoided: this is the deferred gap, and pinning it here is what makes a later
        // change to the narrow budget show up as a failing test rather than as nothing at all.
        let narrow = body(&render(&app, 120, 24));
        assert!(!line_with(&narrow, "Beast").contains("→ planned 10/10"), "{narrow:?}");
        // Positively, and not only by absence: a bare negative passes if the label is dropped, if
        // the note stops being drawn at all, or if the row disappears - none of which is the state
        // being pinned. This is the exact text the cut produces today.
        assert!(line_with(&narrow, "Beast").contains("→ planned 10"), "{narrow:?}");
    }

    #[test]
    fn a_ten_producer_fleet_still_reads_its_whole_condition() {
        // `→ buffer<10` is eleven cells; the column takes them rather than truncating to the lie
        // `→ buffer<1`.
        let mut app = App::new();
        app.armed = ["Beast"].into_iter().map(String::from).collect();
        app.finish_refresh(Ok(vec![row("Beast", "planner", RowState::Dead)]), at(86_400));
        app.set_standby_labels(
            [("Beast".to_string(), "→ buffer<10".to_string())]
                .into_iter()
                .collect(),
        );

        let rendered = body(&render(&app, 120, 24));
        assert!(line_with(&rendered, "Beast").contains("→ buffer<10"), "{rendered:?}");
    }

    /// Seventeen cells, where `✗ refused` and `✗ code 137` fit inside `BEAD_FLOOR`. The column
    /// sizes to the cell it will actually DRAW - a bead id, a verdict, or a standby condition -
    /// and not to `FleetRow::bead` alone, which is only the first of the three.
    #[test]
    fn a_row_that_gave_up_says_how_many_starts_failed() {
        let mut app = App::new();
        app.finish_refresh(Ok(vec![row("Xavier", "planner", RowState::Dead)]), at(86_400));
        app.set_exits(
            [("Xavier".to_string(), LastExit::GaveUp { failures: 5 })]
                .into_iter()
                .collect(),
        );
        app.selected = Some("Xavier".to_string());

        // Below `SPLIT_COLUMNS`, so the Fleet pane has the whole width: seventeen cells do not
        // fit in the 40-column Fleet pane of a split screen, and the case below is what says so.
        let buffer = render(&app, 80, 24);
        let rendered = body(&buffer);
        assert!(
            line_with(&rendered, "Xavier").contains("✗ 5 failed starts"),
            "drawn whole: {rendered:?}"
        );
        let cell = style_where(&buffer, "✗ 5 failed starts");
        assert_eq!(cell.fg, Some(RED));
        assert_eq!(cell.bg, Some(SELECTED_BG), "red survives the selection band");
    }

    #[test]
    fn the_bead_column_is_sized_by_the_cell_it_draws() {
        let rows = vec![row("Xavier", "planner", RowState::Dead)];
        let exits: BTreeMap<String, LastExit> =
            [("Xavier".to_string(), LastExit::GaveUp { failures: 5 })]
                .into_iter()
                .collect();
        let columns = columns(&rows, 80, &BTreeMap::new(), &exits, &BTreeSet::new(), now(), &BTreeMap::new());
        assert_eq!(columns.bead, 18, "seventeen cells and the column's own gap");

        // A pane too narrow to spare them cuts the cell - the clamp below the measurement,
        // unchanged - rather than widening the column past the pane.
        let narrow = self::columns(&rows, 40, &BTreeMap::new(), &exits, &BTreeSet::new(), now(), &BTreeMap::new());
        assert!(narrow.bead < 18, "the clamp still bites: {}", narrow.bead);
        let mut app = App::new();
        app.finish_refresh(Ok(rows), at(86_400));
        app.set_exits(exits);
        let rendered = body(&render(&app, 40, 24));
        assert!(
            !line_with(&rendered, "Xavier").contains("failed starts"),
            "{rendered:?}"
        );
    }

    /// A crash is the ONLY way a row reaches the backoff - a refusal is parked from the first
    /// failure - so the record it left behind must not be what the row shows. The elisp being
    /// ported picks the cell by STATE (`cerebro--entry`), and so does this.
    #[test]
    fn a_backing_off_row_shows_its_countdown_and_not_the_crash_behind_it() {
        let mut app = App::new();
        app.armed = ["Xavier"].into_iter().map(String::from).collect();
        app.set_exits(
            [("Xavier".to_string(), LastExit::Code(137))].into_iter().collect(),
        );
        app.finish_refresh(Ok(vec![row("Xavier", "planner", RowState::Dead)]), at(86_400));
        assert_eq!(app.fleet_rows()[0].state, RowState::Standby, "a crash is retried");
        app.set_standby_labels(
            [("Xavier".to_string(), "↻ retry in 30s, 2 failed".to_string())]
                .into_iter()
                .collect(),
        );

        let buffer = render(&app, 80, 24);
        let rendered = body(&buffer);
        let line = line_with(&rendered, "Xavier");
        assert!(line.contains("↻ retry in 30s, 2 failed"), "drawn whole: {rendered:?}");
        assert!(!line.contains("✗ code 137"), "a bead, a verdict or a condition, never two: {line}");
        assert_eq!(style_where(&buffer, "↻ retry in 30s, 2 failed").fg, Some(BLUE));
    }

    /// Arming is roster-driven, not role-driven: a `standby` roster row of a role with no board
    /// trigger has no condition to show, and its crash must not become invisible on a row nothing
    /// will ever retry.
    #[test]
    fn a_standby_row_with_no_condition_still_shows_why_it_died() {
        let mut app = App::new();
        app.armed = ["Moira"].into_iter().map(String::from).collect();
        app.set_exits([("Moira".to_string(), LastExit::Code(137))].into_iter().collect());
        app.finish_refresh(
            Ok(vec![row("Moira", "user-feedback", RowState::Dead)]),
            at(86_400),
        );
        assert_eq!(app.fleet_rows()[0].state, RowState::Standby);
        // `standby_cell` answers `None` for this role, so `start_due` records no label for it.
        assert!(app.standby_labels.is_empty());

        let buffer = render(&app, 80, 24);
        let rendered = body(&buffer);
        assert!(line_with(&rendered, "Moira").contains("✗ code 137"), "{rendered:?}");
        assert_eq!(style_where(&buffer, "✗ code 137").fg, Some(RED));
    }

    #[test]
    fn a_standby_session_pane_says_standby() {
        let mut app = App::new();
        app.armed = ["Beast"].into_iter().map(String::from).collect();
        app.finish_refresh(Ok(vec![row("Beast", "planner", RowState::Dead)]), at(86_400));
        app.selected = Some("Beast".to_string());
        app.set_session_view(SessionView::Ended {
            at: now(),
            lines: std::sync::Arc::new(vec![Line::from("a retained pass")]),
        });

        // The Session pane's title sits in its own right-hand border row, which `body` folds
        // into the Fleet pane's title line - so this reads the raw screen.
        let rendered = lines(&render(&app, 120, 24));
        assert!(
            rendered.iter().any(|line| line.contains("Beast — standby")),
            "{rendered:?}"
        );
        assert!(
            !rendered.iter().any(|line| line.contains("Beast — ended")),
            "{rendered:?}"
        );
    }
    use crate::sweeps::Finding;

    // --- the Sweeps section (cb-kcs.5.1) ----------------------------------------------------

    fn judged(finding: Finding, label: &str) -> crate::readers::Judged {
        crate::readers::Judged { finding, label: label.to_string() }
    }

    fn with_findings(findings: Vec<crate::readers::Judged>) -> App {
        let mut app = populated();
        app.finish_work_refresh(Ok(WorkBuckets::default()), at(86_400));
        app.finish_sweep_refresh(Ok(findings), at(86_400));
        app
    }

    /// First, above `Claimed`: this pane shows about fourteen rows of a forty-one row document,
    /// and a section below the fold is one nobody presses.
    #[test]
    fn the_sweeps_section_is_first_in_work() {
        let app = with_findings(vec![
            judged(Finding::Unassign { id: "cb-a".into(), priority: Some(2) }, "unassign cb-a — Storm is not running"),
            judged(Finding::Recheck { id: "cb-b".into(), priority: Some(2) }, "recheck cb-b — verdict at 0b444332, 2 merges since"),
        ]);
        let rendered = body(&render(&app, 140, 30));
        let header = rendered.iter().position(|l| l.contains("Sweeps 2")).expect("a header");
        let claimed = rendered.iter().position(|l| l.contains("Claimed")).expect("the queues");
        assert!(header < claimed, "{rendered:#?}");
        assert!(rendered.iter().any(|l| l.contains("unassign cb-a — Storm is not running")));
    }

    /// Nothing at all when there are no findings and no error - no header and no blank. That is
    /// the ordinary day, and the Work pane must look exactly as it did before this bead.
    #[test]
    fn an_empty_successful_sweep_draws_no_section() {
        let app = with_findings(Vec::new());
        let rendered = body(&render(&app, 140, 30));
        assert!(!rendered.iter().any(|l| l.contains("Sweeps")), "{rendered:#?}");
        assert!(!rendered.iter().any(|l| l.contains("x act")), "and no hint for a key with nothing to act on");
    }

    /// A failed sweep with nothing to keep still draws its header: a clean fleet and a fleet
    /// nobody could look at must not draw the same blank.
    #[test]
    fn a_failed_sweep_with_nothing_to_keep_draws_the_header_and_the_reason() {
        let mut app = populated();
        app.finish_work_refresh(Ok(WorkBuckets::default()), at(86_400));
        app.finish_sweep_refresh(
            Err(ReadError::Sweep { script: "sweep-epics".into(), cause: "bd exited 1".into() }),
            at(86_400),
        );
        let rendered = body(&render(&app, 140, 30));
        let line = line_with(&rendered, "Sweeps 0");
        assert!(line.contains("sweep-epics failed"), "{line:?}");
    }

    /// And a stale one keeps its findings AND says which script failed - one of the four `git
    /// fetch`es, so this is ordinary rather than rare, and a stale section that read exactly like a
    /// current one is what Emacs's own silence costs.
    #[test]
    fn a_failed_sweep_keeps_its_findings_and_names_the_script() {
        let mut app = with_findings(vec![judged(
            Finding::Unassign { id: "cb-a".into(), priority: Some(2) },
            "unassign cb-a — Storm is not running",
        )]);
        app.finish_sweep_refresh(
            Err(ReadError::Sweep { script: "sweep-epics".into(), cause: "bd exited 1".into() }),
            at(86_405),
        );
        let rendered = body(&render(&app, 140, 30));
        let line = line_with(&rendered, "Sweeps 1");
        assert!(line.contains("sweep-epics failed"), "{line:?}");
        assert!(rendered.iter().any(|l| l.contains("unassign cb-a")), "{rendered:#?}");
    }

    /// A stranded P0 is gold and the rest are not. The whole of the escalation.
    #[test]
    fn a_stranded_p0_finding_is_gold_and_the_others_are_not() {
        let app = with_findings(vec![
            judged(
                Finding::Unassign { id: "cb-p0".into(), priority: Some(0) },
                "unassign cb-p0 — Storm is not running",
            ),
            judged(
                Finding::Unassign { id: "cb-p2".into(), priority: Some(2) },
                "unassign cb-p2 — Storm is not running",
            ),
        ]);
        let buffer = render(&app, 140, 30);
        assert_eq!(style_where(&buffer, "unassign cb-p0").fg, Some(GOLD));
        assert_ne!(style_where(&buffer, "unassign cb-p2").fg, Some(GOLD));
    }

    /// The cursor's line takes the selected background the Fleet pane's selected row uses.
    #[test]
    fn the_cursor_line_is_highlighted() {
        let mut app = with_findings(vec![
            judged(Finding::Unassign { id: "cb-a".into(), priority: Some(2) }, "unassign cb-a — Storm is not running"),
            judged(Finding::Recheck { id: "cb-b".into(), priority: Some(2) }, "recheck cb-b — verdict at 0b444332, 2 merges since"),
        ]);
        app.work_cursor = Some(app::WorkCursor::Finding("recheck:cb-b".into()));
        let buffer = render(&app, 140, 30);
        assert_eq!(style_where(&buffer, "recheck cb-b").bg, Some(SELECTED_BG));
        assert_ne!(style_where(&buffer, "unassign cb-a").bg, Some(SELECTED_BG));
    }

    /// Cells, not chars, and the pane's own width: a label carrying a wide glyph cut by `chars`
    /// would push the border off the row.
    #[test]
    fn a_sweep_line_is_cut_at_the_pane_width() {
        let long = format!("unassign cb-a — {}", "覚".repeat(60));
        let app = with_findings(vec![judged(Finding::Unassign { id: "cb-a".into(), priority: Some(2) }, &long)]);
        let rendered = body(&render(&app, 140, 30));
        let line = line_with(&rendered, "unassign cb-a");
        // The pane's own inner width, whatever the layout gave it - the assertion is that the
        // label was cut in CELLS, not that the pane is a particular size.
        assert!(
            UnicodeWidthStr::width(line.as_str()) <= 140,
            "the label was not cut: {line:?}"
        );
        assert!(line.contains('…'), "and it was cut by `truncate_cells`: {line:?}");
    }

    /// `x act` is hinted only while there is a finding - INCLUDING on a read-only view, where
    /// `lifecycle_hint` is `None`: acting on a finding writes to the shared board, which is
    /// deliberately outside the supervision lease.
    #[test]
    fn x_act_is_hinted_only_when_there_is_a_finding() {
        let mut app = with_findings(vec![judged(
            Finding::Unassign { id: "cb-a".into(), priority: Some(2) },
            "unassign cb-a — Storm is not running",
        )]);
        app.set_supervision(SupervisionMode::ReadOnly(ReadOnlyReason::NotOwned));
        let header = lines(&render(&app, 160, 30))[0].clone();
        assert!(header.contains("x act"), "{header:?}");
        assert!(!header.contains("s/f/k"), "a read-only view offers no lifecycle key: {header:?}");
        let empty = with_findings(Vec::new());
        assert!(!lines(&render(&empty, 160, 30))[0].contains("x act"));
    }

    /// Every `Prompt` variant is drawn, through the enum's own `text`. cb-4cn is what a renderer
    /// that matched one variant by name cost: a destructive question the navigator could not see.
    #[test]
    fn every_prompt_variant_is_drawn() {
        let variants = [
            Prompt::Kill { name: "Storm".into(), text: "Kill Storm?  y / n".into() },
            Prompt::Disarm {
                name: "Xavier".into(),
                text: "Disarm Xavier? The view will stop bringing it back.  y / n".into(),
            },
            Prompt::Sweep {
                finding: Finding::Unassign { id: "cb-a".into(), priority: Some(2) },
                text: "run bd close cb-a ?  y / n".into(),
            },
        ];
        for prompt in variants {
            let mut app = populated();
            let expected = prompt.text().to_string();
            app.confirm = Some(prompt);
            let header = lines(&render(&app, 160, 20))[0].clone();
            assert!(header.contains(&expected), "{expected:?} was not drawn: {header:?}");
        }
    }


    // --- History, the widened cursor and the two hint clauses (cb-kcs.5.4) --------------------

    fn history_row(agent: &str, state: &str, open: Option<f64>, median: Option<f64>) -> crate::model::HistoryRow {
        crate::model::HistoryRow {
            agent: agent.into(),
            state: state.into(),
            open_min: open,
            median_min: median,
            ..crate::model::HistoryRow::default()
        }
    }

    fn with_history(rows: Vec<crate::model::HistoryRow>) -> App {
        let mut app = work_app(WorkBuckets::default());
        app.finish_history_refresh(Ok(rows), at(86_400));
        app
    }

    #[test]
    fn history_is_the_last_section_of_the_work_pane() {
        let app = with_history(vec![
            history_row("Cyclops", "working", Some(2.4), Some(21.9)),
            history_row("Psylocke", "verify", Some(536.6), Some(2.2)),
            history_row("Beast", "plan", Some(9.0), None),
            history_row("Xavier", "plan", Some(4.0), Some(3.0)),
            // Not running: no line, and not counted.
            history_row("Forge", "sweep", None, Some(3.0)),
            // Waiting for an answer: no line, and not counted (cb-0q1).
            history_row("Moira", "asking", Some(600.0), Some(2.0)),
        ]);
        let rendered = body(&render(&app, 90, 60));

        assert!(line_with(&rendered, "History").starts_with("History 4"), "{rendered:#?}");
        assert!(
            index_of(&rendered, "History 4") > index_of(&rendered, "Merged, unverified"),
            "History is last, the `M-x cerebro` order"
        );
        assert!(rendered.iter().any(|l| l.contains("Cyclops working 2m")), "{rendered:#?}");
        assert!(
            rendered.iter().any(|l| l.contains("Psylocke verify 537m - long, median 2m")),
            "{rendered:#?}"
        );
        assert!(!rendered.iter().any(|l| l.contains("Forge")), "nothing is running there");
        assert!(
            !rendered.iter().any(|l| l.contains("Moira")),
            "a session waiting for an answer is absent from History entirely"
        );

        // The long one is gold, and the ordinary one is not.
        let buffer = render(&app, 90, 60);
        assert_eq!(style_where(&buffer, "Psylocke verify").fg, Some(GOLD));
        assert_ne!(style_where(&buffer, "Cyclops working").fg, Some(GOLD));
    }

    #[test]
    fn nothing_running_draws_no_history_section() {
        let app = with_history(vec![history_row("Forge", "sweep", None, Some(3.0))]);
        let rendered = body(&render(&app, 140, 40));
        assert!(!rendered.iter().any(|l| l.contains("History")), "{rendered:#?}");
    }

    /// A failed run keeps the rows it had and names the script in red beside the header: rows
    /// hours old would otherwise read as current.
    #[test]
    fn a_failed_history_run_names_the_script_beside_its_header() {
        let mut app = with_history(vec![history_row("Cyclops", "working", Some(2.0), Some(9.0))]);
        app.finish_history_refresh(
            Err(ReadError::Invalid { source: "fleet-history".into(), message: "bad json".into() }),
            at(86_700),
        );
        let rendered = body(&render(&app, 140, 40));
        let line = line_with(&rendered, "History 1");
        assert!(line.contains("fleet-history failed"), "{line:?}");
        assert!(rendered.iter().any(|l| l.contains("Cyclops working 2m")), "the rows are kept");

        let buffer = render(&app, 140, 40);
        assert_eq!(style_where(&buffer, "fleet-history failed").fg, Some(RED));
    }

    /// And a first failure has nothing to keep and draws no section at all - the ordinary state
    /// of a machine that has never run the fleet, whose transitions log does not exist.
    #[test]
    fn a_first_history_failure_draws_no_section() {
        let mut app = work_app(WorkBuckets::default());
        app.finish_history_refresh(
            Err(ReadError::Exit {
                source: "fleet-history".into(),
                status: Some(1),
                stderr: "no transitions log".into(),
            }),
            at(86_400),
        );
        let rendered = body(&render(&app, 140, 40));
        assert!(!rendered.iter().any(|l| l.contains("History")), "{rendered:#?}");
        assert!(
            !rendered.iter().any(|l| l.contains("fleet-history failed")),
            "and no word about it either"
        );
    }

    fn beads_app(count: usize) -> App {
        let mut app = work_app(WorkBuckets {
            unplanned: (1..=count)
                .map(|n| bead(&format!("cb-{n:03}"), Some(4), &format!("item {n}")))
                .collect(),
            ..WorkBuckets::default()
        });
        app.focus = app::PaneFocus::Work;
        app
    }

    #[test]
    fn the_cursor_highlights_a_bead_row() {
        let mut app = beads_app(3);
        app.work_cursor = Some(app::WorkCursor::Bead("cb-002".into()));
        let buffer = render(&app, 140, 40);
        assert_eq!(style_where(&buffer, "cb-002").bg, Some(SELECTED_BG));
        assert_ne!(style_where(&buffer, "cb-001").bg, Some(SELECTED_BG));
    }

    /// `Enter` is advertised only under the cursor: always saying it is noise on every frame, and
    /// never saying it means nobody finds it.
    #[test]
    fn the_more_row_names_enter_only_under_the_cursor() {
        let mut app = beads_app(10);
        let rendered = body(&render(&app, 90, 60));
        assert!(
            rendered.iter().any(|l| l.contains("+2 more") && !l.contains("Enter")),
            "{rendered:#?}"
        );

        app.work_cursor = Some(app::WorkCursor::More("Unplanned"));
        let rendered = body(&render(&app, 90, 60));
        assert!(rendered.iter().any(|l| l.contains("+2 more — Enter")), "{rendered:#?}");

        app.expanded.insert("Unplanned");
        let rendered = body(&render(&app, 90, 60));
        assert!(rendered.iter().any(|l| l.contains("all 10 shown — Enter")), "{rendered:#?}");
        assert!(rendered.iter().any(|l| l.contains("cb-010")), "every row is drawn");
    }

    /// Both clauses are the navigator's own hands rather than the supervisor's, so both are shown
    /// on a read-only view, where `s`/`f`/`k` are not.
    #[test]
    fn the_priority_hint_is_shown_only_over_a_bead() {
        let mut app = beads_app(23);
        app.work_cursor = Some(app::WorkCursor::Bead("cb-001".into()));
        let header = lines(&render(&app, 140, 40))[0].clone();
        assert!(header.contains("0-4/+/-/u priority"), "{header}");
        assert!(!header.contains("Enter show all"), "{header}");
        assert!(!header.contains(" s start"), "a read-only view offers no lifecycle key");

        app.work_cursor = Some(app::WorkCursor::More("Unplanned"));
        let header = lines(&render(&app, 140, 40))[0].clone();
        assert!(!header.contains("priority"), "{header}");
    }

    #[test]
    fn the_enter_hint_is_shown_only_over_a_more_row() {
        let mut app = beads_app(23);
        app.work_cursor = Some(app::WorkCursor::More("Unplanned"));
        let header = lines(&render(&app, 140, 40))[0].clone();
        assert!(header.contains("Enter show all"), "{header}");

        app.work_cursor = Some(app::WorkCursor::Bead("cb-001".into()));
        let header = lines(&render(&app, 140, 40))[0].clone();
        assert!(!header.contains("Enter show all"), "{header}");
    }

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    // --- the pinned bead in the Session pane (cb-41r) ------------------------------------------

    fn pinned_app() -> App {
        let mut app = work_app(WorkBuckets {
            claimed: vec![bead("cb-41r", Some(2), "Enter on a bead opens it")],
            ..WorkBuckets::default()
        });
        app.selected = Some("Rogue".to_string());
        app.focus = PaneFocus::Work;
        while !matches!(app.work_cursor, Some(app::WorkCursor::Bead(_))) {
            app.on_key(
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                10,
                at(86_400),
            );
        }
        app
    }

    #[test]
    fn the_session_pane_draws_a_pinned_bead() {
        let mut app = pinned_app();
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 10, at(86_400));
        assert_eq!(app.focus, PaneFocus::Session);

        let rendered = lines(&render(&app, 140, 30));
        assert!(
            rendered.iter().any(|l| l.contains("cb-41r — P2 feature")),
            "{rendered:?}"
        );
        assert!(
            rendered.iter().any(|l| l.contains("[Tab leaves]")),
            "{rendered:?}"
        );
        assert!(
            rendered.iter().any(|l| l.contains("Enter on a bead opens it")),
            "{rendered:?}"
        );
        assert!(
            rendered.iter().any(|l| l.contains("open · feature · P2")),
            "the fields line: {rendered:?}"
        );
        assert!(
            rendered.iter().any(|l| l.contains("Reading cb-41r…")),
            "{rendered:?}"
        );
    }

    /// cb-lor: `Tab` to Fleet drops the pinned bead, and the pane draws the agent instead.
    #[test]
    fn fleet_focus_draws_the_agent_rather_than_the_pinned_bead() {
        let mut app = pinned_app();
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 10, at(86_400));
        assert_eq!(app.focus, PaneFocus::Session);
        live(&mut app, &["Rogue is building cb-lor"]);

        app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), 10, at(86_400));
        assert_eq!(app.focus, PaneFocus::Fleet);

        let rendered = lines(&render(&app, 140, 30));
        assert!(
            !rendered.iter().any(|l| l.contains("cb-41r — P2 feature")),
            "the bead's title is gone: {rendered:?}"
        );
        assert!(
            !rendered.iter().any(|l| l.contains("[Tab leaves]")),
            "{rendered:?}"
        );
        assert!(
            rendered.iter().any(|l| l.contains("Rogue is building cb-lor")),
            "the agent is drawn instead: {rendered:?}"
        );
    }

    #[test]
    fn a_pinned_bead_keeps_the_header_line() {
        let mut app = pinned_app();
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 10, at(86_400));
        app.set_session_view(SessionView::Live {
            lines: Vec::new(),
            cursor: (0, 0),
            back: 0,
        });

        let rendered = lines(&render(&app, 140, 30));
        assert!(
            !rendered[0].contains("has the keyboard"),
            "the child is invisible, so it does not hold the keyboard: {:?}",
            rendered[0]
        );
        assert!(rendered[0].contains("Tab/F1-F3 pane"), "{:?}", rendered[0]);
    }

    #[test]
    fn the_header_offers_enter_bead_only_on_a_bead_row_under_work_focus() {
        let mut app = work_app(WorkBuckets {
            claimed: vec![bead("cb-41r", Some(2), "Enter on a bead opens it")],
            unplanned: (1..=12)
                .map(|n| bead(&format!("cb-{n:02}"), Some(4), "backlog"))
                .collect(),
            ..WorkBuckets::default()
        });
        app.selected = Some("Rogue".to_string());
        app.focus = PaneFocus::Work;
        while !matches!(app.work_cursor, Some(app::WorkCursor::Bead(_))) {
            app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), 10, at(86_400));
        }
        let on_bead = lines(&render(&app, 160, 30));
        assert!(on_bead[0].contains("0-4/+/-/u priority"), "{:?}", on_bead[0]);
        assert!(on_bead[0].contains("Enter bead"), "{:?}", on_bead[0]);

        while !matches!(app.work_cursor, Some(app::WorkCursor::More(_))) {
            app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), 10, at(86_400));
        }
        let on_more = lines(&render(&app, 160, 30));
        assert!(on_more[0].contains("Enter show all"), "{:?}", on_more[0]);
        assert!(!on_more[0].contains("Enter bead"), "{:?}", on_more[0]);

        app.focus = PaneFocus::Fleet;
        let on_fleet = lines(&render(&app, 160, 30));
        assert!(!on_fleet[0].contains("Enter bead"), "{:?}", on_fleet[0]);
    }

    /// The third shortening step: when even the shortened hints do not fit, the cursor clauses go
    /// too and the lifecycle keys, refresh and quit survive — the rule the shortening states.
    /// cb-41r's `Enter bead` is what made a hundred-column header need it.
    #[test]
    fn the_cursor_clauses_are_the_last_thing_to_give_way() {
        let owned = SupervisionMode::ReadOnly(ReadOnlyReason::OwnedBy);
        let mut app = work_app(WorkBuckets {
            claimed: vec![bead("cb-41r", Some(2), "Enter on a bead opens it")],
            ..WorkBuckets::default()
        });
        app.selected = Some("Rogue".to_string());
        app.set_supervision(owned.clone());
        app.focus = PaneFocus::Work;
        while !matches!(app.work_cursor, Some(app::WorkCursor::Bead(_))) {
            app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), 10, at(86_400));
        }
        let used = supervision_title(&owned).width();

        // Wide: everything, the cursor clauses included.
        let wide = fit_hints(&hint_clauses(&app), used, 200);
        assert!(wide.contains("Enter bead"), "{wide:?}");
        assert!(wide.contains("Tab/F1-F3 pane"), "{wide:?}");

        // Narrow enough that even the shortened form will not fit: the clauses go, and the two
        // keys a navigator cannot guess from the screen stay.
        let narrow = fit_hints(&hint_clauses(&app), used, 100);
        assert!(!narrow.contains("Enter bead"), "{narrow:?}");
        assert!(!narrow.contains("0-4/+/-/u priority"), "{narrow:?}");
        assert!(narrow.contains("g refresh"), "{narrow:?}");
        assert!(narrow.contains("q/Esc/Ctrl-C quit"), "{narrow:?}");
    }

    const MOVE_PANE: HintClause =
        HintClause { text: "Tab/F1-F3 pane", rank: HintRank::Movement };
    const MOVE_SCROLL: HintClause =
        HintClause { text: "↑/↓/PgUp/PgDn move", rank: HintRank::Movement };
    const KEEP_LIFECYCLE: HintClause =
        HintClause { text: "s/f/k start·finish·kill", rank: HintRank::Kept };
    const CURSOR_ACT: HintClause = HintClause { text: "x act", rank: HintRank::Cursor };
    const CURSOR_BEAD: HintClause = HintClause { text: "Enter bead", rank: HintRank::Cursor };
    const KEEP_REFRESH: HintClause = HintClause { text: "g refresh", rank: HintRank::Kept };
    const KEEP_QUIT: HintClause = HintClause { text: "q/Esc/Ctrl-C quit", rank: HintRank::Kept };

    /// The one place header widths are asserted: every rank boundary, exact strings.
    ///
    /// Ranks give way WHOLE and in order — movement first, then the cursor clauses, and the kept
    /// clauses never. That is the rule the three literal format strings used to spell out three
    /// times, and it is why adding a hint is now a row rather than a width decision (cb-51u).
    #[test]
    fn the_hint_line_gives_way_by_rank() {
        let all = [
            MOVE_PANE,
            MOVE_SCROLL,
            KEEP_LIFECYCLE,
            CURSOR_ACT,
            CURSOR_BEAD,
            KEEP_REFRESH,
            KEEP_QUIT,
        ];
        let join = |clauses: &[HintClause]| -> String {
            clauses.iter().map(|c| format!(" | {}", c.text)).collect()
        };
        let full = join(&all);
        let no_movement = join(&[KEEP_LIFECYCLE, CURSOR_ACT, CURSOR_BEAD, KEEP_REFRESH, KEEP_QUIT]);
        let kept_only = join(&[KEEP_LIFECYCLE, KEEP_REFRESH, KEEP_QUIT]);
        let kept_list = [KEEP_LIFECYCLE, KEEP_REFRESH, KEEP_QUIT];

        let used = 20;
        let cases: Vec<(&str, &[HintClause], usize, usize, &str)> = vec![
            ("everything fits", &all, used, used + full.width(), &full),
            (
                "one cell too narrow for the full join",
                &all,
                used,
                used + full.width() - 1,
                &no_movement,
            ),
            (
                "exactly wide enough for the movement clauses to be gone",
                &all,
                used,
                used + no_movement.width(),
                &no_movement,
            ),
            (
                "one cell too narrow for that",
                &all,
                used,
                used + no_movement.width() - 1,
                &kept_only,
            ),
            (
                "narrower than even the kept join: the kept join anyway",
                &all,
                used,
                0,
                &kept_only,
            ),
            (
                "no movement and no cursor clauses: one string at every width",
                &kept_list,
                used,
                0,
                &kept_only,
            ),
            (
                "no movement and no cursor clauses, with room to spare",
                &kept_list,
                used,
                1000,
                &kept_only,
            ),
        ];
        for (label, clauses, used, width, expected) in cases {
            assert_eq!(fit_hints(clauses, used, width), expected, "{label}");
        }
    }

    /// What one screen's header costs at one width, and whether it fits.
    ///
    /// The measurement is production code (`HintClause::width`, `tier_width`, `hint_floor`); only
    /// the REPORT lives here, because it is read out of a failing assertion and nowhere else.
    struct HintBudget {
        label: &'static str,
        width: usize,
        used: usize,
        clauses: Vec<HintClause>,
        /// Each floor, and what the join at that floor costs.
        tiers: Vec<(HintRank, usize)>,
        /// The floor `fit_hints` settles on.
        chosen: HintRank,
        /// `used` plus the chosen tier's cost - the cells actually drawn.
        drawn: usize,
    }

    impl HintBudget {
        fn measure(
            label: &'static str,
            clauses: &[HintClause],
            used: usize,
            width: usize,
        ) -> Self {
            let tiers: Vec<(HintRank, usize)> = [
                HintRank::Optional,
                HintRank::Movement,
                HintRank::Cursor,
                HintRank::Kept,
            ]
            .into_iter()
            .map(|floor| (floor, tier_width(clauses, floor)))
            .collect();
            let chosen = hint_floor(clauses, used, width);
            let drawn = used + tier_width(clauses, chosen);
            Self { label, width, used, clauses: clauses.to_vec(), tiers, chosen, drawn }
        }

        /// Cells to spare; negative means the terminal truncates the line.
        fn slack(&self) -> isize {
            self.width as isize - self.drawn as isize
        }

        /// The whole arithmetic, for an assertion message.
        fn report(&self, required: HintRank) -> String {
            let mut out = format!(
                "{} at {} columns: the {:?} tier must survive.\n  title and state: {} cells\n",
                self.label, self.width, required, self.used
            );
            for (floor, _) in &self.tiers {
                let at_rank: Vec<String> = self
                    .clauses
                    .iter()
                    .filter(|clause| clause.rank == *floor)
                    .map(|clause| {
                        format!("\"{HINT_SEPARATOR}{}\" {}", clause.text, clause.width())
                    })
                    .collect();
                out.push_str(&format!(
                    "  {:<9} {}\n",
                    format!("{floor:?}"),
                    if at_rank.is_empty() { "(none)".to_string() } else { at_rank.join(", ") }
                ));
            }
            for (floor, cost) in &self.tiers {
                let drawn = self.used + cost;
                let slack = self.width as isize - drawn as isize;
                out.push_str(&format!(
                    "  {floor:?} tier: {drawn} of {} cells, {}\n",
                    self.width,
                    if slack < 0 {
                        format!("{} too many", -slack)
                    } else {
                        format!("{slack} to spare")
                    }
                ));
            }
            out.push_str(&format!(
                "  fit_hints settles on {:?}, so the clauses below it are not drawn.\n",
                self.chosen
            ));
            out.push_str("Shorten a clause, or give the new one a lower rank (see HintRank).");
            out
        }
    }

    /// The cells APP's header draws before its hints - the test-side twin of `header_line`'s own
    /// sum, through the same function it uses.
    fn header_used(app: &App) -> usize {
        header_state_spans(app).iter().map(|span| span.content.width()).sum()
    }

    /// The guard this bead exists to add: no screen loses a hint tier it has to keep, and no
    /// screen's line runs past its own terminal.
    ///
    /// The rows are the screens the three retrospectives actually broke, at the widths they broke
    /// at - cb-41r (99), cb-5kk (100, 160) and cb-xhu.4.2 (100) - rather than every fixture in
    /// this file. A guard nobody can read is one somebody deletes.
    #[test]
    fn no_screen_loses_a_required_hint_tier_at_its_own_width() {
        let mut owned = populated();
        owned.set_supervision(SupervisionMode::ReadOnly(ReadOnlyReason::OwnedBy));

        let mut stale = work_app(WorkBuckets {
            claimed: vec![bead("cb-123", Some(1), "Preserve session output")],
            ..WorkBuckets::default()
        });
        stale.finish_work_refresh(Err(bd_failure()), at(86_400 + 5));

        // `read-only` requires `Movement` and not `Optional`: the ordinary hundred-column screen
        // drops the optional tier, which is what
        // `the_ordinary_screen_keeps_every_hint_at_a_hundred_columns` has always asserted despite
        // its name.
        let rows: Vec<(&'static str, App, usize, HintRank)> = vec![
            ("starting", populated(), 100, HintRank::Movement),
            ("read-only, another window is driving", owned, 100, HintRank::Kept),
            ("supervising", supervising(), 100, HintRank::Kept),
            ("supervising, wide", supervising(), 200, HintRank::Movement),
            ("work focus, cursor on a bead", pinned_app(), 160, HintRank::Cursor),
            ("stale work", stale, 99, HintRank::Kept),
        ];

        for (label, app, width, required) in rows {
            let budget =
                HintBudget::measure(label, &hint_clauses(&app), header_used(&app), width);
            assert!(
                budget.chosen <= required,
                "{}",
                budget.report(required)
            );
            assert!(
                budget.slack() >= 0,
                "the terminal would cut this line in half (cb-41r)\n{}",
                budget.report(required)
            );
        }
    }

    /// The starting screen's remaining slack at a hundred columns, as a number.
    ///
    /// This PINS A MEASUREMENT, not a policy. All three sightings of the overflow were this
    /// screen, and the number is what a plan needs before it fixes a clause literal. If it
    /// changes, the report in the failure message carries the new one - putting it here and in
    /// the test's name is fine, as long as the change was deliberate.
    #[test]
    fn the_ordinary_screen_has_twelve_cells_of_slack_at_a_hundred_columns() {
        let app = populated();
        let budget = HintBudget::measure(
            "starting",
            &hint_clauses(&app),
            header_used(&app),
            HINT_BUDGET_COLUMNS,
        );
        // Two rather than cb-41r's one: `Cerebro — starting` is a cell shorter than the
        // `Cerebro — read-only` this screen said before cb-abs.2 collapsed the spellings. Twelve
        // since cb-lmk: `Tab/F1-F3 pane` is ten cells shorter than `Tab/Shift-Tab/F1-F3 pane`.
        assert_eq!(budget.slack(), 12, "{}", budget.report(HintRank::Movement));
    }

    /// An overspent budget says which clause, what it costs, and by how many cells the line is
    /// over - so the reader does not have to do the subtraction three retrospectives did by hand.
    #[test]
    fn an_overflowing_clause_is_named_with_its_cost() {
        let app = populated();
        let mut clauses = hint_clauses(&app);
        // A key this view does not have, so nobody can grep it up as a real hint - the convention
        // `a_new_clause_is_one_row_and_breaks_no_other_test` already set.
        let new = HintClause { text: "Ctrl-r reload", rank: HintRank::Movement };
        let first_kept = clauses
            .iter()
            .position(|clause| clause.rank == HintRank::Kept)
            .expect("the kept clauses are always offered");
        clauses.insert(first_kept, new);

        // The report quotes each clause; named here so the assertion below reads as one fragment.
        const QUOTE: char = '"';
        let used = header_used(&app);
        let over = (used + tier_width(&clauses, HintRank::Movement))
            .checked_sub(HINT_BUDGET_COLUMNS)
            .expect("the fabricated clause must overspend the budget for this test to mean anything");
        let budget = HintBudget::measure("read-only", &clauses, used, HINT_BUDGET_COLUMNS);
        let report = budget.report(HintRank::Movement);

        assert!(report.contains("Ctrl-r reload"), "{report}");
        assert!(
            report.contains(&format!("{QUOTE}{HINT_SEPARATOR}{}{QUOTE} {}", new.text, new.width())),
            "the offending clause carries its OWN width, beside itself: {report}"
        );
        assert!(report.contains(&format!("{over} too many")), "{report}");
        assert!(report.contains("the Movement tier must survive"), "{report}");
        assert!(
            report.contains(&format!("fit_hints settles on {:?}", budget.chosen)),
            "the report names the tier drawn instead: {report}"
        );
        assert!(budget.chosen > HintRank::Movement, "{report}");
    }

    /// `header_line` draws `header_state_spans` and then exactly one span of hints.
    ///
    /// That is what makes `used` the cells actually drawn before the hints (cb-51u), and it is
    /// what lets a test measure a screen's budget through the same function the header uses.
    #[test]
    fn the_header_draws_exactly_the_state_spans_it_measures() {
        let mut app = populated();
        app.notice = Some("pruned two worktrees".to_string());
        let state = header_state_spans(&app);
        let line = header_line(&app, 200);
        assert_eq!(
            line.spans.len(),
            state.len() + 1,
            "the hints are one span appended after the state spans: {:?}",
            line.spans
        );
        assert_eq!(line.spans[..state.len()], state[..]);
    }

    /// A clause costs its own text plus the `" | "` that leads it, in CELLS.
    ///
    /// Cells and not chars: `⇧`, `←` and `→` are multi-byte and the arithmetic the hint budget
    /// does is about what the terminal draws.
    #[test]
    fn a_clause_costs_its_text_and_its_separator() {
        assert_eq!(
            HintClause { text: "g refresh", rank: HintRank::Kept }.width(),
            " | g refresh".width()
        );
        let size = HintClause { text: "⇧←→ size", rank: HintRank::Optional };
        assert_eq!(size.width(), " | ⇧←→ size".width());
        assert_ne!(
            size.width(),
            " | ⇧←→ size".len(),
            "bytes are not cells, and the budget is cells"
        );
    }

    /// Which clauses each screen offers, in the order they are drawn, with their ranks.
    ///
    /// The order IS the behaviour: the lifecycle clause sits after `↑/↓/PgUp/PgDn move` and
    /// before `x act`, because that is where the literal string it replaces put it (cb-51u).
    #[test]
    fn the_clauses_a_screen_offers_are_ranked() {
        let refresh = HintClause { text: "g refresh", rank: HintRank::Kept };
        let retry = HintClause { text: "g retry", rank: HintRank::Kept };
        let quit = HintClause { text: "q/Esc/Ctrl-C quit", rank: HintRank::Kept };
        let pane = HintClause { text: "Tab/F1-F3 pane", rank: HintRank::Movement };
        let scroll = HintClause { text: "↑/↓/PgUp/PgDn move", rank: HintRank::Movement };
        // Unconditional (cb-xhu.4.2): the Health section is hidden on a healthy fleet, so the
        // header hint alone would leave `h` undiscoverable exactly when the fleet is fine. Its
        // own rank, dropped first and alone, so it costs no other clause anything.
        let health = HintClause { text: "h health", rank: HintRank::Optional };
        // Beside it, at the same rank and for the same reason (cb-bch.1): the chords always do
        // something, so the clause is unconditional, and `Optional` is what keeps it from
        // costing the movement tier anything.
        let size = HintClause { text: "⇧←→ size", rank: HintRank::Optional };

        assert_eq!(
            hint_clauses(&populated()),
            vec![pane, scroll, health, size, refresh, quit],
            "read-only, no findings, no cursor, no reachable session"
        );
        assert_eq!(
            hint_clauses(&supervising()),
            vec![
                pane,
                scroll,
                HintClause { text: "s/f/k start·finish·kill", rank: HintRank::Kept },
                health,
                size,
                refresh,
                quit
            ],
            "supervising"
        );

        let mut failed = populated();
        failed.finish_refresh(Err(failure()), at(86_400));
        assert_eq!(
            hint_clauses(&failed),
            vec![pane, scroll, health, size, retry, quit],
            "a failed pane asks for a retry rather than a refresh"
        );

        let mut work = work_app(WorkBuckets {
            claimed: vec![bead("cb-51u", Some(2), "header hints are ranked clauses")],
            unplanned: (1..=12)
                .map(|n| bead(&format!("cb-{n:02}"), Some(4), "backlog"))
                .collect(),
            ..WorkBuckets::default()
        });
        work.selected = Some("Rogue".to_string());
        work.focus = PaneFocus::Work;
        while !matches!(work.work_cursor, Some(app::WorkCursor::Bead(_))) {
            work.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), 10, at(86_400));
        }
        assert_eq!(
            hint_clauses(&work),
            vec![
                pane,
                scroll,
                HintClause { text: "a give", rank: HintRank::Optional },
                health,
                size,
                HintClause { text: "0-4/+/-/u priority", rank: HintRank::Cursor },
                HintClause { text: "Enter bead", rank: HintRank::Cursor },
                refresh,
                quit
            ],
            "the cursor on a bead row"
        );

        while !matches!(work.work_cursor, Some(app::WorkCursor::More(_))) {
            work.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), 10, at(86_400));
        }
        assert_eq!(
            hint_clauses(&work),
            vec![
                pane,
                scroll,
                health,
                size,
                HintClause { text: "Enter show all", rank: HintRank::Cursor },
                refresh,
                quit
            ],
            "the cursor on a +N more row"
        );

        let mut fleet_focus = populated();
        fleet_focus.selected = Some("Xavier".to_string());
        fleet_focus.set_session_view(SessionView::Live {
            lines: Vec::new(),
            cursor: (0, 0),
            back: 0,
        });
        fleet_focus.focus = PaneFocus::Fleet;
        assert_eq!(
            hint_clauses(&fleet_focus),
            vec![
                pane,
                scroll,
                health,
                size,
                HintClause { text: "Enter session", rank: HintRank::Cursor },
                refresh,
                quit
            ],
            "Fleet focus with a reachable session"
        );

        let findings = with_findings(vec![judged(
            Finding::Unassign { id: "cb-a".into(), priority: Some(2) },
            "unassign cb-a — Storm is not running",
        )]);
        assert!(
            hint_clauses(&findings)
                .contains(&HintClause { text: "x act", rank: HintRank::Cursor }),
            "a sweep finding offers `x act`"
        );
    }

    /// The bead's actual claim: a fourth hint is one row with a rank, and it breaks nothing.
    ///
    /// In the shape of `cerebro-test/a-sixth-sweep-is-one-row`. `Ctrl-r reload` is a key this view
    /// does not have, so nobody can mistake the fixture for a real hint or grep it up as one.
    #[test]
    fn a_new_clause_is_one_row_and_breaks_no_other_test() {
        let existing = hint_clauses(&supervising());
        let new = HintClause { text: "Ctrl-r reload", rank: HintRank::Cursor };
        let first_kept = existing
            .iter()
            .position(|clause| clause.rank == HintRank::Kept)
            .expect("the kept clauses are always offered");
        let mut clauses = existing.clone();
        clauses.insert(first_kept, new);

        let kept: Vec<&str> = clauses
            .iter()
            .filter(|clause| clause.rank == HintRank::Kept)
            .map(|clause| clause.text)
            .collect();
        let used = 20;
        let full = fit_hints(&clauses, used, 1000);
        assert!(full.contains("Ctrl-r reload"), "at a width that fits everything: {full:?}");

        // One cell too narrow for the full join: the OPTIONAL rank gave way first and alone
        // (cb-xhu.4.2), so both the movement hints and the new clause are still there.
        let no_optional = fit_hints(&clauses, used, used + full.width() - 1);
        assert!(no_optional.contains("Ctrl-r reload"), "{no_optional:?}");
        assert!(no_optional.contains("Tab/F1-F3 pane"), "{no_optional:?}");
        assert!(!no_optional.contains("h health"), "{no_optional:?}");

        // One cell narrower again: the movement rank gives way, and the new clause is still
        // there.
        let no_movement = fit_hints(&clauses, used, used + no_optional.width() - 1);
        assert!(no_movement.contains("Ctrl-r reload"), "{no_movement:?}");
        assert!(!no_movement.contains("Tab/F1-F3 pane"), "{no_movement:?}");

        // One cell narrower again: the cursor rank gives way, the new clause with it, and every
        // kept clause is there character for character.
        let bare = fit_hints(&clauses, used, used + no_movement.width() - 1);
        assert!(!bare.contains("Ctrl-r reload"), "{bare:?}");
        assert_eq!(
            bare,
            kept.iter().map(|text| format!(" | {text}")).collect::<String>(),
            "the kept clauses survive, in order and unaltered"
        );
    }

    // --- stuck rows (cb-ykz.2) ---------------------------------------------------------------

    /// A `working` row whose turn ended 8h49 ago. `now()` is `at(86_400)`.
    fn stuck_row() -> FleetRow {
        FleetRow {
            turn_ended: Some(now() - chrono::Duration::minutes(529)),
            ..working("Storm", "producer", "ci", "cb-ykz.2")
        }
    }

    #[test]
    fn a_stuck_row_says_stuck_in_the_for_column() {
        let mut app = App::new();
        app.finish_refresh(Ok(vec![stuck_row()]), now());

        // Below `SPLIT_COLUMNS`, so the Fleet pane has the whole width and the FOR column is drawn.
        let buffer = render(&app, 80, 24);
        let rendered = body(&buffer);
        let line = line_with(&rendered, "Storm");
        assert!(line.contains("stuck 8h49"), "{rendered:?}");
        assert!(!line.contains("18m 18m"), "the elapsed pair is gone: {rendered:?}");
        assert!(line.contains("cb-ykz.2"), "the BEAD cell still holds the id: {rendered:?}");
        assert!(line.starts_with('✗'), "{line:?}");
        assert_eq!(style_where(&buffer, "stuck 8h49").fg, Some(RED));
        assert_eq!(style_where(&buffer, "✗").fg, Some(RED));
    }

    #[test]
    fn a_narrow_stuck_row_says_stuck_in_the_bead_column() {
        // `LEFT_COLUMN`: the ordinary split-screen Fleet pane, where no FOR column is drawn.
        let mut app = App::new();
        app.finish_refresh(Ok(vec![stuck_row()]), now());

        let buffer = render(&app, 40, 24);
        let rendered = body(&buffer);
        let line = line_with(&rendered, "Storm");
        assert!(line.contains("stuck 8h49"), "{rendered:?}");
        assert!(!line.contains("cb-ykz.2"), "the bead id stands aside: {rendered:?}");
        assert!(line.contains("ci"), "the STATE cell is untouched: {rendered:?}");
        assert_eq!(style_where(&buffer, "stuck 8h49").fg, Some(RED));
    }

    #[test]
    fn the_bead_column_is_sized_for_a_stuck_row() {
        let rows = vec![stuck_row()];
        let narrow = columns(&rows, 40, &BTreeMap::new(), &BTreeMap::new(), &BTreeSet::new(), now(), &BTreeMap::new());
        assert!(
            narrow.bead >= "stuck 11h30".width(),
            "sized for the cell it draws, not for the bead id: {}",
            narrow.bead
        );
    }

    #[test]
    fn a_stuck_row_keeps_its_state_markers() {
        let mut app = App::new();
        app.finish_refresh(
            Ok(vec![FleetRow {
                sessions: 2,
                ..stuck_row()
            }]),
            now(),
        );
        app.set_flagged(["Storm".to_string()].into_iter().collect());

        let rendered = body(&render(&app, 80, 24));
        let line = line_with(&rendered, "Storm");
        assert!(line.contains("ci ■ ×2"), "the STATE cell is this bead's business: {line:?}");
    }

    #[test]
    fn an_ordinary_working_row_is_unchanged() {
        let mut app = App::new();
        app.finish_refresh(Ok(vec![working("Storm", "producer", "ci", "cb-ykz.2")]), now());

        let buffer = render(&app, 80, 24);
        let rendered = body(&buffer);
        let line = line_with(&rendered, "Storm");
        assert!(line.starts_with('●'), "{line:?}");
        assert!(line.contains("18m 18m"), "{rendered:?}");
        assert!(!line.contains("stuck"), "{rendered:?}");
        assert_eq!(style_where(&buffer, "●").fg, Some(GREEN));
    }

    #[test]
    fn a_selected_stuck_row_keeps_its_red() {
        let mut app = App::new();
        app.finish_refresh(Ok(vec![stuck_row()]), now());
        app.selected = Some("Storm".to_string());

        let buffer = render(&app, 80, 24);
        let cell = style_where(&buffer, "stuck 8h49");
        assert_eq!(cell.fg, Some(RED));
        assert_eq!(cell.bg, Some(SELECTED_BG), "red survives the selection band");
    }

    // --- fleet health on the screen (cb-xhu.4.2) -------------------------------------------------

    /// A Work pane whose health reader has answered with the approved mockup's own report.
    fn healthy_screen_app() -> App {
        let mut app = work_app(WorkBuckets {
            claimed: vec![bead("cb-41r", Some(2), "Enter on a bead opens it")],
            ..WorkBuckets::default()
        });
        app.selected = Some("Rogue".to_string());
        app.begin_health_refresh(std::time::Instant::now());
        app.finish_health_refresh(Ok(crate::model::mockup_report()), at(86_400));
        app
    }

    #[test]
    fn the_health_section_is_drawn_above_sweeps() {
        let app = healthy_screen_app();
        let rendered = lines(&render(&app, 140, 40));
        let header = rendered
            .iter()
            .position(|l| l.contains("Health 4"))
            .unwrap_or_else(|| panic!("{rendered:?}"));
        assert!(rendered[header].contains("h report"), "{:?}", rendered[header]);
        assert!(
            rendered[header + 1].contains("Psylocke asking 74m — cb-5kk"),
            "{:?}",
            rendered[header + 1]
        );
        // Above the queues, which is what `Claimed` heads.
        let claimed = rendered
            .iter()
            .position(|l| l.contains("Claimed"))
            .unwrap_or_else(|| panic!("{rendered:?}"));
        assert!(header < claimed, "{rendered:?}");
    }

    #[test]
    fn a_failed_health_read_with_rows_is_named_in_red_beside_its_header() {
        let mut app = healthy_screen_app();
        app.begin_health_refresh(std::time::Instant::now());
        app.finish_health_refresh(
            Err(crate::readers::ReadError::Invalid {
                source: "fleet-health".into(),
                message: "nope".into(),
            }),
            at(86_401),
        );
        let rendered = lines(&render(&app, 140, 40));
        assert!(
            rendered.iter().any(|l| l.contains("Health 4") && l.contains("fleet-health failed")),
            "{rendered:?}"
        );
    }

    #[test]
    fn the_pinned_health_report_fills_the_session_pane() {
        let mut app = healthy_screen_app();
        app.on_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE), 10, at(86_400));
        assert_eq!(app.focus, PaneFocus::Session);

        let rendered = lines(&render(&app, 140, 40));
        assert!(
            rendered.iter().any(|l| l.contains("Fleet health") && l.contains("[Tab leaves]")),
            "the pane's own title: {rendered:?}"
        );
        for text in [
            "Fleet health — last 24h",
            "2026-09-03T13:20:00Z → 2026-09-04T13:20:00Z",
            "Starts per name",
            "ceiling 8",
            "Xavier      15",
            "not counted (these roles hold no bead): Cerebro, Forge, Moira",
            "Running now",
            "long > 60m",
            "Disarmed or given up on",
            "nothing in the window",
        ] {
            assert!(rendered.iter().any(|l| l.contains(text)), "{text:?} in {rendered:?}");
        }
    }

    /// The stacked layout, where the whole screen is forty cells wide: no line pushes the pane
    /// border off its row.
    #[test]
    fn the_pinned_health_report_fits_a_narrow_pane() {
        let mut app = healthy_screen_app();
        app.on_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE), 10, at(86_400));
        let buffer = render(&app, 60, 40);
        for line in lines(&buffer) {
            assert!(line.width() <= 60, "{line:?}");
        }
    }

    #[test]
    fn the_health_hint_is_offered_and_gives_way_before_the_kept_keys() {
        // Offered on every screen, whatever the fleet's health: the section is hidden when the
        // fleet is fine, so the header hint alone would leave `h` undiscoverable exactly then.
        assert!(
            hint_clauses(&populated())
                .contains(&HintClause { text: "h health", rank: HintRank::Optional }),
            "a healthy fleet still offers it"
        );
        // And it costs the ordinary hundred-column screen nothing, which is the whole reason it
        // is `Optional` rather than the `Cursor` rank the plan named.
        let rendered = lines(&render(&populated(), 100, 20));
        for hint in ["Tab/F1-F3 pane", "↑/↓/PgUp/PgDn move", "g refresh"] {
            assert!(rendered[0].contains(hint), "{hint} survives it: {:?}", rendered[0]);
        }
    }

    /// The narrowest screen this view draws at all - 40 columns, the stacked layout - keeps every
    /// section header whole, note and all.
    ///
    /// This is the honest half of the finding-4 fix. Truncating `HealthBodyLine::Section` makes it
    /// consistent with every other line of the pane, but it CANNOT be exercised: ratatui clips a
    /// line to its area whatever we hand it, and the longest header (`Starts per name` plus
    /// `  ceiling 8`, 26 cells) fits the narrowest pane this view will draw. So what is asserted
    /// here is the opposite risk - that the truncation does not fire where it should not.
    #[test]
    fn the_narrowest_pane_keeps_a_health_section_header_whole() {
        let mut app = healthy_screen_app();
        app.on_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE), 10, at(86_400));
        for width in [40_u16, 60, 140] {
            let rendered = lines(&render(&app, width, 40));
            assert!(
                rendered.iter().any(|l| l.contains("Starts per name") && l.contains("ceiling 8")),
                "at {width}: {rendered:?}"
            );
            for line in &rendered {
                assert!(line.width() <= width as usize, "at {width}: {line:?}");
            }
        }
    }

    // --- cb-10d.5: the give list ---------------------------------------------------------------

    fn give_bead_row(id: &str, labels: &[&str]) -> Bead {
        Bead { labels: labels.iter().map(|l| l.to_string()).collect(), ..bead(id, Some(1), "work") }
    }

    fn give_app(open: bool) -> App {
        let mut app = App::new();
        for name in ["Rogue", "Storm", "Xavier"] {
            app.armed.insert(name.to_string());
        }
        app.finish_refresh(
            Ok(vec![
                row("Rogue", "producer", RowState::Dead),
                row("Storm", "producer", RowState::Dead),
                working("Cyclops", "producer", "build", "cb-9su"),
                row("Xavier", "ux", RowState::Dead),
            ]),
            at(86_400),
        );
        app.finish_work_refresh(
            Ok(WorkBuckets {
                planned: vec![give_bead_row("cb-44b", &["ux:agreed"]), give_bead_row("cb-55c", &["ux:agreed"])],
                ..WorkBuckets::default()
            }),
            at(86_400),
        );
        app.focus = app::PaneFocus::Work;
        app.work_cursor = Some(app::WorkCursor::Bead("cb-44b".into()));
        if open {
            app.open_give(20, now());
        }
        app
    }

    #[test]
    fn the_give_list_is_drawn_as_agreed() {
        let app = give_app(true);
        let buffer = render(&app, 100, 24);
        let rendered = lines(&buffer);
        assert!(rendered[0].contains("| Give cb-44b to…  ↑↓ Enter · Esc"), "{:?}", rendered[0]);
        assert_eq!(style_where(&buffer, "Give cb-44b").fg, Some(GOLD));
        let rows = body(&buffer);
        let at = rows.iter().position(|l| l.contains("cb-44b") && !l.contains("Give")).expect("the bead row");
        // The split Work pane is 38 cells inside, so the two widest rows are cut with `…`.
        let expected = [
            "    → Rogue    producer  standby",
            "      Storm    producer  standby",
            "      Cyclops  busy with cb-9su",
            "      Xavier   only designs unpla",
        ];
        for (offset, text) in expected.iter().enumerate() {
            assert!(rows[at + 1 + offset].starts_with(text), "{offset}: {:?}", rows[at + 1 + offset]);
        }
        assert!(rows[at + 5].contains("cb-55c"), "{:?}", rows[at + 5]);
        assert_eq!(style_where(&buffer, "→ Rogue").bg, Some(SELECTED_BG));
        assert!(style_where(&buffer, "Cyclops  busy").add_modifier.contains(Modifier::DIM));
        assert!(style_where(&buffer, "Xavier   only").add_modifier.contains(Modifier::DIM));
        assert!(!style_where(&buffer, "Storm    prod").add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn the_give_list_sits_in_the_stacked_work_pane_and_cuts_long_names() {
        let app = give_app(true);
        let buffer = render(&app, 60, 40);
        let rows = body(&buffer);
        let at = rows.iter().position(|l| l.contains("cb-44b") && !l.contains("Give")).expect("the bead row");
        assert!(rows[at + 1].starts_with("    → Rogue    producer  standby"), "{:?}", rows[at + 1]);
        assert!(rows[at + 4].starts_with("      Xavier   only designs unplanned work"), "{:?}", rows[at + 4]);
        let narrow = render(&app, 40, 40);
        assert!(body_has_cut_give_row(&narrow), "{:#?}", body(&narrow));
    }

    fn body_has_cut_give_row(buffer: &Buffer) -> bool {
        body(buffer).iter().any(|l| l.contains("Xavier") && l.trim_end().ends_with('…'))
    }

    #[test]
    fn a_give_is_hinted_only_on_a_bead() {
        let app = give_app(false);
        let clauses = hint_clauses(&app);
        let at = clauses.iter().position(|c| c.text == "a give").expect("a give on a bead");
        assert_eq!(clauses[at].rank, HintRank::Optional);
        assert_eq!(clauses[at + 1].text, "h health");
        let mut app = give_app(false);
        app.work_cursor = Some(app::WorkCursor::Finding("unassign:cb-a".into()));
        assert!(!hint_clauses(&app).iter().any(|c| c.text == "a give"));
    }
}
