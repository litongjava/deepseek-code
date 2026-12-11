use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use deepseek_code_core::{foreground, runtime::RuntimePaths};
use deepseek_code_server::bridge::BridgeServer;
use serde_json::{json, Value};
use std::{
    fs,
    sync::atomic::{AtomicUsize, Ordering},
    time::SystemTime,
};
use tower::ServiceExt;

#[tokio::test]
async fn catalog_route_filters_fixture_and_only_refresh_one_attempts_network() {
    let dir = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(dir.path().to_owned()).unwrap();
    let server = BridgeServer::new(dir.path().to_owned(), paths.open_database().unwrap());
    let app = server.tenant_router(false, None).await;
    let create = Request::post("/api/providers")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"id":"third-party", "name":"Saved", "baseUrl":"https://saved.example/v1"})
                .to_string(),
        ))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(create).await.unwrap().status(),
        StatusCode::OK
    );

    let entry = |id: &str, url: &str| {
        json!({"id":id,"name":id,"base_url":url,
        "protocol":"openai-responses","key_env":"EXAMPLE_API_KEY","doc":null,
        "models":[{"id":"model","name":"Model","context":32000,"max_output":1024,
            "input_image":true,"reasoning":false,"tool_call":true}]})
    };
    let keep = entry("new", "https://new.example/v1");
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let cache = paths.layout().cache_dir("models-dev");
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join("catalog-v1.json"), json!({"fetched_at":now,"providers":[
        entry("google", "https://another.example"), entry("alias", "https://API.DEEPSEEK.COM/alt"),
        entry("per-model", "https://opencode.ai/elsewhere"), entry("third-party", "https://elsewhere.example"),
        entry("saved-alias", "https://saved.example:9999/v2"), keep
    ]}).to_string()).unwrap();

    // Isolated test executable: refuse every outbound fetch before it can send.
    static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
    foreground::ADMITTED
        .set(|_| {
            ATTEMPTS.fetch_add(1, Ordering::SeqCst);
            false
        })
        .unwrap();
    let get = |query: &str| {
        app.clone().oneshot(
            Request::get(format!("/api/providers/third-party{query}"))
                .body(Body::empty())
                .unwrap(),
        )
    };
    for query in ["", "?refresh=0"] {
        let response = get(query).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({
                "stale":false,"fetched_at":now,"providers":[keep]
            })
        );
    }
    assert_eq!(
        get("?refresh=2").await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 0);
    assert_eq!(
        get("?refresh=1").await.unwrap().status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 1);

    let uri = "/api/providers/third-party";
    let rename = Request::patch(uri)
        .header("content-type", "application/json")
        .body(Body::from(r#"{"name":"Renamed"}"#))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(rename).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        paths
            .read_config()
            .unwrap()
            .providers
            .iter()
            .find(|p| p.id == "third-party")
            .unwrap()
            .name,
        "Renamed"
    );
    let remove = Request::delete(uri).body(Body::empty()).unwrap();
    assert_eq!(app.oneshot(remove).await.unwrap().status(), StatusCode::OK);
    assert!(!paths
        .read_config()
        .unwrap()
        .providers
        .iter()
        .any(|p| p.id == "third-party"));
}
