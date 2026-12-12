use super::*;
use crate::{
    native_engine::provider_runtime::{stream_body, ProviderStream},
    performance::{AttemptBudget, AttemptCounter, RequestFailure},
};
use futures::TryStreamExt;

#[path = "../../../tests/support/codex_server.rs"]
mod mock;
use mock::{answer, completed, tool, Server};

fn provider(server: &Server) -> ResolvedProvider {
    ResolvedProvider {
        provider: serde_json::from_value(
            json!({"id":"test","name":"test","api_format":"openai","builtin_id":"openai",
            "base_url":server.base,"api_key":"fixture-only","enabled":true,"models":[]}),
        )
        .unwrap(),
        model: serde_json::from_value(json!({"id":"gpt-5.4","name":"fixture","enabled":true,
            "api":"openai-codex-responses","supports_web_search":false}))
        .unwrap(),
    }
}

fn body() -> Value {
    json!({"model":"gpt-5.4","stream":true,"store":false,"instructions":"stable","tools":[],
        "input":[{"type":"message","role":"user","content":"hello"}]})
}

fn opts() -> RequestOptions {
    RequestOptions::for_session(Some("session"))
}

async fn start(
    p: &ResolvedProvider,
    options: &RequestOptions,
    body: Value,
    max: u32,
) -> Result<(ProviderStream, AttemptCounter)> {
    stream_body(
        p,
        body,
        "user",
        false,
        256,
        None,
        options,
        reqwest::Client::new(),
        AttemptBudget::new(max),
    )
    .await
}

async fn run(p: &ResolvedProvider, options: &RequestOptions, body: Value) -> String {
    let (stream, count) = start(p, options, body, 1).await.unwrap();
    let chunks = stream.try_collect::<Vec<_>>().await.unwrap().concat();
    assert_eq!(count.attempts(), Some(1));
    assert!(chunks.ends_with("data: [DONE]\n\n"));
    chunks
}

#[tokio::test]
async fn tool_loop_exact_delta_and_http_parity() {
    let steps = vec![tool(0), answer()];
    let server = Server::start(None, [steps.clone(), steps].concat()).await;
    let options = opts();
    let p = provider(&server);
    let mut next = body();
    let input = next["input"].as_array_mut().unwrap();
    input.extend(tool(0)[3]["response"]["output"].as_array().unwrap().clone());
    let delta = json!({"type":"function_call_output","call_id":"call_0","output":"proof"});
    input.push(delta.clone());
    let a = run(&p, &options, body()).await;
    let b = run(&p, &options, next.clone()).await;
    assert!(
        a.contains("call_0") && a.contains("opaque_0") && a.contains("\"completion_tokens\":7"),
        "{a}"
    );
    assert!(b.contains("FINAL_ANSWER"));
    let temp = tempfile::tempdir().unwrap();
    crate::data_layout::write_config_file(
        temp.path().join("config/settings.json"),
        r#"{"codexTransport":"http"}"#,
    )
    .unwrap();
    let http = RequestOptions::from_root(temp.path(), Some("session"), "main");
    assert_eq!(a, run(&p, &http, body()).await);
    assert_eq!(b, run(&p, &http, next.clone()).await);
    let log = server.log.lock().unwrap();
    assert_eq!(log.gets.len(), 1);
    assert_eq!(log.gets[0]["authorization"], "Bearer fixture-only");
    assert_eq!(
        log.gets[0]["openai-beta"],
        "responses_websockets=2026-02-06"
    );
    assert_eq!(log.gets[0]["x-dcl-session-id"], "session");
    assert_eq!(log.sends[0].socket, Some(1));
    assert!(log.sends[0].body.get("stream").is_none());
    assert_eq!(log.sends[0].body["type"], "response.create");
    assert_eq!(log.sends[1].socket, Some(1));
    assert_eq!(log.sends[1].body["previous_response_id"], "resp_0");
    assert_eq!(log.sends[1].body["input"], json!([delta]));
    assert_eq!(log.sends[2].socket, None);
    assert_eq!(log.sends[3].body, next);
    assert!(log.sends[1].bytes < log.sends[3].bytes);
}

#[test]
fn normalization_does_not_hide_edited_calls_or_reasoning() {
    let output = tool(0)[3]["response"]["output"].as_array().unwrap().clone();
    let previous = Previous {
        body: body(),
        id: "r".into(),
        output: output.clone(),
    };
    let mut next = body();
    next["input"].as_array_mut().unwrap().extend(output);
    for key in ["id", "status"] {
        next["input"][2].as_object_mut().unwrap().remove(key);
    }
    assert!(previous.delta(&next).unwrap().is_empty());
    for (index, key) in [
        (2, "call_id"),
        (2, "name"),
        (2, "arguments"),
        (2, "status"),
        (2, "id"),
        (2, "other"),
        (1, "id"),
        (1, "encrypted_content"),
        (1, "summary"),
    ] {
        let mut edited = next.clone();
        edited["input"][index][key] = json!("different");
        assert!(previous.delta(&edited).is_err(), "{key}");
    }
    next["input"][0]["content"] = json!("edited");
    assert!(previous.delta(&next).is_err());
}

#[tokio::test]
async fn properties_model_and_credentials_force_full() {
    let server = Server::start(None, vec![vec![completed("r", json!([]))]; 6]).await;
    let options = opts();
    let mut p = provider(&server);
    let mut current = body();
    for i in 0..6 {
        match i {
            1 => current["tools"] = json!([{"name":"new"}]),
            2 => current["instructions"] = json!("different"),
            3 => {
                p.model.id = "gpt-5.5".into();
                current["model"] = json!(p.model.id);
            }
            4 => p.provider.api_key = "rotated".into(),
            5 => p.provider.api_key = "fixture-only".into(),
            _ => (),
        }
        run(&p, &options, current.clone()).await;
    }
    let log = server.log.lock().unwrap();
    assert_eq!(log.gets.len(), 4);
    assert_eq!(log.gets[2]["authorization"], "Bearer rotated");
    for send in &log.sends {
        assert_eq!(send.body["input"], body()["input"]);
        assert!(send.body.get("previous_response_id").is_none());
    }
}

#[tokio::test]
async fn auxiliary_and_non_codex_requests_only_post() {
    let server = Server::start(None, vec![answer(); 7]).await;
    let mut p = provider(&server);
    for kind in ["title", "suggestion", "compaction", "classifier", "search"] {
        run(&p, &opts().with_purpose(kind), body()).await;
    }
    let mut buffered = body();
    buffered["stream"] = json!(false);
    run(&p, &opts(), buffered).await;
    p.model.api = Some("openai-responses".into());
    run(&p, &opts(), body()).await;
    let log = server.log.lock().unwrap();
    assert!(log.gets.is_empty());
    assert_eq!(log.sends.len(), 7);
}

#[tokio::test]
async fn upgrade_refusal_or_immediate_close_falls_back_once_per_endpoint() {
    let options = opts();
    for status in [Some(404), Some(405), Some(426), Some(502), Some(0), None] {
        let mut steps = vec![answer(), answer()];
        if status.is_none() {
            steps.insert(0, vec![json!("close")]);
        }
        let server = Server::start(status, steps).await;
        let p = provider(&server);
        for _ in 0..2 {
            assert!(run(&p, &options, body()).await.contains("FINAL_ANSWER"));
        }
        let log = server.log.lock().unwrap();
        assert_eq!(log.gets.len(), 1, "{status:?}");
        assert_eq!(
            log.sends
                .iter()
                .filter(|s| s.socket.is_none() && s.body == body())
                .count(),
            2
        );
    }
}

#[tokio::test]
async fn refused_tcp_connect_uses_http_in_same_attempt() {
    let server = Server::start(None, vec![]).await;
    let p = provider(&server);
    drop(server);
    let options = opts();
    let err = start(&p, &options, body(), 1).await.err().unwrap();
    assert_eq!(
        err.downcast_ref::<RequestFailure>().unwrap().attempts(),
        Some(1)
    );
    assert_eq!(
        options.codex_pool.sessions.lock().unwrap()["session"]
            .http
            .len(),
        1
    );
}

#[tokio::test]
async fn handshake_and_wrapped_status_keep_retry_after_without_post() {
    for (handshake, code) in [
        (true, 401),
        (true, 403),
        (true, 429),
        (false, 429),
        (false, 400),
        (false, 503),
    ] {
        let event = json!({"type":"error","status":code,"error":{"code":"rate_limit_exceeded"},"headers":{"Retry-After":"3"}});
        let server = Server::start(
            handshake.then_some(code),
            vec![vec![json!({"type":"response.created"}), event]],
        )
        .await;
        let p = provider(&server);
        let options = opts();
        let req = Request::new(
            reqwest::Method::POST,
            format!("{}/responses", server.base).parse().unwrap(),
        );
        let response = open(&req, body(), &options, &p, None)
            .await
            .unwrap()
            .unwrap();
        let error = crate::performance::checked_response(response)
            .await
            .unwrap_err();
        let api = error
            .downcast_ref::<crate::performance::ApiError>()
            .unwrap();
        assert_eq!(api.status, code);
        assert_eq!(api.retry_after, Some(Duration::from_secs(3)));
        assert!(server
            .log
            .lock()
            .unwrap()
            .sends
            .iter()
            .all(|s| s.socket.is_some()));
    }
}

#[tokio::test]
async fn wrapped_429_retries_as_api_error_and_401_stops() {
    for code in [401, 429] {
        let event = json!({"type":"error","status":code,"error":{"message":"fixture"},"headers":{"retry-after":"0"}});
        let server = Server::start(None, vec![vec![event], answer()]).await;
        let result = start(&provider(&server), &opts(), body(), 2).await;
        if code == 401 {
            let err = result.err().unwrap();
            let failure = err.downcast_ref::<RequestFailure>().unwrap();
            assert_eq!(failure.status(), Some(401));
            assert_eq!(failure.attempts(), Some(1));
        } else {
            let (stream, count) = result.unwrap();
            assert!(stream
                .try_collect::<Vec<_>>()
                .await
                .unwrap()
                .concat()
                .contains("FINAL_ANSWER"));
            assert_eq!(count.attempts(), Some(2));
        }
        let log = server.log.lock().unwrap();
        assert_eq!(log.gets.len(), if code == 401 { 1 } else { 2 });
        assert!(log.sends.iter().all(|s| s.socket.is_some()));
    }
}

#[tokio::test]
async fn expired_connection_reissues_full_only_once_before_content() {
    for code in [
        "previous_response_not_found",
        "websocket_connection_limit_reached",
    ] {
        let error = json!({"type":"error","status":400,"error":{"code":code}});
        let server = Server::start(
            None,
            vec![
                vec![completed("resp", json!([]))],
                vec![json!({"type":"response.in_progress"}), error.clone()],
                answer(),
                vec![error.clone()],
                vec![error],
            ],
        )
        .await;
        let options = opts();
        let p = provider(&server);
        run(&p, &options, body()).await;
        let mut next = body();
        next["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"user","content":"more"}));
        assert!(run(&p, &options, next.clone())
            .await
            .contains("FINAL_ANSWER"));
        let err = start(&p, &options, body(), 1).await.err().unwrap();
        assert_eq!(
            err.downcast_ref::<RequestFailure>().unwrap().status(),
            Some(400)
        );
        let log = server.log.lock().unwrap();
        assert_eq!(log.gets.len(), 3);
        assert_eq!(log.sends.len(), 5);
        assert_eq!(log.sends[1].body["previous_response_id"], "resp");
        assert_eq!(log.sends[2].body["input"], next["input"]);
        assert_eq!(log.sends[2].socket, Some(2));
        assert!(log.sends[2].body.get("previous_response_id").is_none());
    }
}

#[tokio::test]
async fn prelude_close_spends_retry_but_content_never_replays() {
    let server = Server::start(
        None,
        vec![
            vec![json!({"type":"response.created"}), json!("close")],
            answer(),
        ],
    )
    .await;
    let (stream, count) = start(&provider(&server), &opts(), body(), 2).await.unwrap();
    assert!(stream
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .concat()
        .contains("FINAL_ANSWER"));
    assert_eq!(count.attempts(), Some(2));
    assert_eq!(server.log.lock().unwrap().gets.len(), 2);
    for end in [
        json!("close"),
        json!({"type":"error","status":400,"error":{"code":"previous_response_not_found"}}),
    ] {
        let server = Server::start(
            None,
            vec![vec![
                json!({"type":"response.output_text.delta","delta":"once"}),
                end.clone(),
            ]],
        )
        .await;
        let (mut stream, count) = start(&provider(&server), &opts(), body(), 2).await.unwrap();
        assert!(stream.next().await.unwrap().unwrap().contains("once"));
        let error = stream.next().await.unwrap().unwrap_err();
        let failure = error.downcast_ref::<RequestFailure>().unwrap();
        assert_eq!(failure.as_json()["contentStarted"], true);
        if end.is_object() {
            assert_eq!(failure.status(), Some(400));
        }
        assert_eq!(count.attempts(), Some(1));
        assert_eq!(server.log.lock().unwrap().sends.len(), 1);
    }
}

#[tokio::test]
async fn concurrent_children_and_same_session_checkouts_never_share() {
    for same in [false, true] {
        let server = Server::start(None, vec![answer(), answer()]).await;
        let a = opts().with_purpose("subagent");
        let mut b = a.clone();
        if !same {
            b.session_id = Some("second-child".into());
        }
        let p = provider(&server);
        let (first, second) = tokio::join!(start(&p, &a, body(), 1), start(&p, &b, body(), 1));
        for open in [first, second] {
            assert!(open
                .unwrap()
                .0
                .try_collect::<Vec<_>>()
                .await
                .unwrap()
                .concat()
                .contains("FINAL_ANSWER"));
        }
        let log = server.log.lock().unwrap();
        assert_eq!(log.gets.len(), 2);
        assert_ne!(log.sends[0].socket, log.sends[1].socket);
    }
}

#[tokio::test]
async fn pong_and_large_message() {
    let text = "a".repeat(3 * 1024 * 1024);
    let server = Server::start(
        None,
        vec![vec![
            json!("ping"),
            json!({"type":"response.output_text.delta","delta":text}),
            json!("ping"),
            completed("r", json!([])),
        ]],
    )
    .await;
    let result = run(&provider(&server), &opts(), body()).await;
    assert!(result.contains(&text));
    assert_eq!(server.log.lock().unwrap().pongs, 2);
}

async fn wait_closed(server: &Server) {
    timeout(Duration::from_secs(3), async {
        while server.log.lock().unwrap().closed == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("server did not see disconnect");
}

#[tokio::test]
async fn cancellation_drop_and_parked_socket_lifetime() {
    for mode in ["reading", "tool", "session", "end", "idle"] {
        let server = Server::start(None, vec![answer()]).await;
        let options = opts();
        let p = provider(&server);
        if mode == "reading" {
            let (mut stream, _) = start(&p, &options, body(), 1).await.unwrap();
            stream.next().await.unwrap().unwrap();
            drop(stream);
        } else {
            run(&p, &options, body()).await;
            match mode {
                "session" => drop(options),
                "end" => options.codex_pool.end("session"),
                "tool" => drop(Turn::new(&options)),
                _ => {
                    tokio::time::pause();
                    tokio::time::advance(KEEP_ALIVE + Duration::from_millis(1)).await;
                    tokio::time::resume();
                }
            }
        }
        wait_closed(&server).await;
    }
}

#[tokio::test]
async fn silent_body_hits_existing_ninety_second_idle_deadline() {
    let server = Server::start(
        None,
        vec![vec![
            json!({"type":"response.output_text.delta","delta":"start"}),
        ]],
    )
    .await;
    let (mut stream, count) = start(&provider(&server), &opts(), body(), 2).await.unwrap();
    assert!(stream.next().await.unwrap().unwrap().contains("start"));
    tokio::time::pause();
    let error = stream.next().await.unwrap().unwrap_err();
    tokio::time::resume();
    assert_eq!(
        error.downcast_ref::<RequestFailure>().unwrap().as_json()["cause"],
        "provider stream stalled for 90s without new bytes"
    );
    assert_eq!(count.attempts(), Some(1));
}
