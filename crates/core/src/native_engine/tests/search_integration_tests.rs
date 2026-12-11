use super::*;

fn search_provider(base: &str, id: &str) -> ResolvedProvider {
    serde_json::from_value::<crate::native_engine::provider_manager::Provider>(json!({
        "id": id, "name": id, "base_url": base, "api_key": format!("key-{id}"),
        "api_format": "openai", "models": [], "enabled": true,
        "web_search_strategy": "openai_native"
    }))
    .map(|provider| ResolvedProvider {
        provider,
        model: serde_json::from_value(json!({
            "id": id, "name": id, "enabled": true,
            "supports_vision": false, "supports_web_search": true
        }))
        .unwrap(),
    })
    .unwrap()
}

#[tokio::test]
async fn web_search_rejects_invalid_batches_before_any_provider_request() {
    let schema = get_tool_definitions()
        .into_iter()
        .find(|d| d.name == "WebSearch")
        .unwrap()
        .input_schema;
    for bad in [
        json!({"query":"one", "queries":["two"]}),
        json!({"queries":[]}),
        json!({"queries":vec!["term";6]}),
        json!({"queries":[42]}),
        json!({"queries":["ok", "x".repeat(2001)]}),
    ] {
        assert!(crate::structured_output::validate_result(&schema, &bad.to_string()).is_err());
        assert!(
            web_search_batch::run(bad, |_| async { panic!("provider must not be called") })
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn web_search_batches_overlap_filter_and_deduplicate_in_request_order() {
    use axum::{http::StatusCode, response::IntoResponse, routing::post, Json, Router};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = search_provider(
        &format!("http://{}", listener.local_addr().unwrap()),
        "batch",
    );
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let app = Router::new().route("/v1/responses", post(move |Json(body): Json<Value>| {
        let barrier = barrier.clone();
        async move {
            let query = body["input"].to_string();
            if query.contains("failure") { return StatusCode::SERVICE_UNAVAILABLE.into_response(); }
            // Cannot finish either response unless both requests are in flight.
            timeout(Duration::from_secs(5), barrier.wait()).await.unwrap();
            let name = if query.contains("first") { "first" } else { "second" };
            Json(json!({"id":name,"status":"completed","output":[{"type":"web_search_call","status":"completed","action":{"sources":[
                {"url":"https://docs.example/shared","title":"Shared"},
                {"url":format!("https://docs.example/{name}"),"title":name},
                {"url":"https://blocked.docs.example/no","title":"Blocked"},
                {"url":"https://unrelated.test/no","title":"Outside allowlist"}
            ]}}]})).into_response()
        }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (tx, _rx) = mpsc::channel(16);
    let result = execute_builtin_tool(
        "WebSearch",
        json!({"queries":["first","failure","second"],
        "allowed_domains":["docs.example"], "blocked_domains":["blocked.docs.example"]}),
        ".",
        &provider,
        &tx,
        None,
        false,
        Default::default(),
        None,
    )
    .await
    .unwrap();
    server.abort();
    let text = model_tool_output("WebSearch", &result.to_string());
    let (first, rest) = text.split_once("\n\nQuery: failure\nError:").unwrap();
    let (error, second) = rest.split_once("\n\nQuery: second\n").unwrap();
    assert!(
        first.starts_with("Query: first\n1. Shared")
            && first.contains("https://docs.example/first")
    );
    assert!(error.contains("503"));
    assert!(second.starts_with("1. second") && second.contains("https://docs.example/second"));
    assert!(!text.contains("blocked.docs") && !text.contains("unrelated.test"));
    assert_eq!(text.matches("https://docs.example/shared").count(), 1);
    assert!(text.ends_with("Duplicate URLs dropped: 1"));
}

#[tokio::test]
async fn parallel_searches_keep_provider_credentials_and_usage_separate() {
    use axum::{http::HeaderMap, routing::post, Json, Router};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route("/v1/responses", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
        let model = body["model"].as_str().unwrap();
        assert_eq!(headers["authorization"], format!("Bearer key-{model}"));
        assert_eq!(body["tools"][0]["type"], "web_search");
        Json(json!({"id": format!("response-{model}"), "model": model, "status": "completed",
            "output": [{"type":"web_search_call", "status":"completed", "action":{"sources":[{"url":format!("https://{model}.example"), "title":model}]}}],
            "usage":{"input_tokens":100,"output_tokens":20,"total_tokens":120,"input_tokens_details":{"cached_tokens":40}}}))
    }));
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (tx, mut rx) = mpsc::channel(32);
    let (provider_a, provider_b) = (
        search_provider(&base, "model-a"),
        search_provider(&base, "model-b"),
    );
    let a = execute_builtin_tool(
        "WebSearch",
        json!({"query":"Rust release notes"}),
        ".",
        &provider_a,
        &tx,
        None,
        false,
        Default::default(),
        None,
    );
    let b = execute_builtin_tool(
        "WebSearch",
        json!({"query":"Rust release notes"}),
        ".",
        &provider_b,
        &tx,
        None,
        false,
        Default::default(),
        None,
    );
    let (a, b) = tokio::join!(a, b);
    let (a, b) = (a.unwrap().to_string(), b.unwrap().to_string());
    assert!(a.contains("model-a.example") && !a.contains("model-b.example"));
    assert!(b.contains("model-b.example") && !b.contains("model-a.example"));
    let mut completed = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let EngineEvent::RequestSnapshot(snapshot) = event {
            assert_eq!(snapshot["source"], "web_search");
            assert!(!snapshot.to_string().contains("key-"));
            if snapshot["status"] == "completed" {
                completed.push(snapshot);
            }
        }
    }
    assert_eq!(completed.len(), 2);
    for snapshot in completed {
        assert_eq!(snapshot["providerId"], snapshot["model"]);
        assert_eq!(snapshot["totalTokens"], 120);
        assert_eq!(snapshot["cacheReadTokens"], 40);
        assert_eq!(snapshot["apiFormat"], "openai");
        assert!(snapshot["ttftMs"].is_null()); // Nonstreaming search has no measured first token.
    }
    server.abort();
}

#[tokio::test]
async fn search_failure_still_records_provider_usage() {
    use axum::{routing::post, Json, Router};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = search_provider(
        &format!("http://{}", listener.local_addr().unwrap()),
        "failed",
    );
    let app = Router::new().route("/v1/responses", post(|| async {
        Json(json!({"model":"failed", "output":[{"type":"message"}], "usage":{"input_tokens":50,"output_tokens":10,"total_tokens":60}}))
    }));
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (tx, mut rx) = mpsc::channel(8);
    assert!(execute_builtin_tool(
        "WebSearch",
        json!({"query":"Rust"}),
        ".",
        &provider,
        &tx,
        None,
        false,
        Default::default(),
        None,
    )
    .await
    .is_err());
    let mut final_snapshot = None;
    while let Ok(event) = rx.try_recv() {
        if let EngineEvent::RequestSnapshot(snapshot) = event {
            final_snapshot = Some(snapshot);
        }
    }
    let snapshot = final_snapshot.unwrap();
    assert_eq!(snapshot["status"], "error");
    assert_eq!(snapshot["totalTokens"], 60);
    server.abort();
}

#[tokio::test]
async fn deepseek_search_falls_back_to_chat_when_unconfigured() {
    use axum::{http::HeaderMap, routing::post, Json, Router};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut provider = search_provider(
        &format!("http://{}", listener.local_addr().unwrap()),
        "deepseek-flash",
    );
    provider.provider.web_search_strategy = None;
    let app = Router::new().route("/v1/messages", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
        assert_eq!(headers["x-api-key"], "key-deepseek-flash");
        assert_eq!(body["model"], "deepseek-flash");
        Json(json!({"model":"deepseek-flash", "content":[{"type":"web_search_tool_result","content":[{"type":"web_search_result","url":"https://example.com","title":"Result"}]}]}))
    }));
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (tx, _rx) = mpsc::channel(16);
    let value = execute_builtin_tool(
        "WebSearch",
        json!({"query":"weather"}),
        ".",
        &provider,
        &tx,
        None,
        false,
        Default::default(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(value["provider_id"], "deepseek-flash");
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("config.json");
    let mut config = crate::config::AppConfig::default();
    config.deepseek_search.base_url = "https://search.example/v1".into();
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let error = execute_builtin_tool(
        "WebSearch",
        json!({"query":"weather"}),
        ".",
        &provider,
        &tx,
        Some(&path),
        false,
        Default::default(),
        None,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("DeepSeek"));
    server.abort();
}

#[tokio::test]
async fn deepseek_search_reads_independent_endpoint_model_and_new_key_on_each_call() {
    use axum::{http::HeaderMap, routing::post, Json, Router};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/anthropic/v1", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let captured = requests.clone();
    let app = Router::new().route("/anthropic/v1/messages", post(move |headers: HeaderMap, Json(body): Json<Value>| {
        let captured = captured.clone();
        async move {
            captured.lock().await.push((headers["x-api-key"].to_str().unwrap().to_string(), body["model"].as_str().unwrap().to_string()));
            Json(json!({"model":body["model"], "content":[{"type":"web_search_tool_result","content":[{"type":"web_search_result","url":"https://www.rust-lang.org","title":"Rust"}]}],
                "usage":{"input_tokens":30,"output_tokens":10,"cache_read_input_tokens":20}}))
        }
    }));
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("config.json");
    let mut chat = search_provider("http://127.0.0.1:1", "proxy/deepseek-v4.1-flash");
    chat.provider.web_search_strategy = None;
    let (tx, mut rx) = mpsc::channel(16);
    for (key, model) in [
        ("search-key-one", "deepseek-search-one"),
        ("search-key-two", "deepseek-search-two"),
    ] {
        let mut config = crate::config::AppConfig::default();
        config.deepseek_search =
            serde_json::from_value(json!({"base_url":base,"model":model,"api_key":key})).unwrap();
        std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
        let value = execute_builtin_tool(
            "WebSearch",
            json!({"query":"Rust"}),
            ".",
            &chat,
            &tx,
            Some(&config_path),
            false,
            Default::default(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(value["provider_id"], "deepseek-search");
        assert_eq!(value["model"], model);
    }
    assert_eq!(
        *requests.lock().await,
        vec![
            ("search-key-one".into(), "deepseek-search-one".into()),
            ("search-key-two".into(), "deepseek-search-two".into())
        ]
    );
    while let Ok(event) = rx.try_recv() {
        if let EngineEvent::RequestSnapshot(snapshot) = event {
            assert_eq!(snapshot["providerId"], "deepseek-search");
            assert!(!snapshot.to_string().contains("search-key"));
            if snapshot["status"] == "completed" {
                assert_eq!(snapshot["apiFormat"], "anthropic");
                assert_eq!(snapshot["totalTokens"], 60);
            }
        }
    }
    server.abort();
}

#[tokio::test]
async fn web_search_recording_matches_wire_and_existing_trace_id() {
    use axum::{body::Bytes, routing::post, Json, Router};
    let root = tempfile::tempdir().unwrap();
    crate::data_layout::write_config_file(
        crate::data_layout::DataLayout::from_root(&root.path()).config_file("settings.json"),
        r#"{"requestRecording":{"enabled":true}}"#,
    )
    .unwrap();
    let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let capture = captured.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = search_provider(
        &format!("http://{}", listener.local_addr().unwrap()),
        "search-model",
    );
    let app = Router::new().fallback(post(move |body: Bytes| {
        *capture.lock().unwrap() = body.to_vec();
        async { Json(json!({"id":"search-response","status":"completed","output":[{"type":"web_search_call","status":"completed","action":{"sources":[{"url":"https://fixture.example","title":"Fixture"}]}}]})) }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (tx, mut rx) = mpsc::channel(8);
    let result = execute_builtin_tool(
        "WebSearch",
        json!({"query":"fixture"}),
        ".",
        &provider,
        &tx,
        None,
        false,
        crate::native_engine::request_options::RequestOptions::from_root(
            root.path(),
            Some("search-session"),
            "main",
        ),
        None,
    )
    .await
    .unwrap();
    assert!(result.to_string().contains("fixture.example"));
    let mut trace = None;
    while let Ok(event) = rx.try_recv() {
        if let EngineEvent::RequestSnapshot(snapshot) = event {
            trace = Some(snapshot);
        }
    }
    let trace = trace.unwrap();
    let dir = root
        .path()
        .join("diagnostics/request-records/search-session");
    let meta = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().ends_with(".meta.json"))
        .unwrap();
    let value: Value = serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
    assert_eq!(value["purpose"], "web_search");
    assert_eq!(value["model_request_id"], trace["id"]);
    assert_eq!(value["request_id"], trace["id"]);
    assert_eq!(
        std::fs::read(
            meta.to_string_lossy()
                .replace(".meta.json", ".request.json")
        )
        .unwrap(),
        *captured.lock().unwrap()
    );
    assert!(value["stream_completed"] == true);
    server.abort();
}
