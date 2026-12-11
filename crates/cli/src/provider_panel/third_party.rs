use super::*;
use deepseek_code_core::native_engine::models_dev::{self, Catalog, ThirdPartyProvider};
use tokio::task::JoinHandle;

const PAGE_SIZE: usize = 8;

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub(super) struct DraftDefaults {
    pub id: String,
    models: std::sync::Arc<[ListedModel]>,
}

impl Entry {
    pub fn protocol(&self) -> Protocol {
        match self.provider.protocol {
            models_dev::Protocol::OpenaiCompletions => Protocol::OpenAI,
            models_dev::Protocol::OpenaiResponses => Protocol::OpenAIResponses,
            models_dev::Protocol::AnthropicMessages => Protocol::Anthropic,
            models_dev::Protocol::GoogleGenerativeAi => Protocol::Gemini,
        }
    }

    pub fn form(&self) -> View {
        let p = &self.provider;
        let models = p
            .models
            .iter()
            .map(|m| ListedModel {
                id: m.id.clone(),
                name: Some(m.name.clone()),
                context_window: m.context,
                max_tokens: m.max_output,
                supports_vision: Some(m.input_image),
                capabilities: Vec::new(),
            })
            .collect();
        View::ConnectionForm(ConnectionFormState {
            draft: ConnectionDraft {
                catalog: Some(DraftDefaults {
                    id: slugify_provider_id(&p.id),
                    models,
                }),
                name: p.name.clone(),
                address: p.base_url.clone(),
                protocol: self.protocol(),
                wire_protocol: p.protocol.wire_protocol().to_owned(),
                key_hint: p
                    .key_env
                    .as_ref()
                    .map(|env| format!("Enter an API key or the environment variable name {env}")),
                ..ConnectionDraft::blank(false)
            },
            field: FormField::Key,
            editing: false,
            error: None,
        })
    }

    pub fn line(
        &self,
        prefix: &str,
        name: usize,
        protocol: usize,
        host: usize,
        width: usize,
    ) -> String {
        format_overview_row(
            prefix,
            &self.provider.name,
            name,
            self.protocol().label(),
            protocol,
            &self.host,
            host,
            &format!("{} models", self.provider.models.len()),
            width,
        )
    }
}

impl ConnectionDraft {
    pub(super) fn catalog_review(&self) -> Option<View> {
        let models = &self.catalog.as_ref()?.models;
        Some(if models.is_empty() {
            View::ModelConfirm(ModelConfirmState::manual(self.clone(), None, false, None))
        } else {
            View::FetchedModels(FetchedModelsState {
                draft: self.clone(),
                models: models.to_vec(),
                selected_ids: Vec::new(),
                filter: String::new(),
                cursor: 0,
                from_existing_provider: false,
                error: None,
            })
        })
    }
}

impl PanelState {
    pub(super) fn turn_catalog_page(&mut self, key: KeyCode) {
        let Some(page) = self.third_party.page(&self.filter) else {
            return;
        };
        let next = match key {
            KeyCode::Left if page.number > 1 => page.number - 1,
            KeyCode::Right if page.number < page.total => page.number + 1,
            _ => return,
        };
        self.third_party.set_page(next - 1);
        let (connected, presets) = self.filtered_overview();
        self.selected = connected.len() + presets.len() + 1;
    }
}

impl Page<'_> {
    pub fn footer(&self) -> String {
        let hint = if self.rows.is_empty() {
            "No matching providers"
        } else {
            "←/→ page · ↑/↓ select · enter open"
        };
        format!(
            "  Page {}/{} · {hint} · tab change tab · esc close",
            self.number, self.total
        )
    }
}

#[derive(Default)]
pub(super) enum Section {
    #[default]
    Closed,
    Loading(JoinHandle<Result<Catalog>>),
    Failed(String),
    Open {
        rows: Vec<Entry>,
        page: usize,
        cached: Option<String>,
    },
}

impl Drop for Section {
    fn drop(&mut self) {
        if let Self::Loading(task) = self {
            task.abort();
        }
    }
}

pub(super) struct Entry {
    pub provider: ThirdPartyProvider,
    pub host: String,
}

pub(super) struct Page<'a> {
    pub rows: Vec<&'a Entry>,
    pub number: usize,
    pub total: usize,
}

impl Section {
    pub fn toggle(&mut self, paths: &RuntimePaths) {
        *self = match self {
            Self::Open { .. } | Self::Loading(_) => Self::Closed,
            _ => {
                let paths = paths.clone();
                Self::Loading(tokio::spawn(deepseek_code_core::foreground::inherit(
                    async move { models_dev::load(&paths, false).await },
                )))
            }
        };
    }

    pub async fn finish_if_ready(&mut self, connected: &[ProviderConfig]) -> bool {
        let Self::Loading(task) = self else {
            return false;
        };
        if !task.is_finished() {
            return false;
        }
        let result = task.await.map_err(anyhow::Error::from).and_then(|r| r);
        *self = Self::from_result(result, connected);
        true
    }

    fn from_result(result: Result<Catalog>, connected: &[ProviderConfig]) -> Self {
        let catalog = match result {
            Ok(catalog) => catalog,
            Err(error) => return Self::Failed(sanitize_paste(&format!("{error:#}"))),
        };
        let exclude = CONNECTION_PRESETS
            .iter()
            .flat_map(|p| [p.id.to_owned(), p.host.to_owned(), p.default_url.to_owned()])
            .chain(
                connected
                    .iter()
                    .flat_map(|p| [p.id.clone(), provider_host(p)]),
            )
            .collect();
        let rows = models_dev::third_party(&catalog, &exclude)
            .into_iter()
            .filter(|p| {
                // Catalog strings are displayed verbatim by the form and model picker.
                ![&p.id, &p.name, &p.base_url]
                    .iter()
                    .any(|s| s.contains(char::is_control))
                    && !p
                        .key_env
                        .as_deref()
                        .is_some_and(|s| s.contains(char::is_control))
                    && !p.models.iter().any(|m| {
                        m.id.contains(char::is_control) || m.name.contains(char::is_control)
                    })
            })
            .map(|provider| Entry {
                host: address_host(&provider.base_url).to_owned(),
                provider,
            })
            .collect();
        let cached = catalog.stale.then(|| {
            i64::try_from(catalog.fetched_at)
                .ok()
                .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
                .map(|d| d.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| "(unknown date)".into())
        });
        Self::Open {
            rows,
            page: 0,
            cached,
        }
    }

    pub fn header(&self) -> String {
        let hint = match self {
            Self::Loading(_) => "Fetching models.dev…".into(),
            Self::Failed(error) => error.clone(),
            Self::Open {
                cached: Some(date), ..
            } => format!("models.dev · cached {date}"),
            _ => "models.dev".into(),
        };
        format!("Known third-party providers · {hint}")
    }

    pub fn page(&self, query: &str) -> Option<Page<'_>> {
        let Self::Open { rows, page, .. } = self else {
            return None;
        };
        let q = query.trim().to_lowercase();
        let matches: Vec<_> = rows
            .iter()
            .filter(|e| {
                q.is_empty()
                    || [&e.provider.name, &e.provider.id, &e.host]
                        .iter()
                        .any(|s| s.to_lowercase().contains(&q))
            })
            .collect();
        let total = matches.len().div_ceil(PAGE_SIZE).max(1);
        let index = (*page).min(total - 1);
        Some(Page {
            rows: matches
                .into_iter()
                .skip(index * PAGE_SIZE)
                .take(PAGE_SIZE)
                .collect(),
            number: index + 1,
            total,
        })
    }

    pub fn set_page(&mut self, index: usize) {
        if let Self::Open { page, .. } = self {
            *page = index;
        }
    }
}
