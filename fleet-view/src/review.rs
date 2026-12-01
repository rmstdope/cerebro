//! The navigator's implementation review (cb-zeih.6): which shipping beads wait on them, what each
//! row says, and the send-back comment editor. Pure: no file, no program, no clock.
//!
//! `scripts/ship` labels a bead `impl:review` when `scripts/review-needed impl` says the navigator
//! decides, and merges only once `metadata.impl_approved` names the head it would merge
//! (`ship_head`). `scripts/impl-review` writes either decision. Every sentence the navigator reads
//! about a review is spelled once, here.
//!
//! An epic waits here too (cb-zeih.9): the close walk labels it `epic:review` instead of closing
//! it, and the navigator approves or sends it back on the page `scripts/epic-review-page` serves,
//! never from the view.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::labels::{EPIC_REVIEW_LABEL, IMPL_REVIEW_LABEL, SHIP_LABEL};
use crate::model::Bead;

pub const SECTION: &str = "Needs your review";
pub const NOTHING: &str = "Nothing needs your review.";
pub const LOADING: &str = "Loading reviews...";
pub const UNREADABLE: &str = "Couldn't load reviews. Try again with g.";
pub const STALE: &str = "Showing the last successful read \u{2014} decisions unavailable.";
pub const NOT_READY: &str = "Evidence isn't ready. Approval unavailable.";
pub const OPEN_FAILED: &str = "Couldn't open evidence. Try again with o.";
pub const EMPTY_COMMENT: &str = "Enter a comment before sending.";
pub const NO_DECISION: &str = "No decision needed. A new change will need your review.";
pub const OPEN: &str = "o open evidence";
pub const OPEN_NEW: &str = "o open new evidence";
pub const APPROVE: &str = "v approve";
pub const SEND_BACK: &str = "r send back";
pub const SEND_KEY: &str = "F2 Send";
pub const CANCEL_KEY: &str = "Esc Cancel";
pub const EPIC_EVIDENCE: &str = "Evidence for the whole epic";
pub const OPEN_EPIC: &str = "o Review evidence";
pub const EPIC_DECIDED_THERE: &str = "Approve or send back from the review page.";

/// The seven characters of a commit the navigator reads.
pub fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

pub fn evidence_for(head: &str) -> String {
    format!("Evidence for {}", short(head))
}

pub fn approve_prompt(id: &str, head: &str) -> String {
    format!("Approve {id} at {}?  y / n", short(head))
}

pub fn send_title(id: &str) -> String {
    format!("Send {id} back")
}

pub fn saving(id: &str) -> String {
    format!("Saving decision for {id}...")
}

pub fn sent(id: &str) -> String {
    format!("{id} sent back with your comment.")
}

pub fn save_failed(id: &str) -> String {
    format!("Couldn't save the decision for {id}. Try again.")
}

pub fn approved(head: &str) -> String {
    format!("Approved {} \u{2014} waiting to merge", short(head))
}

pub fn changed(old: &str, new: &str) -> String {
    format!("Changed since approval of {} \u{2014} review {}", short(old), short(new))
}

pub fn changed_while(id: &str) -> String {
    format!("{id} changed while you were deciding. No decision saved; review the new evidence.")
}

/// A saved decision whose `bd dolt push` failed: the decision stands, other machines lag.
pub fn unpushed(text: &str) -> String {
    format!("{text} (bd dolt push failed \u{2014} other machines will not see this yet)")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewState {
    /// Waiting on a first decision for this hand-over.
    Decide,
    /// Waiting on a decision, after the navigator approved an earlier head.
    Changed { approved: String },
    /// Approved at the head `ship` holds: nothing to decide, waiting to merge.
    Approved,
    /// An open epic waiting on the review of its rolled-up evidence, decided on its own page.
    Epic,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Review {
    pub id: String,
    /// `metadata.ship_head`: the version the evidence and any decision cover.
    pub head: String,
    pub state: ReviewState,
    /// `metadata.impl_evidence == "yes"`: `ship` found the evidence committed at `head`.
    pub evidence_ready: bool,
}

impl Review {
    /// The `--since` the evidence page is opened with: what changed after the earlier approval.
    pub fn since(&self) -> Option<&str> {
        match &self.state {
            ReviewState::Changed { approved } => Some(approved),
            _ => None,
        }
    }

    /// Whether a decision may be made: an approved head has none left to make.
    pub fn decidable(&self) -> bool {
        self.state != ReviewState::Approved
    }

    /// The suffix an unselected row carries.
    pub fn suffix(&self) -> &'static str {
        match self.state {
            ReviewState::Decide => "review",
            ReviewState::Changed { .. } => "changed",
            ReviewState::Approved => "approved",
            ReviewState::Epic => "epic review",
        }
    }
}

fn sha(value: Option<&serde_json::Value>) -> Option<String> {
    let text = value?.as_str()?;
    (text.len() >= 7 && text.len() <= 40 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| text.to_string())
}

/// This bead's review, or `None` when it is not waiting on the navigator nor approved by them at
/// the head `ship` holds. A merged bead is closed, so it leaves the section by its status.
pub fn review_of(bead: &Bead) -> Option<Review> {
    if bead.issue_type == "epic" {
        let waiting = bead.status == "open" && bead.labels.iter().any(|l| l == EPIC_REVIEW_LABEL);
        return waiting.then(|| Review {
            id: bead.id.clone(),
            head: String::new(),
            state: ReviewState::Epic,
            evidence_ready: true,
        });
    }
    if bead.status != "in_progress" || !bead.labels.iter().any(|l| l == SHIP_LABEL) {
        return None;
    }
    let head = sha(bead.metadata.get("ship_head"))?;
    let approved = sha(bead.metadata.get("impl_approved"));
    let state = if bead.labels.iter().any(|l| l == IMPL_REVIEW_LABEL) {
        match approved {
            Some(approved) if approved != head => ReviewState::Changed { approved },
            _ => ReviewState::Decide,
        }
    } else if approved.as_deref() == Some(head.as_str()) {
        ReviewState::Approved
    } else {
        return None;
    };
    let evidence_ready = bead.metadata.get("impl_evidence").and_then(|v| v.as_str()) == Some("yes");
    Some(Review { id: bead.id.clone(), head, state, evidence_ready })
}

/// The navigator's decision, as `scripts/impl-review` takes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewDecision {
    Approve,
    SendBack { comment: String },
}

/// What one decision came to, already worded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewOutcome {
    Saved { text: String },
    /// The bead moved on from the head decided on (exit 4): nothing was saved.
    Changed { text: String },
    /// Approval asked of a head without evidence (exit 5): nothing was saved.
    NotReady { text: String },
    Failed { text: String },
}

impl ReviewOutcome {
    pub fn text(&self) -> &str {
        match self {
            Self::Saved { text } | Self::Changed { text } | Self::NotReady { text } | Self::Failed { text } => text,
        }
    }
}

/// The send-back comment, open under its review row. It owns the keyboard while open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommentEditor {
    pub id: String,
    pub head: String,
    pub text: String,
    /// The editor's own line under its keys: an empty send, or a failed save.
    pub message: Option<String>,
    /// A send is in flight: keys wait for its answer.
    pub saving: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorAction {
    None,
    Cancel,
    Send(String),
}

impl CommentEditor {
    pub fn new(id: &str, head: &str, draft: String) -> Self {
        Self { id: id.to_string(), head: head.to_string(), text: draft, message: None, saving: false }
    }

    /// One keystroke. `F2` sends - only here, while the editor is open - `Esc` cancels, `Enter`
    /// adds a line. A blank comment is refused in place, with the focus left in the editor.
    pub fn on_key(&mut self, key: KeyEvent) -> EditorAction {
        if key.kind == KeyEventKind::Release || self.saving {
            return EditorAction::None;
        }
        match key.code {
            KeyCode::Esc => EditorAction::Cancel,
            KeyCode::F(2) => {
                if self.text.trim().is_empty() {
                    self.message = Some(EMPTY_COMMENT.to_string());
                    EditorAction::None
                } else {
                    self.message = None;
                    self.saving = true;
                    EditorAction::Send(self.text.clone())
                }
            }
            KeyCode::Enter => {
                self.text.push('\n');
                EditorAction::None
            }
            KeyCode::Backspace => {
                self.text.pop();
                EditorAction::None
            }
            KeyCode::Char(c)
                if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.text.push(c);
                EditorAction::None
            }
            _ => EditorAction::None,
        }
    }

    pub fn paste(&mut self, text: &str) {
        if !self.saving {
            self.text.push_str(&text.replace("\r\n", "\n").replace('\r', "\n"));
        }
    }

    /// The comment's lines as drawn, the last carrying the cursor.
    pub fn lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self.text.split('\n').map(str::to_string).collect();
        if let Some(last) = lines.last_mut() {
            last.push('_');
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HEAD: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
    const OLD: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f001234567";

    fn bead(labels: &[&str], metadata: serde_json::Value) -> Bead {
        Bead {
            id: "cb-123".into(),
            title: "Improve the release summary".into(),
            status: "in_progress".into(),
            issue_type: "feature".into(),
            labels: labels.iter().map(|l| l.to_string()).collect(),
            priority: Some(2),
            updated_at: None,
            assignee: Some("ship".into()),
            metadata,
            external_ref: None,
        }
    }

    #[test]
    fn a_bead_is_a_review_while_it_waits_or_is_approved_at_the_shipping_head() {
        let waiting = bead(&["shipping", "impl:review"], json!({"ship_head": HEAD, "impl_evidence": "yes"}));
        assert_eq!(
            review_of(&waiting),
            Some(Review { id: "cb-123".into(), head: HEAD.into(), state: ReviewState::Decide, evidence_ready: true })
        );
        let changed = bead(&["shipping", "impl:review"], json!({"ship_head": HEAD, "impl_approved": OLD, "impl_evidence": "no"}));
        let review = review_of(&changed).unwrap();
        assert_eq!(review.state, ReviewState::Changed { approved: OLD.into() });
        assert_eq!(review.since(), Some(OLD));
        assert!(!review.evidence_ready);
        let approved = bead(&["shipping"], json!({"ship_head": HEAD, "impl_approved": HEAD}));
        let review = review_of(&approved).unwrap();
        assert_eq!(review.state, ReviewState::Approved);
        assert!(!review.decidable());
        assert_eq!(review.since(), None);
    }

    #[test]
    fn anything_else_is_no_review() {
        for (labels, metadata, status) in [
            (vec!["shipping"], json!({"ship_head": HEAD}), "in_progress"),
            (vec!["shipping"], json!({"ship_head": HEAD, "impl_approved": OLD}), "in_progress"),
            (vec!["impl:review"], json!({"ship_head": HEAD}), "in_progress"),
            (vec!["shipping", "impl:review"], json!({}), "in_progress"),
            (vec!["shipping", "impl:review"], json!({"ship_head": "not-a-sha"}), "in_progress"),
            (vec!["shipping", "impl:review"], json!({"ship_head": HEAD}), "closed"),
        ] {
            let b = Bead { status: status.into(), ..bead(&labels, metadata.clone()) };
            assert_eq!(review_of(&b), None, "{labels:?} {metadata} {status}");
        }
    }

    /// An open epic labelled `epic:review` waits on the navigator's review of its rolled-up
    /// evidence (cb-zeih.9): no head and no evidence flag of its own, since the page reads both.
    #[test]
    fn an_open_epic_waiting_on_its_review_is_an_epic_review() {
        let epic = |status: &str, labels: &[&str]| Bead {
            status: status.into(),
            issue_type: "epic".into(),
            assignee: None,
            ..bead(labels, json!({}))
        };
        let review = review_of(&epic("open", &["epic:review"])).unwrap();
        assert_eq!(
            review,
            Review { id: "cb-123".into(), head: String::new(), state: ReviewState::Epic, evidence_ready: true }
        );
        assert_eq!(review.suffix(), "epic review");
        assert_eq!(review.since(), None);
        assert_eq!(review_of(&epic("open", &[])), None);
        assert_eq!(review_of(&epic("closed", &["epic:review"])), None);
        let feature = Bead { status: "open".into(), ..bead(&["epic:review"], json!({})) };
        assert_eq!(review_of(&feature), None, "only an epic waits on an epic review");
    }

    #[test]
    fn the_words_are_the_agreed_ones() {
        assert_eq!(evidence_for(HEAD), "Evidence for a1b2c3d");
        assert_eq!(approve_prompt("cb-123", HEAD), "Approve cb-123 at a1b2c3d?  y / n");
        assert_eq!(send_title("cb-123"), "Send cb-123 back");
        assert_eq!(saving("cb-123"), "Saving decision for cb-123...");
        assert_eq!(sent("cb-123"), "cb-123 sent back with your comment.");
        assert_eq!(save_failed("cb-123"), "Couldn't save the decision for cb-123. Try again.");
        assert_eq!(approved(HEAD), "Approved a1b2c3d — waiting to merge");
        assert_eq!(changed(OLD, HEAD), "Changed since approval of 0f1e2d3 — review a1b2c3d");
        assert_eq!(
            changed_while("cb-123"),
            "cb-123 changed while you were deciding. No decision saved; review the new evidence."
        );
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn the_editor_takes_lines_refuses_a_blank_send_and_sends_once() {
        let mut editor = CommentEditor::new("cb-123", HEAD, String::new());
        assert_eq!(editor.on_key(key(KeyCode::F(2))), EditorAction::None);
        assert_eq!(editor.message.as_deref(), Some(EMPTY_COMMENT));
        for c in "Fix it".chars() {
            editor.on_key(key(KeyCode::Char(c)));
        }
        editor.on_key(key(KeyCode::Enter));
        editor.paste("and\r\nthis");
        editor.on_key(key(KeyCode::Backspace));
        assert_eq!(editor.lines(), vec!["Fix it", "and", "thi_"]);
        assert_eq!(editor.on_key(key(KeyCode::F(2))), EditorAction::Send("Fix it\nand\nthi".into()));
        assert_eq!(editor.message, None);
        // In flight: nothing more is taken, a second F2 included.
        assert_eq!(editor.on_key(key(KeyCode::F(2))), EditorAction::None);
        assert_eq!(editor.on_key(key(KeyCode::Esc)), EditorAction::None);
        editor.saving = false;
        assert_eq!(editor.on_key(key(KeyCode::Esc)), EditorAction::Cancel);
        assert_eq!(
            editor.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            EditorAction::None
        );
        assert_eq!(editor.text, "Fix it\nand\nthi");
    }
}
