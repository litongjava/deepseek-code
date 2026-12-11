use super::{cache::load_at, Catalog, FIXTURE};
use crate::runtime::RuntimePaths;
use axum::{
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
    Router,
};
use std::{
    fs,
    sync::{Arc, Mutex},
};

const DAY: u64 = 86400;
const TAG: &str = "W/\"fixture-v1\"";
type Reply = (StatusCode, Option<&'static str>, &'static str);
const OK: Reply = (StatusCode::OK, Some(TAG), FIXTURE);
const DOWN: Reply = (StatusCode::SERVICE_UNAVAILABLE, None, "unavailable");

struct Server {
    _dir: tempfile::TempDir,
    paths: RuntimePaths,
    url: String,
    validators: Arc<Mutex<Vec<String>>>,
}

impl Server {
    async fn new(replies: Vec<Reply>) -> Self {
        let validators = Arc::new(Mutex::new(Vec::new()));
        let seen = validators.clone();
        let replies = Arc::new(replies);
        let app = Router::new().route(
            "/api.json",
            get(move |headers: HeaderMap| {
                let mut seen = seen.lock().unwrap();
                let reply = replies.get(seen.len()).copied().unwrap_or(DOWN);
                seen.push(
                    headers
                        .get(header::IF_NONE_MATCH)
                        .map(|v| v.to_str().unwrap())
                        .unwrap_or_default()
                        .to_owned(),
                );
                async move {
                    let (status, etag, body) = reply;
                    let mut response = (status, body).into_response();
                    if let Some(etag) = etag {
                        response
                            .headers_mut()
                            .insert(header::ETAG, etag.parse().unwrap());
                    }
                    response
                }
            }),
        );
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api.json", socket.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().into()).unwrap();
        Self {
            _dir: dir,
            paths,
            url,
            validators,
        }
    }

    async fn load(&self, now: u64, force: bool) -> anyhow::Result<Catalog> {
        load_at(&self.paths, force, &self.url, now).await
    }

    fn snapshot(&self) -> Vec<u8> {
        fs::read(self.paths.data_dir.join("cache/models-dev/catalog-v1.json")).unwrap()
    }

    fn requests(&self, expected: &[&str]) {
        assert_eq!(*self.validators.lock().unwrap(), expected);
    }
}

#[tokio::test]
async fn fresh_fetch_writes_cache_and_second_load_skips_http() {
    let s = Server::new(vec![OK]).await;
    let first = s.load(100, false).await.unwrap();
    assert!(!first.stale);
    assert_eq!((first.providers.len(), first.fetched_at), (5, 100));
    let disk: serde_json::Value = serde_json::from_slice(&s.snapshot()).unwrap();
    assert_eq!(disk["etag"], TAG);
    let hit = s.load(100 + DAY - 1, false).await.unwrap();
    assert_eq!(
        serde_json::to_value(first).unwrap(),
        serde_json::to_value(hit).unwrap()
    );
    s.requests(&[""]);
}

#[tokio::test]
async fn expired_cache_refetches_at_24_hours() {
    let s = Server::new(vec![OK, (StatusCode::OK, None, "{}")]).await;
    s.load(100, false).await.unwrap();
    let new = s.load(100 + DAY, false).await.unwrap();
    assert!(!new.stale && new.providers.is_empty());
    assert_eq!(new.fetched_at, 100 + DAY);
    s.requests(&["", TAG]);
}

#[tokio::test]
async fn forced_304_keeps_models_and_renews_freshness() {
    let s = Server::new(vec![OK, (StatusCode::NOT_MODIFIED, None, "")]).await;
    let first = s.load(100, false).await.unwrap();
    let new = s.load(200, true).await.unwrap();
    assert_eq!(
        serde_json::to_value(first.providers).unwrap(),
        serde_json::to_value(new.providers).unwrap()
    );
    let hit = s.load(100 + DAY, false).await.unwrap();
    assert!(!hit.stale);
    assert_eq!(hit.fetched_at, 200);
    s.requests(&["", TAG]);
}

#[tokio::test]
async fn server_error_returns_stale_without_advancing_timestamp() {
    let s = Server::new(vec![OK, DOWN]).await;
    s.load(100, false).await.unwrap();
    let before = s.snapshot();
    let old = s.load(100 + DAY, false).await.unwrap();
    assert!(old.stale);
    assert_eq!((old.fetched_at, old.providers.len()), (100, 5));
    assert_eq!(s.snapshot(), before);
    s.requests(&["", TAG]);
}

#[tokio::test]
async fn server_error_without_cache_reports_network_failure() {
    let s = Server::new(vec![DOWN]).await;
    let e = s.load(100, false).await.unwrap_err();
    assert!(e.to_string().contains("network fetch failed"));
    assert!(format!("{e:#}").contains("503"));
    s.requests(&[""]);
}

#[tokio::test]
async fn malformed_json_reports_error_and_preserves_cache() {
    let s = Server::new(vec![OK, (StatusCode::OK, Some("\"broken\""), "{")]).await;
    s.load(100, false).await.unwrap();
    let before = s.snapshot();
    assert!(s
        .load(101, true)
        .await
        .unwrap_err()
        .to_string()
        .contains("Invalid models.dev catalog JSON"));
    assert_eq!(s.snapshot(), before);
    assert_eq!(s.load(102, false).await.unwrap().fetched_at, 100);
    s.requests(&["", TAG]);
}
