use super::*;
use crate::native_engine::{
    anthropic_client::{AnthropicClient, AnthropicContent, AnthropicMessage},
    openai_client::{OpenAIClient, OpenAIContent, OpenAIMessage},
    provider_manager::{Provider, ResolvedProvider},
    request_trace::RequestTrace,
};
use axum::{extract::State, http::StatusCode, routing::post, Json, Router};
use std::sync::{Arc, Mutex};

type Requests = Arc<Mutex<Vec<(HeaderMap, Value)>>>;

async fn capture(
    State(requests): State<Requests>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl axum::response::IntoResponse {
    let retry = headers["x-dcl-retry-count"] == "0";
    requests.lock().unwrap().push((headers, body));
    (
        if retry {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::BAD_REQUEST
        },
        Json(json!({"error":{"message":"fixture rejection"}})),
    )
}

#[tokio::test]
async fn model_transports_preserve_identity_effort_and_retry_ids() {
    let requests: Requests = Default::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .fallback(post(capture))
        .with_state(requests.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut previous_turn = String::new();
    for (index, (builtin, api, mode)) in [
        (None, "anthropic-messages", "observed"),
        (None, "anthropic-messages", "stream"),
        (None, "anthropic-messages", "single"),
        (None, "openai-completions", "observed"),
        (None, "openai-completions", "single"),
        (Some("anthropic"), "anthropic-messages", "observed"),
        (Some("openai"), "openai-responses", "observed"),
        (Some("opencode-go"), "openai-completions", "observed"),
    ]
    .into_iter()
    .enumerate()
    {
        let p: Provider = serde_json::from_value(json!({"id":"fixture","name":"fixture","base_url":url,"api_key":"test-only","api_format":"openai","builtin_id":builtin,"enabled":true,"models":[{"id":"gpt-6-astra","name":"fixture","enabled":true,"max_tokens":8192,"supports_vision":true,"supports_web_search":false,"api":api,"effort":"xhigh"}]})).unwrap();
        let mut p = ResolvedProvider {
            model: p.models[0].clone(),
            provider: p,
        };
        p.model.effort = Some("xhigh".into());
        let identity =
            TurnIdentity::new(Some("session-child".into()), Some("session-parent".into()));
        let request_id = format!("request-{index}");
        identity
            .scope(async {
                let (tx, _rx) = tokio::sync::mpsc::channel(8);
                let mut trace = RequestTrace::new(json!({"id":request_id}));
                let context = trace.capture_context(tx);
                assert_eq!(trace.started()["sessionId"], "session-child");
                assert_eq!(trace.started()["parentSessionId"], "session-parent");
                let failed = if builtin.is_none() && api == "anthropic-messages" {
                    let client = AnthropicClient::new();
                    let messages = vec![AnthropicMessage {
                        role: "user".into(),
                        content: AnthropicContent::Text("hello".into()),
                    }];
                    match mode {
                        "single" => client
                            .send_message(&p, messages, None, vec![], 8192)
                            .await
                            .is_err(),
                        "stream" => client
                            .send_message_stream(&p, messages, None, vec![], 8192)
                            .await
                            .is_err(),
                        _ => client
                            .send_message_stream_with_thinking_observed(
                                &p,
                                messages,
                                None,
                                vec![],
                                8192,
                                true,
                                Some(&context),
                            )
                            .await
                            .is_err(),
                    }
                } else {
                    let client = OpenAIClient::new();
                    let messages = vec![OpenAIMessage {
                        role: "user".into(),
                        content: OpenAIContent::Text("hello".into()),
                        tool_calls: None,
                        tool_call_id: None,
                        reasoning_content: None,
                        provider_content: None,
                    }];
                    if mode == "single" {
                        client
                            .send_message(&p, messages, None, vec![], 8192)
                            .await
                            .is_err()
                    } else {
                        client
                            .send_message_stream_observed(
                                &p,
                                messages,
                                None,
                                vec![],
                                8192,
                                Some(&context),
                            )
                            .await
                            .is_err()
                    }
                };
                assert!(failed);
                let captured = requests.lock().unwrap();
                let pair = &captured[index * 2..];
                assert_eq!(pair.len(), 2);
                for (attempt, (headers, body)) in pair.iter().enumerate() {
                    // Generic session headers are not sent to any provider.
                    assert!(!headers.contains_key("x-session-id"));
                    assert!(!headers.contains_key("session-id"));
                    assert!(!headers.contains_key("thread-id"));
                    if builtin == Some("opencode-go") {
                        assert_eq!(headers["x-opencode-session"], "session-child");
                    } else {
                        assert!(!headers.contains_key("x-opencode-session"));
                    }
                    assert_eq!(headers["x-dcl-session-id"], "session-child");
                    assert_eq!(headers["x-parent-session-id"], "session-parent");
                    assert_eq!(headers["x-dcl-runtime"], "rust");
                    assert_eq!(headers["x-dcl-request-kind"], "turn");
                    assert_eq!(headers["x-client-request-id"], headers["x-request-id"]);
                    assert!(!headers["originator"].is_empty());
                    assert!(headers.contains_key("user-agent"));
                    assert_eq!(headers["x-dcl-retry-count"], attempt.to_string());
                    assert_eq!(headers["x-request-id"], pair[0].0["x-request-id"]);
                    assert_eq!(headers["x-dcl-turn-id"], pair[0].0["x-dcl-turn-id"]);
                    assert_eq!(
                        headers["x-dcl-turn-id"],
                        trace.started()["turnId"].as_str().unwrap()
                    );
                    if mode == "observed" {
                        assert_eq!(headers["x-request-id"], request_id);
                    }
                    if api == "anthropic-messages" {
                        assert_eq!(body["output_config"]["effort"], "xhigh");
                        assert_eq!(body["thinking"]["type"], "adaptive");
                        assert!(body["thinking"].get("budget_tokens").is_none());
                    } else if api == "openai-responses" {
                        assert_eq!(body["reasoning"]["effort"], "xhigh");
                    } else {
                        assert_eq!(body["reasoning_effort"], "xhigh");
                    }
                }
                assert_ne!(pair[0].0["x-dcl-turn-id"], previous_turn);
                previous_turn = pair[0].0["x-dcl-turn-id"].to_str().unwrap().into();
            })
            .await;
    }
    server.abort();
}

#[tokio::test]
async fn simultaneous_sessions_children_and_cancellation_do_not_leak_identity() {
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut tasks = Vec::new();
    for session in ["one", "two"] {
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(
            TurnIdentity::new(Some(session.into()), None).scope(async move {
                barrier.wait().await;
                let headers = RequestIdentity::new(None, true, "main").headers();
                assert_eq!(headers["x-opencode-session"], session);
                assert_eq!(headers["x-dcl-session-id"], session);
                // A provider that is not OpenCode never receives a session ID.
                let other = RequestIdentity::new(None, false, "main").headers();
                assert!(!other.contains_key("x-opencode-session"));
                assert!(!other.contains_key("session-id"));
                TurnIdentity::new(Some("child".into()), None)
                    .scope(async {
                        let headers = RequestIdentity::new(None, true, "main").headers();
                        assert_eq!(headers["x-parent-session-id"], session);
                        assert_eq!(headers["x-opencode-session"], "child");
                        assert!(!headers.contains_key("session-id"));
                    })
                    .await;
                assert_eq!(
                    RequestIdentity::new(None, true, "main").headers()["x-opencode-session"],
                    session
                );
            }),
        ));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(1),
        TurnIdentity::new(Some("cancelled".into()), None).scope(std::future::pending::<()>()),
    )
    .await;
    let headers = RequestIdentity::new(None, true, "main").headers();
    assert!(!headers.contains_key("session-id"));
    // Outside a conversation the routing session falls back to the request ID.
    assert_eq!(headers["x-opencode-session"], headers["x-request-id"]);
    assert!(!RequestIdentity::new(None, false, "main")
        .headers()
        .contains_key("x-opencode-session"));
}

#[tokio::test]
async fn explicit_session_identity_covers_manual_compaction_requests_and_retries() {
    let requests: Requests = Default::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .fallback(post(capture))
        .with_state(requests.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let p: Provider = serde_json::from_value(json!({
        "id": "fixture", "name": "fixture", "base_url": url, "api_key": "test-only",
        "api_format": "openai", "enabled": true,
        "models": [{"id": "fixture-model", "name": "fixture", "enabled": true,
            "supports_web_search": false, "api": "openai-completions"}]
    }))
    .unwrap();
    let p = ResolvedProvider {
        model: p.models[0].clone(),
        provider: p,
    };
    // Manual compaction runs without a turn scope, so the explicit session is
    // the only identity available. Two sends model the retry counter.
    let identity = RequestIdentity::for_explicit(
        &p,
        "compaction",
        Some("manual-compaction"),
        Some("parent-session"),
        Some("fixed-request-id"),
    );
    let client = reqwest::Client::new();
    for _ in 0..2 {
        client
            .post(format!("{}/v1/responses/compact", url))
            .headers(identity.headers())
            .json(&json!({}))
            .send()
            .await
            .unwrap();
    }
    let seen = requests.lock().unwrap();
    assert_eq!(seen.len(), 2);
    for (attempt, (headers, _)) in seen.iter().enumerate() {
        assert_eq!(headers["x-dcl-session-id"], "manual-compaction");
        assert_eq!(headers["x-parent-session-id"], "parent-session");
        assert_eq!(headers["x-dcl-request-kind"], "compaction");
        assert_eq!(headers["x-request-id"], "fixed-request-id");
        assert_eq!(headers["x-client-request-id"], "fixed-request-id");
        assert_eq!(headers["x-dcl-retry-count"], attempt.to_string());
        assert!(!headers["originator"].is_empty());
        assert!(headers.contains_key("user-agent"));
    }
    drop(seen);
    // A live turn still owns identity when its session differs from the
    // explicit one.
    TurnIdentity::new(Some("turn-session".into()), None)
        .scope(async {
            let headers = RequestIdentity::for_explicit(
                &p,
                "compaction",
                Some("manual-compaction"),
                None,
                None,
            )
            .headers();
            assert_eq!(headers["x-dcl-session-id"], "turn-session");
        })
        .await;
    server.abort();
}

#[test]
fn request_kind_maps_purposes_without_forwarding_opaque_text() {
    for (purpose, expected) in [
        ("", "turn"),
        ("main", "turn"),
        ("subagent", "turn"),
        ("compaction", "compaction"),
        ("web_search", "web-search"),
        ("suggestion", "suggestion"),
        ("title", "title"),
        ("side_question", "side-question"),
        ("has space", "other"),
        ("naïve", "other"),
    ] {
        assert_eq!(request_kind(purpose), expected, "{purpose:?}");
    }
    assert_eq!(request_kind(&"x".repeat(33)), "other");
}

#[tokio::test]
async fn cache_scope_shares_prompt_cache_key_across_child_sessions_without_merging_ids() {
    let key_a = TurnIdentity::new(Some("child-1".into()), Some("parent-a".into()))
        .with_cache_scope(Some("subagent:web-fetch".into()))
        .scope(async {
            let headers = RequestIdentity::new(None, false, "subagent").headers();
            assert_eq!(headers["x-dcl-session-id"], "child-1");
            assert_eq!(headers["x-parent-session-id"], "parent-a");
            prompt_cache_key(Some("child-1")).unwrap()
        })
        .await;
    let key_b = TurnIdentity::new(Some("child-2".into()), Some("parent-b".into()))
        .with_cache_scope(Some("subagent:web-fetch".into()))
        .scope(async {
            let headers = RequestIdentity::new(None, false, "subagent").headers();
            assert_eq!(headers["x-dcl-session-id"], "child-2");
            assert_eq!(headers["x-parent-session-id"], "parent-b");
            prompt_cache_key(Some("child-2")).unwrap()
        })
        .await;
    let parent_key = TurnIdentity::new(Some("parent-a".into()), None)
        .scope(async { prompt_cache_key(Some("parent-a")).unwrap() })
        .await;
    assert_eq!(key_a, key_b);
    assert_ne!(key_a, parent_key);
}

/// Every reqwest `.post(` in core and CLI must either take its headers from
/// `RequestIdentity` or be a documented non-model integration. This is a
/// textual guard: it keeps a new provider request from silently bypassing the
/// session identity headers, and the allowlist records why each exception is
/// safe. Entries are paths relative to `crates/`.
#[test]
fn request_identity_covers_every_model_provider_post() {
    const ALLOWLIST: &[(&str, &str)] = &[
        ("core/src/foreground.rs", "loopback admission test fixture"),
        ("core/src/memory/mod.rs", "memory backend API"),
        ("core/src/scheduler/mod.rs", "scheduled webhook delivery"),
        ("core/src/computer_use/http_bridge.rs", "local computer bridge"),
        ("core/src/computer_use/browserless.rs", "local browserless service"),
        ("core/src/tools/browser/http.rs", "local dsb browser service"),
        ("core/src/services/anthropic_auth.rs", "OAuth token exchange"),
        ("core/src/services/voice.rs", "speech service"),
        ("core/src/services/remote_control.rs", "remote control sync"),
        ("core/src/services/team.rs", "team sync service"),
        ("core/src/services/feedback.rs", "telemetry"),
        ("core/src/services/github_connector.rs", "GitHub OAuth"),
        ("core/src/services/ide.rs", "local IDE bridge"),
        ("core/src/services/tool_hook_http.rs", "tool hook endpoint"),
        ("core/src/mcp/transport.rs", "MCP transport"),
        ("core/src/mcp/composio.rs", "MCP transport"),
        ("core/src/knowledge/github_hub.rs", "GitHub OAuth"),
        ("core/src/im_integration/mod.rs", "messaging webhooks"),
        ("core/src/im_integration/adapters/telegram_adapter.rs", "messaging webhooks"),
        ("core/src/im_integration/adapters/feishu_adapter.rs", "messaging webhooks"),
        ("core/src/im_integration/adapters/dingtalk_adapter.rs", "messaging webhooks"),
        ("core/src/im_integration/adapters/wecom_adapter.rs", "messaging webhooks"),
        ("core/src/github/mod.rs", "GitHub API"),
        ("core/src/app_studio/mod.rs", "generated JavaScript string"),
        ("core/src/native_engine/provider_runtime/cloud_auth.rs", "cloud OAuth token exchange"),
        ("core/src/native_engine/model_http.rs", "HTTP client fixture"),
        (
            "core/src/native_engine/auto_permissions.rs",
            "classifier transport without session request identity",
        ),
        ("core/src/native_engine/tests/stream_retry_tests.rs", "transport fixture"),
        ("core/src/native_engine/request_recording/tests.rs", "transport fixture"),
        ("core/src/tools/image_generation.rs", "provider image API, reviewed separately"),
        ("core/src/research/mod.rs", "provider research adapter, reviewed separately"),
        ("cli/src/server_account.rs", "dc-server account API; the server adds identity"),
    ];
    fn sources(root: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, found);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                found.push(path);
            }
        }
    }
    let core = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let crates = core.parent().unwrap();
    let mut files = Vec::new();
    sources(&core.join("src"), &mut files);
    let cli = crates.join("cli/src");
    if cli.is_dir() {
        sources(&cli, &mut files);
    }
    let allowed = |relative: &str| {
        ALLOWLIST
            .iter()
            .any(|(path, _reason)| *path == relative)
    };
    let mut failures = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        if !text.contains(".post(") {
            continue;
        }
        let relative = file
            .strip_prefix(crates)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        // These tools each POST to one reader service, not to a model. Keep
        // any additional POST in either file subject to review.
        if matches!(
            relative.as_str(),
            "core/src/tools/web.rs" | "core/src/tools/web_playwright.rs"
        ) && text.matches(".post(").count() == 1
            && text.contains(".post(endpoint)")
        {
            continue;
        }
        if !allowed(&relative) && !text.contains("RequestIdentity") {
            failures.push(relative);
        }
    }
    assert!(
        failures.is_empty(),
        "model-provider .post( calls must take headers from RequestIdentity or be allowlisted: {failures:?}"
    );
}

#[test]
fn only_open_code_providers_are_routed_by_session() {
    fn provider(builtin: Option<&str>, base_url: &str) -> ResolvedProvider {
        let p: Provider = serde_json::from_value(json!({
            "id": "fixture", "name": "fixture", "base_url": base_url,
            "api_key": "test-only", "api_format": "openai", "builtin_id": builtin,
            "enabled": true,
            "models": [{"id":"fixture-model","name":"fixture","enabled":true,"supports_web_search":false}]
        }))
        .unwrap();
        ResolvedProvider {
            model: p.models[0].clone(),
            provider: p,
        }
    }
    assert!(is_opencode(&provider(
        Some("opencode-go"),
        "https://example.test/v1"
    )));
    assert!(is_opencode(&provider(
        Some("opencode"),
        "https://example.test/v1"
    )));
    // A custom provider that points at the OpenCode host is recognized too.
    assert!(is_opencode(&provider(
        None,
        "https://opencode.ai/inference/go/openai/v1"
    )));
    assert!(is_opencode(&provider(None, "https://api.opencode.ai/v1")));
    assert!(!is_opencode(&provider(
        Some("openai"),
        "https://api.openai.com/v1"
    )));
    assert!(!is_opencode(&provider(None, "https://example.com/v1")));
    // A host that merely contains the name is not OpenCode.
    assert!(!is_opencode(&provider(None, "https://not-opencode.ai/v1")));
    assert!(!is_opencode(&provider(
        None,
        "https://opencode.ai.example.com/v1"
    )));
}

#[test]
fn anthropic_effort_preserves_schema_and_legacy_thinking() {
    use crate::native_engine::anthropic_client::apply_effort;
    let mut body = json!({"output_config":{"format":{"type":"json_schema"}}});
    apply_effort(&mut body, "xhigh", "gpt-6-astra", 8192).unwrap();
    assert_eq!(body["output_config"]["format"]["type"], "json_schema");
    assert_eq!(body["output_config"]["effort"], "xhigh");
    let mut legacy = json!({});
    apply_effort(&mut legacy, "high", "claude-sonnet-4-5", 8192).unwrap();
    assert_eq!(legacy["thinking"]["budget_tokens"], 8191);
    assert!(legacy.get("output_config").is_none());
    assert!(apply_effort(&mut json!({}), "invalid", "claude-opus-4-6", 8192).is_err());
    apply_effort(&mut legacy, "off", "claude-sonnet-4-5", 8192).unwrap();
    assert_eq!(legacy["thinking"]["type"], "disabled");
}
