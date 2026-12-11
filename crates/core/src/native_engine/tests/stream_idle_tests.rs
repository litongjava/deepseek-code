use super::*;
use crate::native_engine::{
    engine_core::ReasoningMode,
    provider_manager::ResolvedProvider,
    tool_loop::{EngineEvent, ToolLoopExecutor},
};
use axum::{body::Body, routing::post, Router};
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

const IDLE: Duration = Duration::from_secs(1);
const GAP: Duration = Duration::from_millis(20);

fn data(event: Value) -> String {
    format!("data: {event}\n\n")
}

fn chat(delta: Value, finish: Value) -> String {
    data(json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]}))
}

async fn run_turn(responses: bool, stall: bool) {
    let dir = tempfile::tempdir().unwrap();
    let file = "x".repeat(64);
    std::fs::write(dir.path().join(&file), "read proof").unwrap();
    let args = json!({"file_path":file}).to_string();
    let posts = Arc::new(AtomicUsize::new(0));
    let counter = posts.clone();
    let path = if responses {
        "/v1/responses"
    } else {
        "/v1/chat/completions"
    };
    let app = Router::new().route(path, post(move || {
        let first = counter.fetch_add(1, Ordering::SeqCst) == 0;
        let args = args.clone();
        async move {
            let body = async_stream::stream! {
                let text = if first { "starting" } else { "finished" };
                yield Ok::<_, std::io::Error>(if responses {
                    data(json!({"type":"response.output_text.delta","delta":text}))
                } else {
                    chat(json!({"content":text}), Value::Null)
                });
                if stall {
                    // Keep the connection open: EOF isn't an idle timeout.
                    futures::future::pending::<()>().await;
                }
                let mut item = json!({"type":"function_call","id":"fc","call_id":"call","name":"Read","arguments":""});
                if first {
                    yield Ok(if responses {
                        data(json!({"type":"response.output_item.added","output_index":0,"item":item}))
                    } else {
                        chat(json!({"tool_calls":[{"index":0,"id":"call","type":"function","function":{"name":"Read","arguments":""}}]}), Value::Null)
                    });
                    // At 20 ms per character the arguments alone outlive IDLE.
                    for c in args.chars() {
                        tokio::time::sleep(GAP).await;
                        yield Ok(if responses {
                            data(json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc","delta":c}))
                        } else {
                            chat(json!({"tool_calls":[{"index":0,"function":{"arguments":c}}]}), Value::Null)
                        });
                    }
                    // A split keep-alive comment also outlives IDLE, with no complete SSE frame.
                    yield Ok(":".into());
                    for _ in 0..60 {
                        tokio::time::sleep(GAP).await;
                        yield Ok(" ".into());
                    }
                    yield Ok("\n\n".into());
                    item["arguments"] = json!(args);
                    if responses {
                        yield Ok(data(json!({"type":"response.output_item.done","item":item})));
                    }
                }
                if responses {
                    let output = if first { vec![item] } else { vec![] };
                    yield Ok(data(json!({"type":"response.completed","response":{"status":"completed","output":output}})));
                } else {
                    yield Ok(chat(json!({}), json!(if first { "tool_calls" } else { "stop" })));
                    yield Ok("data: [DONE]\n\n".into());
                }
            };
            ([("content-type", "text/event-stream")], Body::from_stream(body))
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let api = if responses {
        "openai-responses"
    } else {
        "openai-completions"
    };
    let provider = ResolvedProvider {
        provider: serde_json::from_value(json!({"id":"fixture","name":"fixture","api_format":"openai","api_key":"fixture","builtin_id":"openai","base_url":base,"enabled":true,"models":[]})).unwrap(),
        model: serde_json::from_value(json!({"id":"fixture","name":"fixture","enabled":true,"supports_web_search":false,"api":api})).unwrap(),
    };
    let (tx, mut events) = tokio::sync::mpsc::channel(512);
    let mut engine = ToolLoopExecutor::new(
        provider,
        vec![json!({"role":"user","content":"Read the fixture"})],
        None,
        256,
        tx,
        dir.path().to_string_lossy().into_owned(),
        ReasoningMode::Standard,
    )
    .with_permission_host(false);
    let (text, stop) = tokio::time::timeout(
        Duration::from_secs(12),
        TEST_STREAM_IDLE.scope(IDLE, Box::pin(engine.execute())),
    )
    .await
    .expect("turn deadline")
    .unwrap();
    server.abort();
    let mut reads = 0;
    let mut failure = Value::Null;
    while let Ok(event) = events.try_recv() {
        match event {
            EngineEvent::ToolUseDone {
                tool_name,
                output,
                is_error,
                ..
            } => {
                assert_eq!(tool_name, "Read");
                assert!(!is_error && output.contains("read proof"), "{output}");
                reads += 1;
            }
            EngineEvent::RequestSnapshot(snapshot) if snapshot["status"] == "error" => {
                failure = snapshot["failure"].clone();
            }
            _ => {}
        }
    }
    if stall {
        assert_eq!(stop.as_deref(), Some("stream_error"));
        assert_eq!(
            failure["cause"],
            "provider stream stalled for 1s without new bytes"
        );
        assert_eq!(text, "starting");
        assert_eq!(reads, 0);
        assert_eq!(posts.load(Ordering::SeqCst), 1);
    } else {
        assert!(failure.is_null(), "{failure}");
        assert!(text.ends_with("finished"), "{text:?}, stop={stop:?}");
        assert_eq!(reads, 1);
        assert_eq!(posts.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test]
async fn responses_argument_deltas_keep_the_turn_alive() {
    run_turn(true, false).await;
}

#[tokio::test]
async fn chat_argument_deltas_keep_the_turn_alive() {
    run_turn(false, false).await;
}

#[tokio::test]
async fn silence_after_content_still_times_out_on_both_protocols() {
    run_turn(true, true).await;
    run_turn(false, true).await;
}
