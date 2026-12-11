use super::{io_error, AppState};
use crate::{native_engine::models_dev, runtime::RuntimePaths};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, MethodRouter},
    Json,
};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::HashSet, sync::LazyLock};

// Some built-ins (e.g. OpenCode Go) specify the base URL on each model.
static BUILTINS: LazyLock<HashSet<String>> = LazyLock::new(|| {
    let catalog: Value = serde_json::from_str(include_str!(
        "../../../../../../src/data/providerCatalog.json"
    ))
    .expect("embedded Desktop provider catalog");
    let mut exclude = HashSet::new();
    for p in catalog["providers"].as_array().expect("built-in providers") {
        exclude.extend(
            [p["id"].as_str(), p["baseUrl"].as_str()]
                .into_iter()
                .flatten()
                .map(str::to_owned),
        );
        for m in p["models"].as_array().expect("built-in models") {
            if let Some(url) = m["baseUrl"].as_str() {
                exclude.insert(url.to_owned());
            }
        }
    }
    exclude
});

#[derive(Default, Deserialize)]
enum Refresh {
    #[default]
    #[serde(rename = "0")]
    Cached,
    #[serde(rename = "1")]
    Force,
}

#[derive(Deserialize)]
struct CatalogQuery {
    #[serde(default)]
    refresh: Refresh,
}

pub(super) fn route() -> MethodRouter<AppState> {
    // A static route wins over /{id} for every method, even when the user
    // already has a provider named "third-party". Keep its ordinary edits.
    get(list)
        .patch(|state, body| super::providers_patch(Path("third-party".into()), state, body))
        .delete(|state| super::providers_delete(Path("third-party".into()), state))
}

async fn list(
    State(state): State<AppState>,
    Query(query): Query<CatalogQuery>,
) -> Result<Json<models_dev::Catalog>, (StatusCode, Json<Value>)> {
    let paths = RuntimePaths::new(state.data_dir.as_ref().clone()).map_err(io_error)?;
    let mut catalog = models_dev::load(&paths, matches!(query.refresh, Refresh::Force))
        .await
        .map_err(io_error)?;
    let mut exclude = BUILTINS.clone();
    for p in paths.read_config().map_err(io_error)?.providers {
        exclude.extend([p.id, p.base_url]);
    }
    catalog.providers = models_dev::third_party(&catalog, &exclude);
    Ok(Json(catalog))
}
