//! End-to-end tests for mid-turn automatic context compaction during long tool loops.
use axum::{
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
    Json, Router,
};
use deepseek_code_core::{
    cache::FileCache,
    db::session_store::settings::{Preferences, PREFERENCES},
    native_engine::{
        engine_core::ChatRequest,
        provider_manager::{ApiFormat, Provider, ProviderManager},
        tool_loop::{ContextResetReason, EngineEvent},
    },
    permissions::PermissionMode,
    runtime::{self, RuntimePaths, SessionStore},
    services::compaction::microcompact::CLEARED_TOOL_RESULT,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use tokio::sync::Notify;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Protocol {
    OpenAIChat,
    Anthropic,
    OpenAIResponses,
}

pub(super) fn openai_sse(delta: Value, finish: &str, prompt_tokens: u64) -> String {
    let first = json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]});
    let second = json!({
        "choices":[{"index":0,"delta":{},"finish_reason":finish}],
        "usage":{"prompt_tokens":prompt_tokens,"completion_tokens":10,"total_tokens":prompt_tokens + 10}
    });
    format!("data: {first}\n\ndata: {second}\n\ndata: [DONE]\n\n")
}

pub(super) fn anthropic_tool_sse(
    call_id: &str,
    name: &str,
    input: &Value,
    input_tokens: u64,
) -> String {
    let events = [
        json!({"type":"message_start","message":{"id":"m","usage":{"input_tokens":input_tokens}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":call_id,"name":name,"input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":input.to_string()}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":10}}),
        json!({"type":"message_stop"}),
    ];
    events.iter().map(|e| format!("data: {e}\n\n")).collect()
}

pub(super) fn anthropic_text_sse(text: &str, input_tokens: u64) -> String {
    let events = [
        json!({"type":"message_start","message":{"id":"m","usage":{"input_tokens":input_tokens}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":10}}),
        json!({"type":"message_stop"}),
    ];
    events.iter().map(|e| format!("data: {e}\n\n")).collect()
}

pub(super) fn responses_sse(output: Value, delta_text: Option<&str>, input_tokens: u64) -> String {
    let mut frames = String::new();
    if let Some(text) = delta_text {
        let delta = json!({"type":"response.output_text.delta","delta":text});
        frames.push_str(&format!("event: response.output_text.delta\ndata: {delta}\n\n"));
    }
    let done = json!({
        "type":"response.completed",
        "response":{
            "id":"resp-1",
            "status":"completed",
            "output":output,
            "usage":{"input_tokens":input_tokens,"output_tokens":10}
        }
    });
    frames.push_str(&format!("event: response.completed\ndata: {done}\n\n"));
    frames
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    None,
    GitBoundary,
    PlainBoundary,
    RetryTwice,
    Fallback,
    SoftLimit,
    HardLimit,
    HardDuringCooldown,
    Cancel,
    BadRequest,
    Unauthorized,
}

async fn run_with_failure(
    protocol: Protocol,
    prefs: Preferences,
    standalone_frontend: bool,
    failure: Failure,
) -> (
    tempfile::TempDir,
    SessionStore,
    String,
    Vec<(String, HeaderMap, Value)>,
    Vec<EngineEvent>,
) {
    deepseek_code_core::config::OrchestrationConfig::init_global().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let big_file = dir.path().join("evidence.txt");
    // ~45 KB -> ~15,000 estimated tokens; with the normal tool and instruction overhead this crosses the
    // 50% threshold (24,000) of a 48,000 window while still fitting one whole-request summary.
    let marker_line = "BULKY_EVIDENCE_MARKER_0123456789 ".repeat(1400);
    std::fs::write(&big_file, &marker_line).unwrap();

    let boundary_test = matches!(failure, Failure::GitBoundary | Failure::PlainBoundary);
    if boundary_test {
        if failure == Failure::GitBoundary {
            assert!(std::process::Command::new("git").args(["init", "-q"])
                .current_dir(dir.path()).output().unwrap().status.success());
        }
        std::fs::write(dir.path().join(GIT_STATES[0]), "fixture").unwrap();
        std::fs::write(dir.path().join("second-evidence.txt"), &marker_line).unwrap();
    }
    let paths = RuntimePaths::new(dir.path().join("data")).unwrap();
    let store = SessionStore::new(paths.open_database().unwrap());
    if failure == Failure::None {
        std::fs::write(paths.data_dir.join("AGENTS.md"), "compact-global-rule").unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "compact-project-rule").unwrap();
    }
    let model_id = match protocol {
        Protocol::OpenAIResponses => "gpt-6-astra",
        _ => "fixture-model",
    };
    let id = store.create(dir.path(), model_id, "fixture").unwrap();
    store
        .db
        .open_session(&id)
        .unwrap()
        .write(|w| w.set_setting(PREFERENCES, &prefs))
        .unwrap();
    store
        .append(&id, "user", "Inspect evidence.txt and summarize findings")
        .unwrap();

    let turn = store.db.start_turn_timer(&id).unwrap();
    let mut turn = turn;
    let assistant_id = turn.ensure_segment().unwrap();

    let recorded: Arc<Mutex<Vec<(String, HeaderMap, Value)>>> = Arc::default();
    let recorded_clone = recorded.clone();
    let main_step = Arc::new(AtomicUsize::new(0));
    let main_step_clone = main_step.clone();
    let file_path = big_file.to_string_lossy().into_owned();

    let summary_attempts = Arc::new(AtomicUsize::new(0));
    let last_attempt = Arc::new(Mutex::new(None::<std::time::Instant>));
    let app = Router::new().fallback(post(
        move |uri: axum::http::Uri, headers: HeaderMap, Json(body): Json<Value>| {
            let recorded = recorded_clone.clone();
            let main_step = main_step_clone.clone();
            let file_path = file_path.clone();
            let summary_attempts = summary_attempts.clone();
            let last_attempt = last_attempt.clone();
            async move {
                let path = uri.path().to_owned();
                let is_compact = headers
                    .get("x-dcl-request-kind")
                    .and_then(|v| v.to_str().ok())
                    == Some("compaction")
                    || path.ends_with("/responses/compact");
                let is_stream = body["stream"] == true;
                recorded.lock().unwrap().push((path.clone(), headers, body));

                if path.ends_with("/responses/compact") {
                    let status = match failure {
                        Failure::None | Failure::GitBoundary | Failure::PlainBoundary => None,
                        Failure::SoftLimit if main_step.load(Ordering::SeqCst) >= 9 => None,
                        Failure::BadRequest => Some(StatusCode::BAD_REQUEST),
                        Failure::Unauthorized => Some(StatusCode::UNAUTHORIZED),
                        _ => Some(StatusCode::TOO_MANY_REQUESTS),
                    };
                    if let Some(status) = status {
                        return (status, [("retry-after", "0")], "native failure").into_response();
                    }
                    return (
                        StatusCode::OK,
                        Json(json!({
                            "object": "response.compaction",
                            "output": [
                                {"role":"user","content":[{"type":"input_text","text":"Inspect evidence.txt and summarize findings"}]},
                                {"type":"compaction","id":"cmp-1","encrypted_content":"opaque-mid-turn-summary"}
                            ],
                            "usage": {"input_tokens": 31000, "output_tokens": 120}
                        })),
                    )
                        .into_response();
                }

                if is_compact {
                    let attempt = summary_attempts.fetch_add(1, Ordering::SeqCst);
                    let now = std::time::Instant::now();
                    let previous = last_attempt.lock().unwrap().replace(now);
                    if failure == Failure::RetryTwice && attempt == 1 {
                        assert!(now.duration_since(previous.unwrap()) >= std::time::Duration::from_secs(1));
                    }
                    if failure == Failure::Cancel || (failure == Failure::RetryTwice && attempt < 2) {
                        let wait = if failure == Failure::Cancel { "60" } else if attempt == 0 { "1" } else { "0" };
                        return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", wait)], "summary failure").into_response();
                    }
                    if matches!(failure, Failure::SoftLimit | Failure::HardLimit | Failure::HardDuringCooldown) {
                        return (StatusCode::SERVICE_UNAVAILABLE, [("retry-after", "0")], "unavailable").into_response();
                    }
                    let summary = "MID_TURN_SUMMARY: Read evidence.txt (found BULKY_EVIDENCE_MARKER); next step is to report final conclusion.";
                    if !is_stream {
                        return match protocol {
                            Protocol::Anthropic => Json(json!({
                                "id": "msg_frag",
                                "type": "message",
                                "role": "assistant",
                                "content": [{"type": "text", "text": summary}],
                                "stop_reason": "end_turn",
                                "usage": {"input_tokens": 1000, "output_tokens": 20}
                            }))
                            .into_response(),
                            _ => Json(json!({
                                "id": "frag",
                                "object": "chat.completion",
                                "created": 0,
                                "model": "fixture-model",
                                "choices": [{"index": 0, "message": {"role": "assistant", "content": summary}, "finish_reason": "stop"}],
                                "usage": {"prompt_tokens": 1000, "completion_tokens": 20, "total_tokens": 1020}
                            }))
                            .into_response(),
                        };
                    }
                    return match protocol {
                        Protocol::Anthropic => (
                            [("content-type", "text/event-stream")],
                            anthropic_text_sse(summary, 9000),
                        )
                            .into_response(),
                        Protocol::OpenAIChat => (
                            [("content-type", "text/event-stream")],
                            openai_sse(json!({"content": summary}), "stop", 9000),
                        )
                            .into_response(),
                        Protocol::OpenAIResponses => (
                            [("content-type", "text/event-stream")],
                            responses_sse(
                                json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":summary}]}]),
                                Some(summary),
                                9000,
                            ),
                        )
                            .into_response(),
                    };
                }

                let step = main_step.fetch_add(1, Ordering::SeqCst);
                let workspace = std::path::Path::new(&file_path).parent().unwrap();
                // Change Git state only after recording the request, before the next iteration.
                if boundary_test && matches!(step, 0 | 1) {
                    std::fs::rename(workspace.join(GIT_STATES[step]), workspace.join(GIT_STATES[step + 1])).unwrap();
                }
                let second_turn = boundary_test && step == 3;
                let short_read = boundary_test && matches!(step, 1 | 4);
                let read_args = if short_read {
                    json!({"file_path": workspace.join(format!("missing-{step}.txt"))})
                } else if second_turn {
                    json!({"file_path": workspace.join("second-evidence.txt")})
                } else {
                    json!({"file_path": file_path})
                };
                match protocol {
                    Protocol::OpenAIChat => {
                        if step == 0 || short_read || second_turn {
                            let delta = json!({
                                "tool_calls": [{
                                    "index": 0,
                                    "id": if boundary_test { format!("boundary-read-{step}") } else { "call-read-1".to_string() },
                                    "type": "function",
                                    "function": {"name": "Read", "arguments": read_args.to_string()}
                                }]
                            });
                            (
                                [("content-type", "text/event-stream")],
                                openai_sse(delta, "tool_calls", 10_000),
                            )
                                .into_response()
                        } else {
                            (
                                [("content-type", "text/event-stream")],
                                openai_sse(
                                    json!({"content": "FINAL_ANSWER_AFTER_MID_TURN_COMPACT"}),
                                    "stop",
                                    400,
                                ),
                            )
                                .into_response()
                        }
                    }
                    Protocol::Anthropic => {
                        if step == 0 {
                            (
                                [("content-type", "text/event-stream")],
                                anthropic_tool_sse("toolu_read_1", "Read", &read_args, 10_000),
                            )
                                .into_response()
                        } else {
                            (
                                [("content-type", "text/event-stream")],
                                anthropic_text_sse("FINAL_ANSWER_AFTER_MID_TURN_COMPACT", 400),
                            )
                                .into_response()
                        }
                    }
                    Protocol::OpenAIResponses => {
                        if step == 0 || short_read || second_turn || (step < 9 && failure == Failure::SoftLimit) || (step == 1 && matches!(failure, Failure::HardDuringCooldown | Failure::None)) {
                            let output = json!([{
                                "type": "function_call",
                                "id": format!("fc-read-{step}"),
                                "call_id": format!("call-read-{step}"),
                                "name": "Read",
                                "arguments": if step == 0 || boundary_test {read_args.to_string()} else {json!({"file_path":format!("missing-{step}.txt")}).to_string()}
                            }]);
                            (
                                [("content-type", "text/event-stream")],
                                responses_sse(output, None, if failure == Failure::HardLimit || (step == 1 && failure == Failure::HardDuringCooldown) { 47_000 } else if failure == Failure::SoftLimit && step >= 1 { 25_000 } else { 10_000 }),
                            )
                                .into_response()
                        } else {
                            let output = json!([{
                                "type": "message",
                                "role": "assistant",
                                "content": [{"type": "output_text", "text": "FINAL_ANSWER_AFTER_MID_TURN_COMPACT"}]
                            }]);
                            (
                                [("content-type", "text/event-stream")],
                                responses_sse(
                                    output,
                                    Some("FINAL_ANSWER_AFTER_MID_TURN_COMPACT"),
                                    400,
                                ),
                            )
                                .into_response()
                        }
                    }
                }
            }
        },
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (api_format, builtin_id, model_api, base_url) = match protocol {
        Protocol::OpenAIChat => ("openai", None, None, format!("http://{addr}/v1")),
        Protocol::Anthropic => ("anthropic", None, None, format!("http://{addr}")),
        Protocol::OpenAIResponses => (
            "openai",
            Some("openai"),
            Some("openai-responses"),
            format!("http://{addr}/tools/codex/v1"),
        ),
    };
    let provider: Provider = serde_json::from_value(json!({
        "id": "fixture",
        "name": "Fixture",
        "builtin_id": builtin_id,
        "api_format": api_format,
        "base_url": base_url,
        "api_key": "fixture-key",
        "enabled": true,
        "models": [{
            "id": model_id,
            "name": model_id,
            "api": model_api,
            "enabled": true,
            "max_tokens": 1000,
            "context_window": 48000,
            "supports_web_search": false
        }]
    }))
    .unwrap();

    let permissions = runtime::default_permissions();
    permissions.set_mode(PermissionMode::BypassPermissions);
    let engine = runtime::create_engine(
        &paths,
        store.db.clone(),
        Arc::new(tokio::sync::Mutex::new(ProviderManager::in_memory(
            vec![provider.clone()],
            paths.data_dir.join("config/providers.json"),
        ))),
        permissions,
        Arc::new(FileCache::new()),
    );

    let format = match protocol {
        Protocol::Anthropic => ApiFormat::Anthropic,
        _ => ApiFormat::OpenAI,
    };
    let request: ChatRequest = serde_json::from_value(json!({
        "conversation_id": id,
        "messages": store.model_history(&id, &format).unwrap(),
        "assistant_message_id": assistant_id,
        "standalone_frontend": standalone_frontend,
        "model": model_id,
        "provider_id": "fixture",
        "workspace_path": dir.path(),
        "max_tokens": 1000
    }))
    .unwrap();

    let mut rx = engine
        .send_message_with_history(request, false)
        .await
        .unwrap();
    let mut events = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while let Some(event) = rx.recv().await {
            if failure == Failure::Cancel && matches!(&event, EngineEvent::RequestAttempt(v) if v["outcome"] == "retry_wait" && v["waitMs"] == 60000) {
                events.push(event);
                break;
            }
            if !matches!(failure, Failure::HardLimit | Failure::HardDuringCooldown) {
                assert!(!matches!(event, EngineEvent::Error(_)), "unexpected error: {event:?}");
            }
            events.push(event);
        }
    })
    .await
    .unwrap();

    drop(rx);
    assert!(matches!(
        engine
            .wait_for_executor(&id, std::time::Duration::from_secs(2))
            .await,
        deepseek_code_core::native_engine::engine_core::ExecutorWait::Completed
    ));
    if boundary_test {
        turn.finish(deepseek_code_core::db::turn_repo::TurnStatus::Completed).unwrap();
        store.append(&id, "user", "Inspect the second evidence file").unwrap();
        let mut next_turn = store.db.start_turn_timer(&id).unwrap();
        let request = serde_json::from_value(json!({
            "conversation_id": id, "messages": store.model_history(&id, &format).unwrap(),
            "assistant_message_id": next_turn.ensure_segment().unwrap(),
            "model": model_id, "provider_id": "fixture", "workspace_path": dir.path(), "max_tokens": 1000
        })).unwrap();
        let mut rx = engine.send_message_with_history(request, false).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while let Some(event) = rx.recv().await {
                assert!(!matches!(event, EngineEvent::Error(_)), "{event:?}");
            }
        }).await.unwrap();
    }
    if matches!(failure, Failure::HardLimit | Failure::HardDuringCooldown) {
        let rows = store
            .db
            .open_session(&id)
            .unwrap()
            .repository()
            .messages()
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].id, assistant_id);
        assert!(!rows.iter().any(|row| row.is_compact_boundary));
        let reopened = SessionStore::new(paths.open_database().unwrap());
        let saved = reopened.model_history(&id, &format).unwrap();
        assert!(saved
            .iter()
            .any(|r| r["role"] == "tool" && r.to_string().contains("BULKY_EVIDENCE_MARKER")));
        turn.finish(deepseek_code_core::db::turn_repo::TurnStatus::Failed)
            .unwrap();
        reopened
            .append(&id, "user", "Continue from the saved tool result")
            .unwrap();
        let request = serde_json::from_value(json!({
            "conversation_id":id, "messages":reopened.model_history(&id,&format).unwrap(),
            "model":model_id, "provider_id":"fixture", "workspace_path":dir.path(), "max_tokens":1000
        })).unwrap();
        let mut resumed = engine.send_message(request).await.unwrap();
        let mut completed = false;
        while let Some(event) = resumed.recv().await {
            assert!(!matches!(event, EngineEvent::Error(_)), "{event:?}");
            completed |= matches!(event, EngineEvent::MessageStop { ref full_text, .. } if full_text.contains("FINAL_ANSWER"));
        }
        assert!(completed);
    }
    server.abort();
    let _ = server.await;
    let calls = recorded.lock().unwrap().clone();
    (dir, store, id, calls, events)
}

const GIT_STATES: [&str; 3] = ["git-initial.fixture", "git-at-boundary.fixture", "git-after-boundary.fixture"];

async fn check_git_boundary(protocol: Protocol, repo: bool) {
    let prefs = Preferences { autocompact_percent: Some(50.try_into().unwrap()), ..Default::default() };
    let (_, _, _, calls, _) = run_with_failure(protocol, prefs, false,
        if repo { Failure::GitBoundary } else { Failure::PlainBoundary }).await;
    // Each turn: request a large Read, compact, request a small Read, finish.
    // The second turn starts by replaying the first boundary from storage.
    assert_eq!(calls.len(), 8);
    let native = protocol == Protocol::OpenAIResponses;
    for i in [1, 5] {
        if native { assert!(calls[i].0.ends_with("/responses/compact")); }
        else { assert_eq!(calls[i].1["x-dcl-request-kind"], "compaction"); }
    }
    let mut frozen = [None, None, None];
    for (i, state) in [(0, 0), (2, 1), (3, 1), (4, 1), (6, 2), (7, 2)] {
        let body = &calls[i].2;
        let messages = body[if native { "input" } else { "messages" }].as_array().unwrap();
        let wire = body.to_string();
        if i != 0 {
            assert!(wire.contains(if native { "opaque-mid-turn-summary" } else { "MID_TURN_SUMMARY" }), "missing boundary in request {i}");
        }
        let user: String = messages.iter().filter(|m| m["role"] == "user")
            .map(|m| m["content"].to_string()).collect();
        if repo {
            let snapshot = user.split_once("# gitStatus").unwrap().1
                .split_once("</system-reminder>").unwrap().0;
            assert_eq!(frozen[state].get_or_insert_with(|| snapshot.to_owned()).as_str(), snapshot,
                "Git snapshot changed while replaying boundary in request {i}");
        }
        for (marker, expected) in std::iter::once(("# gitStatus", repo))
            .chain(GIT_STATES.iter().enumerate().map(|(j, &name)| (name, repo && j == state))) {
            assert_eq!(user.matches(marker).count(), usize::from(expected), "request {i}, user: {marker}");
            assert_eq!(wire.matches(marker).count(), usize::from(expected), "request {i}, whole body: {marker}");
        }
    }
}

#[tokio::test]
async fn git_boundary_text_replay() { check_git_boundary(Protocol::OpenAIChat, true).await; }

#[tokio::test]
async fn git_boundary_native_replay() { check_git_boundary(Protocol::OpenAIResponses, true).await; }

#[tokio::test]
async fn git_boundary_absent_outside_repo() {
    for protocol in [Protocol::OpenAIChat, Protocol::OpenAIResponses] {
        check_git_boundary(protocol, false).await;
    }
}

fn assert_main_request_rules(body: &Value, system: &Value, standalone: bool) {
    let system = system.to_string();
    let wire = body.to_string();
    for (marker, expected) in [
        ("compact-global-rule", 1),
        ("compact-project-rule", 1),
        ("# Shell and tool batching", 1),
        (r"# Runtime\nLaunched using the dcl command", usize::from(standalone)),
    ] {
        assert_eq!(system.matches(marker).count(), expected, "system: {marker}");
        assert_eq!(
            wire.matches(marker).count(),
            expected,
            "whole request: {marker}"
        );
    }
}

fn assert_summary_only(body: &Value) {
    let wire = body.to_string();
    for marker in [
        "compact-global-rule",
        "compact-project-rule",
        "# Shell and tool batching",
        "# Working environment",
        "The current date and time is",
        "You are deepseek code",
    ] {
        assert!(!wire.contains(marker), "main prompt in compaction: {marker}");
    }
    assert!(wire.contains("Inspect evidence.txt and summarize findings"));
    assert!(wire.contains("BULKY_EVIDENCE_MARKER"));
}

#[tokio::test]
async fn openai_mid_turn_tool_loop_triggers_auto_compact_and_continues() {
    let prefs = Preferences {
        autocompact_percent: Some(50.try_into().unwrap()),
        ..Default::default()
    };
    let (dir, store, id, calls, events) =
        run_with_failure(Protocol::OpenAIChat, prefs, true, Failure::None).await;

    // 1) Initial main request -> 2) mid-turn compaction request -> 3) resumed main request.
    assert_eq!(calls.len(), 3, "expected main + compact + main calls");
    assert_eq!(calls[1].1["x-dcl-request-kind"], "compaction");
    assert_summary_only(&calls[1].2);
    for body in [&calls[0].2, &calls[2].2] {
        let system = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "system")
            .unwrap();
        assert_main_request_rules(body, &system["content"], true);
    }
    let resumed_body = calls[2].2.to_string();
    assert!(resumed_body.contains("MID_TURN_SUMMARY"));
    assert!(!resumed_body.contains("BULKY_EVIDENCE_MARKER_0123456789"));

    // Emitted UI notices & ContextReset(AutoCompact) with rolled-over segment.
    assert!(events.iter().any(|e| matches!(
        e,
        EngineEvent::CompactionNotice(msg) if msg.contains("Auto-compacting conversation")
    )));
    let reset = events.iter().find_map(|e| match e {
        EngineEvent::ContextReset {
            boundary_id,
            assistant_id,
            reason: ContextResetReason::AutoCompact,
            ..
        } => Some((boundary_id.clone(), assistant_id.clone())),
        _ => None,
    });
    let (boundary_id, next_assistant) = reset.expect("expected AutoCompact ContextReset");
    assert!(next_assistant.is_some());
    let completions: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::CompactionCompleted(report) => Some(report.notice().join("\n")),
            _ => None,
        })
        .collect();
    assert_eq!(completions.len(), 1);
    let notice = &completions[0];
    let next_request = events
        .iter()
        .find_map(|event| match event {
            EngineEvent::RequestSnapshot(snapshot)
                if snapshot["contextBoundary"] == boundary_id =>
            {
                snapshot["contextUsage"]["estimated_input_tokens"].as_u64()
            }
            _ => None,
        })
        .expect("continuation request estimate");
    let metadata = store
        .db
        .open_session(&id)
        .unwrap()
        .read(|r| r.message_metadata(&boundary_id))
        .unwrap()
        .unwrap();
    assert_eq!(
        metadata["compactionNotice"]["context_tokens_after"],
        next_request
    );
    assert!(
        notice.starts_with("The original transcript remains in /history."),
        "{notice}"
    );
    assert!(
        notice.contains("compaction input ") && notice.contains("→ retained context ~"),
        "{notice}"
    );
    assert!(notice.contains("Summary saved to:"), "{notice}");

    // Exported summary file exists in cache/compactions/<session>/.
    let export_dir = dir.path().join("data/cache/compactions").join(&id);
    let md_files: Vec<_> = std::fs::read_dir(&export_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("md"))
        .collect();
    assert_eq!(md_files.len(), 1);

    // Durable history has the boundary row and the rolled-over assistant segment after it.
    let rows = store
        .db
        .open_session(&id)
        .unwrap()
        .repository()
        .messages()
        .unwrap();
    let boundary_pos = rows
        .iter()
        .position(|m| m.id == boundary_id && m.is_compact_boundary)
        .expect("expected persisted compact boundary row");
    let next_assistant_id = next_assistant.unwrap();
    let rolled_pos = rows
        .iter()
        .position(|m| m.id == next_assistant_id)
        .expect("expected rolled-over assistant segment row");
    assert!(rolled_pos > boundary_pos);
    assert_eq!(
        deepseek_code_core::services::compaction::count(&store.db, &id)
            .unwrap()
            .proven(),
        1
    );
    assert!(events.iter().any(|e| matches!(
        e,
        EngineEvent::MessageStop { full_text, .. } if full_text.contains("FINAL_ANSWER_AFTER_MID_TURN_COMPACT")
    )));
}

#[tokio::test]
async fn anthropic_mid_turn_tool_loop_triggers_auto_compact_and_continues() {
    let prefs = Preferences {
        autocompact_percent: Some(50.try_into().unwrap()),
        ..Default::default()
    };
    let (_dir, _store, _id, calls, events) =
        run_with_failure(Protocol::Anthropic, prefs, true, Failure::None).await;

    assert_eq!(calls.len(), 3, "expected main + compact + main calls");
    assert_eq!(calls[1].1["x-dcl-request-kind"], "compaction");
    assert_summary_only(&calls[1].2);
    for body in [&calls[0].2, &calls[2].2] {
        assert_main_request_rules(body, &body["system"], true);
    }
    let resumed_messages = calls[2].2["messages"].as_array().unwrap();
    // Valid Anthropic alternation: single user message containing the summary + continuation cue.
    assert_eq!(resumed_messages.len(), 1);
    assert_eq!(resumed_messages[0]["role"], "user");
    let resumed_text = resumed_messages[0].to_string();
    assert!(resumed_text.contains("MID_TURN_SUMMARY"));
    assert!(resumed_text.contains("Continue executing the current task immediately"));
    assert!(!resumed_text.contains("BULKY_EVIDENCE_MARKER_0123456789"));

    assert!(events.iter().any(|e| matches!(
        e,
        EngineEvent::ContextReset {
            reason: ContextResetReason::AutoCompact { .. },
            ..
        }
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        EngineEvent::MessageStop { full_text, .. } if full_text.contains("FINAL_ANSWER_AFTER_MID_TURN_COMPACT")
    )));
}

#[tokio::test]
async fn native_responses_mid_turn_auto_compact_uses_responses_compact_and_continues() {
    let prefs = Preferences {
        autocompact_percent: Some(50.try_into().unwrap()),
        ..Default::default()
    };
    let (_dir, _store, _id, calls, events) =
        run_with_failure(Protocol::OpenAIResponses, prefs, false, Failure::None).await;

    assert_eq!(calls.len(), 4, "expected main, compact and two replay requests");
    assert!(calls[1].0.ends_with("/responses/compact"));
    assert_summary_only(&calls[1].2);
    for body in [&calls[0].2, &calls[2].2] {
        assert_main_request_rules(body, &body["instructions"], false);
    }
    for (i, (path, _, body)) in calls.iter().enumerate() {
        for marker in ["# Working environment", "The current date and time is", "Inspect evidence.txt and summarize findings"] {
            let user = body["input"].as_array().unwrap().iter().filter(|m| m["role"] == "user")
                .map(|m| m["content"].to_string().matches(marker).count()).sum::<usize>();
            let system = body["instructions"].to_string().matches(marker).count();
            let total = body.to_string().matches(marker).count();
            eprintln!("request {i} {path} {marker:?}: user={user} instructions={system} total={total}");
            let expected = usize::from(i != 1 || marker.starts_with("Inspect"));
            assert_eq!(
                (user, system, total),
                (expected, 0, expected),
                "request {i}: {marker}"
            );
        }
    }
    let resumed_input = calls[2].2["input"].as_array().unwrap();
    assert!(resumed_input
        .iter()
        .any(|item| item["type"] == "compaction" && item["encrypted_content"] == "opaque-mid-turn-summary"));
    assert!(resumed_input
        .iter()
        .any(|item| item.to_string().contains("Continue executing the current task immediately")));
    assert!(!calls[2].2.to_string().contains("BULKY_EVIDENCE_MARKER_0123456789"));

    assert!(events.iter().any(|event| matches!(event,
        EngineEvent::ContextReset { reason: ContextResetReason::AutoCompact, .. }
    )));
}

async fn check_failure(
    failure: Failure,
    boundaries: u64,
    native: usize,
    summary: usize,
    main: usize,
) {
    let prefs = Preferences {
        autocompact_percent: Some(50.try_into().unwrap()),
        ..Default::default()
    };
    let (_dir, store, id, calls, events) =
        run_with_failure(Protocol::OpenAIResponses, prefs, false, failure).await;
    let native_calls = calls
        .iter()
        .filter(|(path, _, _)| path.ends_with("/compact"))
        .count();
    let summary_calls = calls
        .iter()
        .filter(|(path, h, _)| {
            !path.ends_with("/compact")
                && h.get("x-dcl-request-kind")
                    .is_some_and(|v| v == "compaction")
        })
        .count();
    assert_eq!(
        (
            native_calls,
            summary_calls,
            calls.len() - native_calls - summary_calls
        ),
        (native, summary, main),
        "{failure:?}"
    );
    assert_eq!(
        deepseek_code_core::services::compaction::count(&store.db, &id)
            .unwrap()
            .proven(),
        boundaries
    );
    let warnings = events.iter().filter(|e| matches!(e, EngineEvent::CompactionNotice(s) if s.contains("Automatic compaction failed"))).count();
    assert_eq!(
        warnings,
        usize::from(matches!(
            failure,
            Failure::SoftLimit | Failure::HardDuringCooldown | Failure::Unauthorized
        ))
    );
    if matches!(failure, Failure::RetryTwice | Failure::Cancel) {
        let waits: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                EngineEvent::RequestAttempt(v) if v["outcome"] == "retry_wait" => {
                    assert_eq!(v["retryAfter"], true);
                    Some(v["waitMs"].as_u64().unwrap())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            waits,
            if failure == Failure::Cancel {
                vec![60_000]
            } else {
                vec![1000, 0]
            }
        );
    }
    if failure == Failure::Fallback {
        let native = calls
            .iter()
            .find(|(path, _, _)| path.ends_with("/compact"))
            .unwrap();
        let summary = calls
            .iter()
            .find(|(path, h, _)| {
                !path.ends_with("/compact")
                    && h.get("x-dcl-request-kind")
                        .is_some_and(|v| v == "compaction")
            })
            .unwrap();
        let (_, prefix) = summary.2["input"].as_array().unwrap().split_last().unwrap();
        assert_eq!(native.2["input"].as_array().unwrap().as_slice(), prefix);
        assert!(native.2["input"]
            .to_string()
            .contains("BULKY_EVIDENCE_MARKER"));
    }
    if failure == Failure::SoftLimit {
        let main_indexes: Vec<_> = calls
            .iter()
            .enumerate()
            .filter_map(|(i, (_, h, _))| {
                (h.get("x-dcl-request-kind")
                    .is_none_or(|v| v != "compaction"))
                .then_some(i)
            })
            .collect();
        assert!(calls[main_indexes[3]].2["input"]
            .to_string()
            .contains("BULKY_EVIDENCE_MARKER"));
        let budget = 1 + attempts();
        assert_eq!(
            main_indexes,
            [
                0,
                budget + 1,
                budget + 2,
                budget + 3,
                budget + 4,
                2 * budget + 5,
                2 * budget + 6,
                2 * budget + 7,
                2 * budget + 8,
                2 * budget + 10
            ]
        );
    }
    if matches!(failure, Failure::HardLimit | Failure::HardDuringCooldown) {
        let message = events
            .iter()
            .find_map(|e| match e {
                EngineEvent::Error(s) => Some(s),
                _ => None,
            })
            .expect("hard limit error");
        assert!(
            message.contains("429") && message.contains("503") && message.contains("/compact"),
            "{message}"
        );
        assert!(calls.last().unwrap().2["input"]
            .to_string()
            .contains("BULKY_EVIDENCE_MARKER"));
    } else if failure != Failure::Cancel {
        assert!(events.iter().any(|e| matches!(e, EngineEvent::MessageStop { full_text, .. } if full_text.contains("FINAL_ANSWER"))));
        let final_body = calls.last().unwrap().2.to_string();
        let expected = match failure {
            Failure::SoftLimit => "opaque-mid-turn-summary",
            Failure::RetryTwice | Failure::Fallback | Failure::BadRequest => "MID_TURN_SUMMARY",
            _ => "BULKY_EVIDENCE_MARKER",
        };
        assert!(final_body.contains(expected));
    }
}

fn attempts() -> usize {
    deepseek_code_core::config::OrchestrationConfig::init_global().unwrap();
    deepseek_code_core::config::OrchestrationConfig::max_retries() as usize + 1
}

#[tokio::test]
async fn native_fallback_honors_summary_retry_after_twice_and_commits_once() {
    check_failure(Failure::RetryTwice, 1, 1, 3, 2).await;
}

#[tokio::test]
async fn exhausted_native_budget_uses_one_summary() {
    check_failure(Failure::Fallback, 1, 1, 1, 2).await;
}

#[tokio::test]
async fn soft_limit_skips_three_steps_then_recovers_after_eight_tool_steps() {
    check_failure(
        Failure::SoftLimit,
        1,
        3,
        2 * attempts(),
        10,
    )
    .await;
}

#[tokio::test]
async fn hard_limit_reports_both_failures_and_resumes_from_saved_tool_results() {
    check_failure(Failure::HardLimit, 0, 1, attempts(), 2).await;
}

#[tokio::test]
async fn hard_capacity_stops_during_cooldown_without_another_attempt() {
    check_failure(Failure::HardDuringCooldown, 0, 1, attempts(), 3).await;
}

#[tokio::test]
async fn closing_turn_during_fallback_backoff_releases_executor() {
    check_failure(Failure::Cancel, 0, 1, 1, 1).await;
}

#[tokio::test]
async fn native_bad_request_falls_back_without_retry_and_auth_failure_skips_fallback() {
    check_failure(Failure::BadRequest, 1, 1, 1, 2).await;
    check_failure(Failure::Unauthorized, 0, 1, 0, 2).await;
}

#[tokio::test]
async fn autocompact_off_disables_mid_turn_auto_compact() {
    let prefs = Preferences {
        autocompact_off: true,
        ..Default::default()
    };
    let (_dir, store, id, calls, events) =
        run_with_failure(Protocol::OpenAIChat, prefs, true, Failure::None).await;

    // Only the two main requests should run — no compaction request, no ContextReset.
    assert_eq!(calls.len(), 2, "expected only 2 main calls when autocompact is off");
    assert!(calls.iter().all(|(_, headers, _)| {
        headers
            .get("x-dcl-request-kind")
            .and_then(|v| v.to_str().ok())
            != Some("compaction")
    }));
    assert!(!events
        .iter()
        .any(|e| matches!(e, EngineEvent::ContextReset { .. })));
    assert_eq!(
        deepseek_code_core::services::compaction::count(&store.db, &id)
            .unwrap()
            .proven(),
        0
    );
}

#[tokio::test]
async fn anthropic_summary_failure_preserves_the_entire_unseen_parallel_batch() {
    deepseek_code_core::config::OrchestrationConfig::init_global().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let big_file = dir.path().join("big.txt");
    let small_file = dir.path().join("small.txt");
    // Exceed the threshold but leave room for the full main request on failure.
    std::fs::write(&big_file, "FRESH_LARGE_RESULT_TOKEN ".repeat(3800)).unwrap();
    std::fs::write(&small_file, "tiny").unwrap();

    let paths = RuntimePaths::new(dir.path().join("data")).unwrap();
    let store = SessionStore::new(paths.open_database().unwrap());
    let id = store.create(dir.path(), "fixture-model", "fixture").unwrap();
    // Slot zero is outside the last ten results, but still part of the new batch.
    store
        .db
        .open_session(&id)
        .unwrap()
        .write(|w| {
            w.set_setting(
                PREFERENCES,
                &Preferences {
                    autocompact_percent: Some(50.try_into().unwrap()),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    store.append(&id, "user", "Read big then small files").unwrap();
    let mut turn = store.db.start_turn_timer(&id).unwrap();
    let assistant_id = turn.ensure_segment().unwrap();

    let recorded: Arc<Mutex<Vec<(HeaderMap, Value)>>> = Arc::default();
    let recorded_clone = recorded.clone();
    let step = Arc::new(AtomicUsize::new(0));
    let step_clone = step.clone();
    let big_path = big_file.to_string_lossy().into_owned();
    let small_path = small_file.to_string_lossy().into_owned();

    let app = Router::new().fallback(post(move |headers: HeaderMap, Json(body): Json<Value>| {
        let recorded = recorded_clone.clone();
        let step = step_clone.clone();
        let big_path = big_path.clone();
        let small_path = small_path.clone();
        async move {
            let summary = headers.get("x-dcl-request-kind").is_some_and(|v| v == "compaction");
            recorded.lock().unwrap().push((headers, body));
            if summary {
                return (StatusCode::BAD_REQUEST, "summary refused").into_response();
            }
            let s = step.fetch_add(1, Ordering::SeqCst);
            if s == 0 {
                // Batch 11 reads in one assistant turn: 1 big + 10 small.
                let mut events = vec![
                    json!({"type":"message_start","message":{"id":"m","usage":{"input_tokens":200}}}),
                ];
                for i in 0..11 {
                    let path = if i == 0 { &big_path } else { &small_path };
                    let input = json!({"file_path": path});
                    events.push(json!({"type":"content_block_start","index":i,"content_block":{"type":"tool_use","id":format!("toolu_{i}"),"name":"Read","input":{}}}));
                    events.push(json!({"type":"content_block_delta","index":i,"delta":{"type":"input_json_delta","partial_json":input.to_string()}}));
                    events.push(json!({"type":"content_block_stop","index":i}));
                }
                events.push(json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":20}}));
                events.push(json!({"type":"message_stop"}));
                let frames: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
                ([("content-type", "text/event-stream")], frames).into_response()
            } else {
                (
                    [("content-type", "text/event-stream")],
                    anthropic_text_sse("DONE_VIA_MICROCOMPACT", 300),
                )
                    .into_response()
            }
        }
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let provider: Provider = serde_json::from_value(json!({
        "id": "fixture",
        "name": "Fixture",
        "api_format": "anthropic",
        "base_url": format!("http://{addr}"),
        "api_key": "fixture-key",
        "enabled": true,
        "models": [{
            "id": "fixture-model",
            "name": "fixture-model",
            "enabled": true,
            "max_tokens": 1000,
            "context_window": 60000,
            "supports_web_search": false
        }]
    }))
    .unwrap();
    let permissions = runtime::default_permissions();
    permissions.set_mode(PermissionMode::BypassPermissions);
    let engine = runtime::create_engine(
        &paths,
        store.db.clone(),
        Arc::new(tokio::sync::Mutex::new(ProviderManager::in_memory(
            vec![provider],
            paths.data_dir.join("config/providers.json"),
        ))),
        permissions,
        Arc::new(FileCache::new()),
    );
    let request: ChatRequest = serde_json::from_value(json!({
        "conversation_id": id,
        "messages": store.model_history(&id, &ApiFormat::Anthropic).unwrap(),
        "assistant_message_id": assistant_id,
        "standalone_frontend": true,
        "model": "fixture-model",
        "provider_id": "fixture",
        "workspace_path": dir.path(),
        "max_tokens": 1000
    }))
    .unwrap();

    let mut rx = engine
        .send_message_with_history(request, false)
        .await
        .unwrap();
    let mut events = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while let Some(event) = rx.recv().await {
            assert!(!matches!(event, EngineEvent::Error(_)), "{event:?}");
            events.push(event);
        }
    })
    .await
    .unwrap();

    server.abort();
    let _ = server.await;
    let calls = recorded.lock().unwrap();
    assert_eq!(calls.len(), 3);
    let kinds: Vec<_> = calls
        .iter()
        .map(|(headers, _)| {
            headers
                .get("x-dcl-request-kind")
                .and_then(|v| v.to_str().ok())
        })
        .collect();
    assert_eq!(kinds, [Some("turn"), Some("compaction"), Some("turn")]);
    assert!(calls[1].1.to_string().contains("FRESH_LARGE_RESULT_TOKEN"));
    let second_body = calls[2].1.to_string();
    assert!(!second_body.contains(CLEARED_TOOL_RESULT));
    assert!(second_body.contains("FRESH_LARGE_RESULT_TOKEN"));
    assert!(!events.iter().any(|e| matches!(
        e,
        EngineEvent::CompactionNotice(msg) if msg.contains("cleared older tool results as fallback")
    )));
    assert!(!events
        .iter()
        .any(|e| matches!(e, EngineEvent::ContextReset { .. })));
}

#[tokio::test]
async fn mid_turn_compaction_cancellation_leaves_db_unmodified() {
    deepseek_code_core::config::OrchestrationConfig::init_global().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let big_file = dir.path().join("evidence.txt");
    std::fs::write(&big_file, "CANCEL_EVIDENCE_DATA ".repeat(2400)).unwrap();

    let paths = RuntimePaths::new(dir.path().join("data")).unwrap();
    let store = SessionStore::new(paths.open_database().unwrap());
    let id = store.create(dir.path(), "fixture-model", "fixture").unwrap();
    store
        .db
        .open_session(&id)
        .unwrap()
        .write(|w| {
            w.set_setting(
                PREFERENCES,
                &Preferences {
                    autocompact_percent: Some(50.try_into().unwrap()),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    store.append(&id, "user", "Read evidence").unwrap();
    let mut turn = store.db.start_turn_timer(&id).unwrap();
    let assistant_id = turn.ensure_segment().unwrap();

    let compact_started = Arc::new(Notify::new());
    let compact_started_clone = compact_started.clone();
    let file_path = big_file.to_string_lossy().into_owned();

    let app = Router::new().fallback(post(move |headers: HeaderMap, Json(_body): Json<Value>| {
        let compact_started = compact_started_clone.clone();
        let file_path = file_path.clone();
        async move {
            let is_compact = headers
                .get("x-dcl-request-kind")
                .and_then(|v| v.to_str().ok())
                == Some("compaction");
            if is_compact {
                compact_started.notify_one();
                std::future::pending::<()>().await;
            }
            let delta = json!({
                "tool_calls": [{
                    "index": 0,
                    "id": "call-read-1",
                    "type": "function",
                    "function": {"name": "Read", "arguments": json!({"file_path": file_path}).to_string()}
                }]
            });
            (
                [("content-type", "text/event-stream")],
                openai_sse(delta, "tool_calls", 300),
            )
                .into_response()
        }
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let provider: Provider = serde_json::from_value(json!({
        "id": "fixture",
        "name": "Fixture",
        "api_format": "openai",
        "base_url": format!("http://{addr}/v1"),
        "api_key": "fixture-key",
        "enabled": true,
        "models": [{
            "id": "fixture-model",
            "name": "fixture-model",
            "enabled": true,
            "max_tokens": 1000,
            "context_window": 32000,
            "supports_web_search": false
        }]
    }))
    .unwrap();
    let permissions = runtime::default_permissions();
    permissions.set_mode(PermissionMode::BypassPermissions);
    let engine = runtime::create_engine(
        &paths,
        store.db.clone(),
        Arc::new(tokio::sync::Mutex::new(ProviderManager::in_memory(
            vec![provider],
            paths.data_dir.join("config/providers.json"),
        ))),
        permissions,
        Arc::new(FileCache::new()),
    );
    let request: ChatRequest = serde_json::from_value(json!({
        "conversation_id": id,
        "messages": store.model_history(&id, &ApiFormat::OpenAI).unwrap(),
        "assistant_message_id": assistant_id,
        "standalone_frontend": true,
        "model": "fixture-model",
        "provider_id": "fixture",
        "workspace_path": dir.path(),
        "max_tokens": 1000
    }))
    .unwrap();

    let rx = engine
        .send_message_with_history(request, false)
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), compact_started.notified())
        .await
        .expect("mid-turn compaction should have started");
    // Dropping the receiver simulates Ctrl-C / host cancellation while compaction is in flight.
    drop(rx);
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    server.abort();
    let _ = server.await;
    assert_eq!(
        deepseek_code_core::services::compaction::count(&store.db, &id)
            .unwrap()
            .proven(),
        0,
        "cancelled mid-turn compaction must not commit a boundary"
    );
}

#[tokio::test]
async fn reported_input_tokens_prevent_premature_mid_turn_auto_compact() {
    deepseek_code_core::config::OrchestrationConfig::init_global().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let small_file = dir.path().join("note.txt");
    std::fs::write(&small_file, "small note\n").unwrap();

    let paths = RuntimePaths::new(dir.path().join("data")).unwrap();
    let store = SessionStore::new(paths.open_database().unwrap());
    let id = store.create(dir.path(), "fixture-model", "fixture").unwrap();
    store
        .db
        .open_session(&id)
        .unwrap()
        .write(|w| {
            w.set_setting(
                PREFERENCES,
                &Preferences {
                    autocompact_percent: Some(50.try_into().unwrap()),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    // Large ASCII prompt (~90 KB -> ~30,000 bytes/3 estimated tokens, above the 24,000 threshold),
    // while the provider reports only 12,000 real input tokens (far below 24,000).
    store
        .append(&id, "user", &"a".repeat(90_000))
        .unwrap();
    let mut turn = store.db.start_turn_timer(&id).unwrap();
    let assistant_id = turn.ensure_segment().unwrap();

    let step = Arc::new(AtomicUsize::new(0));
    let step_clone = step.clone();
    let compact_calls = Arc::new(AtomicUsize::new(0));
    let compact_calls_clone = compact_calls.clone();
    let file_path = small_file.to_string_lossy().into_owned();

    let app = Router::new().fallback(post(move |headers: HeaderMap, Json(_body): Json<Value>| {
        let step = step_clone.clone();
        let compact_calls = compact_calls_clone.clone();
        let file_path = file_path.clone();
        async move {
            if headers
                .get("x-dcl-request-kind")
                .and_then(|v| v.to_str().ok())
                == Some("compaction")
            {
                compact_calls.fetch_add(1, Ordering::SeqCst);
                return (
                    [("content-type", "text/event-stream")],
                    openai_sse(json!({"content": "UNEXPECTED_SUMMARY"}), "stop", 500),
                )
                    .into_response();
            }
            let current = step.fetch_add(1, Ordering::SeqCst);
            if current == 0 {
                let delta = json!({
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-read-small",
                        "type": "function",
                        "function": {"name": "Read", "arguments": json!({"file_path": file_path}).to_string()}
                    }]
                });
                (
                    [("content-type", "text/event-stream")],
                    openai_sse(delta, "tool_calls", 12_000),
                )
                    .into_response()
            } else {
                (
                    [("content-type", "text/event-stream")],
                    openai_sse(json!({"content": "DONE_WITHOUT_COMPACT"}), "stop", 12_100),
                )
                    .into_response()
            }
        }
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let provider: Provider = serde_json::from_value(json!({
        "id": "fixture",
        "name": "fixture",
        "base_url": format!("http://{addr}/v1"),
        "api_key": "test-key",
        "api_format": "openai",
        "enabled": true,
        "models": [{
            "id": "fixture-model",
            "name": "fixture-model",
            "enabled": true,
            "max_tokens": 1000,
            "context_window": 48_000,
            "supports_vision": false,
            "supports_web_search": false
        }]
    }))
    .unwrap();
    let permissions = runtime::default_permissions();
    permissions.set_mode(PermissionMode::BypassPermissions);
    let engine = runtime::create_engine(
        &paths,
        store.db.clone(),
        Arc::new(tokio::sync::Mutex::new(ProviderManager::in_memory(
            vec![provider],
            paths.data_dir.join("config/providers.json"),
        ))),
        permissions,
        Arc::new(FileCache::new()),
    );
    let request: ChatRequest = serde_json::from_value(json!({
        "conversation_id": id,
        "messages": store.model_history(&id, &ApiFormat::OpenAI).unwrap(),
        "assistant_message_id": assistant_id,
        "standalone_frontend": true,
        "model": "fixture-model",
        "provider_id": "fixture",
        "workspace_path": dir.path(),
        "max_tokens": 1000
    }))
    .unwrap();

    let mut rx = engine
        .send_message_with_history(request, false)
        .await
        .unwrap();
    while rx.recv().await.is_some() {}

    server.abort();
    let _ = server.await;
    assert_eq!(
        compact_calls.load(Ordering::SeqCst),
        0,
        "provider-reported 12k input tokens + small tool delta must not trigger 24k auto-compact"
    );
}
