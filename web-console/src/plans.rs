//! An epic's overview plan in front of the navigator (cb-zeih.8): the page's reads and writes, each
//! one `scripts/plan-review` run from the shared root. That script is the only parser of an epic
//! plan and the only writer of its labels, so nothing here knows a section's heading or a label.
//!
//! A read that fails is a `502` carrying the reason, never an empty answer. A write answers a
//! `Reply`: `409` when the plan on the board is not the one shown (exit 4), `400` for a blank note
//! (exit 2), `502` for any other refusal.

use std::time::Duration;

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use cerebro_tui::{control::Reply, ReadError};

use super::{from_this_console, is_plain_name, SnapshotState};

/// A read walks the board once per waiting epic; a write is a few `bd` writes and a push.
const PLAN_READ_TIMEOUT: Duration = Duration::from_secs(60);
const PLAN_WRITE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(serde::Deserialize)]
pub(super) struct Critical {
    hash: String,
    #[serde(default)]
    critical: Vec<String>,
}

#[derive(serde::Deserialize)]
pub(super) struct Approval {
    hash: String,
}

#[derive(serde::Deserialize)]
pub(super) struct SendBack {
    hash: String,
    note: String,
}

type ReadAnswer = Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)>;
type WriteAnswer = (StatusCode, Json<Reply>);

fn is_bead_id(id: &str) -> bool {
    is_plain_name(id, &['.']) && !id.starts_with('-')
}

fn is_hash(hash: &str) -> bool {
    !hash.is_empty() && hash.chars().all(|c| c.is_ascii_hexdigit())
}

fn read_failed(status: StatusCode, error: impl ToString) -> (StatusCode, Json<serde_json::Value>) {
    (status, Json(serde_json::json!({"error": error.to_string()})))
}

/// Run `plan-review ARGS` from the shared root, on a blocking thread.
async fn plan_review(state: SnapshotState, args: Vec<String>, timeout: Duration) -> Result<Result<Vec<u8>, ReadError>, String> {
    tokio::task::spawn_blocking(move || {
        let program = state.reader_paths.scripts_dir.join("plan-review");
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        state.commands.run(&program, &args, Some(&state.reader_paths.shared_root), timeout)
    })
    .await
    .map_err(|panic| panic.to_string())
}

/// A read: the script's JSON, checked to be the SHAPE asked for before it is served.
async fn read(state: SnapshotState, args: Vec<String>, array: bool) -> ReadAnswer {
    let printed = match plan_review(state, args, PLAN_READ_TIMEOUT).await {
        Ok(Ok(printed)) => printed,
        Ok(Err(error)) => return Err(read_failed(StatusCode::BAD_GATEWAY, error)),
        Err(panic) => return Err(read_failed(StatusCode::INTERNAL_SERVER_ERROR, panic)),
    };
    match serde_json::from_slice::<serde_json::Value>(&printed) {
        Ok(value) if (array && value.is_array()) || (!array && value.is_object()) => Ok(Json(value)),
        _ => Err(read_failed(StatusCode::BAD_GATEWAY, "plan-review did not print what was asked for")),
    }
}

async fn write(state: SnapshotState, args: Vec<String>, done: &str) -> WriteAnswer {
    match plan_review(state, args, PLAN_WRITE_TIMEOUT).await {
        Ok(Ok(_)) => (StatusCode::OK, Json(Reply::done(done))),
        Ok(Err(ReadError::Exit { status: Some(4), .. })) => {
            (StatusCode::CONFLICT, Json(Reply::refused("The plan changed while you were reviewing it.")))
        }
        Ok(Err(error @ ReadError::Exit { status: Some(2), .. })) => (StatusCode::BAD_REQUEST, Json(Reply::refused(error.to_string()))),
        Ok(Err(error)) => (StatusCode::BAD_GATEWAY, Json(Reply::refused(error.to_string()))),
        Err(panic) => (StatusCode::INTERNAL_SERVER_ERROR, Json(Reply::refused(panic))),
    }
}

/// The checks every write makes before anything runs: this console's own page, a bead id, a hash.
fn refuse(headers: &HeaderMap, id: &str, hash: &str) -> Option<WriteAnswer> {
    if !from_this_console(headers) {
        return Some((StatusCode::FORBIDDEN, Json(Reply::refused("Only this console’s own page may do that."))));
    }
    if !is_bead_id(id) {
        return Some((StatusCode::BAD_REQUEST, Json(Reply::refused("That is not a bead id."))));
    }
    if !is_hash(hash) {
        return Some((StatusCode::BAD_REQUEST, Json(Reply::refused("That is not a plan's hash."))));
    }
    None
}

pub(super) async fn list(State(state): State<SnapshotState>) -> ReadAnswer {
    read(state, vec!["epics".into()], true).await
}

pub(super) async fn plan(State(state): State<SnapshotState>, Path(id): Path<String>) -> ReadAnswer {
    if !is_bead_id(&id) {
        return Err(read_failed(StatusCode::BAD_REQUEST, "not a bead id"));
    }
    read(state, vec!["epic".into(), id], false).await
}

pub(super) async fn critical(
    State(state): State<SnapshotState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(choice): Json<Critical>,
) -> WriteAnswer {
    if let Some(refused) = refuse(&headers, &id, &choice.hash) {
        return refused;
    }
    if !choice.critical.iter().all(|child| is_bead_id(child)) {
        return (StatusCode::BAD_REQUEST, Json(Reply::refused("That is not a bead id.")));
    }
    let mut args = vec!["critical".to_string(), id.clone(), "--hash".into(), choice.hash];
    args.extend(choice.critical);
    write(state, args, &format!("saved {id}'s critical children")).await
}

pub(super) async fn approve(
    State(state): State<SnapshotState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(approval): Json<Approval>,
) -> WriteAnswer {
    if let Some(refused) = refuse(&headers, &id, &approval.hash) {
        return refused;
    }
    let args = vec!["approve".to_string(), id.clone(), "--hash".into(), approval.hash];
    write(state, args, &format!("approved {id}'s plan")).await
}

/// The note reaches the script through a file under the shared root's state directory, named for
/// the bead, this process and the request (`note_file`) so neither two consoles on one checkout nor
/// two sends from one console stage over each other, and is removed once the script has run,
/// whatever it answered.
pub(super) async fn send_back(
    State(state): State<SnapshotState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(back): Json<SendBack>,
) -> WriteAnswer {
    if let Some(refused) = refuse(&headers, &id, &back.hash) {
        return refused;
    }
    if back.note.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, Json(Reply::refused("Add a note to send this plan back.")));
    }
    let dir = state.reader_paths.shared_root.join(".cerebro/state/plan-review");
    let file = note_file(&dir, &id);
    if let Err(error) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&file, &back.note)) {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(Reply::refused(format!("could not stage the note: {error}"))));
    }
    let args = vec![
        "send-back".to_string(),
        id.clone(),
        "--hash".into(),
        back.hash,
        "--note-file".into(),
        file.to_string_lossy().into_owned(),
    ];
    let answer = write(state, args, &format!("sent {id}'s plan back")).await;
    let _ = std::fs::remove_file(&file);
    answer
}

static NOTES_STAGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn note_file(dir: &std::path::Path, id: &str) -> std::path::PathBuf {
    let request = NOTES_STAGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    dir.join(format!("{id}.{}.{request}.note", std::process::id()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn two_sends_from_one_console_stage_two_files() {
        let dir = std::path::Path::new("/staged");
        assert_ne!(super::note_file(dir, "cb-e"), super::note_file(dir, "cb-e"));
    }
}
