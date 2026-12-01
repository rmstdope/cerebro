//! The Plan review page (cb-zeih.7): a builder's plan, parked for the navigator, read whole and
//! approved or amended before anybody builds it.
//!
//! Pure: keys in, a [`PlanAction`] out. The caller reads the plan (`PlanAction::Read`), writes the
//! decision through `scripts/plan-review` on the one write worker (`PlanAction::Decide`) and hands
//! each answer back through [`PlanReview::on_read`], [`PlanReview::on_recheck`] and
//! [`PlanReview::on_decided`]. What it draws is `ui::draw_plan_review`, from this alone.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

pub const HEADING: &str = "Plan review";
pub const ACTION_APPROVE: &str = "A Approve";
pub const ACTION_AMEND: &str = "M Amend";
pub const ACTION_RETURN: &str = "Esc Return to work list";
pub const ACTION_RETRY: &str = "R Try again";
pub const CONFIRM_TITLE: &str = "Approve this plan?";
pub const CONFIRM_BODY: &str = "Whoever builds it can begin with these details.";
pub const KEEP_REVIEWING: &str = "Keep reviewing";
pub const APPROVE_PLAN: &str = "Approve plan";
pub const AMEND_TITLE: &str = "Amend plan";
pub const CANCEL: &str = "Cancel";
pub const SAVE_AMENDMENT: &str = "Save amendment";
pub const LEAVE_TITLE: &str = "Leave without saving?";
pub const LEAVE_BODY: &str = "Your changes will be lost.";
pub const KEEP_EDITING: &str = "Keep editing";
pub const DISCARD_CHANGES: &str = "Discard changes";
pub const AMENDMENT_SAVED: &str = "Amendment saved — plan approved";
pub const LOADING_TITLE: &str = "Loading plan…";
pub const LOADING_BODY: &str = "The plan will appear here when it is ready.";
pub const EMPTY_TITLE: &str = "No plan to review yet";
pub const EMPTY_BODY: &str = "Your work is still here. Return to the work list and check again later.";
pub const RETURN_TO_LIST: &str = "Return to work list";
pub const FAILED_TITLE: &str = "Couldn't open this plan";
pub const FAILED_BODY: &str = "Your work is still here. Try again, or return to the work list.";
pub const TRY_AGAIN: &str = "Try again";
pub const CHANGED_TITLE: &str = "This plan changed while you were reading.";
pub const CHANGED_BODY: &str = "Reload it before approving or amending.";
pub const RELOAD_PLAN: &str = "Reload plan";
/// Said on the page, above its actions, when a decision could not be written.
pub const SAVE_FAILED: &str = "Couldn't save the plan decision";

/// How often the open plan is re-read, to notice a change made elsewhere.
pub const RECHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

/// What the page has to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanBody {
    Loading,
    Empty,
    Failed,
    Ready(String),
}

/// A control on the page that Tab reaches and Enter activates. `Document` is where the page opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageFocus {
    Document,
    Approve,
    Amend,
    Reload,
    TryAgain,
    Return,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialog {
    /// "Approve this plan?": `confirm` is whether Approve plan, not Keep reviewing, has focus.
    Approve { confirm: bool },
    /// "Leave without saving?": `discard` is whether Discard changes, not Keep editing, has focus.
    Leave { discard: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorFocus {
    Text,
    Cancel,
    Save,
}

/// The amendment being typed: the plan's own text, edited in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Editor {
    pub text: String,
    /// A byte offset into `text`, always on a char boundary.
    pub cursor: usize,
    pub focus: EditorFocus,
    original: String,
}

impl Editor {
    fn new(text: &str) -> Self {
        Self { text: text.to_string(), cursor: 0, focus: EditorFocus::Text, original: text.to_string() }
    }

    pub fn dirty(&self) -> bool {
        self.text != self.original
    }

    /// The cursor as (line, column in chars).
    pub fn cursor_line_col(&self) -> (usize, usize) {
        let before = &self.text[..self.cursor];
        let line = before.matches('\n').count();
        let col = before.rsplit('\n').next().unwrap_or("").chars().count();
        (line, col)
    }

    fn insert(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    fn backspace(&mut self) {
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
            self.text.remove(self.cursor);
        }
    }

    fn delete(&mut self) {
        if self.cursor < self.text.len() {
            self.text.remove(self.cursor);
        }
    }

    fn left(&mut self) {
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
        }
    }

    fn right(&mut self) {
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }

    fn line_start(&self, line: usize) -> usize {
        if line == 0 {
            return 0;
        }
        self.text.match_indices('\n').nth(line - 1).map(|(i, _)| i + 1).unwrap_or(self.text.len())
    }

    fn to_line(&mut self, line: usize, col: usize) {
        let start = self.line_start(line);
        let rest = &self.text[start..];
        let len = rest.find('\n').unwrap_or(rest.len());
        let offset: usize = rest[..len].chars().take(col).map(char::len_utf8).sum();
        self.cursor = start + offset;
    }

    fn vertical(&mut self, down: bool) {
        let (line, col) = self.cursor_line_col();
        let lines = self.text.matches('\n').count() + 1;
        let target = if down { line + 1 } else { line.wrapping_sub(1) };
        if target < lines {
            self.to_line(target, col);
        }
    }
}

/// What a key asks the caller to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanAction {
    None,
    /// Leave the page; the work list keeps the row that opened it.
    Close,
    /// Read the bead's plan, and hand it to [`PlanReview::on_read`].
    Read,
    /// Approve the wording in [`PlanReview::shown`], replaced first by `amended` when there is one.
    Decide { amended: Option<String> },
}

/// What `scripts/plan-review approve` answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanOutcome {
    Approved,
    Amended,
    /// The board's plan is not the one shown: nothing was written.
    Changed,
    Failed { message: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanReview {
    pub id: String,
    pub title: String,
    pub body: PlanBody,
    /// The board's plan differs from the one on screen; nothing may be decided on it.
    pub changed: bool,
    pub focus: PageFocus,
    pub scroll: usize,
    /// The document's viewport height, from the last frame drawn: a page for PgUp/PgDn.
    pub viewport: usize,
    pub dialog: Option<Dialog>,
    pub editor: Option<Editor>,
    /// A decision is being written; keys wait for its answer.
    pub saving: bool,
    /// Why the last decision could not be written.
    pub error: Option<String>,
}

impl PlanReview {
    /// The page for bead ID, loading: the caller reads the plan next.
    pub fn open(id: &str, title: &str) -> Self {
        Self {
            id: id.to_string(),
            title: title.to_string(),
            body: PlanBody::Loading,
            changed: false,
            focus: PageFocus::Document,
            scroll: 0,
            viewport: 1,
            dialog: None,
            editor: None,
            saving: false,
            error: None,
        }
    }

    /// The wording on screen, which is what a decision is about.
    pub fn shown(&self) -> Option<&str> {
        match &self.body {
            PlanBody::Ready(text) => Some(text),
            _ => None,
        }
    }

    /// Whether A and M may act: a plan on screen that is still the board's.
    pub fn decidable(&self) -> bool {
        self.shown().is_some() && !self.changed
    }

    /// Whether the open plan should be re-read to notice a change: read, unchanged, untouched.
    pub fn wants_recheck(&self) -> bool {
        self.decidable() && self.editor.is_none() && self.dialog.is_none() && !self.saving
    }

    /// The page's controls in Tab order, after the document.
    pub fn controls(&self) -> Vec<PageFocus> {
        match &self.body {
            PlanBody::Loading | PlanBody::Empty => vec![PageFocus::Return],
            PlanBody::Failed => vec![PageFocus::TryAgain, PageFocus::Return],
            PlanBody::Ready(_) if self.changed => vec![PageFocus::Reload, PageFocus::Return],
            PlanBody::Ready(_) => vec![PageFocus::Approve, PageFocus::Amend, PageFocus::Return],
        }
    }

    /// A read the caller asked for with `PlanAction::Read`: `Ok(None)` or blank text is no plan.
    pub fn on_read(&mut self, result: Result<Option<String>, String>) {
        self.body = match result {
            Ok(Some(text)) if !text.trim().is_empty() => PlanBody::Ready(text),
            Ok(_) => PlanBody::Empty,
            Err(_) => PlanBody::Failed,
        };
        self.changed = false;
        self.scroll = 0;
        self.focus = PageFocus::Document;
    }

    /// A background re-read of the open plan: different wording pauses every decision. A failed
    /// re-read says nothing about the plan, so it changes nothing.
    pub fn on_recheck(&mut self, result: Result<Option<String>, String>) {
        let Ok(now) = result else { return };
        if let Some(shown) = self.shown() {
            if now.as_deref().unwrap_or("") != shown {
                self.mark_changed();
            }
        }
    }

    fn mark_changed(&mut self) {
        self.changed = true;
        self.dialog = None;
        self.editor = None;
        if !self.controls().contains(&self.focus) {
            self.focus = PageFocus::Document;
        }
    }

    /// The answer to a `Decide`. True when the page is done and should close.
    pub fn on_decided(&mut self, outcome: &PlanOutcome) -> bool {
        self.saving = false;
        match outcome {
            PlanOutcome::Approved | PlanOutcome::Amended => true,
            PlanOutcome::Changed => {
                self.mark_changed();
                false
            }
            PlanOutcome::Failed { message } => {
                self.error = Some(message.clone());
                false
            }
        }
    }

    fn reload(&mut self) -> PlanAction {
        self.body = PlanBody::Loading;
        self.changed = false;
        self.error = None;
        self.focus = PageFocus::Document;
        PlanAction::Read
    }

    pub fn paste(&mut self, text: &str) {
        if self.saving || self.dialog.is_some() {
            return;
        }
        if let Some(editor) = self.editor.as_mut().filter(|e| e.focus == EditorFocus::Text) {
            editor.insert(&text.replace("\r\n", "\n").replace('\r', "\n"));
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> PlanAction {
        if key.kind == KeyEventKind::Release || self.saving {
            return PlanAction::None;
        }
        if let Some(dialog) = self.dialog {
            return self.dialog_key(dialog, key);
        }
        if self.editor.is_some() {
            return self.editor_key(key);
        }
        self.page_key(key)
    }

    fn dialog_key(&mut self, dialog: Dialog, key: KeyEvent) -> PlanAction {
        match (dialog, key.code) {
            (_, KeyCode::Esc) => self.dialog = None,
            (Dialog::Approve { confirm }, KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right) => {
                self.dialog = Some(Dialog::Approve { confirm: !confirm });
            }
            (Dialog::Leave { discard }, KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right) => {
                self.dialog = Some(Dialog::Leave { discard: !discard });
            }
            (Dialog::Approve { confirm: false }, KeyCode::Enter) => self.dialog = None,
            (Dialog::Approve { confirm: true }, KeyCode::Enter) => {
                self.dialog = None;
                self.saving = true;
                self.error = None;
                return PlanAction::Decide { amended: None };
            }
            (Dialog::Leave { discard: false }, KeyCode::Enter) => self.dialog = None,
            (Dialog::Leave { discard: true }, KeyCode::Enter) => {
                self.dialog = None;
                self.editor = None;
            }
            _ => {}
        }
        PlanAction::None
    }

    fn leave_editor(&mut self) {
        let dirty = self.editor.as_ref().is_some_and(Editor::dirty);
        if dirty {
            self.dialog = Some(Dialog::Leave { discard: false });
        } else {
            self.editor = None;
        }
    }

    fn editor_key(&mut self, key: KeyEvent) -> PlanAction {
        let editor = self.editor.as_mut().expect("editor_key runs with an editor");
        match key.code {
            KeyCode::Esc => self.leave_editor(),
            KeyCode::Tab => {
                editor.focus = match editor.focus {
                    EditorFocus::Text => EditorFocus::Cancel,
                    EditorFocus::Cancel => EditorFocus::Save,
                    EditorFocus::Save => EditorFocus::Text,
                }
            }
            KeyCode::BackTab => {
                editor.focus = match editor.focus {
                    EditorFocus::Text => EditorFocus::Save,
                    EditorFocus::Cancel => EditorFocus::Text,
                    EditorFocus::Save => EditorFocus::Cancel,
                }
            }
            KeyCode::Enter => match editor.focus {
                EditorFocus::Text => editor.insert("\n"),
                EditorFocus::Cancel => self.leave_editor(),
                EditorFocus::Save => {
                    if editor.text.trim().is_empty() {
                        return PlanAction::None;
                    }
                    let amended = editor.dirty().then(|| editor.text.clone());
                    self.saving = true;
                    self.error = None;
                    return PlanAction::Decide { amended };
                }
            },
            _ if editor.focus != EditorFocus::Text => {}
            KeyCode::Char(c)
                if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                editor.insert(c.encode_utf8(&mut [0; 4]));
            }
            KeyCode::Backspace => editor.backspace(),
            KeyCode::Delete => editor.delete(),
            KeyCode::Left => editor.left(),
            KeyCode::Right => editor.right(),
            KeyCode::Up => editor.vertical(false),
            KeyCode::Down => editor.vertical(true),
            KeyCode::Home => {
                let (line, _) = editor.cursor_line_col();
                editor.to_line(line, 0);
            }
            KeyCode::End => {
                let (line, _) = editor.cursor_line_col();
                editor.to_line(line, usize::MAX);
            }
            _ => {}
        }
        PlanAction::None
    }

    fn page_key(&mut self, key: KeyEvent) -> PlanAction {
        let loading = self.body == PlanBody::Loading;
        match key.code {
            KeyCode::Esc => return PlanAction::Close,
            KeyCode::Char('a' | 'A') if self.decidable() => {
                self.dialog = Some(Dialog::Approve { confirm: false });
            }
            KeyCode::Char('m' | 'M') if self.decidable() => {
                let text = self.shown().unwrap_or_default().to_string();
                self.editor = Some(Editor::new(&text));
            }
            KeyCode::Char('r' | 'R') if !loading && self.body != PlanBody::Empty => return self.reload(),
            KeyCode::Tab | KeyCode::BackTab => {
                let mut ring = vec![PageFocus::Document];
                ring.extend(self.controls());
                let at = ring.iter().position(|f| *f == self.focus).unwrap_or(0);
                let next = if key.code == KeyCode::Tab { at + 1 } else { at + ring.len() - 1 };
                self.focus = ring[next % ring.len()];
            }
            KeyCode::Enter => {
                return match self.focus {
                    PageFocus::Document => PlanAction::None,
                    PageFocus::Return => PlanAction::Close,
                    PageFocus::Approve => self.page_key(KeyEvent::from(KeyCode::Char('a'))),
                    PageFocus::Amend => self.page_key(KeyEvent::from(KeyCode::Char('m'))),
                    PageFocus::Reload | PageFocus::TryAgain => self.reload(),
                }
            }
            KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down => self.scroll += 1,
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(self.viewport.max(1)),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll += self.viewport.max(1),
            KeyCode::Home => self.scroll = 0,
            KeyCode::End => self.scroll = usize::MAX,
            _ => {}
        }
        PlanAction::None
    }

    /// The geometry of the frame just drawn: the document's line count and viewport height.
    pub fn note_geometry(&mut self, content_lines: usize, viewport_lines: usize) {
        self.viewport = viewport_lines.max(1);
        self.scroll = self.scroll.min(content_lines.saturating_sub(viewport_lines));
    }
}

/// The amendment's text broken into rows of at most WIDTH cells, every character kept (a plan's
/// indentation and blank lines included), and the cursor's (row, column) among them.
pub fn editor_rows(text: &str, cursor: usize, width: usize) -> (Vec<String>, (usize, usize)) {
    use unicode_width::UnicodeWidthChar;
    let width = width.max(1);
    let mut rows = vec![String::new()];
    let mut used = 0usize;
    let mut at = (0, 0);
    for (offset, ch) in text.char_indices() {
        if offset == cursor {
            at = (rows.len() - 1, used);
        }
        if ch == '\n' {
            rows.push(String::new());
            used = 0;
            continue;
        }
        let cells = ch.width().unwrap_or(0);
        if used + cells > width {
            rows.push(String::new());
            used = 0;
            if offset == cursor {
                at = (rows.len() - 1, 0);
            }
        }
        rows.last_mut().expect("never empty").push(ch);
        used += cells;
    }
    if cursor >= text.len() {
        at = if used >= width { (rows.len(), 0) } else { (rows.len() - 1, used) };
        if at.0 == rows.len() {
            rows.push(String::new());
        }
    }
    (rows, at)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAN: &str = "## Context\nWhy.\n\n## Increments\n1. First.";

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::from(code)
    }

    fn ready() -> PlanReview {
        let mut review = PlanReview::open("cb-x", "A bead");
        review.on_read(Ok(Some(PLAN.to_string())));
        review
    }

    fn typed(review: &mut PlanReview, text: &str) {
        for c in text.chars() {
            review.on_key(key(KeyCode::Char(c)));
        }
    }

    /// An empty plan offers only the way back, as agreed: `R` does nothing there.
    #[test]
    fn an_empty_plan_offers_only_the_way_back() {
        let mut review = PlanReview::open("cb-x", "A bead");
        review.on_read(Ok(None));
        assert_eq!(review.on_key(key(KeyCode::Char('r'))), PlanAction::None);
        assert_eq!(review.body, PlanBody::Empty);
        assert_eq!(review.on_key(key(KeyCode::Esc)), PlanAction::Close);
    }

    #[test]
    fn the_amendment_keeps_every_character_and_finds_its_cursor() {
        let (rows, at) = editor_rows("ab\n  cdef", 6, 3);
        assert_eq!(rows, ["ab", "  c", "def"]);
        assert_eq!(at, (2, 0), "the cursor before `d` sits on the wrapped row");
        assert_eq!(editor_rows("abc", 3, 3), (vec!["abc".into(), String::new()], (1, 0)));
        assert_eq!(editor_rows("", 0, 3), (vec![String::new()], (0, 0)));
        assert_eq!(editor_rows("a\n", 2, 3).1, (1, 0));
    }

    #[test]
    fn a_read_becomes_the_plan_the_empty_state_or_the_failure() {
        let review = ready();
        assert_eq!(review.body, PlanBody::Ready(PLAN.into()));
        assert_eq!(review.focus, PageFocus::Document, "the page opens at its heading and text");
        for empty in [Ok(None), Ok(Some("  \n".to_string()))] {
            let mut review = PlanReview::open("cb-x", "t");
            review.on_read(empty);
            assert_eq!(review.body, PlanBody::Empty);
            assert_eq!(review.controls(), vec![PageFocus::Return]);
        }
        let mut review = PlanReview::open("cb-x", "t");
        review.on_read(Err("bd failed".into()));
        assert_eq!(review.body, PlanBody::Failed);
    }

    #[test]
    fn loading_only_returns_to_the_work_list() {
        let mut review = PlanReview::open("cb-x", "t");
        for c in ['a', 'm', 'r'] {
            assert_eq!(review.on_key(key(KeyCode::Char(c))), PlanAction::None);
        }
        assert!(review.dialog.is_none() && review.editor.is_none());
        assert_eq!(review.on_key(key(KeyCode::Esc)), PlanAction::Close);
    }

    #[test]
    fn a_failed_read_retries_on_the_page() {
        let mut review = PlanReview::open("cb-x", "t");
        review.on_read(Err("no".into()));
        assert_eq!(review.on_key(key(KeyCode::Char('a'))), PlanAction::None);
        assert_eq!(review.on_key(key(KeyCode::Char('r'))), PlanAction::Read);
        assert_eq!(review.body, PlanBody::Loading);
        review.on_read(Err("no".into()));
        review.on_key(key(KeyCode::Tab));
        assert_eq!(review.focus, PageFocus::TryAgain);
        assert_eq!(review.on_key(key(KeyCode::Enter)), PlanAction::Read);
    }

    #[test]
    fn approval_is_confirmed_with_keep_reviewing_focused_first() {
        let mut review = ready();
        assert_eq!(review.on_key(key(KeyCode::Char('a'))), PlanAction::None);
        assert_eq!(review.dialog, Some(Dialog::Approve { confirm: false }));
        assert_eq!(review.on_key(key(KeyCode::Enter)), PlanAction::None, "Enter on Keep reviewing");
        assert_eq!(review.dialog, None);
        review.on_key(key(KeyCode::Char('A')));
        review.on_key(key(KeyCode::Esc));
        assert_eq!(review.dialog, None, "Esc cancels");
        review.on_key(key(KeyCode::Char('a')));
        review.on_key(key(KeyCode::Tab));
        assert_eq!(review.on_key(key(KeyCode::Enter)), PlanAction::Decide { amended: None });
        assert!(review.saving);
        assert_eq!(review.on_key(key(KeyCode::Esc)), PlanAction::None, "keys wait for the write");
        assert!(review.on_decided(&PlanOutcome::Approved));
    }

    #[test]
    fn tab_reaches_the_page_controls_and_enter_activates_them() {
        let mut review = ready();
        review.on_key(key(KeyCode::Tab));
        assert_eq!(review.focus, PageFocus::Approve);
        review.on_key(key(KeyCode::Tab));
        assert_eq!(review.focus, PageFocus::Amend);
        review.on_key(key(KeyCode::Enter));
        assert!(review.editor.is_some());
        review.on_key(key(KeyCode::Esc));
        review.on_key(key(KeyCode::Tab));
        assert_eq!(review.focus, PageFocus::Return);
        assert_eq!(review.on_key(key(KeyCode::Enter)), PlanAction::Close);
        review.on_key(key(KeyCode::Tab));
        assert_eq!(review.focus, PageFocus::Document, "Tab wraps to the document");
    }

    #[test]
    fn an_amendment_types_shortcuts_as_text_and_saves_as_the_approved_plan() {
        let mut review = ready();
        review.on_key(key(KeyCode::Char('m')));
        typed(&mut review, "AMR ");
        review.on_key(key(KeyCode::Enter));
        let editor = review.editor.as_ref().unwrap();
        assert!(editor.text.starts_with("AMR \n## Context"), "{:?}", editor.text);
        assert!(review.dialog.is_none());
        review.on_key(key(KeyCode::Tab));
        review.on_key(key(KeyCode::Tab));
        let action = review.on_key(key(KeyCode::Enter));
        assert_eq!(action, PlanAction::Decide { amended: Some(format!("AMR \n{PLAN}")) });
    }

    #[test]
    fn leaving_an_amendment_asks_only_when_something_was_typed() {
        let mut review = ready();
        review.on_key(key(KeyCode::Char('m')));
        review.on_key(key(KeyCode::Esc));
        assert!(review.editor.is_none() && review.dialog.is_none(), "no edits: straight back");

        review.on_key(key(KeyCode::Char('m')));
        typed(&mut review, "x");
        review.on_key(key(KeyCode::Esc));
        assert_eq!(review.dialog, Some(Dialog::Leave { discard: false }));
        review.on_key(key(KeyCode::Enter));
        assert_eq!(review.editor.as_ref().unwrap().text, format!("x{PLAN}"), "Keep editing keeps it");

        review.on_key(key(KeyCode::Tab));
        review.on_key(key(KeyCode::Enter));
        assert_eq!(review.dialog, Some(Dialog::Leave { discard: false }), "Cancel asks too");
        review.on_key(key(KeyCode::Tab));
        assert_eq!(review.on_key(key(KeyCode::Enter)), PlanAction::None);
        assert!(review.editor.is_none(), "Discard changes returns to the plan");
        assert_eq!(review.body, PlanBody::Ready(PLAN.into()), "nothing written");
    }

    #[test]
    fn saving_unchanged_text_approves_it_and_blank_text_is_refused() {
        let mut review = ready();
        review.on_key(key(KeyCode::Char('m')));
        review.on_key(key(KeyCode::BackTab));
        assert_eq!(review.on_key(key(KeyCode::Enter)), PlanAction::Decide { amended: None });

        let mut review = ready();
        review.on_key(key(KeyCode::Char('m')));
        review.editor.as_mut().unwrap().text = " \n".into();
        review.editor.as_mut().unwrap().cursor = 0;
        review.on_key(key(KeyCode::BackTab));
        assert_eq!(review.on_key(key(KeyCode::Enter)), PlanAction::None);
        assert!(!review.saving);
    }

    #[test]
    fn a_changed_plan_pauses_decisions_until_it_is_reloaded() {
        let mut review = ready();
        assert!(review.wants_recheck());
        review.on_recheck(Ok(Some(PLAN.into())));
        assert!(!review.changed);
        review.on_recheck(Err("bd timed out".into()));
        assert!(!review.changed, "a failed re-read says nothing about the plan");
        review.on_recheck(Ok(Some("new".into())));
        assert!(review.changed);
        assert_eq!(review.on_key(key(KeyCode::Char('a'))), PlanAction::None);
        assert_eq!(review.on_key(key(KeyCode::Char('m'))), PlanAction::None);
        assert!(review.dialog.is_none() && review.editor.is_none());
        assert_eq!(review.controls(), vec![PageFocus::Reload, PageFocus::Return]);
        review.on_key(key(KeyCode::Tab));
        assert_eq!(review.on_key(key(KeyCode::Enter)), PlanAction::Read);
        review.on_read(Ok(Some("new".into())));
        assert!(review.decidable());
    }

    #[test]
    fn a_save_refused_as_changed_shows_the_changed_state_and_a_failure_stays() {
        let mut review = ready();
        review.on_key(key(KeyCode::Char('m')));
        typed(&mut review, "x");
        review.on_key(key(KeyCode::BackTab));
        assert!(matches!(review.on_key(key(KeyCode::Enter)), PlanAction::Decide { .. }));
        assert!(!review.on_decided(&PlanOutcome::Changed));
        assert!(review.changed && review.editor.is_none());

        let mut review = ready();
        review.on_key(key(KeyCode::Char('m')));
        typed(&mut review, "x");
        review.on_key(key(KeyCode::BackTab));
        review.on_key(key(KeyCode::Enter));
        assert!(!review.on_decided(&PlanOutcome::Failed { message: "bd refused".into() }));
        assert_eq!(review.error.as_deref(), Some("bd refused"));
        assert_eq!(review.editor.as_ref().unwrap().text, format!("x{PLAN}"), "the edit is kept");
        assert!(review.on_decided(&PlanOutcome::Amended));
    }

    #[test]
    fn the_editor_moves_by_line_and_pastes_as_text() {
        let mut review = ready();
        review.on_key(key(KeyCode::Char('m')));
        review.on_key(key(KeyCode::Down));
        review.on_key(key(KeyCode::End));
        assert_eq!(review.editor.as_ref().unwrap().cursor_line_col(), (1, 4));
        review.paste("a\r\nb");
        review.on_key(key(KeyCode::Backspace));
        review.on_key(key(KeyCode::Backspace));
        review.on_key(key(KeyCode::Up));
        review.on_key(key(KeyCode::Home));
        review.on_key(key(KeyCode::Delete));
        assert_eq!(review.editor.as_ref().unwrap().text, "# Context\nWhy.a\n\n## Increments\n1. First.");
    }

    #[test]
    fn the_document_scrolls_within_the_drawn_geometry() {
        let mut review = ready();
        review.note_geometry(50, 10);
        review.on_key(key(KeyCode::PageDown));
        assert_eq!(review.scroll, 10);
        review.on_key(key(KeyCode::End));
        review.note_geometry(50, 10);
        assert_eq!(review.scroll, 40);
        review.on_key(key(KeyCode::Home));
        assert_eq!(review.scroll, 0);
    }
}
