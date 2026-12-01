//! The epic plan review endpoints (cb-zeih.8): each one runs `scripts/plan-review` from the shared
//! root and answers what it said, so the page never parses a plan or writes a label itself.

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
};
use cerebro_tui::{Programs, ReaderPaths, SupervisionMode};
use cerebro_web::ReadOnlyService;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tower::ServiceExt;

/// `plan-review`, answering each call in turn from ANSWERS: the bytes printed, or the exit status.
/// It records the arguments, and the text of a `--note-file` as it was when the script ran.
struct PlanReview {
    root: PathBuf,
    answers: Mutex<Vec<Result<&'static str, i32>>>,
    calls: Mutex<Vec<String>>,
    notes: Mutex<Vec<(PathBuf, String)>>,
}

impl PlanReview {
    fn new(root: &Path, answers: &[Result<&'static str, i32>]) -> Arc<Self> {
        Arc::new(Self {
            root: root.to_path_buf(),
            answers: Mutex::new(answers.iter().rev().cloned().collect()),
            calls: Mutex::default(),
            notes: Mutex::default(),
        })
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl cerebro_tui::CommandRunner for PlanReview {
    fn run(
        &self,
        program: &Path,
        args: &[&str],
        cwd: Option<&Path>,
        _timeout: Duration,
    ) -> Result<Vec<u8>, cerebro_tui::ReadError> {
        assert_eq!(program, self.root.join("scripts/plan-review"));
        assert_eq!(cwd, Some(self.root.as_path()));
        if let Some(at) = args.iter().position(|a| *a == "--note-file") {
            let path = PathBuf::from(args[at + 1]);
            let text = std::fs::read_to_string(&path).unwrap();
            self.notes.lock().unwrap().push((path, text));
        }
        let shown: Vec<&str> = args.iter().map(|a| if a.contains('/') { "<file>" } else { a }).collect();
        self.calls.lock().unwrap().push(shown.join(" "));
        match self.answers.lock().unwrap().pop().unwrap_or(Ok("")) {
            Ok(out) => Ok(out.as_bytes().to_vec()),
            Err(status) => Err(cerebro_tui::ReadError::Exit {
                source: cerebro_tui::Invocation::new(program, args),
                status: Some(status),
                stderr: format!("plan-review: refused ({status})"),
            }),
        }
    }
}

fn console(script: &Arc<PlanReview>) -> ReadOnlyService {
    ReadOnlyService::new(
        ReaderPaths {
            consumer_root: script.root.clone(),
            shared_root: script.root.clone(),
            scripts_dir: script.root.join("scripts"),
        },
        Programs::default(),
        script.clone(),
        SupervisionMode::Supervising,
        PathBuf::from("/assets"),
    )
}

const OURS: &[(&str, &str)] = &[("x-cerebro-input", "1")];

fn request(method: Method, path: &str, body: Option<&str>, headers: &[(&str, &str)]) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:5173")
        .header("content-type", "application/json");
    for (key, value) in headers {
        request = request.header(*key, *value);
    }
    request.body(Body::from(body.unwrap_or("").to_string())).unwrap()
}

async fn send(script: &Arc<PlanReview>, request: Request<Body>) -> (StatusCode, serde_json::Value) {
    let response = console(script).router().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null))
}

async fn read(script: &Arc<PlanReview>, path: &str) -> (StatusCode, serde_json::Value) {
    send(script, request(Method::GET, path, None, &[])).await
}

async fn write(script: &Arc<PlanReview>, path: &str, body: &str, headers: &[(&str, &str)]) -> (StatusCode, serde_json::Value) {
    send(script, request(Method::POST, path, Some(body), headers)).await
}

#[tokio::test]
async fn the_plans_waiting_are_what_plan_review_lists() {
    let root = tempfile::tempdir().unwrap();
    let list = r#"[{"id":"cb-e","title":"The epic","children":2,"since":"2026-11-30T10:00:00Z"}]"#;
    let script = PlanReview::new(root.path(), &[Ok(list)]);
    let (status, body) = read(&script, "/api/plans").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::from_str::<serde_json::Value>(list).unwrap());
    assert_eq!(script.calls(), vec!["epics"]);
}

#[tokio::test]
async fn a_list_that_cannot_be_read_is_a_failure_never_an_empty_list() {
    let root = tempfile::tempdir().unwrap();
    for answer in [Err(1), Ok("not json"), Ok(r#"{"id":"cb-e"}"#)] {
        let script = PlanReview::new(root.path(), &[answer]);
        let (status, body) = read(&script, "/api/plans").await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{answer:?}");
        assert!(body["error"].is_string(), "{answer:?}: {body}");
    }
}

#[tokio::test]
async fn one_plan_is_what_plan_review_reads_and_a_failure_says_why() {
    let root = tempfile::tempdir().unwrap();
    let plan = r#"{"id":"cb-e","hash":"abc","children":[]}"#;
    let script = PlanReview::new(root.path(), &[Ok(plan), Err(1)]);
    let (status, body) = read(&script, "/api/plans/cb-e").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["hash"], "abc");
    let (status, body) = read(&script, "/api/plans/cb-e").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(body["error"].as_str().unwrap().contains("refused"), "{body}");
    assert_eq!(script.calls(), vec!["epic cb-e", "epic cb-e"]);
}

#[tokio::test]
async fn critical_choices_approval_and_send_back_run_plan_review() {
    let root = tempfile::tempdir().unwrap();
    let script = PlanReview::new(root.path(), &[]);
    let (status, body) =
        write(&script, "/api/plans/cb-e/critical", r#"{"hash":"abc","critical":["cb-e.1","cb-e.2"]}"#, OURS).await;
    assert_eq!((status, body["done"].clone()), (StatusCode::OK, serde_json::json!(true)));
    let (status, _) = write(&script, "/api/plans/cb-e/critical", r#"{"hash":"abc","critical":[]}"#, OURS).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = write(&script, "/api/plans/cb-e/approve", r#"{"hash":"abc"}"#, OURS).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = write(&script, "/api/plans/cb-e/send-back", r#"{"hash":"abc","note":"Split it."}"#, OURS).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        script.calls(),
        vec![
            "critical cb-e --hash abc cb-e.1 cb-e.2",
            "critical cb-e --hash abc",
            "approve cb-e --hash abc",
            "send-back cb-e --hash abc --note-file <file>",
        ]
    );
    let notes = script.notes.lock().unwrap().clone();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].1, "Split it.");
    assert!(notes[0].0.starts_with(root.path().join(".cerebro/state/plan-review")), "{:?}", notes[0].0);
    assert!(!notes[0].0.exists(), "the staged note is removed once the script has read it");
}

#[tokio::test]
async fn a_changed_plan_is_a_conflict_a_blank_note_a_bad_request_and_a_refusal_a_failure() {
    let root = tempfile::tempdir().unwrap();
    for (path, body, answer, want) in [
        ("critical", r#"{"hash":"abc","critical":[]}"#, Err(4), StatusCode::CONFLICT),
        ("approve", r#"{"hash":"abc"}"#, Err(4), StatusCode::CONFLICT),
        ("send-back", r#"{"hash":"abc","note":"x"}"#, Err(4), StatusCode::CONFLICT),
        ("send-back", r#"{"hash":"abc","note":"x"}"#, Err(2), StatusCode::BAD_REQUEST),
        ("approve", r#"{"hash":"abc"}"#, Err(1), StatusCode::BAD_GATEWAY),
        ("critical", r#"{"hash":"abc","critical":[]}"#, Err(1), StatusCode::BAD_GATEWAY),
    ] {
        let script = PlanReview::new(root.path(), &[answer]);
        let (status, reply) = write(&script, &format!("/api/plans/cb-e/{path}"), body, OURS).await;
        assert_eq!(status, want, "{path} {answer:?}");
        assert_eq!(reply["done"], false, "{path} {answer:?}: {reply}");
    }
}

#[tokio::test]
async fn only_this_console_may_decide_a_plan_and_only_about_plain_names() {
    let root = tempfile::tempdir().unwrap();
    for (path, body, headers, want) in [
        ("/api/plans/cb-e/approve", r#"{"hash":"abc"}"#, &[][..], StatusCode::FORBIDDEN),
        ("/api/plans/cb-e/approve", r#"{"hash":"abc"}"#, &[("x-cerebro-input", "1"), ("origin", "https://evil.example")][..], StatusCode::FORBIDDEN),
        ("/api/plans/-rf/approve", r#"{"hash":"abc"}"#, OURS, StatusCode::BAD_REQUEST),
        ("/api/plans/cb-e/approve", r#"{"hash":"--shown"}"#, OURS, StatusCode::BAD_REQUEST),
        ("/api/plans/cb-e/critical", r#"{"hash":"abc","critical":["--hash"]}"#, OURS, StatusCode::BAD_REQUEST),
        ("/api/plans/cb-e/send-back", r#"{"hash":"abc","note":"  \n"}"#, OURS, StatusCode::BAD_REQUEST),
    ] {
        let script = PlanReview::new(root.path(), &[]);
        assert_eq!(write(&script, path, body, headers).await.0, want, "{path} {body} {headers:?}");
        assert!(script.calls().is_empty(), "nothing ran for {path} {body}");
    }
    let script = PlanReview::new(root.path(), &[]);
    assert_eq!(read(&script, "/api/plans/.hidden").await.0, StatusCode::BAD_REQUEST);
    assert!(script.calls().is_empty());
}
