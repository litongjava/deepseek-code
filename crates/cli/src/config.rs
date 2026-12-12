use crate::{
    args::{ApiFormatArg, Cli, ConfigCommands},
    legacy_api_config::ApiConfig,
};
use anyhow::{bail, ensure, Context, Result};
use deepseek_code_core::{
    config::{assistant_name, ConfigManager, ModelConfig, ProviderConfig},
    native_engine::provider_manager::{
        one_million_context_base, resolve_model_selection, ApiFormat, Provider,
    },
    runtime::{provider_from_config, RuntimePaths},
};
use serde_json::{json, Value};
use std::{collections::HashMap, path::Path};

/// User-supplied overrides belong to one selection. Keep the key's source
/// name so a later saved-session transition resolves its current value.
#[derive(Clone)]
pub(crate) struct StartupProvider {
    pub id: String,
    base_url: bool,
    api_key_env: Option<String>,
    api_format: bool,
    bound_builtin: bool,
    max_tokens: Option<u32>,
}

impl StartupProvider {
    pub fn new(id: &str, cli: &Cli) -> Self {
        Self {
            id: id.into(),
            base_url: cli.base_url.is_some(),
            api_key_env: cli.api_key_env.clone(),
            api_format: cli.api_format.is_some(),
            bound_builtin: cli.bound_builtin.is_some(),
            max_tokens: cli.max_tokens,
        }
    }

    // Provenance and the key source name are retained; transport values come
    // from the session binding, including on a later process transfer.
    pub fn apply(&self, cli: &mut Cli, provider: &Provider) {
        cli.base_url = self.base_url.then(|| provider.base_url.clone());
        cli.api_key_env.clone_from(&self.api_key_env);
        cli.api_format = self.api_format.then_some(match provider.api_format { ApiFormat::OpenAI => ApiFormatArg::Openai, ApiFormat::Anthropic => ApiFormatArg::Anthropic });
        cli.bound_builtin = provider.builtin_id.clone().filter(|_| self.bound_builtin);
        cli.max_tokens = self.max_tokens;
    }


}

pub struct Selection {
    pub providers: Vec<Provider>,
    pub model: String,
    pub provider_id: String,
}

impl Selection {
    /// Replace the selected model's configuration with the launcher's snapshot.
    /// The receiver must first establish that this launch owns the snapshot.
    pub fn apply_worker_model_snapshot(&mut self, required: bool) -> Result<()> {
        use deepseek_code_core::{
            native_engine::provider_manager::{resolve_model_selection, ModelConfig},
            services::background_sessions::WORKER_MODEL_ENV,
        };

        let value = match std::env::var(WORKER_MODEL_ENV) {
            Ok(value) => value,
            Err(std::env::VarError::NotPresent) if !required => return Ok(()),
            Err(error) => return Err(error).context("Reading worker model snapshot"),
        };
        let mut snapshot: ModelConfig = serde_json::from_str(&value)?;
        let provider = self
            .providers
            .iter_mut()
            .find(|p| p.id == self.provider_id)
            .context("Worker provider unavailable")?;
        let expected = resolve_model_selection(&provider.models, &self.model)
            .context("Worker model unavailable")?;
        ensure!(
            snapshot.id == expected.id,
            "Worker model snapshot does not match the selected model"
        );
        let model = provider
            .models
            .iter_mut()
            .find(|m| m.id == expected.id)
            .context("Worker model unavailable")?;
        snapshot.effort.clone_from(&model.effort);
        *model = snapshot;
        Ok(())
    }
}

fn preferences(paths: &RuntimePaths) -> Result<Value> {
    let path = paths.layout().config_file("cli.json");
    if !path.exists() {
        return Ok(json!({}));
    }
    Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?)
}

/// The model new sessions start with, until `--model` or `/model` says otherwise.
pub fn save_default_model(paths: &RuntimePaths, provider: &str, model: &str) -> Result<()> {
    let mut prefs = preferences(paths)?;
    prefs["model"] = json!(format!("{provider}::{model}"));
    save_preferences(paths, &prefs)
}

pub(crate) fn default_effort(paths: &RuntimePaths) -> Result<Option<deepseek_code_core::db::session_store::settings::Effort>> {
    Ok(serde_json::from_value(preferences(paths)?["effort"].clone())?)
}

pub(crate) fn save_default_effort(paths: &RuntimePaths, effort: Option<&str>) -> Result<()> {
    let mut prefs = preferences(paths)?;
    prefs["effort"] = json!(effort);
    save_preferences(paths, &prefs).context("Saving effort for new CLI sessions")
}

/// The provider and model saved by `save_default_model`, if a preference file
/// exists and holds a qualified value. Unreadable or malformed preferences
/// report none rather than failing a caller that only wants to compare them.
pub fn default_model(paths: &RuntimePaths) -> Option<(String, String)> {
    let prefs = preferences(paths).ok()?;
    let saved = prefs["model"].as_str()?;
    let (provider, model) = split_model(saved);
    let provider = provider?;
    (!provider.is_empty() && !model.is_empty()).then(|| (provider.to_owned(), model.to_owned()))
}

// Set by a test to fail the commit after the temporary file is written, which
// is the window a crash would otherwise leave half-written.
#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_PREFERENCE_COMMIT: std::cell::Cell<bool> =
        std::cell::Cell::new(false);
}

fn save_preferences(paths: &RuntimePaths, value: &Value) -> Result<()> {
    let path = paths.layout().config_file("cli.json");
    let directory = path.parent().context("CLI preferences have no parent")?;
    std::fs::create_dir_all(directory)?;
    let json = serde_json::to_vec_pretty(value)?;
    // A crash or a failed write must leave the previous file usable, so the new
    // content goes to a temporary file and replaces the old one in one step.
    let temporary = directory.join(format!("cli.json.{}.tmp", uuid::Uuid::new_v4()));
    let commit = || -> Result<()> {
        std::fs::write(&temporary, &json)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
        }
        #[cfg(test)]
        {
            let fail = FAIL_PREFERENCE_COMMIT.with(|flag| flag.replace(false));
            if fail {
                bail!("injected preference commit failure");
            }
        }
        std::fs::rename(&temporary, &path)?;
        Ok(())
    };
    if let Err(error) = commit() {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

/// Default output budget per model. Claude models follow the reference CLI's
/// table; DeepSeek counts thinking against the budget and accepts far more
/// than 8K. Other OpenAI-compatible endpoints often reject larger values.
pub(crate) fn default_max_tokens(model: &str) -> u32 {
    let model = model.to_ascii_lowercase();
    if model.starts_with("deepseek") {
        return 32_000;
    }
    if !model.contains("claude") {
        return 8192;
    }
    if model.contains("opus-4-6") {
        64_000
    } else if model.contains("claude-3-opus") || model.contains("claude-3-haiku") {
        4096
    } else if model.contains("claude-3-sonnet") || model.contains("3-5-sonnet") || model.contains("3-5-haiku") {
        8192
    } else {
        32_000
    }
}

/// Known context windows for CLI model defaults.
pub(crate) fn default_context_window(model: &str) -> Option<u32> {
    let id = model.rsplit("::").next().unwrap_or(model);
    let id = id.rsplit('/').next().unwrap_or(id);
    if id.to_ascii_lowercase().starts_with("gpt-") {
        return Some(258_000);
    }
    if let Some(limit) =
        deepseek_code_core::native_engine::token_counter::TokenCounter::default_context_window(model)
    {
        return Some(limit);
    }
    if let Some(limit) = deepseek_code_core::native_engine::opencode_catalog::context_window(model) {
        return Some(limit);
    }
    let model = model.to_ascii_lowercase();
    if model.starts_with("deepseek-flash") || model.starts_with("deepseek-v4") {
        Some(1_048_576)
    } else if model.contains("claude") {
        Some(200_000)
    } else {
        None
    }
}

/// Send images by default; only model families known to be text-only opt out.
#[allow(dead_code)]
pub(crate) fn default_supports_vision(model: &str) -> bool {
    deepseek_code_core::native_engine::provider_manager::default_supports_vision(model)
}

pub(crate) fn provider_template(model: &str) -> ProviderConfig {
    let model = ApiConfig::resolve_model_alias(model);
    let metadata = ApiConfig::get_provider_metadata(&model);
    let anthropic = model.starts_with("claude");
    let max_tokens = default_max_tokens(&model);
    let context_window = default_context_window(&model);
    ProviderConfig {
        id: "cli".into(),
        name: "CLI".into(),
        provider_type: if anthropic { "anthropic" } else { "openai" }.into(),
        api_key: None,
        base_url: metadata
            .map(|m| m.default_base_url)
            .unwrap_or(if model.starts_with("deepseek") {
                "https://api.deepseek.com"
            } else {
                "https://api.openai.com/v1"
            })
            .into(),
        models: vec![ModelConfig {
            id: model.clone(),
            name: model,
            enabled: true,
            max_tokens: Some(max_tokens),
            supports_vision: None,
            image_mode: None,
            supports_tools: true,
            supports_streaming: true,
            context_window,
            supports_text: true,
            api: None,
            cost_per_1k_input: None,
            cost_per_1k_output: None,
            reasoning_replay: None,
        }],
        enabled: true,
        is_default: false,
        settings: HashMap::new(),
        supports_web_search: false,
        web_search_strategy: None,
        web_search_tested_at: None,
        web_search_test_reason: None,
    }
}

fn split_model(model: &str) -> (Option<&str>, &str) {
    model
        .split_once("::")
        .map(|(p, m)| (Some(p), m))
        .unwrap_or((None, model))
}

// Literal catalog IDs take precedence over both aliases and the [1m] modifier.
fn resolve_model_id(raw: &str, known: impl Fn(&str) -> bool) -> String {
    if known(raw) {
        return raw.to_owned();
    }
    if let Some(base) = one_million_context_base(raw) {
        let id = if known(base) {
            base.to_owned()
        } else {
            ApiConfig::resolve_model_alias(base)
        };
        return format!("{id}[1m]");
    }
    ApiConfig::resolve_model_alias(raw)
}

pub fn select(
    cli: &Cli,
    paths: &RuntimePaths,
    resumed_model: Option<&str>,
    resumed_provider: Option<&str>,
) -> Result<Selection> {
    let prefs = preferences(paths)?;
    let config = paths.read_config()?;
    let mut providers = paths.providers()?;
    // An explicitly pinned SDK agent can invoke any enabled catalog entry.
    // Apply each provider's configured key source before selecting the parent.
    for entry in &mut providers {
        if let Some(key_env) = config.providers.iter().find(|p| p.id == entry.id)
            .and_then(|p| p.settings.get("apiKeyEnv")).and_then(Value::as_str)
        {
            entry.api_key = std::env::var(key_env).unwrap_or_default();
        } else if let Some(builtin) = &entry.builtin_id {
            let name = deepseek_code_core::native_engine::provider_runtime::credential_env(builtin);
            if let Ok(value) = std::env::var(name) {
                if !value.is_empty() { entry.api_key = value; }
            }
        }
    }
    let default_provider = config.default_provider_id.as_deref().or_else(|| {
        config
            .providers
            .iter()
            .find(|p| p.is_default)
            .map(|p| p.id.as_str())
    });
    let selected_provider = cli
        .provider
        .as_deref()
        .or(resumed_provider)
        .or(default_provider);
    let first_model = providers
        .iter()
        .filter(|p| p.enabled && selected_provider.map_or(true, |id| p.id == id))
        .flat_map(|p| &p.models)
        .find(|m| m.enabled)
        .map(|m| m.id.as_str());
    let model = cli
        .model
        .as_deref()
        .or(resumed_model)
        .or_else(|| {
            prefs["model"].as_str().filter(|saved| {
                cli.provider
                    .as_deref()
                    .is_none_or(|explicit| split_model(saved).0 == Some(explicit))
            })
        })
        .or(first_model)
        .unwrap_or(if std::env::var_os("DEEPSEEK_API_KEY").is_some() {
            "deepseek-flash"
        } else {
            "sonnet"
        });
    let (qualified_provider, raw_model) = split_model(model);
    if let (Some(explicit), Some(qualified)) = (cli.provider.as_deref(), qualified_provider) {
        ensure!(
            explicit == qualified,
            "--provider conflicts with qualified model ID"
        );
    }
    let selected_provider = qualified_provider.or(selected_provider);
    let known = |model: &str| {
        providers.iter().any(|p| {
            p.enabled
                && selected_provider.is_none_or(|id| id == p.id)
                && p.models.iter().any(|m| m.enabled && m.id == model)
        })
    };
    let model = resolve_model_id(raw_model, known);
    let exact = known(&model);
    let matching: Vec<usize> = providers
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            p.enabled
                && selected_provider.map_or(true, |id| p.id == id)
                && if exact {
                    p.models.iter().any(|m| m.enabled && m.id == model)
                } else {
                    resolve_model_selection(&p.models, &model).is_some()
                }
        })
        .map(|(i, _)| i)
        .collect();
    ensure!(
        matching.len() <= 1,
        "Model exists in several providers; select --provider or provider::model"
    );
    let metadata = ApiConfig::get_provider_metadata(&model);
    let builtin_key_env = matching
        .first()
        .and_then(|index| providers[*index].builtin_id.as_deref())
        .map(deepseek_code_core::native_engine::provider_runtime::credential_env);
    let configured_key_env = matching
        .first()
        .and_then(|index| {
            config
                .providers
                .iter()
                .find(|p| p.id == providers[*index].id)
        })
        .and_then(|p| p.settings.get("apiKeyEnv"))
        .and_then(Value::as_str);
    let key_env = cli
        .api_key_env
        .as_deref()
        .or(configured_key_env)
        .or(builtin_key_env.as_deref())
        .unwrap_or_else(|| {
            if model.starts_with("deepseek") {
                "DEEPSEEK_API_KEY"
            } else {
                metadata.map(|m| m.auth_env).unwrap_or("OPENAI_API_KEY")
            }
        });
    let key = std::env::var(key_env).ok().filter(|s| !s.is_empty());
    let bound_without_key = cli.bound_builtin.is_some() && cli.api_key_env.is_none();
    if cli.api_key_env.is_some() || (configured_key_env.is_some() && !bound_without_key) {
        ensure!(
            key.is_some(),
            "API key environment variable {key_env} is empty or unset"
        );
    }
    let env_url = if model.starts_with("deepseek") {
        std::env::var("DEEPSEEK_BASE_URL").ok()
    } else {
        metadata.and_then(|m| std::env::var(m.base_url_env).ok())
    };
    let base_url = cli.base_url.clone().or(env_url);
    let index = if let Some(index) = matching.first() {
        *index
    } else {
        ensure!(
            selected_provider.is_none() || selected_provider == Some("cli-runtime"),
            "Selected provider does not contain enabled model {model}"
        );
        let base=deepseek_code_core::native_engine::provider_manager::one_million_context_base(&model).unwrap_or(&model);
        let mut p = provider_from_config(&provider_template(base));
        p.id = "cli-runtime".into();
        providers.push(p);
        providers.len() - 1
    };
    let p = &mut providers[index];
    if let Some(key) = key {
        p.api_key = key;
    }
    if let Some(url) = base_url {
        p.base_url = url;
        p.builtin_id = None;
    }
    if let Some(format) = cli.api_format {
        p.api_format = match format {
            ApiFormatArg::Anthropic => ApiFormat::Anthropic,
            ApiFormatArg::Openai => ApiFormat::OpenAI,
        };
        p.builtin_id = None;
    }
    if let Some(builtin) = &cli.bound_builtin {
        p.builtin_id = Some(builtin.clone());
        if bound_without_key {
            p.api_key.clear();
        }
    }
    ensure!(!p.api_key.trim().is_empty() || matches!(p.builtin_id.as_deref(),Some("amazon-bedrock"|"google-vertex")), "No API key configured; set {key_env}, use --api-key-env, or configure a provider in Desktop");
    if cli.max_tokens.is_some() || cli.effort.is_some() {
        p.models
            .iter_mut()
            .filter(|m| m.id == model || (!exact && Some(m.id.as_str())==deepseek_code_core::native_engine::provider_manager::one_million_context_base(&model)))
            .for_each(|m| { if let Some(limit) = cli.max_tokens { m.max_tokens = Some(limit); }
                if let Some(effort) = &cli.effort { m.effort = Some(effort.clone()); } });
    }
    let provider_id = p.id.clone();
    Ok(Selection {
        providers,
        model,
        provider_id,
    })
}

pub fn redact(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                let key = key.to_ascii_lowercase();
                if key.contains("key")
                    || key.ends_with("_token")
                    || key == "token"
                    || key.contains("secret")
                    || key.contains("password")
                    || key == "env"
                {
                    if !value.is_null() {
                        *value = json!("[redacted]");
                    }
                } else {
                    redact(value);
                }
            }
        }
        Value::Array(values) => values.iter_mut().for_each(redact),
        _ => {}
    }
}

pub(crate) fn memory_switches(paths: &RuntimePaths) -> Result<Value> {
    let config = deepseek_code_core::services::memory_files::config(&crate::services::context(paths)?)?;
    Ok(json!({
        "global_enabled": config.global_enabled,
        "project_enabled": config.project_enabled,
        "team_enabled": config.team_enabled,
        "session_enabled": config.session_enabled,
        "profile_enabled": config.profile_enabled,
    }))
}

pub(crate) fn set_memory_switch(paths: &RuntimePaths, scope: &str, enabled: bool) -> Result<()> {
    use deepseek_code_core::services::memory_files;
    let context = crate::services::context(paths)?;
    let mut config = memory_files::config(&context)?;
    match scope {
        "global" => config.global_enabled = enabled,
        "project" => config.project_enabled = enabled,
        "team" => config.team_enabled = enabled,
        "session" => config.session_enabled = enabled,
        "profile" => config.profile_enabled = enabled,
        _ => bail!("Expected global, project, team, session, or profile"),
    }
    memory_files::save_config(&context, &config)
}

fn choices<'a>(mut ids: impl Iterator<Item = &'a str>, empty: &str) -> String {
    let mut names = ids.by_ref().take(5).collect::<Vec<_>>();
    if names.is_empty() {
        return empty.into();
    }
    if ids.next().is_some() {
        names.push("…");
    }
    names.join(", ")
}

// Validate against the startup catalog without requiring credentials. Only the
// CLI-managed provider can be created or extended by `config set model`.
fn configured_model(paths: &RuntimePaths, id: &str, raw: &str) -> Result<Option<String>> {
    ensure!(
        !id.is_empty() && !raw.trim().is_empty() && !raw.contains("::"),
        "Expected provider::model with a single provider and model ID"
    );
    let providers = paths.providers()?;
    let provider = providers.iter().find(|p| p.id == id);
    if id == "cli" && provider.is_none() {
        return Ok(None);
    }
    let provider = provider.filter(|p| p.enabled).with_context(|| {
        let available = choices(
            providers
                .iter()
                .filter(|p| p.enabled)
                .map(|p| p.id.as_str()),
            "none; use /provider add",
        );
        format!("Provider {id} not found or disabled. Available providers: {available}")
    })?;
    let models = &provider.models;
    let model = resolve_model_id(raw, |name| models.iter().any(|m| m.enabled && m.id == name));
    if resolve_model_selection(models, &model).is_some() {
        return Ok(Some(model));
    }
    let base = one_million_context_base(&model).unwrap_or(&model);
    if id == "cli"
        && !models
            .iter()
            .any(|m| m.id == model || m.id == raw || m.id == base)
    {
        return Ok(None);
    }
    let available = choices(
        models.iter().filter(|m| m.enabled).map(|m| m.id.as_str()),
        "none; use /provider edit",
    );
    bail!("Model {raw} not found or disabled in {id}. Enabled models: {available}")
}

fn save_cli_provider(manager: &mut ConfigManager, provider: ProviderConfig) -> Result<()> {
    manager.update_config(|c| {
        c.providers.retain(|p| p.id != "cli");
        c.providers.push(provider);
    })
}

fn set_model(paths: &RuntimePaths, value: &str) -> Result<String> {
    let (provider, raw) = split_model(value);
    let existing = match provider {
        Some(id) => configured_model(paths, id, raw)?,
        None => None,
    };
    let model = if let Some(model) = existing {
        model
    } else {
        preferences(paths)?; // Reject malformed preferences before writing config.json.
        let model = ApiConfig::resolve_model_alias(raw);
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        let mut cli = manager
            .get_provider("cli")
            .cloned()
            .unwrap_or_else(|| provider_template(&model));
        if !cli.models.iter().any(|m| m.id == model) {
            cli.models.push(provider_template(&model).models.remove(0));
        }
        save_cli_provider(&mut manager, cli)?;
        model
    };
    let id = provider.unwrap_or("cli");
    save_default_model(paths, id, &model)?;
    Ok(format!("Updated model: {id}::{model}"))
}

pub fn run(paths: &RuntimePaths, action: &ConfigCommands) -> Result<()> {
    paths.read_config()?; // Never overwrite a malformed Desktop config with defaults.
    match action {
        ConfigCommands::HttpGrants { action } => {
            use crate::args::HttpGrantCommands;
            use deepseek_code_core::permissions::http_grants;
            match action {
                HttpGrantCommands::List => return crate::services::print(&http_grants::list(&paths.data_dir)?),
                HttpGrantCommands::Revoke { id } => {
                    ensure!(http_grants::revoke(&paths.data_dir, *id)?, "No HTTP grant with ID {id}");
                    command_eprintln!("Revoked HTTP grant {id}");
                }
            }
        }
        ConfigCommands::Show => {
            let mut value = json!({"data_dir":paths.data_dir,"preferences":preferences(paths)?,"config":paths.read_config()?,"shell":deepseek_code_core::services::shell_settings::inspect(&paths.data_dir)?,"python":deepseek_code_core::services::python_settings::load(&paths.data_dir)?,"permissions.auto":deepseek_code_core::permissions::auto_config::load(&crate::services::context(paths)?)?,"memory":memory_switches(paths)?,"experience":json!({"enabled":deepseek_code_core::experience::enabled(&crate::services::context(paths)?)}),"tools":crate::tool_settings::rows(paths, None)?});
            value[deepseek_code_core::config::command_output::KEY] =
                json!(deepseek_code_core::config::command_output::enabled(
                    Some(&paths.data_dir),
                    &std::env::current_dir()?,
                ));
            value["superAgent"] =
                serde_json::to_value(deepseek_code_core::super_agent::SuperAgentConfig::load(
                    &crate::services::context(paths)?,
                )?)?;
            value[assistant_name::KEY] = json!(assistant_name::load(&paths.data_dir)?);
            value["knowledge"] = json!({"enabled": deepseek_code_core::project_knowledge::enabled(&crate::services::context(paths)?)});
            redact(&mut value);
            println!("{}", serde_json::to_string_pretty(&value)?);
        }
        ConfigCommands::Set { key, value } => {
            if let Some(field) = key.strip_prefix("superAgent.agents.") {
                deepseek_code_core::super_agent::SuperAgentConfig::set_member(
                    &crate::services::context(paths)?,
                    field,
                    value,
                )?;
                command_eprintln!("Updated {key}");
                return Ok(());
            }
            if key == assistant_name::KEY {
                assistant_name::set(&paths.data_dir, value)?;
                eprintln!("Updated {key}");
                return Ok(());
            }
            if let Some(field) = key.strip_prefix("shell.") {
                deepseek_code_core::services::shell_settings::set(&paths.data_dir, field, value)?;
                eprintln!("Updated {key}; applies to the next command or new terminal");
                return Ok(());
            }
            if let Some(field) = key.strip_prefix("python.") {
                deepseek_code_core::services::python_settings::set(&paths.data_dir, field, value)?;
                eprintln!("Updated {key}; applies to the next Python tool call");
                return Ok(());
            }
            if matches!(
                key.as_str(),
                deepseek_code_core::config::command_output::KEY
                    | "tools.summarize_long_command_output"
            ) {
                let enabled = value.parse::<bool>().context("Expected true or false")?;
                deepseek_code_core::config::command_output::set(&paths.data_dir, enabled)?;
                eprintln!("Updated {key}");
                return Ok(());
            }
            if matches!(key.as_str(), "experience.enabled" | "knowledge.enabled") {
                let enabled = value.parse::<bool>().context("Expected true or false")?;
                let context = crate::services::context(paths)?;
                if key == "knowledge.enabled" {
                    deepseek_code_core::project_knowledge::set_enabled(&context, enabled)?;
                } else {
                    deepseek_code_core::experience::set_enabled(&context, enabled)?;
                }
                eprintln!("Updated {key}");
                return Ok(());
            }
            if let Some(scope) = key.strip_prefix("memory.").and_then(|field| field.strip_suffix("_enabled")) {
                let enabled = value.parse::<bool>().context("Expected true or false")?;
                set_memory_switch(paths, scope, enabled)?;
                eprintln!("Updated {key}");
                return Ok(());
            }
            if key.starts_with("tools.") {
                let effective = crate::tool_settings::set_key(paths, key, value)?;
                command_eprintln!("Updated {key}; {effective}");
                return Ok(());
            }
            if key == deepseek_code_core::permissions::auto_config::KEY {
                let config: deepseek_code_core::permissions::auto_config::AutoConfig = serde_json::from_str(value)?;
                deepseek_code_core::permissions::auto_config::save(&crate::services::context(paths)?, &config)?;
                return crate::services::print(&config);
            }
            if let Some(field) = key.strip_prefix("search.") {
                // The independent DeepSeek search service, as in Desktop's web search settings.
                let mut manager = ConfigManager::new(paths.data_dir.clone());
                let mut search = manager.get_config().deepseek_search.clone();
                match field {
                    "api_key" => search.api_key = value.trim().into(),
                    "base_url" => search.base_url = value.trim().into(),
                    "model" => search.model = value.trim().into(),
                    "provider" => {
                        let provider = value.trim().to_ascii_lowercase();
                        search.provider = (!provider.is_empty()).then_some(provider);
                    }
                    _ => bail!("Unsupported setting: {key}"),
                }
                search.validate()?;
                manager.update_config(|c| c.deepseek_search = search)?;
                eprintln!("Updated {key}");
                return Ok(());
            }
            if let Some(field) = key
                .strip_prefix("fetch.")
                .or_else(|| key.strip_prefix("web_fetch."))
            {
                ensure!(field == "proxy", "Unsupported setting: {key}");
                let mut manager = ConfigManager::new(paths.data_dir.clone());
                let mut web_fetch = manager.get_config().web_fetch.clone();
                web_fetch.set_proxy(value)?;
                let cleared = web_fetch.proxy.is_none();
                manager.update_config(|c| c.web_fetch = web_fetch)?;
                eprintln!("{} {key}", if cleared { "Cleared" } else { "Updated" });
                return Ok(());
            }
            if key == "model" {
                eprintln!("{}", set_model(paths, value)?);
                return Ok(());
            }
            ensure!(
                ["base_url", "api_format", "api_key", "max_tokens"].contains(&key.as_str()),
                "Unsupported setting: {key}"
            );
            let prefs = preferences(paths)?;
            let saved = prefs["model"].as_str().unwrap_or("sonnet");
            let (provider, raw) = split_model(saved);
            // Never copy a malformed, multiply qualified preference into the catalog.
            let model = if raw.contains("::") { "sonnet" } else { raw };
            let mut manager = ConfigManager::new(paths.data_dir.clone());
            let mut p = manager
                .get_provider("cli")
                .cloned()
                .unwrap_or_else(|| provider_template(model));
            match key.as_str() {
                "base_url" => {
                    ensure!(
                        value.starts_with("https://") || value.starts_with("http://"),
                        "API URL must start with http:// or https://"
                    );
                    p.base_url = value.clone();
                }
                "api_format" => {
                    ensure!(
                        ["openai", "anthropic"].contains(&value.as_str()),
                        "Expected openai or anthropic"
                    );
                    p.provider_type = value.clone();
                }
                "api_key" => p.api_key = Some(value.clone()),
                "max_tokens" => {
                    let n: u32 = value
                        .parse()
                        .context("max_tokens must be a positive integer")?;
                    ensure!(n > 0, "max_tokens must be positive");
                    p.models.iter_mut().for_each(|m| m.max_tokens = Some(n));
                }
                _ => unreachable!(),
            }
            save_cli_provider(&mut manager, p)?;
            if provider.is_some_and(|id| id != "cli") {
                eprintln!(
                    "Updated {key} for the CLI provider, not the current default model ({saved})"
                );
            } else {
                eprintln!("Updated {key}");
            }
        }
        ConfigCommands::Memory { scope, state } => {
            if let (Some(scope), Some(state)) = (scope, state) {
                set_memory_switch(paths, scope, state == "on")?;
            }
            let switches = memory_switches(paths)?;
            if let Some(scope) = scope {
                let key = format!("{scope}_enabled");
                crate::services::print(&json!({ &key: switches[&key] }))?;
            } else {
                crate::services::print(&switches)?;
            }
        }
        ConfigCommands::Reset => {
            ConfigManager::new(paths.data_dir.clone()).remove_provider("cli")?;
            save_preferences(paths, &json!({}))?;
            eprintln!("CLI settings reset; other Desktop providers preserved");
        }
        ConfigCommands::ImportLegacy { source } => import_legacy(paths, source)?,
    }
    Ok(())
}

fn import_legacy(paths: &RuntimePaths, source: &Path) -> Result<()> {
    let text = std::fs::read_to_string(source).context("Cannot read legacy settings")?;
    let old: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .context("Invalid legacy settings")?;
    let model = old["model"]
        .as_str()
        .context("Legacy settings must include model")?;
    let mut provider = provider_template(model);
    provider.id = "legacy-cli".into();
    provider.name = "Imported CLI".into();
    if let Some(url) = old["api"]["base_url"].as_str() {
        provider.base_url = url.into();
    }
    provider.api_key = old["api"]["api_key"].as_str().map(String::from);
    if let Some(limit) = old["api"]["max_tokens"].as_u64() {
        let limit = u32::try_from(limit).context("Invalid legacy max_tokens")?;
        ensure!(limit > 0, "Invalid legacy max_tokens");
        provider.models[0].max_tokens = Some(limit);
    }
    // The old REPL used an OpenAI-compatible endpoint for non-Anthropic hosts.
    if !provider.base_url.contains("api.anthropic.com") {
        provider.provider_type = "openai".into();
    }
    let mut manager = ConfigManager::new(paths.data_dir.clone());
    if manager.get_provider("legacy-cli").is_some() {
        bail!("legacy-cli provider already exists; refusing to overwrite it");
    }
    manager.add_provider(provider)?;
    let mut prefs = preferences(paths)?;
    prefs["model"] = json!(format!(
        "legacy-cli::{}",
        ApiConfig::resolve_model_alias(model)
    ));
    save_preferences(paths, &prefs)?;
    eprintln!("Imported legacy provider. Source settings were not modified.");
    Ok(())
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn tester_settings_share_the_member_model_configuration() -> Result<()> {
        use deepseek_code_core::super_agent::SuperAgentConfig;
        let tmp = tempfile::tempdir()?;
        let paths = RuntimePaths::new(tmp.path().join("data"))?;
        let context = crate::services::context(&paths)?;
        let set = |key: &str, value: &str| {
            run(
                &paths,
                &ConfigCommands::Set {
                    key: format!("superAgent.agents.{key}"),
                    value: value.into(),
                },
            )
        };
        assert!(SuperAgentConfig::load(&context)?.agents.tester.enabled);
        set("coder.model", "coder-choice")?;
        set("reviewer.model", "review-choice")?;
        set("tester.model", "test-choice")?;
        set("tester.enabled", "false")?;
        assert!(set("tester.enabled", "maybe").is_err());
        let agents = SuperAgentConfig::load(&context)?.agents;
        assert_eq!(agents.tester.model.as_deref(), Some("test-choice"));
        assert!(!agents.tester.enabled);
        set("tester.model", "inherit")?;
        let agents = SuperAgentConfig::load(&context)?.agents;
        assert!(agents.tester.model.is_none());
        assert_eq!(agents.coder.model.as_deref(), Some("coder-choice"));
        assert_eq!(agents.reviewer.model.as_deref(), Some("review-choice"));
        Ok(())
    }
    #[test]
    fn shell_configuration_is_shared_and_does_not_need_a_provider() {
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path().join("data")).unwrap();
        run(&paths, &ConfigCommands::Set { key: "shell.toolDefault".into(), value: "pwsh".into() }).unwrap();
        let settings = deepseek_code_core::services::shell_settings::load(&paths.data_dir).unwrap();
        assert_eq!(settings.tool_default, "pwsh");
        assert_eq!(settings.terminal_default, "auto");
        assert!(run(&paths, &ConfigCommands::Set { key: "shell.bashPath".into(), value: "does-not-exist".into() }).is_err());
        run(&paths, &ConfigCommands::Set { key: "python.path".into(), value: "/opt/python".into() }).unwrap();
        assert_eq!(
            deepseek_code_core::services::python_settings::load(&paths.data_dir)
                .unwrap()
                .path
                .as_deref(),
            Some("/opt/python")
        );
        run(&paths, &ConfigCommands::Set { key: "python.path".into(), value: String::new() }).unwrap();
        assert_eq!(
            deepseek_code_core::services::python_settings::load(&paths.data_dir).unwrap().path,
            None
        );
    }

    #[test]
    fn saved_default_model_is_read_in_provider_model_form() {
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path().join("data")).unwrap();
        assert_eq!(default_model(&paths), None);
        save_default_model(&paths, "cli", "fixture-model").unwrap();
        assert_eq!(
            default_model(&paths),
            Some(("cli".into(), "fixture-model".into()))
        );
        deepseek_code_core::data_layout::write_config_file(
            paths.layout().config_file("cli.json"),
            r#"{"model":"broken"}"#,
        )
        .unwrap();
        assert_eq!(default_model(&paths), None);
    }

    #[test]
    fn gpt_templates_default_to_258k_without_changing_output_budget() {
        for id in [
            "gpt-6-astra",
            "gpt-6.2-astra",
            "gpt-6.3-astra",
            "proxy::openai/GPT-future",
        ] {
            let provider = provider_template(id);
            assert_eq!(provider.models[0].context_window, Some(258_000), "{id}");
        }
        assert_eq!(
            provider_template("gpt-6.3-astra").models[0].max_tokens,
            Some(8192)
        );
        assert_eq!(default_context_window("not-gpt-future"), None);
    }

    #[test]
    fn output_budgets_follow_the_model_family() {
        assert_eq!(default_max_tokens("deepseek-flash"), 32_000);
        assert_eq!(default_max_tokens("claude-opus-4-6"), 64_000);
        assert_eq!(default_max_tokens("claude-sonnet-4-5"), 32_000);
        assert_eq!(default_max_tokens("claude-3-5-haiku-latest"), 8192);
        assert_eq!(default_max_tokens("claude-3-opus-20240229"), 4096);
        assert_eq!(default_max_tokens("gpt-4o"), 8192);
        assert_eq!(default_context_window("deepseek-flash"), Some(1_048_576));
        assert_eq!(default_context_window("gpt-4o"), Some(258_000));
        assert_eq!(default_context_window("kimi-k3.1-pro"), Some(1_048_576));
        assert_eq!(provider_template("kimi-k3.1-pro").models[0].supports_vision, None);
    }

    #[test]
    fn provider_templates_follow_known_vision_capabilities() {
        // Unknown IDs keep image input; known text-only families opt out.
        for model in ["gpt-6-astra", "custom-model", "claude-opus-4-8"] {
            assert!(default_supports_vision(model));
        }
        for model in ["deepseek-flash", "deepseek-v4-pro", "qwen3-coder"] {
            assert!(!default_supports_vision(model));
        }
        assert!(default_supports_vision("qwen3-vl-235b"));
    }
}

#[cfg(test)]
mod set_model_tests {
    use super::*;
    use std::fs;

    fn set(paths: &RuntimePaths, key: &str, value: &str) -> Result<()> {
        run(
            paths,
            &ConfigCommands::Set {
                key: key.into(),
                value: value.into(),
            },
        )
    }

    fn catalog(paths: &RuntimePaths) -> Result<()> {
        let mut proxy = provider_template("gpt-6.3-astra");
        proxy.id = "proxy".into();
        let mut disabled = provider_template("off").models.remove(0);
        disabled.enabled = false;
        proxy.models.push(disabled);
        let mut other = provider_template("sonnet");
        other.id = "other".into();
        let mut offline = proxy.clone();
        offline.id = "offline".into();
        offline.enabled = false;
        ConfigManager::new(paths.data_dir.clone())
            .update_config(|config| config.providers = vec![proxy, other, offline])?;
        save_preferences(
            paths,
            &json!({"model":"proxy::gpt-6.3-astra", "effort":"high"}),
        )
    }

    #[test]
    fn qualified_selection_only_changes_the_preference_without_needing_a_key() -> Result<()> {
        let root = tempfile::tempdir()?;
        let paths = RuntimePaths::new(root.path().join("data"))?;
        catalog(&paths)?;
        let config = paths.layout().config_file("config.json");
        let original = fs::read(&config)?;
        for (value, expected) in [
            ("other::sonnet[1m]", "other::claude-sonnet-4-6[1m]"),
            ("proxy::gpt-6.3-astra", "proxy::gpt-6.3-astra"),
            ("proxy::gpt-6.3-astra[1m]", "proxy::gpt-6.3-astra[1m]"),
        ] {
            assert_eq!(
                set_model(&paths, value)?,
                format!("Updated model: {expected}")
            );
            assert_eq!(fs::read(&config)?, original);
            assert_eq!(
                preferences(&paths)?,
                json!({"model":expected,"effort":"high"})
            );
        }
        Ok(())
    }

    #[test]
    fn missing_or_disabled_selection_leaves_both_files_untouched() -> Result<()> {
        let root = tempfile::tempdir()?;
        let paths = RuntimePaths::new(root.path().join("data"))?;
        catalog(&paths)?;
        let config = paths.layout().config_file("config.json");
        let prefs = paths.layout().config_file("cli.json");
        let original = (fs::read(&config)?, fs::read(&prefs)?);
        for (value, missing, hint) in [
            ("unknown::gpt-6.3-astra", "unknown", "proxy"),
            ("offline::gpt-6.3-astra", "offline", "other"),
            (
                "proxy::claude-sonnet-4-6",
                "claude-sonnet-4-6",
                "gpt-6.3-astra",
            ),
            ("proxy::off", "off", "gpt-6.3-astra"),
            ("proxy::off[1m]", "off[1m]", "gpt-6.3-astra"),
            ("cli::cli::nested", "provider::model", "single"),
        ] {
            let error = set(&paths, "model", value).unwrap_err().to_string();
            assert!(error.contains(missing) && error.contains(hint), "{error}");
            assert_eq!((fs::read(&config)?, fs::read(&prefs)?), original);
        }
        Ok(())
    }

    #[test]
    fn explicit_cli_and_bare_models_keep_single_qualification_and_aliases() -> Result<()> {
        let root = tempfile::tempdir()?;
        let paths = RuntimePaths::new(root.path().join("data"))?;
        for (value, expected) in [
            ("cli::custom", "custom"),
            ("deepseek-flash", "deepseek-flash"),
            ("sonnet", "claude-sonnet-4-6"),
            ("cli::custom", "custom"),
        ] {
            set(&paths, "model", value)?;
            assert_eq!(preferences(&paths)?["model"], format!("cli::{expected}"));
        }
        let config = paths.read_config()?;
        assert_eq!(config.providers.len(), 1);
        assert_eq!(config.providers[0].id, "cli");
        let ids: Vec<_> = config.providers[0]
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(ids, ["custom", "deepseek-flash", "claude-sonnet-4-6"]);
        Ok(())
    }

    #[test]
    fn cli_settings_do_not_retarget_the_saved_default_or_embed_its_provider() -> Result<()> {
        for (key, value) in [
            ("base_url", "http://localhost:1234/v1"),
            ("api_format", "anthropic"),
            ("api_key", "fixture-only"),
            ("max_tokens", "4096"),
        ] {
            let root = tempfile::tempdir()?;
            let paths = RuntimePaths::new(root.path().join("data"))?;
            catalog(&paths)?;
            let prefs = paths.layout().config_file("cli.json");
            let original = fs::read(&prefs)?;
            let before = paths.read_config()?.providers;
            set(&paths, key, value)?;
            assert_eq!(fs::read(prefs)?, original);
            let mut providers = paths.read_config()?.providers;
            let cli = providers.pop().unwrap();
            assert_eq!(
                serde_json::to_value(providers)?,
                serde_json::to_value(before)?
            );
            assert_eq!(cli.id, "cli");
            assert_eq!(cli.models[0].id, "gpt-6.3-astra");
            match key {
                "base_url" => assert_eq!(cli.base_url, value),
                "api_format" => assert_eq!(cli.provider_type, value),
                "api_key" => assert_eq!(cli.api_key.as_deref(), Some(value)),
                "max_tokens" => assert_eq!(cli.models[0].max_tokens, Some(4096)),
                _ => unreachable!(),
            }
        }
        Ok(())
    }

    #[test]
    fn creating_cli_never_copies_or_repairs_a_nested_preference() -> Result<()> {
        let root = tempfile::tempdir()?;
        let paths = RuntimePaths::new(root.path().join("data"))?;
        save_default_model(&paths, "cli", "proxy::nested")?;
        let prefs = paths.layout().config_file("cli.json");
        let before = fs::read(&prefs)?;
        set(&paths, "max_tokens", "4096")?;
        assert_eq!(fs::read(prefs)?, before);
        assert!(!paths.read_config()?.providers[0].models[0]
            .id
            .contains("::"));
        Ok(())
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;

    #[test]
    fn saved_selection_survives_restart_and_explicit_provider_wins() {
        use clap::Parser;
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path().join("data")).unwrap();
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager.update_config(|config| {
            config.providers = ["first", "second"].into_iter().map(|id| {
                let mut provider = provider_template("fixture-model");
                provider.id = id.into();
                provider.api_key = Some("fixture-only".into());
                provider
            }).collect();
            config.default_provider_id = Some("first".into());
        }).unwrap();
        save_default_model(&paths, "second", "fixture-model").unwrap();
        let selected = select(&Cli::parse_from(["dcl"]), &paths, None, None).unwrap();
        assert_eq!(selected.provider_id, "second");
        let selected = select(&Cli::parse_from(["dcl", "--provider", "first"]), &paths, None, None).unwrap();
        assert_eq!(selected.provider_id, "first");
        let selected = select(&Cli::parse_from(["dcl"]), &paths, Some("fixture-model"), Some("first")).unwrap();
        assert_eq!(selected.provider_id, "first");
    }

    #[test]
    fn the_saved_default_model_is_read_back_and_malformed_values_are_ignored() {
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path().join("data")).unwrap();
        assert_eq!(default_model(&paths), None);
        save_default_model(&paths, "second", "fixture-model").unwrap();
        assert_eq!(
            default_model(&paths),
            Some(("second".into(), "fixture-model".into()))
        );
        deepseek_code_core::data_layout::write_config_file(
            paths.layout().config_file("cli.json"),
            r#"{"model":"unqualified"}"#,
        )
        .unwrap();
        assert_eq!(default_model(&paths), None);
        deepseek_code_core::data_layout::write_config_file(
            paths.layout().config_file("cli.json"),
            "not json",
        )
        .unwrap();
        assert_eq!(default_model(&paths), None);
    }

    #[test]
    fn saving_preferences_keeps_the_previous_file_when_the_commit_fails() {
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path().join("data")).unwrap();
        save_default_model(&paths, "first", "model-a").unwrap();
        let path = paths.layout().config_file("cli.json");
        let before = std::fs::read(&path).unwrap();

        FAIL_PREFERENCE_COMMIT.with(|flag| flag.set(true));
        let error = save_default_model(&paths, "second", "model-b").unwrap_err();
        assert!(
            error.to_string().contains("injected preference commit failure"),
            "{error:#}"
        );

        assert_eq!(std::fs::read(&path).unwrap(), before, "the old file survives");
        assert_eq!(
            default_model(&paths),
            Some(("first".into(), "model-a".into()))
        );
        let leftovers: Vec<_> = std::fs::read_dir(&paths.data_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
    }

    #[test]
    fn saved_preferences_are_private_to_the_owner() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let root = tempfile::tempdir().unwrap();
            let paths = RuntimePaths::new(root.path().join("data")).unwrap();
            save_default_model(&paths, "one", "model-a").unwrap();
            let mode = std::fs::metadata(paths.layout().config_file("cli.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "mode {mode:o}");
        }
    }

    #[test]
    fn search_settings_are_saved_where_web_search_reads_them() {
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path().join("data")).unwrap();
        let set = |key: &str, value: &str| run(&paths, &ConfigCommands::Set { key: key.into(), value: value.into() });
        set("search.api_key", " search-key ").unwrap();
        set("search.model", "deepseek-pro").unwrap();
        set("search.provider", "OpenAI").unwrap();
        assert!(set("search.base_url", "ftp://example.com").is_err());
        assert!(set("search.other", "x").is_err());
        assert!(set("search.provider", "gemini").is_err());
        let saved: deepseek_code_core::config::AppConfig = serde_json::from_slice(
            &std::fs::read(paths.layout().config_file("config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved.deepseek_search.api_key, "search-key");
        assert_eq!(saved.deepseek_search.model, "deepseek-pro");
        assert_eq!(saved.deepseek_search.provider.as_deref(), Some("openai"));
        assert_eq!(saved.deepseek_search.base_url, "https://api.deepseek.com/anthropic/v1");
        let mut shown = json!({"config": saved});
        redact(&mut shown);
        assert!(!shown.to_string().contains("search-key"));
    }

    #[test]
    fn web_fetch_proxy_settings_are_saved_cleared_and_kept_on_rejection() {
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path().join("data")).unwrap();
        let set = |key: &str, value: &str| run(&paths, &ConfigCommands::Set { key: key.into(), value: value.into() });
        let saved = || paths.read_config().unwrap().web_fetch.proxy;
        set("fetch.proxy", "http://127.0.0.1:10808").unwrap();
        assert_eq!(saved().as_deref(), Some("http://127.0.0.1:10808"));
        let error = set("fetch.proxy", "socks5://127.0.0.1:1080")
            .unwrap_err()
            .to_string();
        assert!(error.contains("http://127.0.0.1:10808"), "{error}");
        assert_eq!(
            saved().as_deref(),
            Some("http://127.0.0.1:10808"),
            "a rejected value must keep the saved proxy"
        );
        assert!(set("fetch.other", "x").is_err());
        set("web_fetch.proxy", "off").unwrap();
        assert_eq!(saved(), None);
        set("fetch.proxy", "https://proxy.example:8443").unwrap();
        assert_eq!(saved().as_deref(), Some("https://proxy.example:8443"));
    }
}
