use super::{parse, Catalog, ThirdPartyProvider};
use crate::{native_engine::model_http, runtime::RuntimePaths};
use anyhow::{ensure, Context, Result};
use reqwest::header::{ETAG, IF_NONE_MATCH};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::Path, time::SystemTime};
use tokio::task::spawn_blocking;

const URL: &str = "https://models.dev/api.json";
const TTL: u64 = 24 * 60 * 60;
const MAX_BYTES: usize = 32 * 1024 * 1024;
const FILE: &str = "catalog-v1.json";

// Publish the validator and its compact data together, including when CLI and
// Desktop refresh concurrently. A future incompatible schema can use a new file.
#[derive(Deserialize, Serialize)]
struct Snapshot {
    fetched_at: u64,
    etag: Option<String>,
    providers: Vec<ThirdPartyProvider>,
}

impl Snapshot {
    fn read(path: &Path) -> Result<Option<Self>> {
        match fs::read(path) {
            // A damaged cache cannot be revalidated. Fetch unconditionally.
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).context("Reading models.dev cache"),
        }
    }

    fn save(&self, dir: &Path) -> Result<()> {
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(&serde_json::to_vec(self)?)?;
        tmp.as_file().sync_all()?;
        tmp.persist(dir.join(FILE))?;
        Ok(())
    }

    fn catalog(self, stale: bool) -> Catalog {
        Catalog {
            providers: self.providers,
            fetched_at: self.fetched_at,
            stale,
        }
    }
}

enum Fetched {
    NotModified(Option<String>),
    Body(Vec<u8>, Option<String>),
}

async fn fetch(url: &str, etag: Option<&str>) -> Result<Fetched> {
    let client = model_http::streaming_client(model_http::Redirect::Default)?;
    let mut request = client.get(url).timeout(model_http::configured_idle()?);
    if let Some(etag) = etag {
        request = request.header(IF_NONE_MATCH, etag);
    }
    let mut response = crate::foreground::send(request).await?.error_for_status()?;
    let validator = response
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        ensure!(etag.is_some(), "Unexpected 304 without a cached validator");
        return Ok(Fetched::NotModified(validator));
    }
    ensure!(
        response.status().is_success(),
        "Unexpected HTTP status {}",
        response.status()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= MAX_BYTES,
            "models.dev response exceeds 32 MiB"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(Fetched::Body(bytes, validator))
}

/// Load the shared catalog. Force refresh bypasses freshness but still uses
/// If-None-Match. A network failure can return stale data; invalid new JSON
/// returns an error without overwriting the last usable snapshot.
pub async fn load(paths: &RuntimePaths, force_refresh: bool) -> Result<Catalog> {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_secs();
    load_at(paths, force_refresh, URL, now).await
}

pub(super) async fn load_at(
    paths: &RuntimePaths,
    force: bool,
    url: &str,
    now: u64,
) -> Result<Catalog> {
    let dir = paths.layout().cache_dir("models-dev");
    let path = dir.join(FILE);
    let cached = spawn_blocking(move || Snapshot::read(&path)).await??;
    if !force
        && cached
            .as_ref()
            .is_some_and(|s| now.checked_sub(s.fetched_at).is_some_and(|age| age < TTL))
    {
        return Ok(cached.unwrap().catalog(false));
    }
    let fetched = fetch(url, cached.as_ref().and_then(|s| s.etag.as_deref())).await;
    let snapshot = match fetched {
        Err(e) => {
            return match cached {
                Some(s) if !crate::foreground::refused(&e) => Ok(s.catalog(true)),
                _ => Err(e).context("models.dev network fetch failed"),
            }
        }
        Ok(Fetched::NotModified(validator)) => {
            let mut s = cached.context("Missing models.dev snapshot for 304")?;
            s.etag = validator.or(s.etag);
            s.fetched_at = now;
            s
        }
        Ok(Fetched::Body(bytes, etag)) => Snapshot {
            fetched_at: now,
            etag,
            providers: spawn_blocking(move || parse::providers(&bytes)).await??,
        },
    };
    spawn_blocking(move || {
        snapshot.save(&dir).context("Writing models.dev cache")?;
        Ok(snapshot.catalog(false))
    })
    .await?
}
