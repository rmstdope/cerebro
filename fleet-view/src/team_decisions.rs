//! Team decisions (cb-zeih.1): the changes to the project's rule documents waiting on the
//! navigator, and the screen they are decided on.
//!
//! `scripts/rules-gate` records each change a pull request makes to `.cerebro/architecture.md`,
//! `.cerebro/security.md` or `.cerebro/test-architecture.md` as
//! `.cerebro/state/rule-changes/<fingerprint>.json`, and `ship` merges a rules change only once
//! `.cerebro/state/rule-decisions.jsonl` holds an approval of that fingerprint. This module is the
//! pure half of the view: what the two files say ([`derive`]) and what a key does on the screen
//! ([`DecisionsView`]). The reads and the one append are `readers`'; drawing is `ui`'s.

use chrono::{DateTime, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::Deserialize;

use crate::app::PaneContent;

/// How many decided changes the empty queue shows under `Recently decided`.
pub const RECENT: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    /// Anything but a map update: shipping waits for the navigator's approval.
    Rules,
    /// Only the architecture map changed: the team sees it, nobody has to click.
    Map,
}

/// One change to the rule documents, as `rules-gate` recorded it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Change {
    pub fingerprint: String,
    pub kind: ChangeKind,
    pub pr: u64,
    pub head: String,
    #[serde(default)]
    pub bead: String,
    pub files: Vec<String>,
    pub diff: String,
    #[serde(default)]
    pub lines: u64,
    pub at: DateTime<Utc>,
    /// When `rules-gate` last met this change after meeting another on the same pull request: a
    /// pull request that went back to an earlier text. Absent until that happens.
    #[serde(default)]
    pub seen: Option<DateTime<Utc>>,
}

impl Change {
    /// The last time this change was the pull request's: what "newest" means for supersession and
    /// for the order the queue is drawn in.
    pub fn sighted(&self) -> DateTime<Utc> {
        self.seen.map_or(self.at, |seen| seen.max(self.at))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Approved,
    Requested(String),
    /// A map update opened by the navigator.
    Seen,
}

/// One line of `rule-decisions.jsonl`.
#[derive(Clone, Debug, PartialEq)]
pub struct DecisionRecord {
    pub at: DateTime<Utc>,
    pub fingerprint: String,
    pub verdict: Verdict,
}

/// A change and the decision that settled it.
#[derive(Clone, Debug, PartialEq)]
pub struct Decided {
    pub change: Change,
    pub record: DecisionRecord,
}

/// What the two files say: the waiting changes in the order the screen lists them, and every
/// decided one, newest decision first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuleQueue {
    pub rules: Vec<Change>,
    pub maps: Vec<Change>,
    pub decided: Vec<Decided>,
}

impl RuleQueue {
    /// The count beside the queue: every rules change waiting, and every map update not yet opened.
    pub fn count(&self) -> usize {
        self.rules.len() + self.maps.len()
    }

    /// The waiting changes in list order: rules first, then map updates, newest first in each.
    pub fn waiting(&self) -> impl Iterator<Item = &Change> {
        self.rules.iter().chain(self.maps.iter())
    }

    pub fn recent(&self) -> &[Decided] {
        &self.decided[..self.decided.len().min(RECENT)]
    }

    fn find(&self, fingerprint: &str) -> Option<Shown<'_>> {
        if let Some(change) = self.waiting().find(|c| c.fingerprint == fingerprint) {
            return Some(Shown::Waiting(change));
        }
        self.decided
            .iter()
            .find(|d| d.change.fingerprint == fingerprint)
            .map(Shown::Decided)
    }
}

/// The change the detail shows, and whether it still waits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shown<'a> {
    Waiting(&'a Change),
    Decided(&'a Decided),
}

impl<'a> Shown<'a> {
    pub fn change(self) -> &'a Change {
        match self {
            Self::Waiting(change) => change,
            Self::Decided(decided) => &decided.change,
        }
    }
}

/// The queue the two files make. A rules change is settled by its newest `approved` or `requested`
/// line, a map update by any line at all. An undecided change for a pull request that has a newer
/// change since is gone: only the newest can still merge.
pub fn derive(mut changes: Vec<Change>, decisions: &[DecisionRecord]) -> RuleQueue {
    changes.sort_by(|a, b| b.sighted().cmp(&a.sighted()).then_with(|| a.fingerprint.cmp(&b.fingerprint)));
    let mut queue = RuleQueue::default();
    let mut newest_for_pr = std::collections::BTreeSet::new();
    for change in changes {
        let newest = newest_for_pr.insert(change.pr);
        let settled = decisions
            .iter()
            .rev()
            .find(|r| {
                r.fingerprint == change.fingerprint
                    && match change.kind {
                        ChangeKind::Rules => !matches!(r.verdict, Verdict::Seen),
                        ChangeKind::Map => true,
                    }
            })
            .cloned();
        match (settled, change.kind) {
            (Some(record), _) => queue.decided.push(Decided { change, record }),
            (None, _) if !newest => {}
            (None, ChangeKind::Rules) => queue.rules.push(change),
            (None, ChangeKind::Map) => queue.maps.push(change),
        }
    }
    queue.decided.sort_by(|a, b| b.record.at.cmp(&a.record.at));
    queue
}

#[derive(Deserialize)]
struct RawDecision {
    at: DateTime<Utc>,
    fingerprint: String,
    decision: String,
    #[serde(default)]
    reason: String,
}

/// The lines of `rule-decisions.jsonl` this view understands; any other line is skipped, which can
/// only hide a decision and so never lets a change through.
pub fn parse_decisions(text: &str) -> Vec<DecisionRecord> {
    text.lines()
        .filter_map(|line| serde_json::from_str::<RawDecision>(line).ok())
        .filter_map(|raw| {
            let verdict = match raw.decision.as_str() {
                "approved" => Verdict::Approved,
                "requested" => Verdict::Requested(raw.reason),
                "seen" => Verdict::Seen,
                _ => return None,
            };
            Some(DecisionRecord { at: raw.at, fingerprint: raw.fingerprint, verdict })
        })
        .collect()
}

pub fn parse_change(text: &str) -> Result<Change, String> {
    serde_json::from_str(text).map_err(|e| e.to_string())
}

/// The line `readers::append_rule_decision` writes.
pub fn decision_line(record: &DecisionRecord) -> String {
    let (decision, reason) = match &record.verdict {
        Verdict::Approved => ("approved", ""),
        Verdict::Requested(reason) => ("requested", reason.as_str()),
        Verdict::Seen => ("seen", ""),
    };
    serde_json::json!({
        "at": record.at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "fingerprint": record.fingerprint,
        "decision": decision,
        "reason": reason,
    })
    .to_string()
}

/// What a change is called in the list: which documents it touches.
pub fn label(change: &Change) -> String {
    let names: Vec<&str> = change
        .files
        .iter()
        .map(|file| match file.rsplit('/').next().unwrap_or(file) {
            "security.md" => "Security rules",
            "test-architecture.md" => "Test architecture rules",
            "architecture.md" if change.kind == ChangeKind::Map => "System map",
            "architecture.md" => "Architecture rules",
            _ => "Rules",
        })
        .collect();
    names.join(" + ")
}

/// The words the screen says after a decision, or when one could not be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    Approved,
    Requested,
    SendFailed,
}

impl Notice {
    pub fn text(self) -> &'static str {
        match self {
            Self::Approved => "Rules approved. This change can move ahead.",
            Self::Requested => {
                "Change requested. Your note is sent, and this change appears under \u{201c}Recently decided.\u{201d}"
            }
            Self::SendFailed => "Couldn't send your request. Nothing has changed. Try again.",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewFocus {
    #[default]
    List,
    Detail,
    Request,
    History,
}

/// What a key on the screen asks the caller to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewAction {
    None,
    Close,
    Refresh,
    /// Append this decision, stamped with the caller's clock, then hand the result to
    /// [`DecisionsView::recorded`].
    Record { fingerprint: String, verdict: Verdict },
}

/// The Team decisions screen. Its selection outlives closing it, so `D` brings the navigator back
/// to where they were.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DecisionsView {
    pub open: bool,
    /// Opened with `F4` from a live session: Esc gives the keyboard back to it.
    pub from_session: bool,
    pub focus: ViewFocus,
    /// The waiting change the list has selected, by fingerprint so a refresh keeps it.
    pub selected: Option<String>,
    /// The decided change `View all decisions` has selected.
    pub history_selected: Option<String>,
    /// The change the detail shows.
    pub detail: Option<String>,
    /// Whether the detail was opened from the full history, which Esc goes back to.
    pub detail_from_history: bool,
    pub detail_scroll: usize,
    pub draft: String,
    pub notice: Option<Notice>,
}

fn select_step(items: &[&str], current: Option<&str>, down: bool) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let at = current.and_then(|fp| items.iter().position(|i| *i == fp));
    let next = match (at, down) {
        (None, _) => 0,
        (Some(i), true) => (i + 1).min(items.len() - 1),
        (Some(i), false) => i.saturating_sub(1),
    };
    Some(items[next].to_string())
}

impl DecisionsView {
    pub fn open(&mut self, from_session: bool) {
        self.open = true;
        self.from_session = from_session;
        self.focus = ViewFocus::List;
        self.detail = None;
        self.notice = None;
    }

    /// The waiting change the list shows as selected: the remembered one while it still waits,
    /// else the first.
    pub fn selected_in<'a>(&self, queue: &'a RuleQueue) -> Option<&'a Change> {
        let remembered = self.selected.as_deref();
        queue
            .waiting()
            .find(|c| Some(c.fingerprint.as_str()) == remembered)
            .or_else(|| queue.waiting().next())
    }

    pub fn history_selected_in<'a>(&self, queue: &'a RuleQueue) -> Option<&'a Decided> {
        let remembered = self.history_selected.as_deref();
        queue
            .decided
            .iter()
            .find(|d| Some(d.change.fingerprint.as_str()) == remembered)
            .or_else(|| queue.decided.first())
    }

    /// The change the detail shows, if it is still in the files.
    pub fn shown<'a>(&self, queue: &'a RuleQueue) -> Option<Shown<'a>> {
        self.detail.as_deref().and_then(|fp| queue.find(fp))
    }

    /// Whether `Approve rules` and `Ask for a change` apply to what the detail shows.
    pub fn decidable(&self, queue: &RuleQueue) -> bool {
        matches!(self.shown(queue), Some(Shown::Waiting(c)) if c.kind == ChangeKind::Rules)
    }

    pub fn on_key(&mut self, key: KeyEvent, content: &PaneContent<RuleQueue>) -> ViewAction {
        let fresh = matches!(content, PaneContent::Fresh { .. });
        let empty = RuleQueue::default();
        let queue = content.value().unwrap_or(&empty);
        if self.focus == ViewFocus::Request {
            return self.request_key(key, queue, fresh);
        }
        if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return ViewAction::None;
        }
        match (self.focus, key.code) {
            (_, KeyCode::Char('g')) => ViewAction::Refresh,
            (ViewFocus::List, KeyCode::Esc) => {
                self.open = false;
                ViewAction::Close
            }
            (ViewFocus::List, KeyCode::Up | KeyCode::Down) => {
                let items: Vec<&str> = queue.waiting().map(|c| c.fingerprint.as_str()).collect();
                let current = self.selected_in(queue).map(|c| c.fingerprint.as_str());
                self.selected = select_step(&items, current, key.code == KeyCode::Down);
                self.notice = None;
                ViewAction::None
            }
            (ViewFocus::List, KeyCode::Enter) => {
                let Some(change) = self.selected_in(queue) else { return ViewAction::None };
                self.selected = Some(change.fingerprint.clone());
                self.show(change.fingerprint.clone(), false);
                if change.kind == ChangeKind::Map && fresh {
                    return ViewAction::Record {
                        fingerprint: change.fingerprint.clone(),
                        verdict: Verdict::Seen,
                    };
                }
                ViewAction::None
            }
            (ViewFocus::List | ViewFocus::Detail, KeyCode::Char('v')) => {
                self.focus = ViewFocus::History;
                self.notice = None;
                ViewAction::None
            }
            (ViewFocus::History, KeyCode::Esc) => {
                self.focus = ViewFocus::List;
                ViewAction::None
            }
            (ViewFocus::History, KeyCode::Up | KeyCode::Down) => {
                let items: Vec<&str> =
                    queue.decided.iter().map(|d| d.change.fingerprint.as_str()).collect();
                let current = self.history_selected_in(queue).map(|d| d.change.fingerprint.as_str());
                self.history_selected = select_step(&items, current, key.code == KeyCode::Down);
                ViewAction::None
            }
            (ViewFocus::History, KeyCode::Enter) => {
                if let Some(decided) = self.history_selected_in(queue) {
                    let fp = decided.change.fingerprint.clone();
                    self.history_selected = Some(fp.clone());
                    self.show(fp, true);
                }
                ViewAction::None
            }
            (ViewFocus::Detail, KeyCode::Esc) => {
                self.focus = if self.detail_from_history { ViewFocus::History } else { ViewFocus::List };
                self.detail = None;
                ViewAction::None
            }
            (ViewFocus::Detail, KeyCode::Up) => {
                self.detail_scroll = self.detail_scroll.saturating_sub(1);
                ViewAction::None
            }
            (ViewFocus::Detail, KeyCode::Down) => {
                self.detail_scroll += 1;
                ViewAction::None
            }
            (ViewFocus::Detail, KeyCode::PageUp) => {
                self.detail_scroll = self.detail_scroll.saturating_sub(10);
                ViewAction::None
            }
            (ViewFocus::Detail, KeyCode::PageDown) => {
                self.detail_scroll += 10;
                ViewAction::None
            }
            (ViewFocus::Detail, KeyCode::Char('a')) if fresh && self.decidable(queue) => {
                self.notice = None;
                ViewAction::Record {
                    fingerprint: self.detail.clone().unwrap_or_default(),
                    verdict: Verdict::Approved,
                }
            }
            (ViewFocus::Detail, KeyCode::Char('c')) if fresh && self.decidable(queue) => {
                self.focus = ViewFocus::Request;
                self.draft.clear();
                self.notice = None;
                ViewAction::None
            }
            _ => ViewAction::None,
        }
    }

    fn show(&mut self, fingerprint: String, from_history: bool) {
        self.detail = Some(fingerprint);
        self.detail_from_history = from_history;
        self.detail_scroll = 0;
        self.focus = ViewFocus::Detail;
        self.notice = None;
    }

    fn request_key(&mut self, key: KeyEvent, queue: &RuleQueue, fresh: bool) -> ViewAction {
        match key.code {
            KeyCode::Esc => {
                self.focus = ViewFocus::Detail;
                self.draft.clear();
                self.notice = None;
                ViewAction::None
            }
            KeyCode::Enter => {
                let reason = self.draft.trim();
                if reason.is_empty() || !fresh || !self.decidable(queue) {
                    return ViewAction::None;
                }
                ViewAction::Record {
                    fingerprint: self.detail.clone().unwrap_or_default(),
                    verdict: Verdict::Requested(reason.to_string()),
                }
            }
            KeyCode::Backspace => {
                self.draft.pop();
                ViewAction::None
            }
            KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                self.draft.push(c);
                ViewAction::None
            }
            _ => ViewAction::None,
        }
    }

    /// Text pasted while the request box has the keyboard, one line.
    pub fn paste(&mut self, text: &str) {
        if self.open && self.focus == ViewFocus::Request {
            self.draft.extend(text.chars().map(|c| if c.is_control() { ' ' } else { c }));
        }
    }

    /// The result of a `Record` the caller carried out. A decision that was written leaves the
    /// detail for the list, saying so; one that was not keeps everything, the note included.
    pub fn recorded(&mut self, verdict: &Verdict, result: Result<(), String>) {
        match (verdict, result) {
            (Verdict::Seen, _) => {}
            (Verdict::Approved, Ok(())) => self.decided(Notice::Approved),
            (Verdict::Requested(_), Ok(())) => self.decided(Notice::Requested),
            (_, Err(_)) => self.notice = Some(Notice::SendFailed),
        }
    }

    fn decided(&mut self, notice: Notice) {
        self.focus = ViewFocus::List;
        self.detail = None;
        self.selected = None;
        self.draft.clear();
        self.notice = Some(notice);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minute: u32) -> DateTime<Utc> {
        format!("2026-12-01T10:{minute:02}:00Z").parse().unwrap()
    }
    fn change(fp: &str, kind: ChangeKind, pr: u64, minute: u32) -> Change {
        Change {
            fingerprint: fp.into(),
            kind,
            pr,
            head: "h".into(),
            bead: "cb-x".into(),
            files: vec![if kind == ChangeKind::Map { ".cerebro/architecture.md" } else { ".cerebro/security.md" }.into()],
            diff: "+- a rule".into(),
            lines: 1,
            at: at(minute),
            seen: None,
        }
    }
    fn record(fp: &str, verdict: Verdict, minute: u32) -> DecisionRecord {
        DecisionRecord { at: at(minute), fingerprint: fp.into(), verdict }
    }
    fn fps(changes: &[Change]) -> Vec<&str> {
        changes.iter().map(|c| c.fingerprint.as_str()).collect()
    }
    fn fresh(queue: RuleQueue) -> PaneContent<RuleQueue> {
        PaneContent::Fresh { value: queue, read_at: at(0) }
    }
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// A pull request that goes back to an earlier text is that earlier change again: the gate
    /// stamps it `seen` when it meets it anew, and it is the one the queue shows (review of #642).
    #[test]
    fn a_change_sighted_again_is_the_pull_requests_newest() {
        let mut back = change("a", ChangeKind::Rules, 7, 1);
        back.seen = Some(at(9));
        let queue = derive(
            vec![back, change("b", ChangeKind::Rules, 7, 5)],
            &[record("b", Verdict::Requested("no".into()), 6)],
        );
        assert_eq!(fps(&queue.rules), ["a"], "the change ship is waiting on is on the screen");
        assert_eq!(queue.count(), 1);
    }

    #[test]
    fn rules_come_before_maps_newest_first_and_the_count_is_what_waits() {
        let queue = derive(
            vec![
                change("m1", ChangeKind::Map, 1, 1),
                change("r1", ChangeKind::Rules, 2, 2),
                change("m2", ChangeKind::Map, 3, 5),
                change("r2", ChangeKind::Rules, 4, 4),
            ],
            &[],
        );
        assert_eq!(fps(&queue.rules), ["r2", "r1"]);
        assert_eq!(fps(&queue.maps), ["m2", "m1"]);
        assert_eq!(queue.count(), 4);
    }

    #[test]
    fn a_rules_change_is_settled_by_its_newest_decision_and_never_by_seen() {
        let changes = vec![change("r1", ChangeKind::Rules, 1, 1), change("r2", ChangeKind::Rules, 2, 1)];
        let queue = derive(
            changes,
            &[
                record("r1", Verdict::Seen, 2),
                record("r2", Verdict::Requested("why".into()), 2),
                record("r2", Verdict::Approved, 3),
            ],
        );
        assert_eq!(fps(&queue.rules), ["r1"]);
        assert_eq!(queue.decided.len(), 1);
        assert_eq!(queue.decided[0].record.verdict, Verdict::Approved);
    }

    #[test]
    fn a_map_update_is_counted_until_opened_and_then_kept_in_history() {
        let changes = vec![change("m1", ChangeKind::Map, 1, 1)];
        assert_eq!(derive(changes.clone(), &[]).count(), 1);
        let queue = derive(changes, &[record("m1", Verdict::Seen, 2)]);
        assert_eq!(queue.count(), 0);
        assert_eq!(queue.decided[0].change.fingerprint, "m1");
    }

    #[test]
    fn a_later_edit_replaces_an_undecided_change_but_not_a_decided_one() {
        let queue = derive(
            vec![
                change("old", ChangeKind::Rules, 7, 1),
                change("new", ChangeKind::Rules, 7, 3),
                change("approved", ChangeKind::Rules, 7, 0),
            ],
            &[record("approved", Verdict::Approved, 1)],
        );
        assert_eq!(fps(&queue.rules), ["new"]);
        assert_eq!(queue.decided[0].change.fingerprint, "approved");
    }

    #[test]
    fn decided_changes_are_newest_decision_first_and_recent_is_five() {
        let changes: Vec<Change> = (0..7).map(|i| change(&format!("r{i}"), ChangeKind::Rules, i, 1)).collect();
        let records: Vec<DecisionRecord> =
            (0..7).map(|i| record(&format!("r{i}"), Verdict::Approved, 10 + i as u32)).collect();
        let queue = derive(changes, &records);
        assert_eq!(queue.decided[0].change.fingerprint, "r6");
        assert_eq!(queue.recent().len(), RECENT);
        assert_eq!(queue.decided.len(), 7);
    }

    #[test]
    fn decision_lines_round_trip_and_bad_lines_are_skipped() {
        let records = [
            record("a", Verdict::Approved, 1),
            record("b", Verdict::Requested("Say \"which\"\nstore".into()), 2),
            record("c", Verdict::Seen, 3),
        ];
        let mut text: String = records.iter().map(|r| decision_line(r) + "\n").collect();
        text.push_str("not json\n{\"at\":\"2026-12-01T10:00:00Z\",\"fingerprint\":\"d\",\"decision\":\"maybe\"}\n");
        assert_eq!(parse_decisions(&text), records);
    }

    #[test]
    fn a_change_is_named_by_the_documents_it_touches() {
        let mut c = change("x", ChangeKind::Rules, 1, 1);
        c.files = vec![".cerebro/architecture.md".into(), ".cerebro/security.md".into()];
        assert_eq!(label(&c), "Architecture rules + Security rules");
        c.files = vec![".cerebro/test-architecture.md".into()];
        assert_eq!(label(&c), "Test architecture rules");
        assert_eq!(label(&change("m", ChangeKind::Map, 1, 1)), "System map");
    }

    fn two_rules_and_a_map() -> PaneContent<RuleQueue> {
        fresh(derive(
            vec![
                change("r1", ChangeKind::Rules, 1, 2),
                change("r2", ChangeKind::Rules, 2, 1),
                change("m1", ChangeKind::Map, 3, 3),
            ],
            &[],
        ))
    }

    #[test]
    fn arrows_choose_enter_opens_and_esc_returns_to_the_same_selection() {
        let content = two_rules_and_a_map();
        let mut view = DecisionsView::default();
        view.open(false);
        view.on_key(key(KeyCode::Down), &content);
        view.on_key(key(KeyCode::Down), &content);
        view.on_key(key(KeyCode::Down), &content);
        assert_eq!(view.selected.as_deref(), Some("m1"));
        view.on_key(key(KeyCode::Up), &content);
        assert_eq!(view.on_key(key(KeyCode::Enter), &content), ViewAction::None);
        assert_eq!((view.focus, view.detail.as_deref()), (ViewFocus::Detail, Some("r2")));
        view.on_key(key(KeyCode::Esc), &content);
        assert_eq!((view.focus, view.selected.as_deref()), (ViewFocus::List, Some("r2")));
        assert_eq!(view.on_key(key(KeyCode::Esc), &content), ViewAction::Close);
        assert!(!view.open);
        view.open(false);
        assert_eq!(view.selected_in(content.value().unwrap()).unwrap().fingerprint, "r2");
    }

    #[test]
    fn opening_a_map_update_marks_it_seen() {
        let content = fresh(derive(vec![change("m1", ChangeKind::Map, 3, 3)], &[]));
        let mut view = DecisionsView::default();
        view.open(false);
        assert_eq!(
            view.on_key(key(KeyCode::Enter), &content),
            ViewAction::Record { fingerprint: "m1".into(), verdict: Verdict::Seen }
        );
        assert_eq!(view.on_key(key(KeyCode::Char('a')), &content), ViewAction::None);
        view.recorded(&Verdict::Seen, Err("disk full".into()));
        assert_eq!((view.notice, view.focus), (None, ViewFocus::Detail));
    }

    #[test]
    fn approve_records_that_exact_change_and_returns_to_the_list() {
        let content = two_rules_and_a_map();
        let mut view = DecisionsView::default();
        view.open(false);
        view.on_key(key(KeyCode::Enter), &content);
        let action = view.on_key(key(KeyCode::Char('a')), &content);
        assert_eq!(action, ViewAction::Record { fingerprint: "r1".into(), verdict: Verdict::Approved });
        view.recorded(&Verdict::Approved, Ok(()));
        assert_eq!((view.focus, view.notice), (ViewFocus::List, Some(Notice::Approved)));
    }

    #[test]
    fn a_request_needs_a_reason_and_cancel_writes_nothing() {
        let content = two_rules_and_a_map();
        let mut view = DecisionsView::default();
        view.open(false);
        view.on_key(key(KeyCode::Enter), &content);
        view.on_key(key(KeyCode::Char('c')), &content);
        assert_eq!(view.focus, ViewFocus::Request);
        view.on_key(key(KeyCode::Char(' ')), &content);
        assert_eq!(view.on_key(key(KeyCode::Enter), &content), ViewAction::None);
        view.on_key(key(KeyCode::Esc), &content);
        assert_eq!((view.focus, view.draft.as_str()), (ViewFocus::Detail, ""));
        view.on_key(key(KeyCode::Char('c')), &content);
        for c in "Nox".chars() {
            view.on_key(key(KeyCode::Char(c)), &content);
        }
        view.on_key(key(KeyCode::Backspace), &content);
        view.paste("t\nyet");
        let action = view.on_key(key(KeyCode::Enter), &content);
        assert_eq!(
            action,
            ViewAction::Record { fingerprint: "r1".into(), verdict: Verdict::Requested("Not yet".into()) }
        );
    }

    #[test]
    fn a_request_that_cannot_be_sent_stays_open_with_its_note() {
        let content = two_rules_and_a_map();
        let mut view = DecisionsView::default();
        view.open(false);
        view.on_key(key(KeyCode::Enter), &content);
        view.on_key(key(KeyCode::Char('c')), &content);
        view.on_key(key(KeyCode::Char('x')), &content);
        let verdict = Verdict::Requested("x".into());
        view.recorded(&verdict, Err("read-only".into()));
        assert_eq!((view.focus, view.draft.as_str()), (ViewFocus::Request, "x"));
        assert_eq!(view.notice, Some(Notice::SendFailed));
        view.recorded(&verdict, Ok(()));
        assert_eq!((view.focus, view.notice), (ViewFocus::List, Some(Notice::Requested)));
        assert!(view.draft.is_empty());
    }

    #[test]
    fn a_stale_list_takes_no_decision() {
        let PaneContent::Fresh { value, read_at } = two_rules_and_a_map() else { unreachable!() };
        let stale = PaneContent::Stale { value, read_at, failed_at: at(5), error: "x".into() };
        let mut view = DecisionsView::default();
        view.open(false);
        view.on_key(key(KeyCode::Enter), &stale);
        assert_eq!(view.focus, ViewFocus::Detail);
        assert_eq!(view.on_key(key(KeyCode::Char('a')), &stale), ViewAction::None);
        view.on_key(key(KeyCode::Char('c')), &stale);
        assert_eq!(view.focus, ViewFocus::Detail);
        assert_eq!(view.on_key(key(KeyCode::Char('g')), &stale), ViewAction::Refresh);
    }

    #[test]
    fn the_full_history_opens_a_past_decision_read_only() {
        let content = fresh(derive(
            vec![change("r1", ChangeKind::Rules, 1, 1), change("r2", ChangeKind::Rules, 2, 1)],
            &[record("r1", Verdict::Approved, 2), record("r2", Verdict::Approved, 3)],
        ));
        let mut view = DecisionsView::default();
        view.open(false);
        view.on_key(key(KeyCode::Char('v')), &content);
        view.on_key(key(KeyCode::Down), &content);
        view.on_key(key(KeyCode::Down), &content);
        view.on_key(key(KeyCode::Enter), &content);
        assert_eq!(view.detail.as_deref(), Some("r1"));
        assert!(!view.decidable(content.value().unwrap()));
        assert_eq!(view.on_key(key(KeyCode::Char('a')), &content), ViewAction::None);
        view.on_key(key(KeyCode::Esc), &content);
        assert_eq!(view.focus, ViewFocus::History);
        view.on_key(key(KeyCode::Esc), &content);
        assert_eq!(view.focus, ViewFocus::List);
    }
}
