//! Interactive provider management. Credentials are stored inline, or read
//! from the environment when the user names a variable.
#[cfg(test)]
use crate::fixture_sql::FixtureSql;
use crate::terminal::input::TerminalInput;
use crate::{args::Cli, config, session::Session};
use anyhow::{bail, ensure, Context, Result};
use clap::Parser;
use deepseek_code_core::{
    config::{assistant_name, ConfigManager, DeepSeekSearchConfig, ProviderConfig, WebFetchConfig},
    runtime::RuntimePaths,
};
use serde_json::{json, Value};

async fn ask(input: &mut TerminalInput, prompt: &str) -> Result<String> {
    let prompt = format!("{prompt}: ");
    let line = tokio::select! {
        line = input.read_answer(&prompt) => line?.context("Input closed")?,
        _ = crate::signals::interrupted() => bail!("Cancelled"),
    };
    ensure!(line.trim() != "/cancel", "Cancelled");
    Ok(line.trim().into())
}

/// Like [`ask`], but the typed text is hidden, for credentials.
async fn ask_secret(input: &mut TerminalInput, prompt: &str) -> Result<String> {
    let prompt = format!("{prompt}: ");
    let line = tokio::select! {
        line = input.read_secret(&prompt) => line?.context("Input closed")?,
        _ = crate::signals::interrupted() => bail!("Cancelled"),
    };
    ensure!(line.trim() != "/cancel", "Cancelled");
    Ok(line.trim().into())
}

/// Asks until `check` accepts the answer, explaining each rejection.
async fn ask_valid<T>(
    input: &mut TerminalInput,
    prompt: &str,
    default: Option<&str>,
    check: impl Fn(&str) -> std::result::Result<T, String>,
) -> Result<T> {
    let label = match default {
        Some(default) => format!("{prompt} [{default}]"),
        None => prompt.to_owned(),
    };
    for _ in 0..3 {
        let answer = ask(input, &label).await?;
        let answer = if answer.is_empty() {
            default.unwrap_or_default().to_owned()
        } else {
            answer
        };
        match check(&answer) {
            Ok(value) => return Ok(value),
            Err(reason) => command_eprintln!("  {reason}"),
        }
    }
    bail!("Provider setup cancelled after three invalid answers; nothing was saved")
}

/// Where the wizard keeps the credential for the provider it saves.
#[derive(Debug)]
pub(crate) enum Credential {
    /// Written to `api_key` in config.json.
    Key(String),
    /// The name of an environment variable read at launch.
    Env(String),
}

fn looks_like_secret(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    ["sk-", "sk_", "key-", "bearer "]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
        // Long opaque tokens are keys even when they contain only upper-case
        // letters and digits, as some providers issue them.
        || (value.len() >= 32
            && value.chars().any(|c| c.is_ascii_digit())
            && value.chars().all(|c| c.is_ascii_alphanumeric()))
}

fn strip_prefix_ignore_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &value[prefix.len()..])
}

fn is_env_name(value: &str) -> bool {
    !value.is_empty()
        && !value.as_bytes()[0].is_ascii_digit()
        && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Variable names are conventionally upper case; anything else is more likely
/// a key the user pasted. `set` covers lower-case names already exported.
fn looks_like_env_name(value: &str) -> bool {
    is_env_name(value)
        && (value.chars().all(|c| !c.is_ascii_lowercase()) || std::env::var_os(value).is_some())
}

fn key_credential(value: &str) -> std::result::Result<Credential, String> {
    let value = strip_prefix_ignore_case(value, "bearer ")
        .unwrap_or(value)
        .trim();
    if value.is_empty() {
        return Err(
            "Enter an API key, or an environment variable NAME such as DEEPSEEK_API_KEY.".into(),
        );
    }
    if value.chars().any(char::is_whitespace) || value.chars().any(char::is_control) {
        return Err("An API key has no spaces or control characters; paste just the key, or enter an environment variable NAME (e.g. DEEPSEEK_API_KEY).".into());
    }
    Ok(Credential::Key(value.to_owned()))
}

fn env_credential(value: &str) -> std::result::Result<Credential, String> {
    if is_env_name(value) {
        Ok(Credential::Env(value.to_owned()))
    } else {
        Err("Enter an environment variable NAME: letters, digits and _, not starting with a digit (e.g. DEEPSEEK_API_KEY), or prefix a literal key with key:.".into())
    }
}

/// Accepts either an inline API key or the name of an environment variable.
/// `key:` and `env:` force one meaning when the value is ambiguous.
pub(crate) fn parse_credential(value: &str) -> std::result::Result<Credential, String> {
    let value = value.trim();
    if let Some(key) = strip_prefix_ignore_case(value, "key:") {
        return key_credential(key);
    }
    if let Some(name) = strip_prefix_ignore_case(value, "env:") {
        return env_credential(name.trim());
    }
    if looks_like_secret(value) {
        return key_credential(value);
    }
    if looks_like_env_name(value) {
        return Ok(Credential::Env(value.to_owned()));
    }
    key_credential(value)
}

/// DeepSeek serves the Anthropic protocol under `/anthropic`.
pub(crate) fn deepseek_base_url(protocol: &str, url: &str) -> Option<String> {
    let trimmed = url.trim_end_matches('/');
    let rest = trimmed.split_once("://")?.1;
    let host = rest.split(['/', ':']).next()?.to_ascii_lowercase();
    (host == "api.deepseek.com" && protocol == "anthropic" && !trimmed.ends_with("/anthropic"))
        .then(|| format!("{trimmed}/anthropic"))
}

pub(crate) fn is_opencode_url(url: &str) -> bool {
    let trimmed = url.trim().trim_end_matches('/');
    let Some((_, rest)) = trimmed.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let host = authority
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    host == "opencode.ai" || host.ends_with(".opencode.ai")
}

/// OpenCode Go serves each protocol under `/inference/go/...`; the bare host
/// is a web page. Returns the URL to use when the entered one is not an API base.
pub(crate) fn opencode_base_url(protocol: &str, url: &str) -> Option<String> {
    let trimmed = url.trim_end_matches('/');
    let rest = trimmed.split_once("://")?.1;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority.split(':').next()?.to_ascii_lowercase();
    let path = format!("/{path}");
    if host != "opencode.ai" || path.starts_with("/inference/go/") || path.starts_with("/zen") {
        return None;
    }
    let suffix = match protocol {
        "anthropic" | "claude" => "/inference/go/anthropic/v1",
        "gemini" => "/inference/go/google/v1beta",
        _ => "/inference/go/openai/v1",
    };
    Some(format!("https://opencode.ai{suffix}"))
}

/// The transport APIs the wizard offers, in prompt order (default: openai-responses).
const APIS: &[(&str, &str)] = &[
    ("openai-responses", "OpenAI Responses API"),
    ("openai-completions", "OpenAI Chat Completions API"),
    ("anthropic-messages", "Anthropic Messages API"),
    ("google-generative-ai", "Google Gemini API"),
];

/// Valid protocols for each transport API, in prompt order.
fn protocols_for_api(api: &str) -> &'static [(&'static str, &'static str)] {
    match api {
        "openai-responses" => &[
            ("openai-responses", "Standard OpenAI Responses protocol"),
            (
                "openai-codex-responses",
                "Codex Responses (developer input for prompt cache reuse)",
            ),
            ("azure-openai-responses", "Azure OpenAI Responses protocol"),
        ],
        "openai-completions" => &[
            (
                "openai-completions",
                "OpenAI Chat Completions-compatible protocol",
            ),
            ("mistral-conversations", "Mistral Conversations protocol"),
        ],
        "anthropic-messages" => &[("anthropic-messages", "Anthropic Messages protocol")],
        "google-generative-ai" => &[
            ("google-generative-ai", "Google Gemini protocol"),
            ("google-vertex", "Google Vertex AI protocol"),
        ],
        _ => &[("openai-responses", "Standard OpenAI Responses protocol")],
    }
}

/// Accepts the numbered choice or API name (defaults to openai-responses).
fn parse_api(value: &str) -> std::result::Result<String, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "1" | "responses" | "openai-responses" => Ok("openai-responses".into()),
        "2" | "openai" | "completions" | "openai-completions" => Ok("openai-completions".into()),
        "3" | "anthropic" | "claude" | "anthropic-messages" => Ok("anthropic-messages".into()),
        "4" | "gemini" | "google-generative-ai" => Ok("google-generative-ai".into()),
        _ => Err(
            "Enter 1-4 (openai-responses, openai-completions, anthropic-messages or google-generative-ai)."
                .into(),
        ),
    }
}

/// Accepts the numbered choice or protocol name for the selected API.
fn parse_protocol_for_api(api: &str, value: &str) -> std::result::Result<String, String> {
    let options = protocols_for_api(api);
    let trimmed = value.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Ok(options[0].0.into());
    }
    if let Ok(index) = trimmed.parse::<usize>() {
        if (1..=options.len()).contains(&index) {
            return Ok(options[index - 1].0.into());
        }
    }
    if let Some((name, _)) = options.iter().find(|(name, _)| *name == trimmed) {
        return Ok((*name).into());
    }
    let names = options
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!("Enter 1-{} ({names}).", options.len()))
}

fn infer_provider_api_and_protocol(provider: Option<&ProviderConfig>) -> (&'static str, Option<&str>) {
    let Some(provider) = provider else {
        return ("openai-responses", Some("openai-responses"));
    };
    let existing = provider
        .models
        .first()
        .and_then(|m| m.api.as_deref());
    let api = match existing {
        Some("openai-responses" | "openai-codex-responses" | "azure-openai-responses") => {
            "openai-responses"
        }
        Some("openai-completions" | "mistral-conversations") => "openai-completions",
        Some("anthropic-messages") => "anthropic-messages",
        Some("google-generative-ai" | "google-vertex") => "google-generative-ai",
        _ => match provider.provider_type.as_str() {
            "anthropic" | "claude" => "anthropic-messages",
            "gemini" => "google-generative-ai",
            "responses" => "openai-responses",
            _ => "openai-completions",
        },
    };
    (api, existing)
}

fn list_protocol_for_api(api: &str) -> &'static str {
    match api {
        "openai-responses" => "responses",
        "anthropic-messages" => "anthropic",
        "google-generative-ai" => "gemini",
        _ => "openai",
    }
}

fn validate_model_ids(value: &str) -> std::result::Result<Vec<String>, String> {
    let models: Vec<_> = value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if models.is_empty() {
        Err("Enter at least one model ID (e.g. deepseek-flash).".into())
    } else if models
        .iter()
        .any(|m| m.contains("::") || m.contains(char::is_whitespace))
    {
        Err("Model IDs cannot contain spaces or ::; separate several with commas.".into())
    } else {
        Ok(models.into_iter().map(str::to_owned).collect())
    }
}

fn push_unique(models: &mut Vec<String>, model: String) {
    if !models.contains(&model) {
        models.push(model);
    }
}

/// Reads comma-separated numbers from the listed models, or typed IDs.
fn parse_model_selection(
    value: &str,
    listed: &[String],
) -> std::result::Result<Vec<String>, String> {
    let tokens: Vec<_> = value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if tokens.is_empty() {
        return Ok(vec![listed[0].clone()]);
    }
    let mut chosen = Vec::new();
    for token in tokens {
        if token.eq_ignore_ascii_case("all") {
            for model in listed {
                push_unique(&mut chosen, model.clone());
            }
        } else if let Ok(number) = token.parse::<usize>() {
            let model = number
                .checked_sub(1)
                .and_then(|index| listed.get(index))
                .ok_or_else(|| {
                    format!(
                        "Enter a number from 1 to {}, a model ID, or all.",
                        listed.len()
                    )
                })?;
            push_unique(&mut chosen, model.clone());
        } else if token.contains("::") || token.contains(char::is_whitespace) {
            return Err(
                "Model IDs cannot contain spaces or ::; separate several with commas.".into(),
            );
        } else {
            push_unique(&mut chosen, token.to_owned());
        }
    }
    Ok(chosen)
}

/// Lists the endpoint's models as a numbered choice. When the endpoint cannot
/// be reached, or the key is not in this terminal, typed IDs still work.
async fn choose_models(
    input: &mut TerminalInput,
    protocol: &str,
    url: &str,
    api_key: Option<&str>,
) -> Result<Vec<String>> {
    let mut listing_failed = false;
    let listed = match api_key.filter(|key| !key.is_empty()) {
        Some(key) => {
            command_eprintln!(
                "  Listing models from {}…",
                deepseek_code_core::native_engine::model_listing::display_url(url, key)
            );
            match tokio::time::timeout(
                std::time::Duration::from_secs(20),
                deepseek_code_core::native_engine::model_listing::list_models(protocol, url, key),
            )
            .await
            {
                Ok(Ok(models)) => models,
                Ok(Err(error)) => {
                    command_eprintln!(
                        "  Could not list models: {}",
                        deepseek_code_core::native_engine::model_listing::redact_secrets(
                            &format!("{error:#}"),
                            key,
                        )
                    );
                    listing_failed = true;
                    Vec::new()
                }
                Err(_) => {
                    command_eprintln!("  Listing models timed out.");
                    listing_failed = true;
                    Vec::new()
                }
            }
        }
        None => Vec::new(),
    };
    if listed.is_empty() {
        if listing_failed {
            command_eprintln!(
                "  Check the Base URL and key, or /cancel and run /provider add again."
            );
        }
        return ask_valid(
            input,
            "Model IDs (comma separated; first is default)",
            None,
            validate_model_ids,
        )
        .await;
    }
    command_eprintln!(
        "Models available from {}:",
        deepseek_code_core::native_engine::model_listing::display_url(
            url,
            api_key.unwrap_or_default()
        )
    );
    for (index, model) in listed.iter().enumerate() {
        command_eprintln!("  {:>2}. {model}", index + 1);
    }
    ask_valid(
        input,
        "Model numbers (comma separated; first is default, all for every model)",
        Some("1"),
        |value| parse_model_selection(value, &listed),
    )
    .await
}

pub async fn wizard(
    paths: &RuntimePaths,
    input: &mut TerminalInput,
    edit: Option<&str>,
) -> Result<String> {
    paths.read_config()?;
    command_eprintln!(
        "Provider setup; /cancel cancels. Enter an API key directly, or the NAME of an environment variable that holds it."
    );
    let mut manager = ConfigManager::new(paths.data_dir.clone());
    let id = match edit {
        Some(id) => id.to_owned(),
        None => {
            ask_valid(input, "Provider ID", None, |id| {
                if !id.is_empty()
                    && id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                {
                    Ok(id.to_owned())
                } else {
                    Err("Use letters, digits, - or _ for the ID (e.g. deepseek).".into())
                }
            })
            .await?
        }
    };
    let previous = manager.get_provider(&id).cloned();
    ensure!(
        edit.is_some() || previous.is_none(),
        "Provider exists; use /provider edit {id}"
    );
    ensure!(edit.is_none() || previous.is_some(), "Provider not found");
    let (default_api, existing_protocol) = infer_provider_api_and_protocol(previous.as_ref());
    let default_api_choice = APIS
        .iter()
        .position(|(name, _)| *name == default_api)
        .map(|i| (i + 1).to_string())
        .unwrap_or_else(|| "1".into());
    command_eprintln!("API:");
    for (index, (name, description)) in APIS.iter().enumerate() {
        command_eprintln!("  {}. {name} — {description}", index + 1);
    }
    let api = ask_valid(input, "API (1-4)", Some(&default_api_choice), parse_api).await?;
    let protocol_options = protocols_for_api(&api);
    let default_protocol_choice = existing_protocol
        .and_then(|p| protocol_options.iter().position(|(name, _)| *name == p))
        .map(|i| (i + 1).to_string())
        .unwrap_or_else(|| "1".into());
    command_eprintln!("Protocol:");
    for (index, (name, description)) in protocol_options.iter().enumerate() {
        command_eprintln!("  {}. {name} — {description}", index + 1);
    }
    let protocol_prompt = if protocol_options.len() == 1 {
        "Protocol (1)".to_owned()
    } else {
        format!("Protocol (1-{})", protocol_options.len())
    };
    let protocol = ask_valid(
        input,
        &protocol_prompt,
        Some(&default_protocol_choice),
        |value| parse_protocol_for_api(&api, value),
    )
    .await?;
    let list_protocol = list_protocol_for_api(&api);
    let url = ask_valid(input, "Base URL", None, |url| {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            Err("The URL must start with http:// or https:// (e.g. https://api.deepseek.com).".into())
        } else if url.contains('@') || url.contains('?') || url.contains('#') {
            Err("Leave credentials, query strings and fragments out of the URL; enter the API key in the next question.".into())
        } else {
            Ok(url.to_owned())
        }
    })
    .await?;
    let url = match deepseek_base_url(list_protocol, &url) {
        Some(corrected) => {
            command_eprintln!(
                "  DeepSeek serves the Anthropic protocol at {corrected}; using that URL."
            );
            corrected
        }
        None => url,
    };
    let url = match opencode_base_url(list_protocol, &url) {
        Some(corrected) => {
            command_eprintln!("  OpenCode Go serves this protocol at {corrected}; using that URL.");
            command_eprintln!(
                "  For every OpenCode model and protocol, choose the OpenCode Go preset (/provider add opencode-go)."
            );
            corrected
        }
        None => url,
    };
    let suggested = if url.contains("deepseek.com") {
        Some("DEEPSEEK_API_KEY")
    } else if url.contains("opencode.ai") {
        Some("OPENCODE_API_KEY")
    } else {
        None
    };
    let credential = ask_valid(
        input,
        "API key, or environment variable name (key:<key> forces a literal key)",
        suggested,
        parse_credential,
    )
    .await?;
    let (stored_key, key_env) = match credential {
        Credential::Key(key) => {
            command_eprintln!("  The key will be saved in config.json, readable only by you.");
            (Some(key), None)
        }
        Credential::Env(name) => {
            if std::env::var_os(&name).is_none() {
                command_eprintln!("  Note: {name} is not set in this terminal; set it before selecting this provider.");
            }
            (None, Some(name))
        }
    };
    let key_for_listing = match (&stored_key, &key_env) {
        (Some(key), _) => Some(key.clone()),
        (None, Some(name)) => std::env::var(name).ok(),
        (None, None) => None,
    };
    let models = choose_models(input, list_protocol, &url, key_for_listing.as_deref()).await?;
    let mut provider = previous.unwrap_or_else(|| config::provider_template(&models[0]));
    provider.id = id.clone();
    provider.name = id.clone();
    provider.provider_type = match api.as_str() {
        "openai-responses" | "openai-completions" => "openai".into(),
        "anthropic-messages" => "anthropic".into(),
        "google-generative-ai" => "gemini".into(),
        _ => "openai".into(),
    };
    provider.base_url = url;
    provider.api_key = stored_key.clone();
    provider.enabled = true;
    provider.settings.remove("builtinId");
    provider.settings.remove("apiKeyEnv");
    if let Some(name) = &key_env {
        provider.settings.insert("apiKeyEnv".into(), json!(name));
    }
    provider.models = models
        .iter()
        .map(|id| {
            let mut model = config::provider_template(id).models.remove(0);
            model.id = id.clone();
            model.name = id.clone();
            model.api = Some(protocol.clone());
            model
        })
        .collect();
    if api == "openai-responses" {
        let builtin = if is_opencode_url(&provider.base_url) {
            "opencode-go"
        } else {
            "openai"
        };
        provider.settings.insert("builtinId".into(), json!(builtin));
    } else if api == "google-generative-ai" {
        provider
            .settings
            .insert("builtinId".into(), json!("google"));
    } else if protocol == "mistral-conversations" {
        provider
            .settings
            .insert("builtinId".into(), json!("mistral"));
    }
    manager.update_config(|c| {
        c.providers.retain(|p| p.id != id);
        c.providers.push(provider);
    })?;
    match (&stored_key, &key_env) {
        (Some(_), _) => command_eprintln!(
            "Saved {id} ({} models); the API key is stored in config.json (readable only by you).",
            models.len()
        ),
        (None, Some(name)) if std::env::var_os(name).is_some() => {
            command_eprintln!(
                "Saved {id} ({} models); the API key is read from {name}.",
                models.len()
            );
        }
        (None, Some(name)) => command_eprintln!(
            "Saved {id} ({} models). Set {name} in the launching shell before selecting it.",
            models.len()
        ),
        (None, None) => unreachable!("the wizard always has a credential"),
    }
    let key_available = match (&stored_key, &key_env) {
        (Some(_), _) => true,
        (None, Some(name)) => std::env::var_os(name).is_some(),
        (None, None) => false,
    };
    if key_available {
        command_eprintln!("Checking the connection with {}…", models[0]);
        match verify(paths, &id, &models[0]).await {
            Ok(()) => command_eprintln!("Connected with {}.", models[0]),
            Err(error) => {
                let detail = format!("{error:#}");
                command_eprintln!("The connection test failed: {detail}");
                command_eprintln!("{id} is saved; fix it with /provider edit {id}.");
                // A gateway can serve a model list while refusing one model in
                // this region; that is not something the URL or key can fix.
                if detail.to_ascii_lowercase().contains("region") {
                    command_eprintln!(
                        "{} is not available in this region; pick another model with /provider edit {id}.",
                        models[0]
                    );
                }
            }
        }
    }
    Ok(id)
}

pub fn select(paths: &RuntimePaths, provider: &str, model: &str) -> Result<config::Selection> {
    select_saved(paths, provider, model, None)
}

pub(crate) fn select_saved(
    paths: &RuntimePaths,
    provider: &str,
    model: &str,
    startup: Option<(
        &config::StartupProvider,
        &deepseek_code_core::native_engine::provider_manager::Provider,
    )>,
) -> Result<config::Selection> {
    let mut cli = Cli::parse_from(["dcl"]);
    cli.provider = Some(provider.into());
    cli.model = Some(model.into());
    cli.base_url = None;
    if let Some((startup, bound)) = startup.filter(|(startup, _)| startup.id == provider) {
        startup.apply(&mut cli, bound);
    }
    config::select(&cli, paths, None, None)
}

pub fn status(session: &Session) {
    command_eprintln!(
        "Provider: {}\nModel: {}\nRouting: {}",
        session.binding_state().provider_id,
        session.binding_state().model,
        if session.auto_route {
            "automatic"
        } else {
            "selected provider"
        }
    );
}

/// The transport a saved model uses, as the list query names it.
fn query_protocol(api: &str) -> &'static str {
    match api {
        "openai-responses" | "openai-codex-responses" => "responses",
        "anthropic-messages" => "anthropic",
        "google-generative-ai" => "gemini",
        _ => "openai",
    }
}

/// The transport implied by a saved `provider_type`.
fn provider_protocol(provider_type: &str) -> &'static str {
    match provider_type {
        "anthropic" | "claude" => "anthropic",
        "gemini" => "gemini",
        "responses" => "responses",
        _ => "openai",
    }
}

/// The address and protocol one query can use for this provider's whole list.
/// A provider that routes each model to its own address or protocol cannot be
/// synchronized from a single endpoint.
fn refresh_endpoint(provider: &ProviderConfig) -> Result<(String, &'static str)> {
    ensure!(
        !provider.base_url.trim().is_empty(),
        "Provider {} routes each model to its own address, so its list cannot be synchronized; refreshing it is not supported yet. Its configuration is unchanged.",
        provider.id
    );
    let base_protocol = provider_protocol(&provider.provider_type);
    let mut protocols: std::collections::BTreeSet<&'static str> = provider
        .models
        .iter()
        .filter_map(|model| model.api.as_deref())
        .filter(|api| !api.is_empty())
        .map(query_protocol)
        .collect();
    // A model without its own `api` uses the provider transport, so a mixed
    // list cannot be routed from one endpoint.
    let uses_provider_transport = provider
        .models
        .iter()
        .any(|model| model.api.as_deref().is_none_or(|api| api.is_empty()));
    if protocols.is_empty() || uses_provider_transport {
        protocols.insert(base_protocol);
    }
    ensure!(
        protocols.len() == 1,
        "Provider {} serves its models over several protocols ({}), so one query cannot synchronize its list; refreshing it is not supported yet. Its configuration is unchanged.",
        provider.id,
        protocols.iter().copied().collect::<Vec<_>>().join(", ")
    );
    Ok((
        provider.base_url.trim().to_owned(),
        *protocols.iter().next().unwrap(),
    ))
}

/// The credential the saved provider already uses, in the same order as
/// `config::select`: the configured, built-in or model-family variable, then a
/// key saved in the configuration. An explicitly configured variable is
/// authoritative, so an unset one is an error rather than a silent fallback.
fn provider_api_key(provider: &ProviderConfig) -> Result<String> {
    let configured = provider
        .settings
        .get("apiKeyEnv")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty());
    let builtin = provider
        .settings
        .get("builtinId")
        .and_then(Value::as_str)
        .map(deepseek_code_core::native_engine::provider_runtime::credential_env);
    let first_model = provider
        .models
        .first()
        .map(|model| model.id.as_str())
        .unwrap_or_default();
    let model_default = if first_model.starts_with("deepseek") {
        "DEEPSEEK_API_KEY".to_owned()
    } else {
        crate::legacy_api_config::ApiConfig::get_provider_metadata(first_model)
            .map(|metadata| metadata.auth_env.to_owned())
            .unwrap_or_else(|| "OPENAI_API_KEY".to_owned())
    };
    let name = configured
        .map(str::to_owned)
        .or(builtin)
        .unwrap_or(model_default);
    let env_key = std::env::var(&name)
        .ok()
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty());
    if configured.is_some() {
        return env_key.with_context(|| {
            format!(
                "The API key for {} comes from {name}, which is empty or unset; set it and run the refresh again. Nothing was changed.",
                provider.id
            )
        });
    }
    if let Some(key) = env_key {
        return Ok(key);
    }
    if let Some(key) = provider
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        return Ok(key.to_owned());
    }
    bail!(
        "No API key is saved for {} and {name} is empty or unset; set it and run the refresh again. Nothing was changed.",
        provider.id
    )
}

/// Asks for the model that replaces one the endpoint no longer offers. Esc,
/// an empty answer or `/cancel` cancels the whole refresh.
async fn choose_replacement(
    input: &mut TerminalInput,
    provider: &str,
    available: &[String],
    gone: &str,
) -> Result<String> {
    if !input.is_fixture() && crate::terminal::picker::available() {
        use crate::terminal::picker::{Entry, Picker};
        let entries: Vec<Entry> = available
            .iter()
            .map(|model| Entry {
                title: model.clone(),
                detail: String::new(),
            })
            .collect();
        let subtitle = format!("{provider} no longer offers {gone}; conversation history is kept");
        let picker = Picker {
            heading: "Choose a replacement model",
            subtitle: Some(&subtitle),
            entries: &entries,
            search: entries.len() > 8,
            hint: "Enter to confirm \u{b7} Esc to cancel",
            selected: 0,
        };
        return match picker.run()? {
            Some(index) => Ok(available[index].clone()),
            None => bail!("Refresh cancelled; nothing was changed"),
        };
    }
    command_eprintln!(
        "{provider} no longer offers {gone}. Choose a replacement model; conversation history is kept:"
    );
    for (index, model) in available.iter().enumerate() {
        command_eprintln!("  {:>2}. {model}", index + 1);
    }
    for _ in 0..3 {
        let answer = ask(input, "Model ID or number (blank cancels)").await?;
        if answer.is_empty() {
            bail!("Refresh cancelled; nothing was changed");
        }
        if let Some(model) = answer
            .parse::<usize>()
            .ok()
            .and_then(|number| number.checked_sub(1))
            .and_then(|index| available.get(index))
        {
            return Ok(model.clone());
        }
        if available.contains(&answer) {
            return Ok(answer);
        }
        command_eprintln!(
            "  Enter a number from 1 to {} or a listed model ID.",
            available.len()
        );
    }
    bail!("No replacement model chosen; nothing was changed")
}

/// The default preference must not change while the refresh waits for a
/// replacement; writing it then would discard the other edit.
fn ensure_default_unchanged(
    paths: &RuntimePaths,
    expected: &Option<(String, String)>,
) -> Result<()> {
    ensure!(
        &config::default_model(paths) == expected,
        "The saved default model changed while refreshing; run the refresh again. Nothing was changed"
    );
    Ok(())
}

/// Restores only this refresh's provider entry, after checking that it still
/// holds the list this refresh wrote. A concurrent edit is left alone.
fn restore_provider(
    manager: &mut ConfigManager,
    target: &str,
    written: &ProviderConfig,
    original: &ProviderConfig,
) -> Result<()> {
    manager.reload()?;
    let still_ours = manager.get_provider(target).is_some_and(|current| {
        serde_json::to_value(current).ok() == serde_json::to_value(written).ok()
    });
    if !still_ours {
        return Ok(());
    }
    manager.update_config(|config| {
        if let Some(slot) = config
            .providers
            .iter_mut()
            .find(|provider| provider.id == target)
        {
            *slot = original.clone();
        }
    })
}

/// Saved, enabled provider IDs for `/provider refresh` completion.
pub fn provider_ids(paths: &RuntimePaths) -> Vec<String> {
    paths
        .read_config()
        .map(|config| {
            config
                .providers
                .iter()
                .filter(|provider| provider.enabled)
                .map(|provider| provider.id.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// Replaces one saved provider's model list with the endpoint's, keeping the
/// current model and the saved default when they still exist.
async fn refresh_provider(
    paths: &RuntimePaths,
    session: &mut Session,
    input: &mut TerminalInput,
    id: Option<&str>,
) -> Result<()> {
    // A malformed configuration is never overwritten; the save reloads it too.
    let config = paths.read_config()?;
    let target = id
        .unwrap_or(&session.binding_state().provider_id)
        .to_owned();
    let provider = config
        .providers
        .iter()
        .find(|provider| provider.id == target)
        .cloned()
        .with_context(|| {
            let saved: Vec<&str> = config
                .providers
                .iter()
                .map(|provider| provider.id.as_str())
                .collect();
            if saved.is_empty() {
                "No saved providers; save one with /provider add before refreshing".to_owned()
            } else {
                format!(
                    "Provider {target} is not saved (saved: {}). A provider from command-line options or environment variables has no saved model list; save it with /provider add first.",
                    saved.join(", ")
                )
            }
        })?;
    let (base_url, protocol) = refresh_endpoint(&provider)?;
    let key = provider_api_key(&provider)?;
    command_eprintln!(
        "Querying the model list from {}\u{2026}",
        deepseek_code_core::native_engine::model_listing::display_url(&base_url, &key)
    );
    let listed = tokio::select! {
        result = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            deepseek_code_core::native_engine::model_listing::list_models(protocol, &base_url, &key),
        ) => match result {
            Ok(result) => result,
            Err(_) => bail!("The model list query timed out after 20 seconds; nothing was changed"),
        },
        _ = crate::signals::interrupted() => bail!("Refresh cancelled; nothing was changed"),
    };
    let listed = match listed {
        Ok(listed) => listed,
        Err(error) => bail!(
            "Could not query the model list: {}\nNothing was changed.",
            deepseek_code_core::native_engine::model_listing::redact_secrets(
                &format!("{error:#}"),
                &key,
            )
        ),
    };
    ensure!(
        !listed.is_empty(),
        "The endpoint returned no models; nothing was changed"
    );

    let api = provider
        .models
        .iter()
        .find_map(|model| model.api.clone().filter(|api| !api.is_empty()));
    let (models, sync) = deepseek_code_core::native_engine::model_listing::apply_upstream(
        &provider.models,
        &listed,
        |model_id| {
            let mut model = config::provider_template(model_id).models.remove(0);
            model.id = model_id.to_owned();
            model.name = model_id.to_owned();
            model.api = api.clone();
            model
        },
    );

    let enabled: std::collections::HashSet<&str> = models
        .iter()
        .filter(|model| model.enabled)
        .map(|model| model.id.as_str())
        .collect();
    let previous_model = session.binding_state().model.clone();
    let current_invalid =
        target == session.binding_state().provider_id && !enabled.contains(previous_model.as_str());
    let saved_default = config::default_model(paths);
    // Valid means the endpoint still offers the model and it is enabled
    // locally; comparing against the removed set alone would miss a default
    // that was already invalid before this refresh.
    let default_invalid = saved_default
        .as_ref()
        .is_some_and(|(provider, model)| provider == &target && !enabled.contains(model.as_str()));
    let mut gone: Vec<String> = Vec::new();
    if current_invalid {
        gone.push(previous_model.clone());
    }
    if default_invalid {
        if let Some((_, model)) = &saved_default {
            if !gone.contains(model) {
                gone.push(model.clone());
            }
        }
    }
    let available: Vec<String> = models
        .iter()
        .filter(|model| model.enabled)
        .map(|model| model.id.clone())
        .collect();
    let replacement = if gone.is_empty() {
        None
    } else {
        ensure!(
            !available.is_empty(),
            "{} no longer offers {} and no enabled model remains to replace it; nothing was changed.",
            provider.id,
            gone.join(" and ")
        );
        Some(choose_replacement(input, &provider.id, &available, &gone.join(" and ")).await?)
    };
    // The default is written when it no longer resolves, or when switching to a
    // replacement needs a default that was never saved.
    let default_to_write = if default_invalid || (current_invalid && saved_default.is_none()) {
        Some(
            replacement
                .clone()
                .expect("an invalidated default model needs a replacement"),
        )
    } else {
        None
    };

    // Read both files again right before writing so a concurrent edit is never
    // overwritten; the selection above waits for the user, so this is late.
    ensure!(
        paths.layout().config_file("config.json").exists(),
        "The configuration file was removed while refreshing; nothing was changed"
    );
    let mut manager = ConfigManager::new(paths.data_dir.clone());
    manager.reload()?;
    let latest = manager.get_provider(&target).cloned().context(
        "The provider was removed while its models were being refreshed; nothing was changed",
    )?;
    ensure!(
        serde_json::to_value(&latest)? == serde_json::to_value(&provider)?,
        "Provider {target} changed while its models were being refreshed; run the refresh again. Other configuration changes were preserved."
    );
    ensure_default_unchanged(paths, &saved_default)?;

    let mut updated = provider.clone();
    updated.models = models;
    let written = updated.clone();
    manager.update_config(|config| {
        if let Some(slot) = config
            .providers
            .iter_mut()
            .find(|provider| provider.id == target)
        {
            *slot = written;
        }
    })?;

    if current_invalid {
        let replacement = replacement
            .as_deref()
            .expect("a removed current model needs a replacement");
        let selection = match select(paths, &target, replacement) {
            Ok(selection) => selection,
            Err(error) => {
                restore_provider(&mut manager, &target, &updated, &provider)?;
                return Err(error.context(
                    "The replacement model could not be selected; the previous model list was restored",
                ));
            }
        };
        if let Err(error) = session.switch(paths, selection).await {
            restore_provider(&mut manager, &target, &updated, &provider)?;
            return Err(error.context(
                "The replacement model could not be selected; the previous model list was restored",
            ));
        }
        command_eprintln!("Switched to {replacement}; conversation history preserved.");
    }

    if let Some(default_model) = default_to_write.as_deref() {
        if let Err(error) = config::save_default_model(paths, &target, default_model) {
            // Restore the list the selection reads from first, then the session.
            restore_provider(&mut manager, &target, &updated, &provider)?;
            if current_invalid {
                let selection = select(paths, &target, &previous_model)?;
                session.switch(paths, selection).await?;
            }
            return Err(error.context(
                "The default model could not be saved; the previous model list and selection were restored",
            ));
        }
    }

    command_eprintln!(
        "Refreshed {target}: {} added, {} removed, {} unchanged.",
        sync.added.len(),
        sync.removed.len(),
        sync.kept.len()
    );
    command_eprintln!(
        "Added: {}",
        if sync.added.is_empty() {
            "none".to_owned()
        } else {
            sync.added.join(", ")
        }
    );
    command_eprintln!(
        "Removed: {}",
        if sync.removed.is_empty() {
            "none".to_owned()
        } else {
            sync.removed.join(", ")
        }
    );
    command_eprintln!(
        "Unchanged: {}",
        if sync.kept.is_empty() {
            "none".to_owned()
        } else {
            sync.kept.join(", ")
        }
    );
    Ok(())
}

/// A provider offered by the first-run setup.
struct Preset {
    id: &'static str,
    name: &'static str,
    /// Entry of the embedded catalog shared with Desktop; None for DeepSeek,
    /// which uses its OpenAI-compatible endpoint directly.
    builtin: Option<&'static str>,
    /// Models offered by the preset. For a preset that expands to the whole
    /// catalog (see `preset_uses_entire_catalog`), this only seeds the template
    /// and the first entry becomes the default; the saved provider still keeps
    /// every model of the catalog entry.
    models: &'static [&'static str],
    key_url: &'static str,
}

const OPENCODE_RESPONSES_BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";

const PRESETS: &[Preset] = &[
    // Default OpenCode preset: uses OpenAI Responses protocol out of the box.
    Preset {
        id: "opencode",
        name: "OpenCode (recommended)",
        builtin: Some("opencode-go"),
        models: &[
            "deepseek-v4.1-flash",
            "deepseek-v4-pro",
            "glm-5.3",
            "kimi-k3",
        ],
        key_url: "https://opencode.ai/auth",
    },
    Preset {
        id: "deepseek",
        name: "DeepSeek",
        builtin: None,
        models: &["deepseek-flash", "deepseek-v4-pro"],
        key_url: "https://platform.deepseek.com/api_keys",
    },
    Preset {
        id: "anthropic",
        name: "Anthropic Claude",
        builtin: Some("anthropic"),
        models: &["claude-sonnet-4-5", "claude-opus-4-6", "claude-haiku-4-5"],
        key_url: "https://console.anthropic.com/settings/keys",
    },
    Preset {
        id: "openai",
        name: "OpenAI",
        builtin: Some("openai"),
        models: &["gpt-5.1", "gpt-5-mini", "gpt-4.1"],
        key_url: "https://platform.openai.com/api-keys",
    },
    Preset {
        id: "moark",
        name: "MoArk",
        builtin: Some("moark"),
        models: &["GLM-5.3"],
        key_url: "https://moark.com/",
    },
    Preset {
        id: "moonshotai-cn",
        name: "Moonshot Kimi (China)",
        builtin: Some("moonshotai-cn"),
        models: &["kimi-k2.7-code", "kimi-k2-thinking"],
        key_url: "https://platform.moonshot.cn/console/api-keys",
    },
    Preset {
        id: "zai-coding-cn",
        name: "Zhipu GLM Coding Plan (China)",
        builtin: Some("zai-coding-cn"),
        models: &["glm-5.1", "glm-4.7"],
        key_url: "https://open.bigmodel.cn/usercenter/apikeys",
    },
    Preset {
        id: "minimax-cn",
        name: "MiniMax (China)",
        builtin: Some("minimax-cn"),
        models: &["MiniMax-M3", "MiniMax-M2.7"],
        key_url: "https://platform.minimaxi.com/user-center/basic-information/interface-key",
    },
    Preset {
        id: "qwen-token-plan-cn",
        name: "Alibaba Qwen Token Plan (China)",
        builtin: Some("qwen-token-plan-cn"),
        models: &["qwen3.6-flash", "deepseek-v4-flash", "glm-5.1"],
        key_url: "https://bailian.console.aliyun.com/",
    },
    // Saves every catalog model over four protocols, not just these four; the
    // first entry seeds the template and becomes the default model.
    Preset {
        id: "opencode-go",
        name: "OpenCode Go",
        builtin: Some("opencode-go"),
        models: &[
            "deepseek-v4.1-flash",
            "deepseek-v4-pro",
            "glm-5.3",
            "kimi-k3",
        ],
        key_url: "https://opencode.ai/auth",
    },
    Preset {
        id: "openrouter",
        name: "OpenRouter",
        builtin: Some("openrouter"),
        models: &["anthropic/claude-sonnet-4.5", "anthropic/claude-opus-4.6"],
        key_url: "https://openrouter.ai/keys",
    },
];

fn preset_by_id(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|preset| preset.id == id)
}

/// OpenCode and OpenCode Go advertise dozens of models, so their presets keep
/// the whole catalog instead of a hand-picked subset.
fn preset_uses_entire_catalog(preset: &Preset) -> bool {
    matches!(preset.id, "opencode" | "opencode-go")
}

/// The default OpenCode preset routes models over OpenAI Responses.
fn preset_uses_responses(preset: &Preset) -> bool {
    preset.id == "opencode"
}

fn preset_key_env(preset: &Preset) -> String {
    match preset.builtin {
        Some(id) => deepseek_code_core::native_engine::provider_runtime::credential_env(id),
        None => "DEEPSEEK_API_KEY".into(),
    }
}

/// The saved provider for a preset, with models taken from the catalog.
fn preset_provider(
    preset: &Preset,
    api_key: Option<String>,
) -> Result<deepseek_code_core::config::ProviderConfig> {
    let mut provider = config::provider_template(preset.models[0]);
    provider.id = preset.id.into();
    provider.name = preset.name.trim_end_matches(" (recommended)").into();
    // A pasted key is stored; otherwise the key is read from the environment.
    if api_key.is_none() {
        provider
            .settings
            .insert("apiKeyEnv".into(), json!(preset_key_env(preset)));
    }
    provider.api_key = api_key;
    provider.enabled = true;
    provider.is_default = true;
    match preset.builtin {
        None => {
            provider.provider_type = "openai".into();
            provider.base_url = "https://api.deepseek.com".into();
            provider.models = preset
                .models
                .iter()
                .map(|id| {
                    let mut model = config::provider_template(id).models.remove(0);
                    model.id = (*id).into();
                    model.name = (*id).into();
                    model
                })
                .collect();
        }
        Some(builtin) => {
            let entry = deepseek_code_core::native_engine::provider_runtime::catalog_entry(builtin)
                .with_context(|| format!("The built-in catalog has no {builtin} entry"))?;
            provider.provider_type = "openai".into();
            provider.base_url = if preset_uses_responses(preset) {
                OPENCODE_RESPONSES_BASE_URL.into()
            } else {
                entry["baseUrl"].as_str().unwrap_or_default().into()
            };
            provider.settings.insert("builtinId".into(), json!(builtin));
            let catalog = entry["models"].as_array().cloned().unwrap_or_default();
            let wanted: Vec<&str> = if preset_uses_entire_catalog(preset) {
                catalog
                    .iter()
                    .filter_map(|model| model["id"].as_str())
                    .collect()
            } else {
                preset.models.to_vec()
            };
            // A catalog refresh that drops a model must fail loudly here rather
            // than silently saving a shorter list.
            let missing: Vec<_> = wanted
                .iter()
                .filter(|id| !catalog.iter().any(|model| model["id"] == **id))
                .collect();
            ensure!(
                missing.is_empty(),
                "Preset {} references models missing from the built-in catalog: {missing:?}",
                preset.id
            );
            provider.models = wanted
                .iter()
                .filter_map(|id| catalog.iter().find(|model| model["id"] == *id))
                .map(|model| {
                    let id = model["id"].as_str().unwrap_or_default();
                    let mut config = config::provider_template(id).models.remove(0);
                    config.id = id.into();
                    config.name = model["name"].as_str().unwrap_or(id).into();
                    config.api = if preset_uses_responses(preset) {
                        Some("openai-responses".into())
                    } else {
                        model["api"].as_str().map(String::from)
                    };
                    config.context_window =
                        model["contextWindow"].as_u64().map(|value| value as u32);
                    config.max_tokens = model["maxTokens"]
                        .as_u64()
                        .map(|value| (value as u32).min(32_000));
                    config.supports_vision = model["inputTypes"]
                        .as_array()
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(Value::as_str)
                                .any(|item| item.eq_ignore_ascii_case("image"))
                        });
                    config
                })
                .collect();
            ensure!(
                !provider.models.is_empty(),
                "No preset model is in the built-in catalog"
            );
        }
    }
    Ok(provider)
}

/// Sends a tiny request with the saved provider so a bad key shows up now.
pub(crate) async fn verify(paths: &RuntimePaths, provider: &str, model: &str) -> Result<()> {
    let selection = select(paths, provider, model)?;
    let manager = deepseek_code_core::native_engine::provider_manager::ProviderManager::in_memory(
        selection.providers,
        paths.layout().config_file("providers.json"),
    );
    let resolved = manager
        .resolve_selected(&selection.provider_id, &selection.model)
        .context("The saved provider could not be resolved")?;
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        deepseek_code_core::native_engine::generation::generate(
            resolved,
            "Reply OK.",
            "This is a connection test. Reply only OK.",
        ),
    )
    .await
    .context("The connection test timed out")??;
    Ok(())
}

async fn configure_preset(
    paths: &RuntimePaths,
    input: &mut TerminalInput,
    preset: &Preset,
) -> Result<Option<config::Selection>> {
    let key_env = preset_key_env(preset);
    // Keep the chosen model across a retry with another key.
    let mut chosen: Option<String> = None;
    loop {
        let api_key = if std::env::var_os(&key_env).is_some_and(|value| !value.is_empty()) {
            command_eprintln!("Using the API key from {key_env}.");
            None
        } else {
            if preset.id == "opencode" {
                command_eprintln!(
                    "Create an OpenAI API key for OpenCode at {} (defaults to OpenAI Responses protocol)",
                    preset.key_url
                );
            } else {
                command_eprintln!("Get an API key at {}", preset.key_url);
            }
            let prompt =
                format!("Paste the API key (hidden), or press Enter to set {key_env} yourself: ");
            let key = input
                .read_secret(&prompt)
                .await?
                .context("Input closed")?
                .trim()
                .to_owned();
            if key.is_empty() {
                command_eprintln!("Set it in your shell, then start dcl again:");
                command_eprintln!("  bash/zsh:   export {key_env}=<your key>");
                command_eprintln!(
                    "  PowerShell: setx {key_env} \"<your key>\"   (then open a new terminal)"
                );
                return Ok(None);
            }
            anyhow::ensure!(
                !key.contains(char::is_whitespace),
                "An API key has no spaces; paste it again"
            );
            Some(key)
        };
        let provider = preset_provider(preset, api_key.clone())?;
        // List the available models after the key, then test the chosen one.
        let model = match &chosen {
            Some(model) => model.clone(),
            None => {
                let model = choose_default_model(input, &provider).await?;
                chosen = Some(model.clone());
                model
            }
        };
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager.update_config(|c| {
            c.providers.retain(|p| p.id != provider.id);
            for other in &mut c.providers {
                other.is_default = false;
            }
            c.default_provider_id = Some(provider.id.clone());
            c.providers.push(provider);
        })?;
        command_eprintln!("Checking the connection with {model}…");
        match verify(paths, preset.id, &model).await {
            Ok(()) => {
                command_eprintln!(
                    "Connected. {} is saved as the default provider{}.",
                    preset.name.trim_end_matches(" (recommended)"),
                    if api_key.is_some() {
                        " (key stored in config.json, readable only by you)"
                    } else {
                        ""
                    }
                );
                crate::config::save_default_model(paths, preset.id, &model)?;
                return Ok(Some(select(paths, preset.id, &model)?));
            }
            Err(error) => {
                command_eprintln!("The connection test failed: {error:#}");
                if api_key.is_none() {
                    command_eprintln!(
                        "Check the value of {key_env}, or unset it to paste a key here."
                    );
                    return Ok(None);
                }
                let again = ask(input, "Paste a different key? [Y/n]").await?;
                if again.eq_ignore_ascii_case("n") {
                    return Ok(Some(select(paths, preset.id, &model)?));
                }
            }
        }
    }
}

/// After the key works: which of the provider's models runs by default.
async fn choose_default_model(
    input: &mut TerminalInput,
    provider: &deepseek_code_core::config::ProviderConfig,
) -> Result<String> {
    let models: Vec<_> = provider
        .models
        .iter()
        .filter(|model| model.enabled)
        .collect();
    ensure!(
        !models.is_empty(),
        "This provider has no models to choose from"
    );
    if models.len() < 2 {
        return Ok(models[0].id.clone());
    }
    if crate::terminal::picker::available() {
        use crate::terminal::picker::{Entry, Picker};
        let entries: Vec<Entry> = models
            .iter()
            .map(|model| Entry {
                title: model.id.clone(),
                detail: if model.name == model.id {
                    String::new()
                } else {
                    model.name.clone()
                },
            })
            .collect();
        let picker = Picker {
            heading: "Choose the model to use",
            subtitle: Some("Change it later with /model"),
            entries: &entries,
            // A gateway can list dozens of models, so let typing narrow them.
            search: entries.len() > 8,
            hint: "Enter to confirm \u{b7} Esc for the first",
            selected: 0,
        };
        return Ok(models[picker.run()?.unwrap_or(0)].id.clone());
    }
    command_eprintln!("\nChoose the model to use:");
    for (index, model) in models.iter().enumerate() {
        command_eprintln!(
            "  {:>2}. {}{}",
            index + 1,
            model.id,
            model
                .api
                .as_deref()
                .map(|api| format!(" ({api})"))
                .unwrap_or_default()
        );
    }
    let choice = ask(input, "Number [1]").await?;
    let index = choice
        .parse::<usize>()
        .ok()
        .filter(|number| (1..=models.len()).contains(number))
        .unwrap_or(1);
    Ok(models[index - 1].id.clone())
}

/// First-run setup: pick a built-in provider (OpenCode by default), a saved
/// one, or a custom endpoint; the key is checked before the session starts.
pub async fn setup(paths: &RuntimePaths, input: &mut TerminalInput) -> Result<config::Selection> {
    let saved: Vec<_> = paths
        .read_config()?
        .providers
        .into_iter()
        .filter(|p| p.enabled)
        .collect();
    if saved.is_empty() {
        command_eprintln!("Welcome to DeepSeek Code! Connect a model provider to get started.");
    }
    loop {
        command_eprintln!("\nChoose a provider:");
        for (index, preset) in PRESETS.iter().enumerate() {
            command_eprintln!("  {:>2}. {}", index + 1, preset.name);
        }
        let custom = PRESETS.len() + 1;
        command_eprintln!("  {custom:>2}. Another OpenAI- or Anthropic-compatible endpoint");
        for provider in &saved {
            let models: Vec<_> = provider
                .models
                .iter()
                .filter(|m| m.enabled)
                .map(|m| m.id.as_str())
                .collect();
            command_eprintln!("      saved: {} ({})", provider.id, models.join(", "));
        }
        let choice = ask(input, "Number or saved provider ID [1]").await?;
        let choice = if choice.is_empty() {
            "1".to_owned()
        } else {
            choice
        };
        let result: Result<Option<config::Selection>> = async {
            match choice.parse::<usize>() {
                Ok(number) if (1..=PRESETS.len()).contains(&number) => {
                    configure_preset(paths, input, &PRESETS[number - 1]).await
                }
                Ok(number) if number == custom => {
                    let id = wizard(paths, input, None).await?;
                    let config = paths.read_config()?;
                    let model = config
                        .providers
                        .iter()
                        .find(|provider| provider.id == id)
                        .and_then(|provider| provider.models.first())
                        .map(|model| model.id.clone())
                        .context("The saved provider has no models")?;
                    Ok(Some(select(paths, &id, &model)?))
                }
                Ok(_) => anyhow::bail!("Choose a number from the list"),
                Err(_) => {
                    let provider = saved
                        .iter()
                        .find(|provider| provider.id == choice)
                        .context("No saved provider has that ID")?;
                    let model = provider
                        .models
                        .iter()
                        .find(|m| m.enabled)
                        .map(|m| m.id.clone())
                        .context("That provider has no enabled models")?;
                    Ok(Some(select(paths, &choice, &model)?))
                }
            }
        }
        .await;
        match result {
            Ok(Some(selection)) => return Ok(selection),
            Ok(None) => {}
            Err(error) => command_eprintln!("Error: {error:#}"),
        }
    }
}

/// One-line search state; the API key is never printed.
pub(crate) fn search_summary(search: &DeepSeekSearchConfig) -> String {
    format!(
        "Web search: provider {} | base URL {} | model {} | API key {}",
        search_provider_label(search.effective_provider()),
        search.base_url.trim(),
        search.model.trim(),
        if search.api_key.trim().is_empty() {
            "[not set]"
        } else {
            "[set]"
        }
    )
}

/// The short value shown for the search row in settings menus.
pub(crate) fn search_status(search: &DeepSeekSearchConfig) -> String {
    if search.api_key.trim().is_empty() {
        "not configured".into()
    } else {
        format!(
            "configured ({}: {})",
            search.effective_provider(),
            search.model.trim()
        )
    }
}

/// The search providers offered by the wizard, in prompt order.
const SEARCH_PRESETS: &[(&str, &str, &str)] = &[
    (
        "deepseek",
        "DeepSeek",
        "https://api.deepseek.com/anthropic/v1",
    ),
    ("openai", "OpenAI", "https://api.openai.com/v1"),
    ("anthropic", "Anthropic", "https://api.anthropic.com"),
];

fn search_provider_label(provider: &str) -> &'static str {
    match provider {
        "openai" => "OpenAI",
        "anthropic" => "Anthropic",
        _ => "DeepSeek",
    }
}

fn search_provider_models(provider: &str) -> &'static [&'static str] {
    match provider {
        "openai" => &["gpt-5-mini", "gpt-5.1", "gpt-4.1"],
        "anthropic" => &["claude-haiku-4-5", "claude-sonnet-4-5", "claude-opus-4-6"],
        _ => &["deepseek-flash", "deepseek-v4-pro"],
    }
}

/// The host part of an HTTP(S) URL, without a port or userinfo.
fn search_url_host(url: &str) -> Option<String> {
    let rest = url.trim().split_once("://")?.1;
    let authority = rest.split('/').next()?;
    let host = authority.rsplit('@').next()?.split(':').next()?;
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// A provider implied by a well-known host; a custom host keeps the current
/// effective provider.
fn search_provider_from_url(url: &str) -> Option<&'static str> {
    match search_url_host(url)?.as_str() {
        "api.deepseek.com" => Some("deepseek"),
        "api.openai.com" => Some("openai"),
        "api.anthropic.com" => Some("anthropic"),
        _ => None,
    }
}

fn parse_search_protocol(value: &str) -> std::result::Result<String, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "deepseek" => Ok("deepseek".into()),
        "2" | "openai" => Ok("openai".into()),
        "3" | "anthropic" | "claude" => Ok("anthropic".into()),
        _ => Err("Enter 1, 2 or 3 (deepseek, openai or anthropic).".into()),
    }
}

/// The saved WebFetch proxy, or `none`.
pub(crate) fn fetch_proxy_status(web_fetch: &WebFetchConfig) -> String {
    web_fetch.normalized_proxy().unwrap_or("none").to_owned()
}

fn search_base_url(value: &str) -> std::result::Result<String, String> {
    let mut candidate = DeepSeekSearchConfig::default();
    candidate.base_url = value.into();
    candidate
        .validate()
        .map(|()| value.to_owned())
        .map_err(|error| error.to_string())
}

fn search_model(value: &str) -> std::result::Result<String, String> {
    let mut candidate = DeepSeekSearchConfig::default();
    candidate.model = value.into();
    candidate
        .validate()
        .map(|()| value.to_owned())
        .map_err(|error| error.to_string())
}

/// A pasted API key stays on one line and within a reasonable size, so a
/// whitespace or control character means the paste went wrong.
fn validate_search_api_key(value: &str) -> std::result::Result<(), String> {
    if value
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err("An API key has no spaces or control characters; paste it again".into());
    }
    if value.chars().count() > 8_192 {
        return Err("An API key is at most 8192 characters; paste it again".into());
    }
    Ok(())
}

/// `/search-config` and `/config search`: a summary plus an optional wizard or
/// one quick field. Values apply to the next search without restarting.
pub(crate) async fn search_config(
    argument: &str,
    paths: &RuntimePaths,
    input: &mut TerminalInput,
) -> Result<()> {
    let mut manager = ConfigManager::new(paths.data_dir.clone());
    let mut search = manager.get_config().deepseek_search.clone();
    let argument = argument.trim();
    if !argument.is_empty() {
        let (field, value) = argument
            .split_once(char::is_whitespace)
            .unwrap_or((argument, ""));
        let value = value.trim();
        match field {
            "api_key" => {
                ensure!(!value.is_empty(), "Usage: /config search api_key KEY");
                if let Err(reason) = validate_search_api_key(value) {
                    bail!("{reason}");
                }
                search.api_key = value.into();
            }
            "base_url" => {
                ensure!(!value.is_empty(), "Usage: /config search base_url URL");
                search.base_url = value.into();
            }
            "model" => {
                ensure!(!value.is_empty(), "Usage: /config search model MODEL");
                search.model = value.into();
            }
            "provider" => {
                ensure!(
                    !value.is_empty(),
                    "Usage: /config search provider deepseek|openai|anthropic"
                );
                search.provider = Some(value.to_ascii_lowercase());
            }
            "clear" => {
                ensure!(value.is_empty(), "Usage: /config search clear");
                search.api_key.clear();
            }
            _ => bail!(
                "Usage: /config search [provider deepseek|openai|anthropic|api_key KEY|base_url URL|model MODEL|clear]"
            ),
        }
        search.validate()?;
        let summary = search_summary(&search);
        manager.update_config(|c| c.deepseek_search = search)?;
        command_eprintln!("Updated {summary}");
        return Ok(());
    }
    command_eprintln!("{}", search_summary(&search));
    command_eprintln!("/cancel cancels; blank keeps the current value at each step.");
    let original_provider = search.effective_provider().to_owned();
    let original_model = search.model.clone();

    // Step 1: the provider preset, a custom endpoint, or a pasted base URL.
    command_eprintln!("Provider:");
    for (index, (_, label, url)) in SEARCH_PRESETS.iter().enumerate() {
        command_eprintln!("  {}. {label} — {url}", index + 1);
    }
    command_eprintln!("  4. Custom URL — enter a custom HTTP(S) base URL");
    let mut accepted = false;
    for _ in 0..3 {
        let answer = ask(
            input,
            "Search provider (1-4, a provider name, or a base URL; blank keeps current)",
        )
        .await?;
        let choice = answer.to_ascii_lowercase();
        match choice.as_str() {
            "" => {
                accepted = true;
                break;
            }
            "1" | "deepseek" => {
                search.provider = Some("deepseek".into());
                search.base_url = SEARCH_PRESETS[0].2.into();
                accepted = true;
                break;
            }
            "2" | "openai" => {
                search.provider = Some("openai".into());
                search.base_url = SEARCH_PRESETS[1].2.into();
                accepted = true;
                break;
            }
            "3" | "anthropic" | "claude" => {
                search.provider = Some("anthropic".into());
                search.base_url = SEARCH_PRESETS[2].2.into();
                accepted = true;
                break;
            }
            "4" | "custom" => {
                let base_url = ask_valid(
                    input,
                    "Search API base URL",
                    Some(&search.base_url),
                    search_base_url,
                )
                .await?;
                let protocol = ask_valid(
                    input,
                    "Search protocol (1. deepseek, 2. openai, 3. anthropic)",
                    Some(search.effective_provider()),
                    parse_search_protocol,
                )
                .await?;
                search.base_url = base_url;
                search.provider = Some(protocol);
                accepted = true;
                break;
            }
            _ if choice.starts_with("http://") || choice.starts_with("https://") => {
                match search_base_url(&answer) {
                    Ok(base_url) => {
                        let current = search.effective_provider().to_owned();
                        search.provider = Some(
                            search_provider_from_url(&base_url)
                                .map(str::to_owned)
                                .unwrap_or(current),
                        );
                        search.base_url = base_url;
                        accepted = true;
                        break;
                    }
                    Err(reason) => command_eprintln!("  {reason}"),
                }
            }
            _ => command_eprintln!(
                "  Enter 1-4, deepseek/openai/anthropic, custom, or an http(s) base URL."
            ),
        }
    }
    ensure!(
        accepted,
        "Search provider setup cancelled after three invalid answers; nothing was saved"
    );

    // Step 2: the API key, kept hidden.
    let mut accepted = false;
    for _ in 0..3 {
        let key = ask_secret(
            input,
            &format!(
                "{} Search API key (hidden; blank keeps current, 'clear' removes)",
                search_provider_label(search.effective_provider())
            ),
        )
        .await?;
        if key.is_empty() {
            accepted = true;
            break;
        }
        if key.eq_ignore_ascii_case("clear") {
            search.api_key.clear();
            accepted = true;
            break;
        }
        match validate_search_api_key(&key) {
            Ok(()) => {
                search.api_key = key;
                accepted = true;
                break;
            }
            Err(reason) => command_eprintln!("  {reason}"),
        }
    }
    ensure!(
        accepted,
        "Search API key setup cancelled after three invalid answers; nothing was saved"
    );

    // Step 3: a preset model for the chosen provider, or a typed model ID.
    let provider_changed = search.effective_provider() != original_provider;
    let provider = search.effective_provider();
    let presets = search_provider_models(provider);
    let default_model = if provider_changed {
        presets[0].to_owned()
    } else {
        original_model
    };
    command_eprintln!("{} search models:", search_provider_label(provider));
    for (index, model) in presets.iter().enumerate() {
        command_eprintln!("  {}. {model}", index + 1);
    }
    let mut accepted = false;
    for _ in 0..3 {
        let answer = ask(input, &format!("Model ID or number [{default_model}]")).await?;
        let candidate = if answer.is_empty() {
            default_model.clone()
        } else if let Ok(number) = answer.parse::<usize>() {
            match number.checked_sub(1).and_then(|index| presets.get(index)) {
                Some(model) => (*model).to_owned(),
                None => {
                    command_eprintln!(
                        "  Enter a number from 1 to {} or a model ID.",
                        presets.len()
                    );
                    continue;
                }
            }
        } else {
            answer
        };
        match search_model(&candidate) {
            Ok(model) => {
                search.model = model;
                accepted = true;
                break;
            }
            Err(reason) => command_eprintln!("  {reason}"),
        }
    }
    ensure!(
        accepted,
        "Search model setup cancelled after three invalid answers; nothing was saved"
    );
    search.validate()?;
    let summary = search_summary(&search);
    manager.update_config(|c| c.deepseek_search = search)?;
    command_eprintln!("Saved {summary}");
    Ok(())
}

pub(crate) async fn configure_assistant_name(
    paths: &RuntimePaths,
    input: &mut TerminalInput,
    argument: Option<&str>,
) -> Result<()> {
    let value = match argument {
        Some(value) => value.to_owned(),
        None => {
            let current = assistant_name::load(&paths.data_dir)?;
            let prompt = format!("Assistant name [{current}] (blank keeps current, clear restores default)");
            ask(input, &prompt).await?
        }
    };
    if !value.is_empty() {
        let name = if value.eq_ignore_ascii_case("clear") { "" } else { &value };
        assistant_name::set(&paths.data_dir, name)?;
    }
    command_eprintln!("Assistant name: {}", assistant_name::load(&paths.data_dir)?);
    Ok(())
}

/// `/config fetch-proxy`: set or clear the WebFetch proxy, or ask for it.
pub(crate) fn set_language(paths: &RuntimePaths, value: &str) -> Result<String> {
    let normalized = deepseek_code_core::config::ui_language::normalize_setting(value)?;
    let mut manager = ConfigManager::new(paths.data_dir.clone());
    manager.update_config(|c| c.language = normalized.clone())?;
    deepseek_code_core::config::ui_language::set_language(normalized.as_deref());
    Ok(deepseek_code_core::config::ui_language::display_value(
        normalized.as_deref(),
    ))
}

pub(crate) fn shell_status(data_dir: &std::path::Path) -> String {
    let Ok(settings) = deepseek_code_core::services::shell_settings::load(data_dir) else {
        return "invalid".into();
    };
    match settings.tool_default.as_str() {
        "brush" => "brush (built-in)".into(),
        "wsl" => match settings.wsl.distribution.as_deref() {
            Some(distro) => format!("wsl ({distro})"),
            None => "wsl (no distribution)".into(),
        },
        "bash" => match settings.resolve(None, false) {
            Ok(resolved) if resolved.program.to_ascii_lowercase().contains("git") => {
                "git-bash".into()
            }
            Ok(_) => "bash".into(),
            Err(_) => "git-bash (not found)".into(),
        },
        other => other.to_owned(),
    }
}

pub(crate) async fn configure_shell(
    argument: &str,
    paths: &RuntimePaths,
    input: &mut TerminalInput,
) -> Result<()> {
    use deepseek_code_core::services::shell_settings;
    let argument = argument.trim();
    if !argument.is_empty() {
        let mut parts = argument.split_whitespace();
        let first = parts.next().unwrap_or_default();
        if first == "show" {
            let info = shell_settings::inspect(&paths.data_dir)?;
            command_eprintln!("{}", serde_json::to_string_pretty(&info)?);
            return Ok(());
        }
        if first == "set" {
            let field = parts
                .next()
                .ok_or_else(|| anyhow::anyhow!("Usage: /config shell set <field> <value>"))?;
            let rest = argument
                .split_once(field)
                .map(|(_, tail)| tail.trim())
                .unwrap_or_default();
            if cfg!(windows) && matches!(field, "toolDefault" | "terminalDefault") && rest == "bash" {
                bail!("On Windows, use 'git-bash' or 'brush' instead of generic 'bash'");
            }
            shell_settings::set(&paths.data_dir, field, rest)?;
            command_eprintln!(
                "Shell updated ({field}): {}; applies to the next command",
                shell_status(&paths.data_dir)
            );
            return Ok(());
        }
        if cfg!(windows) && first == "bash" {
            bail!("On Windows, use 'git-bash' or 'brush' instead of generic 'bash'");
        }
        shell_settings::set(&paths.data_dir, "toolDefault", first)?;
        command_eprintln!(
            "Shell: {}; applies to the next command",
            shell_status(&paths.data_dir)
        );
        return Ok(());
    }

    let current = shell_settings::load(&paths.data_dir)?;
    let candidates: &[(&str, &str)] = if cfg!(windows) {
        &[
            ("brush", "built-in Rust POSIX/Bash shell (brush-core)"),
            ("git-bash", "Git for Windows Bash"),
            ("pwsh", "PowerShell 7"),
            ("powershell", "Windows PowerShell 5.1"),
            ("cmd", "Windows Command Prompt (cmd.exe)"),
            ("wsl", "Windows Subsystem for Linux distribution"),
        ]
    } else {
        &[
            ("brush", "built-in Rust POSIX/Bash shell (brush-core)"),
            ("bash", "System Bash"),
            ("zsh", "Zsh"),
            ("fish", "Fish"),
            ("sh", "POSIX sh"),
        ]
    };
    let current_key = if cfg!(windows) && current.tool_default == "bash" {
        "git-bash"
    } else {
        current.tool_default.as_str()
    };
    let answer = if !input.is_fixture() && crate::terminal::picker::available() {
        use crate::terminal::picker::{Entry, Picker};
        let entries: Vec<Entry> = candidates
            .iter()
            .map(|(name, desc)| Entry {
                title: (*name).to_owned(),
                detail: (*desc).to_owned(),
            })
            .collect();
        let selected = candidates
            .iter()
            .position(|(name, _)| *name == current_key)
            .unwrap_or(0);
        let subtitle = format!("Current: {}", shell_status(&paths.data_dir));
        let picker = Picker {
            heading: "Select default tool shell",
            subtitle: Some(&subtitle),
            entries: &entries,
            search: false,
            hint: "↑/↓ to move · Enter to select · Esc to cancel",
            selected,
        };
        match picker.run()? {
            Some(index) => candidates[index].0.to_owned(),
            None => {
                command_eprintln!("Shell unchanged: {}", shell_status(&paths.data_dir));
                return Ok(());
            }
        }
    } else {
        let names: Vec<&str> = candidates.iter().map(|(name, _)| *name).collect();
        command_eprintln!(
            "Shell: {} (toolDefault={}, terminalDefault={})",
            shell_status(&paths.data_dir),
            current.tool_default,
            current.terminal_default
        );
        command_eprintln!("Available shells: {}", names.join(" | "));
        ask(
            input,
            if cfg!(windows) {
                "Default tool shell (blank keeps current, or enter e.g. brush / git-bash / wsl)"
            } else {
                "Default tool shell (blank keeps current, or enter e.g. brush / bash)"
            },
        )
        .await?
    };
    let answer = answer.trim();
    if answer.is_empty() {
        command_eprintln!("Shell unchanged: {}", shell_status(&paths.data_dir));
        return Ok(());
    }
    if cfg!(windows) && answer == "bash" {
        bail!("On Windows, use 'git-bash' or 'brush' instead of generic 'bash'");
    }
    if answer == "wsl" {
        let distros = deepseek_code_core::services::wsl::distributions()
            .await
            .unwrap_or_default();
        let distro = if !input.is_fixture()
            && crate::terminal::picker::available()
            && !distros.is_empty()
        {
            use crate::terminal::picker::{Entry, Picker};
            let entries: Vec<Entry> = distros
                .iter()
                .map(|name| Entry {
                    title: name.clone(),
                    detail: "WSL distribution".into(),
                })
                .collect();
            let selected = current
                .wsl
                .distribution
                .as_deref()
                .and_then(|cur| distros.iter().position(|d| d == cur))
                .unwrap_or(0);
            let picker = Picker {
                heading: "Select WSL distribution",
                subtitle: None,
                entries: &entries,
                search: entries.len() > 8,
                hint: "↑/↓ to move · Enter to select · Esc to cancel",
                selected,
            };
            match picker.run()? {
                Some(index) => distros[index].clone(),
                None => {
                    command_eprintln!("Shell unchanged: {}", shell_status(&paths.data_dir));
                    return Ok(());
                }
            }
        } else {
            if !distros.is_empty() {
                command_eprintln!("Installed WSL distributions: {}", distros.join(", "));
            }
            let default_distro = current
                .wsl
                .distribution
                .as_deref()
                .or_else(|| distros.first().map(String::as_str))
                .unwrap_or("");
            let prompt = if default_distro.is_empty() {
                "WSL distribution name".to_owned()
            } else {
                format!("WSL distribution name [{default_distro}]")
            };
            let picked = ask(input, &prompt).await?;
            if picked.trim().is_empty() {
                default_distro.to_owned()
            } else {
                picked.trim().to_owned()
            }
        };
        ensure!(!distro.is_empty(), "WSL distribution is required");
        shell_settings::set(&paths.data_dir, "wsl.distribution", &distro)?;
    }
    shell_settings::set(&paths.data_dir, "toolDefault", answer)?;
    command_eprintln!(
        "Saved shell: {}; applies to the next command",
        shell_status(&paths.data_dir)
    );
    Ok(())
}

pub(crate) async fn fetch_proxy(
    argument: &str,
    paths: &RuntimePaths,
    input: &mut TerminalInput,
) -> Result<()> {
    let mut manager = ConfigManager::new(paths.data_dir.clone());
    let mut web_fetch = manager.get_config().web_fetch.clone();
    let argument = argument.trim();
    if !argument.is_empty() {
        web_fetch.set_proxy(argument)?;
        let status = fetch_proxy_status(&web_fetch);
        manager.update_config(|c| c.web_fetch = web_fetch)?;
        command_eprintln!("WebFetch proxy: {status}");
        return Ok(());
    }
    command_eprintln!(
        "WebFetch proxy: {} (use an HTTP proxy such as http://127.0.0.1:10808)",
        fetch_proxy_status(&web_fetch)
    );
    for _ in 0..3 {
        let answer = ask(
            input,
            "HTTP proxy URL (blank keeps current, clear/none/off removes)",
        )
        .await?;
        if answer.is_empty() {
            command_eprintln!(
                "WebFetch proxy unchanged: {}",
                fetch_proxy_status(&web_fetch)
            );
            return Ok(());
        }
        let mut candidate = web_fetch.clone();
        match candidate.set_proxy(&answer) {
            Ok(()) => {
                let status = fetch_proxy_status(&candidate);
                manager.update_config(|c| c.web_fetch = candidate)?;
                command_eprintln!("Saved WebFetch proxy: {status}");
                return Ok(());
            }
            Err(error) => command_eprintln!("  {error:#}"),
        }
    }
    bail!("WebFetch proxy setup cancelled after three invalid answers; nothing was saved")
}

pub async fn handle(
    line: &str,
    paths: &RuntimePaths,
    session: &mut Session,
    input: &mut TerminalInput,
) -> Result<bool> {
    let mut words = line.split_whitespace();
    let command = words.next().unwrap_or_default();
    // A missing directory is read-only: the settings tabs can mutate config,
    // so usage falls through to its text form and config is never opened.
    if session.is_missing_workspace() && matches!(command, "/config" | "/cost" | "/usage") {
        return Ok(false);
    }
    // Status uses the same scrollable report as a running turn. Config and
    // usage retain their settings tabs; arguments keep the text forms.
    if words.clone().next().is_none() && !input.is_fixture() && crate::terminal::picker::available()
    {
        if command == "/status" {
            let text = crate::status_commands::text(session, "").await?;
            crate::terminal::live::show_inspection("Status", &text)?;
            return Ok(true);
        }
        let tab = match command {
            "/config" => Some("Config"),
            "/cost" | "/usage" => Some("Usage"),
            _ => None,
        };
        if let Some(tab) = tab {
            crate::settings_dialog::run(tab, paths, session, input).await?;
            return Ok(true);
        }
    }
    if command == "/statusline" {
        crate::statusline_commands::handle(
            line.strip_prefix("/statusline").unwrap().trim(),
            session,
            input,
        )
        .await?;
        return Ok(true);
    }
    if command == "/config" {
        return settings_menu(
            line.strip_prefix("/config").unwrap().trim(),
            paths,
            session,
            input,
        )
        .await
        .map(|()| true);
    }
    if command == "/search-config" {
        search_config(
            line.trim().strip_prefix("/search-config").unwrap().trim(),
            paths,
            input,
        )
        .await?;
        return Ok(true);
    }
    if !["/provider", "/model", "/test"].contains(&command) {
        return Ok(false);
    }
    if command == "/test" {
        ensure!(words.next().is_none(), "Usage: /test");
        status(session);
        command_eprintln!(
            "Testing a real text request (no tools or conversation history); Ctrl+C cancels."
        );
        let started = std::time::Instant::now();
        let state = session.binding_state();
        let response = tokio::select! {
            result = session.engine.generate_text(&state.provider_id, &state.model, "This is a connection test. Reply only OK.", "Reply OK.") => result?,
            _ = crate::signals::interrupted() => bail!("Test cancelled"),
        };
        command_eprintln!(
            "Connection test passed in {:.2}s. Response: {}",
            started.elapsed().as_secs_f64(),
            response.chars().take(200).collect::<String>()
        );
        return Ok(true);
    }
    let argument = words.next();
    if matches!(
        (command, argument),
        ("/provider", Some("refresh")) | ("/model", Some("refresh"))
    ) {
        let id = if command == "/provider" {
            words.next()
        } else {
            None
        };
        ensure!(
            words.next().is_none(),
            if command == "/provider" {
                "Usage: /provider refresh [ID]"
            } else {
                "Usage: /model refresh"
            }
        );
        refresh_provider(paths, session, input, id).await?;
        return Ok(true);
    }
    if command == "/provider" && matches!(argument, Some("add" | "edit")) {
        if argument == Some("add") {
            if let Some(target) = words.next() {
                let preset = preset_by_id(target).with_context(|| {
                    format!(
                        "Unknown preset {target}; run /provider add without an ID for the wizard"
                    )
                })?;
                ensure!(words.next().is_none(), "Unexpected argument");
                if let Some(selection) = configure_preset(paths, input, preset).await? {
                    session.switch(paths, selection).await?;
                    config::save_default_model(
                        paths,
                        &session.binding_state().provider_id,
                        &session.binding_state().model,
                    )?;
                    status(session);
                }
                return Ok(true);
            }
        }
        let edit = if argument == Some("edit") {
            Some(words.next().context("Usage: /provider edit ID")?)
        } else {
            None
        };
        ensure!(words.next().is_none(), "Unexpected argument");
        let id = wizard(paths, input, edit).await?;
        let answer = ask(input, &format!("Switch this session to {id} now? [Y/n]")).await?;
        if !answer.eq_ignore_ascii_case("n") && !answer.eq_ignore_ascii_case("no") {
            let config = paths.read_config()?;
            let model = config
                .providers
                .iter()
                .find(|provider| provider.id == id)
                .and_then(|provider| provider.models.iter().find(|model| model.enabled))
                .map(|model| model.id.clone())
                .context("The saved provider has no enabled models")?;
            session.switch(paths, select(paths, &id, &model)?).await?;
            config::save_default_model(
                paths,
                &session.binding_state().provider_id,
                &session.binding_state().model,
            )?;
            status(session);
        }
        return Ok(true);
    }
    ensure!(
        words.next().is_none(),
        "Use /provider [ID|list|refresh [ID]|add|edit ID] or /model [ID|list|refresh]"
    );
    let config = paths.read_config()?;
    let providers: Vec<_> = config.providers.iter().filter(|p| p.enabled).collect();
    let (provider, model) = if command == "/provider" {
        if argument.is_none() && !input.is_fixture() && crate::terminal::picker::available() {
            crate::provider_panel::run(paths, session).await?;
            return Ok(true);
        }
        for (i, p) in providers.iter().enumerate() {
            command_eprintln!("{}. {} — {} ({})", i + 1, p.id, p.name, p.provider_type);
        }
        if argument == Some("list") {
            return Ok(true);
        }
        ensure!(
            !providers.is_empty(),
            "No saved providers; use /provider add"
        );
        let choice = match argument {
            Some(id) => id.to_owned(),
            None => ask(input, "Provider ID or number (blank keeps current)").await?,
        };
        if choice.is_empty() {
            return Ok(true);
        }
        let provider = providers
            .iter()
            .find(|p| p.id == choice)
            .copied()
            .or_else(|| {
                choice
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| i.checked_sub(1))
                    .and_then(|i| providers.get(i).copied())
            })
            .context("Provider not found")?;
        let model = provider
            .models
            .iter()
            .find(|m| m.enabled && m.id == session.binding_state().model)
            .or_else(|| provider.models.iter().find(|m| m.enabled))
            .context("Provider has no enabled models")?;
        (provider.id.clone(), model.id.clone())
    } else {
        let mut candidates: Vec<(&ProviderConfig, &deepseek_code_core::config::ModelConfig)> =
            Vec::new();
        let current_provider_id = session.binding_state().provider_id.clone();
        let current_model_id = session.binding_state().model.clone();
        // Put the active provider's models first, followed by other saved providers.
        if let Some(active) = providers.iter().find(|p| p.id == current_provider_id) {
            for model in active.models.iter().filter(|m| m.enabled) {
                candidates.push((*active, model));
            }
        }
        for provider in &providers {
            if provider.id == current_provider_id {
                continue;
            }
            for model in provider.models.iter().filter(|m| m.enabled) {
                candidates.push((*provider, model));
            }
        }
        if argument.is_none() && crate::terminal::picker::available() && !candidates.is_empty() {
            use crate::terminal::input::editor::Screen;
            use crate::terminal::picker::{Key, Picked, Picker};
            let efforts = crate::session_commands::EFFORTS;
            let current_effort = crate::session_commands::session_effort(session)?;
            let mut effort = efforts
                .iter()
                .position(|level| Some(*level) == current_effort.as_deref())
                .unwrap_or(0);
            let mut selected_entry = candidates
                .iter()
                .position(|(p, m)| p.id == current_provider_id && m.id == current_model_id)
                .unwrap_or(0);
            let mut query = String::new();
            let mut screen = Screen::default();
            loop {
                let level = efforts[effort];
                let entries: Vec<_> = candidates
                    .iter()
                    .map(|(p, m)| {
                        format_model_picker_entry(
                            &p.id,
                            m,
                            level,
                            p.id == current_provider_id && m.id == current_model_id,
                        )
                    })
                    .collect();
                let selected = filtered_position(&entries, &query, selected_entry);
                let picker = Picker {
                    heading: "Select model",
                    subtitle: None,
                    entries: &entries,
                    search: true,
                    hint: "Enter to switch \u{b7} Esc to cancel \u{b7} \u{2190}/\u{2192} to adjust effort",
                    selected,
                };
                match picker.run_keys_with_query(&[Key::Left, Key::Right], &mut screen, &mut query)?
                {
                    Picked::Key(Key::Left, index) => {
                        if let Some(index) = index {
                            selected_entry = index;
                        }
                        effort = (effort + efforts.len() - 1) % efforts.len();
                    }
                    Picked::Key(Key::Right, index) => {
                        if let Some(index) = index {
                            selected_entry = index;
                        }
                        effort = (effort + 1) % efforts.len();
                    }
                    Picked::Entry(index) => {
                        let (chosen_provider, chosen_model) = candidates[index];
                        let chosen =
                            (efforts[effort] != "default").then(|| efforts[effort].to_owned());
                        let effort_change = (chosen != current_effort).then_some(chosen.as_deref());
                        let change_model = chosen_provider.id != current_provider_id
                            || chosen_model.id != current_model_id;
                        if change_model || effort_change.is_some() {
                            let selection = change_model
                                .then(|| select(paths, &chosen_provider.id, &chosen_model.id))
                                .transpose()?;
                            session
                                .switch_with_effort(paths, selection, effort_change)
                                .await?;
                        }
                        if let Some(level) = effort_change {
                            config::save_default_effort(paths, level)?;
                            command_eprintln!(
                                "Session effort: {} (also saved for new sessions)",
                                level.unwrap_or("default")
                            );
                        }
                        if change_model {
                            config::save_default_model(
                                paths,
                                &session.binding_state().provider_id,
                                &session.binding_state().model,
                            )?;
                            status(session);
                            command_eprintln!(
                                "Conversation history preserved. Use /test to verify connectivity."
                            );
                        }
                        return Ok(true);
                    }
                    _ => return Ok(true),
                }
            }
        }
        let provider = providers
            .iter()
            .find(|p| p.id == session.binding_state().provider_id)
            .with_context(|| {
                let saved = providers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>();
                let next = match saved.first() {
                    Some(first) => format!("Switch to a saved provider with /provider {first} (saved: {}).", saved.join(", ")),
                    None => "Start with -m MODEL to use another model, or save a provider with /provider add.".into(),
                };
                format!(
                    "The current provider ({}) comes from command-line options or environment variables and is not saved, so it has no model list. {next}",
                    session.binding_state().provider_id
                )
            })?;
        let models: Vec<_> = provider.models.iter().filter(|m| m.enabled).collect();
        for (i, m) in models.iter().enumerate() {
            command_eprintln!("{}. {}", i + 1, m.id);
        }
        if argument == Some("list") {
            return Ok(true);
        }
        let choice = match argument {
            Some(id) => id.to_owned(),
            None => ask(input, "Model ID or number (blank keeps current)").await?,
        };
        if choice.is_empty() {
            return Ok(true);
        }
        let model = models
            .iter()
            .find(|m| m.id == choice)
            .copied()
            .or_else(|| {
                choice
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| i.checked_sub(1))
                    .and_then(|i| models.get(i).copied())
            })
            .context("Model not found")?;
        (provider.id.clone(), model.id.clone())
    };
    let selection = select(paths, &provider, &model)?;
    session.switch(paths, selection).await?;
    config::save_default_model(
        paths,
        &session.binding_state().provider_id,
        &session.binding_state().model,
    )?;
    status(session);
    command_eprintln!("Conversation history preserved. Use /test to verify connectivity.");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_use_catalog_models_and_their_key_variables() {
        for preset in PRESETS {
            let provider = preset_provider(preset, None).unwrap();
            assert!(!provider.models.is_empty(), "{}", preset.id);
            // OpenCode Go routes each model to its own base URL through the catalog.
            if preset.id != "opencode-go" {
                assert!(provider.base_url.starts_with("https://"), "{}", preset.id);
            }
        }
        assert_eq!(PRESETS[0].id, "opencode");
        assert!(PRESETS[0].name.contains("recommended"));
        let opencode = preset_provider(&PRESETS[0], Some("oc-test".into())).unwrap();
        assert_eq!(
            opencode.base_url,
            "https://opencode.ai/inference/go/openai/v1"
        );
        assert_eq!(opencode.settings["builtinId"], "opencode-go");
        assert_eq!(opencode.api_key.as_deref(), Some("oc-test"));
        assert_eq!(preset_key_env(&PRESETS[0]), "OPENCODE_API_KEY");
        assert!(opencode
            .models
            .iter()
            .all(|model| model.api.as_deref() == Some("openai-responses")));

        let deepseek =
            preset_provider(preset_by_id("deepseek").unwrap(), Some("sk-test".into())).unwrap();
        assert_eq!(deepseek.base_url, "https://api.deepseek.com");
        assert_eq!(deepseek.models[0].id, "deepseek-flash");
        assert_eq!(deepseek.api_key.as_deref(), Some("sk-test"));
        assert_eq!(
            preset_key_env(preset_by_id("moonshotai-cn").unwrap()),
            "MOONSHOT_API_KEY"
        );
        let anthropic = preset_provider(preset_by_id("anthropic").unwrap(), None).unwrap();
        assert_eq!(anthropic.settings["builtinId"], "anthropic");
        assert_eq!(
            anthropic.models[0].api.as_deref(),
            Some("anthropic-messages")
        );
        let moark = preset_provider(preset_by_id("moark").unwrap(), None).unwrap();
        assert_eq!(moark.base_url, "https://moark.com/v1");
        assert_eq!(moark.settings["builtinId"], "moark");
        assert_eq!(moark.models[0].id, "GLM-5.3");
        assert_eq!(moark.models[0].api.as_deref(), Some("openai-completions"));
        assert_eq!(preset_key_env(preset_by_id("moark").unwrap()), "MOARK_API_KEY");
    }

    #[test]
    fn opencode_go_preset_uses_the_catalog_and_open_code_key() {
        let preset = preset_by_id("opencode-go").expect("OpenCode Go preset");
        let provider = preset_provider(preset, None).unwrap();
        assert_eq!(provider.base_url, "");
        assert_eq!(provider.settings["builtinId"], "opencode-go");
        assert_eq!(provider.settings["apiKeyEnv"], "OPENCODE_API_KEY");
        assert_eq!(preset_key_env(preset), "OPENCODE_API_KEY");
        // The preset lists every catalog model, so /provider add can offer them.
        let catalog =
            deepseek_code_core::native_engine::provider_runtime::catalog_entry("opencode-go")
                .unwrap()["models"]
                .as_array()
                .unwrap()
                .len();
        assert_eq!(provider.models.len(), catalog);
        assert!(provider
            .models
            .iter()
            .all(|model| model.api.as_deref().is_some_and(|api| !api.is_empty())));
        let protocols: std::collections::BTreeSet<_> = provider
            .models
            .iter()
            .filter_map(|model| model.api.as_deref())
            .collect();
        assert_eq!(
            protocols,
            [
                "anthropic-messages",
                "google-generative-ai",
                "openai-completions",
                "openai-responses",
            ]
            .into_iter()
            .collect()
        );
        // One representative model per protocol must be selectable from the
        // preset, not only the chat models listed in Preset.models.
        for (id, api) in [
            ("deepseek-v4.1-flash", "openai-completions"),
            ("grok-4.7", "openai-responses"),
            ("minimax-m3", "anthropic-messages"),
            ("gemini-4-argon", "google-generative-ai"),
        ] {
            let model = provider
                .models
                .iter()
                .find(|model| model.id == id)
                .unwrap_or_else(|| panic!("{id} is missing from the preset"));
            assert_eq!(model.api.as_deref(), Some(api), "{id}");
        }
        // The first catalog entry stays the default so the connection test is
        // predictable.
        assert_eq!(provider.models[0].id, "deepseek-v4.1-flash");
    }

    #[test]
    fn opencode_base_urls_are_corrected_for_each_protocol() {
        assert_eq!(
            opencode_base_url("openai", "https://opencode.ai/v1").as_deref(),
            Some("https://opencode.ai/inference/go/openai/v1")
        );
        assert_eq!(
            opencode_base_url("responses", "https://opencode.ai/v1").as_deref(),
            Some("https://opencode.ai/inference/go/openai/v1")
        );
        assert_eq!(
            opencode_base_url("anthropic", "https://opencode.ai/v1").as_deref(),
            Some("https://opencode.ai/inference/go/anthropic/v1")
        );
        assert_eq!(
            opencode_base_url("gemini", "https://opencode.ai/v1").as_deref(),
            Some("https://opencode.ai/inference/go/google/v1beta")
        );
        assert_eq!(
            opencode_base_url("openai", "https://opencode.ai/inference/go/openai/v1"),
            None
        );
        assert_eq!(
            opencode_base_url("openai", "https://opencode.ai/zen/go/v1"),
            None
        );
        assert_eq!(opencode_base_url("openai", "https://example.com/v1"), None);
    }

    #[test]
    fn numbered_protocol_and_model_choices_are_parsed() {
        assert_eq!(parse_api("").unwrap(), "openai-responses");
        assert_eq!(parse_api("1").unwrap(), "openai-responses");
        assert_eq!(parse_api("2").unwrap(), "openai-completions");
        assert_eq!(parse_api("openai").unwrap(), "openai-completions");
        assert_eq!(parse_api("3").unwrap(), "anthropic-messages");
        assert_eq!(parse_api("Claude").unwrap(), "anthropic-messages");
        assert_eq!(parse_api("4").unwrap(), "google-generative-ai");
        assert_eq!(parse_api("OpenAI-Responses").unwrap(), "openai-responses");
        assert!(parse_api("5").is_err());

        assert_eq!(
            parse_protocol_for_api("openai-responses", "").unwrap(),
            "openai-responses"
        );
        assert_eq!(
            parse_protocol_for_api("openai-responses", "2").unwrap(),
            "openai-codex-responses"
        );
        assert_eq!(
            parse_protocol_for_api("openai-responses", "openai-codex-responses").unwrap(),
            "openai-codex-responses"
        );
        assert_eq!(
            parse_protocol_for_api("openai-responses", "3").unwrap(),
            "azure-openai-responses"
        );
        assert!(parse_protocol_for_api("openai-responses", "4").is_err());
        let listed = vec![
            "model-a".to_owned(),
            "model-b".to_owned(),
            "model-c".to_owned(),
        ];
        assert_eq!(parse_model_selection("", &listed).unwrap(), ["model-a"]);
        assert_eq!(
            parse_model_selection("2,3", &listed).unwrap(),
            ["model-b", "model-c"]
        );
        assert_eq!(parse_model_selection("2,2", &listed).unwrap(), ["model-b"]);
        assert_eq!(parse_model_selection("all", &listed).unwrap(), listed);
        assert_eq!(
            parse_model_selection("typed-model", &listed).unwrap(),
            ["typed-model"]
        );
        assert!(parse_model_selection("9", &listed)
            .unwrap_err()
            .contains("1 to 3"));
        assert!(parse_model_selection("two words", &listed)
            .unwrap_err()
            .contains("cannot contain spaces"));
    }

    #[test]
    fn provider_answers_accept_keys_or_variable_names_and_fix_deepseek_urls() {
        for key in [
            "sk-170b23aa867d47839ee0a01eddf73ff5",
            "123456",
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789ABCD",
        ] {
            match parse_credential(key) {
                Ok(Credential::Key(value)) => assert_eq!(value, key),
                other => panic!("{key} was not read as a key: {other:?}"),
            }
        }
        match parse_credential("DEEPSEEK_API_KEY") {
            Ok(Credential::Env(name)) => assert_eq!(name, "DEEPSEEK_API_KEY"),
            other => panic!("an environment name was not recognised: {other:?}"),
        }
        assert!(matches!(
            parse_credential("env:DEEPSEEK_API_KEY"),
            Ok(Credential::Env(_))
        ));
        assert!(matches!(
            parse_credential("key:DEEPSEEK_API_KEY"),
            Ok(Credential::Key(_))
        ));
        assert!(parse_credential("two words")
            .unwrap_err()
            .contains("no spaces"));
        assert!(parse_credential("env:1KEY")
            .unwrap_err()
            .contains("letters, digits"));
        assert!(parse_credential("")
            .unwrap_err()
            .contains("Enter an API key"));
        assert_eq!(
            deepseek_base_url("anthropic", "https://api.deepseek.com/").as_deref(),
            Some("https://api.deepseek.com/anthropic")
        );
        assert_eq!(
            deepseek_base_url("anthropic", "https://api.deepseek.com/anthropic"),
            None
        );
        assert_eq!(
            deepseek_base_url("openai", "https://api.deepseek.com"),
            None
        );
    }

    fn answers(lines: &[&str]) -> TerminalInput {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for line in lines {
            tx.send((*line).into()).unwrap();
        }
        rx.into()
    }

    #[tokio::test]
    async fn wizard_preserves_other_providers_and_stores_environment_references() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        for (id, api) in [("one", "openai"), ("two", "anthropic"), ("three", "gemini")] {
            wizard(
                &paths,
                &mut answers(&[
                    id,
                    api,
                    "1",
                    "http://127.0.0.1:8317",
                    "INTERACTIVE_TEST_UNSET_KEY",
                    "model-a,model-b",
                ]),
                None,
            )
            .await
            .unwrap();
        }
        let config = paths.read_config().unwrap();
        assert_eq!(config.providers.len(), 3);
        assert!(config.providers.iter().all(|p| p.api_key.is_none()));
        let gemini = config.providers.iter().find(|p| p.id == "three").unwrap();
        assert_eq!(gemini.settings["builtinId"], "google");
        assert_eq!(
            gemini.models[0].api.as_deref(),
            Some("google-generative-ai")
        );
        assert!(select(&paths, "three", "model-a").is_err());
        let before = std::fs::read(paths.layout().config_file("config.json")).unwrap();
        assert!(wizard(&paths, &mut answers(&["one"]), None).await.is_err());
        assert!(wizard(&paths, &mut answers(&["/cancel"]), Some("one"))
            .await
            .is_err());
        assert_eq!(
            before,
            std::fs::read(paths.layout().config_file("config.json")).unwrap()
        );
        wizard(
            &paths,
            &mut answers(&[
                "openai",
                "1",
                "http://localhost:9999/v1",
                "INTERACTIVE_TEST_UNSET_KEY",
                "new-model",
            ]),
            Some("one"),
        )
        .await
        .unwrap();
        assert_eq!(paths.read_config().unwrap().providers.len(), 3);
    }

    #[tokio::test]
    async fn wizard_saves_responses_transport_and_edit_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        // Empty API and protocol choices default to openai-responses + openai-responses.
        wizard(
            &paths,
            &mut answers(&[
                "responses-test",
                "",
                "",
                "http://localhost:8317/v1",
                "UNSET_RESPONSES_TEST_KEY",
                "custom-model",
            ]),
            None,
        )
        .await
        .unwrap();
        let saved = paths.read_config().unwrap();
        let provider = saved
            .providers
            .iter()
            .find(|p| p.id == "responses-test")
            .unwrap();
        assert_eq!(provider.provider_type, "openai");
        assert_eq!(provider.settings["builtinId"], "openai");
        assert_eq!(provider.models[0].api.as_deref(), Some("openai-responses"));
        let runtime = deepseek_code_core::runtime::provider_from_config(provider);
        assert_eq!(runtime.builtin_id.as_deref(), Some("openai"));
        assert_eq!(runtime.models[0].api.as_deref(), Some("openai-responses"));

        // Edit to select openai-codex-responses protocol.
        wizard(
            &paths,
            &mut answers(&[
                "1",
                "2",
                "http://localhost:8317/tools/codex/v1",
                "UNSET_RESPONSES_TEST_KEY",
                "custom-model",
            ]),
            Some("responses-test"),
        )
        .await
        .unwrap();
        let saved = paths.read_config().unwrap();
        let provider = saved
            .providers
            .iter()
            .find(|p| p.id == "responses-test")
            .unwrap();
        assert_eq!(provider.settings["builtinId"], "openai");
        assert_eq!(
            provider.models[0].api.as_deref(),
            Some("openai-codex-responses")
        );

        // Edit to openai-completions clears builtinId.
        wizard(
            &paths,
            &mut answers(&[
                "2",
                "1",
                "http://localhost:8317/v1",
                "UNSET_RESPONSES_TEST_KEY",
                "custom-model",
            ]),
            Some("responses-test"),
        )
        .await
        .unwrap();
        let saved = paths.read_config().unwrap();
        let provider = saved
            .providers
            .iter()
            .find(|p| p.id == "responses-test")
            .unwrap();
        assert!(!provider.settings.contains_key("builtinId"));
        assert_eq!(provider.models[0].api.as_deref(), Some("openai-completions"));
    }

    #[tokio::test]
    async fn wizard_lists_the_endpoint_models_and_accepts_numbers() {
        use axum::{routing::get, Json, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/v1/models",
            get(|headers: axum::http::HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer 123456");
                Json(json!({"data": [{"id": "model-a"}, {"id": "model-b"}]}))
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let url = format!("{base}/v1");
        wizard(
            &paths,
            &mut answers(&["listed", "2", "1", &url, "123456", "2"]),
            None,
        )
        .await
        .unwrap();
        let config = paths.read_config().unwrap();
        let provider = config.providers.iter().find(|p| p.id == "listed").unwrap();
        assert_eq!(provider.models.len(), 1);
        assert_eq!(provider.models[0].id, "model-b");
    }

    #[tokio::test]
    async fn wizard_accepts_a_pasted_key_and_can_switch_back_to_a_variable() {
        use axum::{
            routing::{get, post},
            Json, Router,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                "/v1/models",
                get(|| async { Json(json!({"data": [{"id": "model-a"}]})) }),
            )
            .route(
                "/v1/chat/completions",
                post(|| async {
                    Json(json!({"id":"test","object":"chat.completion","created":0,"model":"model-a","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}))
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        wizard(
            &paths,
            &mut answers(&["local", "openai", "1", &url, "123456", "model-a"]),
            None,
        )
        .await
        .unwrap();
        let config = paths.read_config().unwrap();
        let provider = config.providers.iter().find(|p| p.id == "local").unwrap();
        assert_eq!(provider.api_key.as_deref(), Some("123456"));
        assert!(!provider.settings.contains_key("apiKeyEnv"));
        wizard(
            &paths,
            &mut answers(&["openai", "1", &url, "DEEPSEEK_API_KEY", "model-a"]),
            Some("local"),
        )
        .await
        .unwrap();
        let config = paths.read_config().unwrap();
        let provider = config.providers.iter().find(|p| p.id == "local").unwrap();
        assert!(provider.api_key.is_none());
        assert_eq!(provider.settings["apiKeyEnv"], "DEEPSEEK_API_KEY");
        wizard(
            &paths,
            &mut answers(&["openai", "1", &url, "key:ABC123", "model-a"]),
            Some("local"),
        )
        .await
        .unwrap();
        let config = paths.read_config().unwrap();
        let provider = config.providers.iter().find(|p| p.id == "local").unwrap();
        assert_eq!(provider.api_key.as_deref(), Some("ABC123"));
        assert!(!provider.settings.contains_key("apiKeyEnv"));
        select(&paths, "local", "model-a").unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn wizard_keeps_a_provider_saved_when_the_connection_test_fails() {
        use axum::{
            routing::{get, post},
            Json, Router,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                "/v1/models",
                get(|| async { Json(json!({"data": [{"id": "model-a"}]})) }),
            )
            .route(
                "/v1/chat/completions",
                post(|| async {
                    (
                        axum::http::StatusCode::UNAUTHORIZED,
                        Json(json!({"error": "invalid key"})),
                    )
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let id = wizard(
            &paths,
            &mut answers(&["broken", "openai", "1", &url, "123456", "model-a"]),
            None,
        )
        .await
        .unwrap();
        assert_eq!(id, "broken");
        let provider = paths
            .read_config()
            .unwrap()
            .providers
            .into_iter()
            .find(|provider| provider.id == "broken")
            .expect("the provider stays saved after a failed check");
        assert_eq!(provider.api_key.as_deref(), Some("123456"));
        assert_eq!(provider.models[0].id, "model-a");
        server.abort();
    }

    #[tokio::test]
    async fn switching_and_testing_preserves_history_and_failure_preserves_selection() {
        use axum::{routing::post, Json, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route("/v1/chat/completions", post(|Json(body): Json<serde_json::Value>| async move {
            assert!(body.get("tools").is_none_or(|v| v.as_array().is_some_and(Vec::is_empty)));
            assert!(!body.to_string().contains("private-history-marker"));
            Json(json!({"id":"test","object":"chat.completion","created":0,"model":"model-a","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}))
        }));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        for id in ["one", "two"] {
            let mut p = config::provider_template("model-a");
            p.id = id.into();
            p.base_url = url.clone();
            p.api_key = Some("mock-only".into());
            manager.add_provider(p).unwrap();
        }
        let cli = Cli::parse_from(["dcl"]);
        let mut session = Session::open(
            &cli,
            &paths,
            select(&paths, "one", "model-a").unwrap(),
            None,
        )
        .await
        .unwrap();
        session
            .store
            .append(&session.id, "user", "private-history-marker")
            .unwrap();
        let before = serde_json::to_value(session.store.history(&session.id).unwrap()).unwrap();
        let id = session.id.clone();
        let mut menu_input = answers(&["theme", "light", "done"]);
        handle("/config", &paths, &mut session, &mut menu_input)
            .await
            .unwrap();
        assert_eq!(
            crate::display_commands::load(&session).unwrap().theme,
            "light"
        );
        let mut input = answers(&[]);
        handle("/config permissions plan", &paths, &mut session, &mut input)
            .await
            .unwrap();
        assert_eq!(session.permission_mode(), "plan");
        assert!(handle(
            "/config invalid-setting value",
            &paths,
            &mut session,
            &mut input
        )
        .await
        .is_err());
        assert_eq!(session.permission_mode(), "plan");
        handle("/provider two", &paths, &mut session, &mut input)
            .await
            .unwrap();
        assert_eq!(session.binding_state().provider_id, "two");
        assert!(handle("/model missing", &paths, &mut session, &mut input)
            .await
            .is_err());
        assert_eq!(session.binding_state().provider_id, "two");
        assert_eq!(session.binding_state().model, "model-a");
        handle("/test", &paths, &mut session, &mut input)
            .await
            .unwrap();
        assert_eq!(session.id, id);
        assert_eq!(
            before,
            serde_json::to_value(session.store.history(&session.id).unwrap()).unwrap()
        );
        let mut failed = select(&paths, "two", "model-a").unwrap();
        for provider in &mut failed.providers {
            if provider.id == "two" {
                provider.base_url = format!("{url}/missing");
            }
        }
        session.switch(&paths, failed).await.unwrap();
        assert!(handle("/test", &paths, &mut session, &mut input)
            .await
            .is_err());
        assert_eq!(
            before,
            serde_json::to_value(session.store.history(&session.id).unwrap()).unwrap()
        );
        let resumed = session.store.resume(&session.id).unwrap();
        assert_eq!(resumed.provider.as_deref(), Some("two"));
        session.close().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn config_sets_and_resets_the_compact_reminder_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager.add_provider(refresh_provider_config(
            "one",
            "http://127.0.0.1:1/v1",
            &[("model-a", true)],
        )).unwrap();
        let mut session = open_refresh_session(&paths, "one", "model-a").await;
        let mut input = answers(&[]);
        assert_eq!(crate::session_commands::compact_reminder_label(&session).unwrap(), "default");
        handle("/config compact-reminder 70%", &paths, &mut session, &mut input).await.unwrap();
        assert_eq!(crate::session_commands::compact_reminder_label(&session).unwrap(), "70%");
        assert!(handle("/config compact-reminder 20%", &paths, &mut session, &mut input).await.is_err());
        assert_eq!(crate::session_commands::compact_reminder_label(&session).unwrap(), "70%");
        handle("/config compact-reminder default", &paths, &mut session, &mut input).await.unwrap();
        assert_eq!(crate::session_commands::compact_reminder_label(&session).unwrap(), "default");
        session.close().await.unwrap();
    }

    fn refresh_provider_config(
        id: &str,
        base_url: &str,
        models: &[(&str, bool)],
    ) -> deepseek_code_core::config::ProviderConfig {
        let mut provider = config::provider_template(models[0].0);
        provider.id = id.into();
        provider.name = id.into();
        provider.base_url = base_url.into();
        provider.api_key = Some("fixture-only".into());
        provider.models = models
            .iter()
            .map(|(model_id, enabled)| {
                let mut model = config::provider_template(model_id).models.remove(0);
                model.id = (*model_id).into();
                model.name = (*model_id).into();
                model.enabled = *enabled;
                model
            })
            .collect();
        provider
    }

    async fn open_refresh_session(paths: &RuntimePaths, provider: &str, model: &str) -> Session {
        let cli = Cli::parse_from(["dcl"]);
        Session::open(&cli, paths, select(paths, provider, model).unwrap(), None)
            .await
            .unwrap()
    }

    async fn listing_fixture(models: serde_json::Value) -> (String, tokio::task::JoinHandle<()>) {
        listing_fixture_with(models, || {}).await
    }

    /// Starts a model-list endpoint that runs `on_request` when the list is
    /// fetched. The fetch happens after the refresh read the configuration and
    /// before it writes, so the callback can change the saved state there.
    async fn listing_fixture_with(
        models: serde_json::Value,
        on_request: impl Fn() + Send + Sync + 'static,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use axum::{routing::get, Json, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let on_request = std::sync::Arc::new(on_request);
        let app = Router::new().route(
            "/v1/models",
            get(move || {
                let models = models.clone();
                let on_request = on_request.clone();
                async move {
                    on_request();
                    Json(models)
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), server)
    }

    #[tokio::test]
    async fn refresh_adds_and_removes_models_and_keeps_same_id_settings() {
        let (base, server) = listing_fixture(json!({
            "data": [{"id": "keep"}, {"id": "new"}],
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut provider = refresh_provider_config(
            "one",
            &format!("{base}/v1"),
            &[("keep", true), ("gone", true)],
        );
        provider.models[0].name = "Local keep".into();
        provider.models[0].context_window = Some(1234);
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager.add_provider(provider).unwrap();
        let mut session = open_refresh_session(&paths, "one", "keep").await;

        handle("/model refresh", &paths, &mut session, &mut answers(&[]))
            .await
            .unwrap();

        let saved = paths.read_config().unwrap();
        let provider = saved.providers.iter().find(|p| p.id == "one").unwrap();
        assert_eq!(
            provider
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["keep", "new"]
        );
        assert_eq!(provider.models[0].name, "Local keep");
        assert_eq!(provider.models[0].context_window, Some(1234));
        assert!(provider.models[1].enabled, "a new model starts enabled");
        assert_eq!(session.binding_state().provider_id, "one");
        assert_eq!(
            session.binding_state().model,
            "keep",
            "the current model still exists"
        );
        session.close().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn refresh_cancel_keeps_the_saved_list_and_selection() {
        let (base, server) = listing_fixture(json!({"data": [{"id": "new"}]})).await;
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let provider = refresh_provider_config("one", &format!("{base}/v1"), &[("gone", true)]);
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager.add_provider(provider).unwrap();
        let mut session = open_refresh_session(&paths, "one", "gone").await;
        let before = std::fs::read(paths.layout().config_file("config.json")).unwrap();

        let error = handle("/model refresh", &paths, &mut session, &mut answers(&[""]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error:#}");
        assert_eq!(
            std::fs::read(paths.layout().config_file("config.json")).unwrap(),
            before
        );
        assert_eq!(session.binding_state().provider_id, "one");
        assert_eq!(session.binding_state().model, "gone");
        session.close().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn refresh_switches_a_removed_current_model_and_preserves_history() {
        let (base, server) = listing_fixture(json!({
            "data": [{"id": "keep"}, {"id": "new"}],
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let provider = refresh_provider_config(
            "one",
            &format!("{base}/v1"),
            &[("keep", true), ("gone", true)],
        );
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager.add_provider(provider).unwrap();
        config::save_default_model(&paths, "one", "gone").unwrap();
        let mut session = open_refresh_session(&paths, "one", "gone").await;
        session
            .store
            .append(&session.id, "user", "refresh-history-marker")
            .unwrap();
        let before = serde_json::to_value(session.store.history(&session.id).unwrap()).unwrap();

        handle(
            "/provider refresh one",
            &paths,
            &mut session,
            &mut answers(&["2"]),
        )
        .await
        .unwrap();

        assert_eq!(session.binding_state().provider_id, "one");
        assert_eq!(
            session.binding_state().model,
            "new",
            "the replacement is selected"
        );
        assert_eq!(
            before,
            serde_json::to_value(session.store.history(&session.id).unwrap()).unwrap(),
            "conversation history is preserved"
        );
        assert_eq!(
            config::default_model(&paths),
            Some(("one".into(), "new".into()))
        );
        session.close().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn refresh_aborts_when_the_provider_is_removed_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let removed = data_dir.clone();
        let (base, server) = listing_fixture_with(
            json!({"data": [{"id": "keep"}, {"id": "new"}]}),
            move || {
                ConfigManager::new(removed.clone())
                    .remove_provider("one")
                    .unwrap();
            },
        )
        .await;
        let paths = RuntimePaths::new(data_dir).unwrap();
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager
            .add_provider(refresh_provider_config(
                "one",
                &format!("{base}/v1"),
                &[("keep", true)],
            ))
            .unwrap();
        manager
            .add_provider(refresh_provider_config(
                "two",
                &format!("{base}/v1"),
                &[("other", true)],
            ))
            .unwrap();
        config::save_default_model(&paths, "two", "other").unwrap();
        let before = paths.read_config().unwrap();
        let two_before =
            serde_json::to_value(before.providers.iter().find(|p| p.id == "two").unwrap()).unwrap();
        let mut session = open_refresh_session(&paths, "one", "keep").await;

        let error = handle(
            "/provider refresh one",
            &paths,
            &mut session,
            &mut answers(&[]),
        )
        .await
        .unwrap_err();

        let message = format!("{error:#}");
        assert!(
            message.contains("was removed while its models were being refreshed"),
            "{message}"
        );
        let saved = paths.read_config().unwrap();
        assert!(
            saved.providers.iter().all(|provider| provider.id != "one"),
            "the concurrent removal stands"
        );
        let two_after =
            serde_json::to_value(saved.providers.iter().find(|p| p.id == "two").unwrap()).unwrap();
        assert_eq!(two_after, two_before, "the other provider is unchanged");
        assert_eq!(session.binding_state().provider_id, "one");
        assert_eq!(
            session.binding_state().model,
            "keep",
            "the session is unchanged"
        );
        assert_eq!(
            config::default_model(&paths),
            Some(("two".into(), "other".into())),
            "the saved default is unchanged"
        );
        session.close().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn refresh_aborts_when_the_provider_changes_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let changed = data_dir.clone();
        let (base, server) = listing_fixture_with(
            json!({"data": [{"id": "keep"}, {"id": "new"}]}),
            move || {
                let mut manager = ConfigManager::new(changed.clone());
                manager.reload().unwrap();
                manager
                    .update_config(|config| {
                        if let Some(slot) = config.providers.iter_mut().find(|p| p.id == "one") {
                            slot.models[0].context_window = Some(999_999);
                        }
                    })
                    .unwrap();
            },
        )
        .await;
        let paths = RuntimePaths::new(data_dir).unwrap();
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager
            .add_provider(refresh_provider_config(
                "one",
                &format!("{base}/v1"),
                &[("keep", true)],
            ))
            .unwrap();
        manager
            .add_provider(refresh_provider_config(
                "two",
                &format!("{base}/v1"),
                &[("other", true)],
            ))
            .unwrap();
        let before = paths.read_config().unwrap();
        let two_before =
            serde_json::to_value(before.providers.iter().find(|p| p.id == "two").unwrap()).unwrap();
        let mut session = open_refresh_session(&paths, "one", "keep").await;

        let error = handle(
            "/provider refresh one",
            &paths,
            &mut session,
            &mut answers(&[]),
        )
        .await
        .unwrap_err();

        let message = format!("{error:#}");
        assert!(
            message.contains("changed while its models were being refreshed"),
            "{message}"
        );
        let saved = paths.read_config().unwrap();
        let one = saved.providers.iter().find(|p| p.id == "one").unwrap();
        assert_eq!(
            one.models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["keep"],
            "the refreshed list is not written"
        );
        assert_eq!(
            one.models[0].context_window,
            Some(999_999),
            "the concurrent edit stands"
        );
        let two_after =
            serde_json::to_value(saved.providers.iter().find(|p| p.id == "two").unwrap()).unwrap();
        assert_eq!(two_after, two_before, "the other provider is unchanged");
        assert_eq!(session.binding_state().provider_id, "one");
        assert_eq!(
            session.binding_state().model,
            "keep",
            "the session is unchanged"
        );
        session.close().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn refresh_keeps_a_concurrent_change_to_another_provider() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        let changed = data_dir.clone();
        let (base, server) = listing_fixture_with(
            json!({"data": [{"id": "keep"}, {"id": "new"}]}),
            move || {
                let mut manager = ConfigManager::new(changed.clone());
                manager.reload().unwrap();
                manager
                    .update_config(|config| {
                        if let Some(slot) = config.providers.iter_mut().find(|p| p.id == "two") {
                            slot.name = "Renamed two".into();
                        }
                    })
                    .unwrap();
            },
        )
        .await;
        let paths = RuntimePaths::new(data_dir).unwrap();
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager
            .add_provider(refresh_provider_config(
                "one",
                &format!("{base}/v1"),
                &[("keep", true)],
            ))
            .unwrap();
        manager
            .add_provider(refresh_provider_config(
                "two",
                &format!("{base}/v1"),
                &[("other", true)],
            ))
            .unwrap();
        // The current model survives the refresh, so no prompt appears.
        let mut session = open_refresh_session(&paths, "one", "keep").await;

        handle(
            "/provider refresh one",
            &paths,
            &mut session,
            &mut answers(&[]),
        )
        .await
        .unwrap();

        let saved = paths.read_config().unwrap();
        let one = saved.providers.iter().find(|p| p.id == "one").unwrap();
        assert_eq!(
            one.models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["keep", "new"],
            "the target provider is refreshed"
        );
        let two = saved.providers.iter().find(|p| p.id == "two").unwrap();
        assert_eq!(two.name, "Renamed two", "the concurrent edit stands");
        assert_eq!(
            two.models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["other"],
            "the other provider's list is untouched"
        );
        assert_eq!(session.binding_state().provider_id, "one");
        assert_eq!(session.binding_state().model, "keep");
        session.close().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn refresh_without_a_saved_default_records_the_replacement() {
        let (base, server) = listing_fixture(json!({
            "data": [{"id": "keep"}, {"id": "new"}],
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let provider = refresh_provider_config(
            "one",
            &format!("{base}/v1"),
            &[("keep", true), ("gone", true)],
        );
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager.add_provider(provider).unwrap();
        let mut session = open_refresh_session(&paths, "one", "gone").await;
        assert_eq!(config::default_model(&paths), None);

        handle("/model refresh", &paths, &mut session, &mut answers(&["2"]))
            .await
            .unwrap();

        assert_eq!(session.binding_state().model, "new");
        assert_eq!(
            config::default_model(&paths),
            Some(("one".into(), "new".into())),
            "a switch with no saved default records the replacement"
        );
        session.close().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn a_valid_default_elsewhere_survives_a_current_model_replacement() {
        let (base, server) = listing_fixture(json!({
            "data": [{"id": "keep"}, {"id": "new"}],
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager
            .add_provider(refresh_provider_config(
                "one",
                &format!("{base}/v1"),
                &[("keep", true), ("gone", true)],
            ))
            .unwrap();
        manager
            .add_provider(refresh_provider_config(
                "two",
                &format!("{base}/v1"),
                &[("other", true)],
            ))
            .unwrap();
        config::save_default_model(&paths, "two", "other").unwrap();
        let mut session = open_refresh_session(&paths, "one", "gone").await;

        handle("/model refresh", &paths, &mut session, &mut answers(&["1"]))
            .await
            .unwrap();

        assert_eq!(session.binding_state().model, "keep");
        assert_eq!(
            config::default_model(&paths),
            Some(("two".into(), "other".into())),
            "a valid default is kept, even for another provider"
        );
        session.close().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn an_already_invalid_default_asks_for_a_replacement() {
        let (base, server) = listing_fixture(json!({
            "data": [{"id": "keep"}, {"id": "new"}],
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager
            .add_provider(refresh_provider_config(
                "one",
                &format!("{base}/v1"),
                &[("keep", true), ("gone", true)],
            ))
            .unwrap();
        // The saved default names a model this provider never had, so the
        // removed set alone would not notice it.
        config::save_default_model(&paths, "one", "already-gone").unwrap();
        let mut session = open_refresh_session(&paths, "one", "keep").await;

        handle("/model refresh", &paths, &mut session, &mut answers(&["2"]))
            .await
            .unwrap();

        assert_eq!(
            session.binding_state().model,
            "keep",
            "the current model is unchanged"
        );
        assert_eq!(
            config::default_model(&paths),
            Some(("one".into(), "new".into())),
            "an unresolved default is replaced"
        );
        session.close().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn a_valid_default_in_the_same_provider_survives_a_current_replacement() {
        let (base, server) = listing_fixture(json!({
            "data": [{"id": "keep"}, {"id": "defaulted"}, {"id": "new"}],
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager
            .add_provider(refresh_provider_config(
                "one",
                &format!("{base}/v1"),
                &[("keep", true), ("defaulted", true), ("gone", true)],
            ))
            .unwrap();
        config::save_default_model(&paths, "one", "defaulted").unwrap();
        let mut session = open_refresh_session(&paths, "one", "gone").await;

        handle("/model refresh", &paths, &mut session, &mut answers(&["1"]))
            .await
            .unwrap();

        assert_eq!(session.binding_state().model, "keep");
        assert_eq!(
            config::default_model(&paths),
            Some(("one".into(), "defaulted".into())),
            "only an invalidated default is replaced"
        );
        session.close().await.unwrap();
        server.abort();
    }

    #[test]
    fn a_default_changed_during_the_selection_stops_the_save() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let expected = config::default_model(&paths);
        config::save_default_model(&paths, "one", "changed").unwrap();
        let error = ensure_default_unchanged(&paths, &expected).unwrap_err();
        assert!(
            error.to_string().contains("changed while refreshing"),
            "{error:#}"
        );
        assert_eq!(
            config::default_model(&paths),
            Some(("one".into(), "changed".into())),
            "the guard never writes"
        );
    }

    #[tokio::test]
    async fn a_failed_switch_restores_the_saved_list() {
        let (base, server) = listing_fixture(json!({
            "data": [{"id": "keep"}, {"id": "new"}],
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager
            .add_provider(refresh_provider_config(
                "one",
                &format!("{base}/v1"),
                &[("keep", true), ("gone", true)],
            ))
            .unwrap();
        let mut session = open_refresh_session(&paths, "one", "gone").await;
        // A real database failure on the switch, without a product hook.
        session
            .store
            .db
            .directory_sql(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER refresh_switch_failure BEFORE UPDATE ON deepseek_code_conversations \
                     BEGIN SELECT RAISE(ABORT, 'injected'); END;",
                )
            })
            .unwrap()
            .unwrap();

        let error = handle("/model refresh", &paths, &mut session, &mut answers(&["2"]))
            .await
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("previous model list was restored"),
            "{message}"
        );
        assert_eq!(
            paths.read_config().unwrap().providers[0]
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["keep", "gone"],
            "the saved list is restored"
        );
        assert_eq!(
            session.binding_state().model,
            "gone",
            "the session is unchanged"
        );
        session
            .store
            .db
            .directory_sql(|conn| conn.execute_batch("DROP TRIGGER refresh_switch_failure"))
            .unwrap()
            .unwrap();
        session.close().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn a_failed_default_save_restores_the_list_and_selection() {
        let (base, server) = listing_fixture(json!({
            "data": [{"id": "keep"}, {"id": "new"}],
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager
            .add_provider(refresh_provider_config(
                "one",
                &format!("{base}/v1"),
                &[("keep", true), ("gone", true)],
            ))
            .unwrap();
        let mut session = open_refresh_session(&paths, "one", "gone").await;
        // The preference file already holds an unrelated setting and a default
        // this provider no longer offers. A failure between the temporary file
        // and the rename must leave every byte of it in place.
        let cli_path = paths.layout().config_file("cli.json");
        std::fs::write(&cli_path, r#"{"model":"one::already-gone","theme":"dark"}"#).unwrap();
        let before = std::fs::read(&cli_path).unwrap();
        config::FAIL_PREFERENCE_COMMIT.with(|flag| flag.set(true));

        let error = handle("/model refresh", &paths, &mut session, &mut answers(&["2"]))
            .await
            .unwrap_err();

        let message = format!("{error:#}");
        assert!(
            message.contains("previous model list and selection were restored"),
            "{message}"
        );
        assert_eq!(
            paths.read_config().unwrap().providers[0]
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["keep", "gone"],
            "the saved list is restored"
        );
        assert_eq!(
            session.binding_state().model,
            "gone",
            "the session is restored"
        );
        assert_eq!(
            std::fs::read(&cli_path).unwrap(),
            before,
            "the preference file survives the failed commit"
        );
        assert_eq!(
            config::default_model(&paths),
            Some(("one".into(), "already-gone".into()))
        );
        let leftovers: Vec<_> = std::fs::read_dir(&paths.data_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
        session.close().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn refreshing_another_provider_replaces_its_default_without_switching() {
        let (base, server) = listing_fixture(json!({"data": [{"id": "fresh"}]})).await;
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager
            .add_provider(refresh_provider_config(
                "one",
                &format!("{base}/v1"),
                &[("current", true)],
            ))
            .unwrap();
        manager
            .add_provider(refresh_provider_config(
                "two",
                &format!("{base}/v1"),
                &[("old", true)],
            ))
            .unwrap();
        config::save_default_model(&paths, "two", "old").unwrap();
        let mut session = open_refresh_session(&paths, "one", "current").await;

        handle(
            "/provider refresh two",
            &paths,
            &mut session,
            &mut answers(&["1"]),
        )
        .await
        .unwrap();

        assert_eq!(
            session.binding_state().provider_id,
            "one",
            "another provider stays unselected"
        );
        assert_eq!(session.binding_state().model, "current");
        let saved = paths.read_config().unwrap();
        let provider = saved.providers.iter().find(|p| p.id == "two").unwrap();
        assert_eq!(
            provider
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["fresh"]
        );
        assert_eq!(
            config::default_model(&paths),
            Some(("two".into(), "fresh".into()))
        );
        session.close().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn refresh_arguments_are_validated_before_querying() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut manager = ConfigManager::new(paths.data_dir.clone());
        manager
            .add_provider(refresh_provider_config(
                "one",
                "http://127.0.0.1:1/v1",
                &[("model-a", true)],
            ))
            .unwrap();
        let mut session = open_refresh_session(&paths, "one", "model-a").await;
        let mut input = answers(&[]);

        let error = handle(
            "/provider refresh one extra",
            &paths,
            &mut session,
            &mut input,
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("Usage: /provider refresh [ID]"),
            "{error:#}"
        );
        let error = handle("/model refresh extra", &paths, &mut session, &mut input)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("Usage: /model refresh"),
            "{error:#}"
        );
        let error = handle(
            "/provider refresh missing",
            &paths,
            &mut session,
            &mut input,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("is not saved"), "{error:#}");
        assert_eq!(
            paths
                .read_config()
                .unwrap()
                .providers
                .iter()
                .find(|p| p.id == "one")
                .unwrap()
                .models
                .len(),
            1,
            "failed commands never write"
        );
        session.close().await.unwrap();
    }

    #[test]
    fn refresh_endpoint_requires_one_complete_transport() {
        let mut provider = config::provider_template("model-a");
        provider.id = "one".into();
        provider.provider_type = "openai".into();
        provider.base_url = "http://127.0.0.1:1/v1".into();
        assert_eq!(
            refresh_endpoint(&provider).unwrap(),
            ("http://127.0.0.1:1/v1".into(), "openai")
        );
        provider.models[0].api = Some("anthropic-messages".into());
        assert_eq!(refresh_endpoint(&provider).unwrap().1, "anthropic");
        provider
            .models
            .insert(0, config::provider_template("model-b").models.remove(0));
        let error = refresh_endpoint(&provider).unwrap_err();
        assert!(error.to_string().contains("several protocols"), "{error:#}");

        provider.models.clear();
        provider.base_url.clear();
        let error = refresh_endpoint(&provider).unwrap_err();
        assert!(error.to_string().contains("own address"), "{error:#}");
    }

    #[test]
    fn refresh_credentials_follow_the_saved_precedence() {
        let env = "DCL_REFRESH_CREDENTIAL_FIXTURE";
        std::env::set_var(env, "from-environment");
        let mut provider = config::provider_template("fixture-model");
        provider.settings.insert("apiKeyEnv".into(), json!(env));
        provider.api_key = Some("from-config".into());
        assert_eq!(provider_api_key(&provider).unwrap(), "from-environment");
        std::env::remove_var(env);
        let error = provider_api_key(&provider).unwrap_err().to_string();
        assert!(
            error.contains(env),
            "the variable name is reported: {error}"
        );
        assert!(!error.contains("from-environment"), "{error}");
        assert!(!error.contains("from-config"), "{error}");

        let builtin = "dcl-refresh-inline-fixture";
        let builtin_env =
            deepseek_code_core::native_engine::provider_runtime::credential_env(builtin);
        std::env::remove_var(&builtin_env);
        let mut provider = config::provider_template("fixture-model");
        provider.settings.insert("builtinId".into(), json!(builtin));
        provider.api_key = Some("from-config".into());
        assert_eq!(provider_api_key(&provider).unwrap(), "from-config");
        provider.api_key = None;
        let error = provider_api_key(&provider).unwrap_err().to_string();
        assert!(error.contains(&builtin_env), "{error}");
    }

    async fn config_test_session(paths: &RuntimePaths) -> Session {
        let mut provider = config::provider_template("model-a");
        provider.id = "one".into();
        provider.api_key = Some("fixture-only".into());
        ConfigManager::new(paths.data_dir.clone())
            .add_provider(provider)
            .unwrap();
        let cli = Cli::parse_from(["dcl"]);
        Session::open(&cli, paths, select(paths, "one", "model-a").unwrap(), None)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn search_config_interactive_and_quick_forms_save_masked_values() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut session = config_test_session(&paths).await;

        // Step 1 keeps the provider, step 2 stores the key, step 3 takes a typed model.
        let mut input = answers(&["", "sk-search-fixture", "deepseek-pro"]);
        handle("/search-config", &paths, &mut session, &mut input)
            .await
            .unwrap();
        let saved = paths.read_config().unwrap().deepseek_search;
        assert_eq!(saved.api_key, "sk-search-fixture");
        assert_eq!(saved.base_url, "https://api.deepseek.com/anthropic/v1");
        assert_eq!(saved.model, "deepseek-pro");
        assert!(saved.provider.is_none(), "blank keeps the unset provider");
        let summary = search_summary(&saved);
        assert!(summary.contains("DeepSeek"), "{summary}");
        assert!(summary.contains("[set]"), "{summary}");
        assert!(!summary.contains("sk-search-fixture"), "{summary}");
        assert_eq!(search_status(&saved), "configured (deepseek: deepseek-pro)");

        let mut empty = answers(&[]);
        handle(
            "/config search api_key quick-key",
            &paths,
            &mut session,
            &mut empty,
        )
        .await
        .unwrap();
        // A base URL typed at step 1 keeps the current effective provider.
        let mut interactive = answers(&["https://search.example/v1", "", ""]);
        handle("/config search", &paths, &mut session, &mut interactive)
            .await
            .unwrap();
        let saved = paths.read_config().unwrap().deepseek_search;
        assert_eq!(saved.api_key, "quick-key");
        assert_eq!(saved.base_url, "https://search.example/v1");
        assert_eq!(saved.provider.as_deref(), Some("deepseek"));
        assert_eq!(saved.model, "deepseek-pro", "blank keeps the current model");

        assert!(handle(
            "/config search base_url ftp://example.com",
            &paths,
            &mut session,
            &mut empty
        )
        .await
        .is_err());
        assert_eq!(
            paths.read_config().unwrap().deepseek_search.base_url,
            "https://search.example/v1",
            "a rejected base URL keeps the saved value"
        );

        handle(
            "/config search provider OpenAI",
            &paths,
            &mut session,
            &mut empty,
        )
        .await
        .unwrap();
        assert_eq!(
            paths
                .read_config()
                .unwrap()
                .deepseek_search
                .provider
                .as_deref(),
            Some("openai")
        );
        handle(
            "/search-config provider anthropic",
            &paths,
            &mut session,
            &mut empty,
        )
        .await
        .unwrap();
        assert!(handle(
            "/config search provider gemini",
            &paths,
            &mut session,
            &mut empty
        )
        .await
        .is_err());
        assert_eq!(
            paths
                .read_config()
                .unwrap()
                .deepseek_search
                .provider
                .as_deref(),
            Some("anthropic"),
            "a rejected provider keeps the saved value"
        );

        handle("/config search clear", &paths, &mut session, &mut empty)
            .await
            .unwrap();
        let cleared = paths.read_config().unwrap().deepseek_search;
        assert!(cleared.api_key.is_empty());
        assert_eq!(search_status(&cleared), "not configured");
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn search_config_rejects_whitespace_keys_and_retries() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut session = config_test_session(&paths).await;

        // Step 1 keeps the provider, then two keys are tried at step 2.
        let mut input = answers(&["", "sk-bad key", "sk-good-key", ""]);
        handle("/search-config", &paths, &mut session, &mut input)
            .await
            .unwrap();
        assert_eq!(
            paths.read_config().unwrap().deepseek_search.api_key,
            "sk-good-key",
            "a key with whitespace is rejected and the next answer is used"
        );

        let mut invalid = answers(&["", "a b", "c\td", "e f"]);
        assert!(handle("/search-config", &paths, &mut session, &mut invalid)
            .await
            .is_err());
        assert_eq!(
            paths.read_config().unwrap().deepseek_search.api_key,
            "sk-good-key",
            "three invalid keys save nothing"
        );

        let mut invalid = answers(&["gemini", "1.5", "nope"]);
        assert!(handle("/search-config", &paths, &mut session, &mut invalid)
            .await
            .is_err());
        let saved = paths.read_config().unwrap().deepseek_search;
        assert!(
            saved.provider.is_none(),
            "three invalid providers save nothing"
        );
        assert_eq!(saved.api_key, "sk-good-key");
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn search_config_presets_switch_provider_and_default_model() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut session = config_test_session(&paths).await;
        let mut empty = answers(&[]);
        handle(
            "/config search api_key deepseek-key",
            &paths,
            &mut session,
            &mut empty,
        )
        .await
        .unwrap();
        handle(
            "/config search model deepseek-v4-pro",
            &paths,
            &mut session,
            &mut empty,
        )
        .await
        .unwrap();

        // OpenAI preset: a blank model picks the new provider's first preset,
        // and an invalid number is retried.
        let mut input = answers(&["2", "openai-key", "9", "1"]);
        handle("/search-config", &paths, &mut session, &mut input)
            .await
            .unwrap();
        let saved = paths.read_config().unwrap().deepseek_search;
        assert_eq!(saved.provider.as_deref(), Some("openai"));
        assert_eq!(saved.base_url, "https://api.openai.com/v1");
        assert_eq!(saved.api_key, "openai-key");
        assert_eq!(saved.model, "gpt-5-mini");

        // Anthropic by name, second preset model by number, blank key kept.
        let mut input = answers(&["anthropic", "", "2"]);
        handle("/search-config", &paths, &mut session, &mut input)
            .await
            .unwrap();
        let saved = paths.read_config().unwrap().deepseek_search;
        assert_eq!(saved.provider.as_deref(), Some("anthropic"));
        assert_eq!(saved.base_url, "https://api.anthropic.com");
        assert_eq!(saved.api_key, "openai-key");
        assert_eq!(saved.model, "claude-sonnet-4-5");

        // Back to DeepSeek by number, first preset model.
        let mut input = answers(&["1", "", "1"]);
        handle("/search-config", &paths, &mut session, &mut input)
            .await
            .unwrap();
        let saved = paths.read_config().unwrap().deepseek_search;
        assert_eq!(saved.provider.as_deref(), Some("deepseek"));
        assert_eq!(saved.base_url, "https://api.deepseek.com/anthropic/v1");
        assert_eq!(saved.api_key, "openai-key");
        assert_eq!(saved.model, "deepseek-flash");
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn search_config_custom_url_and_direct_url_choose_the_protocol() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut session = config_test_session(&paths).await;

        // Option 4 asks for the URL and then the protocol.
        let mut input = answers(&[
            "4",
            "https://gateway.example/search",
            "2",
            "gateway-key",
            "1",
        ]);
        handle("/search-config", &paths, &mut session, &mut input)
            .await
            .unwrap();
        let saved = paths.read_config().unwrap().deepseek_search;
        assert_eq!(saved.provider.as_deref(), Some("openai"));
        assert_eq!(saved.base_url, "https://gateway.example/search");
        assert_eq!(saved.api_key, "gateway-key");
        assert_eq!(saved.model, "gpt-5-mini");

        // A direct URL infers a known host.
        let mut input = answers(&["https://api.anthropic.com", "", ""]);
        handle("/search-config", &paths, &mut session, &mut input)
            .await
            .unwrap();
        let saved = paths.read_config().unwrap().deepseek_search;
        assert_eq!(saved.provider.as_deref(), Some("anthropic"));
        assert_eq!(saved.base_url, "https://api.anthropic.com");
        assert_eq!(saved.api_key, "gateway-key");
        assert_eq!(saved.model, "claude-haiku-4-5");

        // Option 4 defaults the protocol to the current effective provider.
        let mut input = answers(&["4", "https://gateway.example/messages", "", "", "3"]);
        handle("/search-config", &paths, &mut session, &mut input)
            .await
            .unwrap();
        let saved = paths.read_config().unwrap().deepseek_search;
        assert_eq!(saved.provider.as_deref(), Some("anthropic"));
        assert_eq!(saved.base_url, "https://gateway.example/messages");
        assert_eq!(saved.model, "claude-opus-4-6");
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn search_config_direct_url_accepts_uppercase_scheme() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut session = config_test_session(&paths).await;

        // A pasted URL counts as a direct URL even when its scheme is
        // uppercase, and the saved value keeps the original casing.
        let mut input = answers(&["HTTPS://api.openai.com/v1", "", ""]);
        handle("/search-config", &paths, &mut session, &mut input)
            .await
            .unwrap();
        let saved = paths.read_config().unwrap().deepseek_search;
        assert_eq!(saved.base_url, "HTTPS://api.openai.com/v1");
        assert_eq!(saved.provider.as_deref(), Some("openai"));
        assert_eq!(saved.model, "gpt-5-mini");
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn search_config_blank_answers_keep_current_values() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut session = config_test_session(&paths).await;
        let mut input = answers(&[]);
        for command in [
            "/config search provider openai",
            "/config search base_url https://api.openai.com/v1",
            "/config search model gpt-5.1",
            "/config search api_key keep-key",
        ] {
            handle(command, &paths, &mut session, &mut input)
                .await
                .unwrap();
        }
        let before = paths.read_config().unwrap().deepseek_search;
        let mut blank = answers(&["", "", ""]);
        handle("/search-config", &paths, &mut session, &mut blank)
            .await
            .unwrap();
        let after = paths.read_config().unwrap().deepseek_search;
        assert_eq!(after.provider, before.provider);
        assert_eq!(after.base_url, before.base_url);
        assert_eq!(after.model, before.model);
        assert_eq!(after.api_key, before.api_key);
        assert_eq!(after.model, "gpt-5.1");
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn search_config_quick_form_rejects_whitespace_keys_without_saving() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut session = config_test_session(&paths).await;
        let mut input = answers(&[]);

        handle(
            "/config search api_key sk-good-key",
            &paths,
            &mut session,
            &mut input,
        )
        .await
        .unwrap();
        for invalid in [
            "/config search api_key \"bad key\"",
            "/config search api_key bad\tkey",
        ] {
            assert!(handle(invalid, &paths, &mut session, &mut input)
                .await
                .is_err());
        }
        assert_eq!(
            paths.read_config().unwrap().deepseek_search.api_key,
            "sk-good-key",
            "a rejected quick key keeps the saved value"
        );
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn shell_config_switches_to_brush_and_back_to_bash() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut session = config_test_session(&paths).await;
        let mut input = answers(&[]);

        handle("/config shell brush", &paths, &mut session, &mut input)
            .await
            .unwrap();
        let loaded = deepseek_code_core::services::shell_settings::load(&paths.data_dir).unwrap();
        assert_eq!(loaded.tool_default, "brush");
        assert_eq!(shell_status(&paths.data_dir), "brush (built-in)");

        let mut prompt = answers(&["git-bash"]);
        handle("/config shell", &paths, &mut session, &mut prompt)
            .await
            .unwrap();
        let loaded = deepseek_code_core::services::shell_settings::load(&paths.data_dir).unwrap();
        assert_eq!(loaded.tool_default, "bash");

        handle("/config shell brush", &paths, &mut session, &mut input)
            .await
            .unwrap();
        if cfg!(windows) {
            assert!(handle("/config shell bash", &paths, &mut session, &mut input)
                .await
                .is_err());
        }
        handle("/config shell git-bash", &paths, &mut session, &mut input)
            .await
            .unwrap();
        let loaded = deepseek_code_core::services::shell_settings::load(&paths.data_dir).unwrap();
        assert_eq!(loaded.tool_default, "bash");
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn assistant_name_quick_and_menu_forms_share_the_saved_name() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut session = config_test_session(&paths).await;
        let mut input = answers(&[]);
        let name = || assistant_name::load(&paths.data_dir).unwrap();
        handle("/config assistant-name 编程  助手", &paths, &mut session, &mut input).await.unwrap();
        handle("/config assistant_name", &paths, &mut session, &mut input).await.unwrap();
        assert_eq!(name(), "编程  助手");
        handle("/config assistant_name Test_Name", &paths, &mut session, &mut input).await.unwrap();
        assert_eq!(name(), "Test_Name");
        let mut menu = answers(&["assistant_name", "我的 助手", "assistant-name", "", "done"]);
        handle("/config", &paths, &mut session, &mut menu).await.unwrap();
        assert_eq!(name(), "我的 助手");
        handle("/config assistant_name clear", &paths, &mut session, &mut input).await.unwrap();
        assert_eq!(name(), assistant_name::DEFAULT);
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn presentation_settings_round_trip_through_config_and_apply_immediately() {
        use crate::terminal::presentation::{self, Presentation};
        let _settings = presentation::scoped(false, false);
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut session = config_test_session(&paths).await;
        let mut input = answers(&[]);
        assert_eq!(Presentation::load(&paths).unwrap(), Presentation::default());
        paths.set_user_setting("editorMode", "vim".into()).unwrap();
        for (command, e_ink, compact) in [
            ("/config color-scheme e-ink", true, false),
            ("/config tool-display compact", true, true),
            ("/config color-scheme default", false, true),
            ("/config tool-display default", false, false),
        ] {
            handle(command, &paths, &mut session, &mut input)
                .await
                .unwrap();
            let expected = Presentation { e_ink, compact };
            assert_eq!(presentation::current(), expected);
            assert_eq!(Presentation::load(&paths).unwrap(), expected);
            assert_eq!(paths.user_settings().unwrap()["editorMode"], "vim");
        }
        let saved = paths.user_settings().unwrap();
        assert_eq!(saved["colorScheme"], "default");
        assert_eq!(saved["toolDisplay"], "default");
        for command in ["/config tool-display e-ink", "/config color-scheme compact"] {
            assert!(handle(command, &paths, &mut session, &mut input)
                .await
                .is_err());
            assert_eq!(paths.user_settings().unwrap(), saved);
            assert_eq!(presentation::current(), Presentation::default());
        }
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn memory_switches_in_text_settings_use_the_saved_config() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut session = config_test_session(&paths).await;
        let mut input = answers(&["memory global off", "memory team on", "done"]);
        handle("/config", &paths, &mut session, &mut input).await.unwrap();
        handle("/config memory profile off", &paths, &mut session, &mut input).await.unwrap();
        assert_eq!(memory_status(&paths, &session.id, Some("profile")).unwrap(), "profile: false");
        assert!(handle("/config memory team invalid", &paths, &mut session, &mut input).await.is_err());
        assert_eq!(config::memory_switches(&paths).unwrap(), serde_json::json!({
            "global_enabled": false, "project_enabled": true, "team_enabled": true, "session_enabled": true, "profile_enabled": false,
        }));
        assert!(memory_status(&paths, &session.id, None).unwrap().contains("no bound team"));
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn fetch_proxy_quick_and_interactive_forms_save_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut session = config_test_session(&paths).await;
        let proxy = || paths.read_config().unwrap().web_fetch.proxy;
        let mut input = answers(&[]);

        handle(
            "/config fetch-proxy http://127.0.0.1:10808",
            &paths,
            &mut session,
            &mut input,
        )
        .await
        .unwrap();
        assert_eq!(proxy().as_deref(), Some("http://127.0.0.1:10808"));
        handle(
            "/config fetch-proxy clear",
            &paths,
            &mut session,
            &mut input,
        )
        .await
        .unwrap();
        assert_eq!(proxy(), None);

        let mut prompt = answers(&["http://127.0.0.1:10809"]);
        handle("/config fetch-proxy", &paths, &mut session, &mut prompt)
            .await
            .unwrap();
        assert_eq!(proxy().as_deref(), Some("http://127.0.0.1:10809"));

        let mut prompt = answers(&["off"]);
        handle("/config fetch-proxy", &paths, &mut session, &mut prompt)
            .await
            .unwrap();
        assert_eq!(proxy(), None);

        handle(
            "/config fetch-proxy http://127.0.0.1:10810",
            &paths,
            &mut session,
            &mut input,
        )
        .await
        .unwrap();
        let mut prompt = answers(&["socks5://127.0.0.1:1080", "http://127.0.0.1:10811"]);
        handle("/config fetch-proxy", &paths, &mut session, &mut prompt)
            .await
            .unwrap();
        assert_eq!(
            proxy().as_deref(),
            Some("http://127.0.0.1:10811"),
            "a retry replaces the rejected answer"
        );

        let mut invalid = answers(&["socks5://a", "socks5://b", "socks5://c"]);
        assert!(
            handle("/config fetch-proxy", &paths, &mut session, &mut invalid)
                .await
                .is_err()
        );
        assert_eq!(
            proxy().as_deref(),
            Some("http://127.0.0.1:10811"),
            "three invalid answers save nothing"
        );
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn config_fetch_playwright_toggles_and_persists_setting() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().to_path_buf()).unwrap();
        let mut session = config_test_session(&paths).await;
        let mut input = answers(&[]);

        assert!(
            deepseek_code_core::config::web_fetch::load_settings(&paths.data_dir)
                .unwrap()
                .playwright_fallback
        );
        handle("/config fetch-playwright off", &paths, &mut session, &mut input)
            .await
            .unwrap();
        assert!(
            !deepseek_code_core::config::web_fetch::load_settings(&paths.data_dir)
                .unwrap()
                .playwright_fallback
        );
        handle("/config fetch-playwright on", &paths, &mut session, &mut input)
            .await
            .unwrap();
        assert!(
            deepseek_code_core::config::web_fetch::load_settings(&paths.data_dir)
                .unwrap()
                .playwright_fallback
        );
        assert!(
            handle("/config fetch-playwright maybe", &paths, &mut session, &mut input)
                .await
                .is_err()
        );
        session.close().await.unwrap();
    }
}

fn memory_status(paths: &RuntimePaths, session: &str, scope: Option<&str>) -> Result<String> {
    let switches = config::memory_switches(paths)?;
    let mut status = match scope {
        Some(scope) => format!("{scope}: {}", switches[format!("{scope}_enabled")]),
        None => switches.to_string(),
    };
    if matches!(scope, None | Some("team")) && switches["team_enabled"] == true
        && deepseek_code_core::services::teams::team_for_session(&paths.data_dir, session)?.is_none()
    {
        status.push_str(" (no bound team)");
    }
    Ok(status)
}

async fn settings_menu(
    argument: &str,
    paths: &RuntimePaths,
    session: &mut Session,
    input: &mut TerminalInput,
) -> Result<()> {
    let mut direct = if argument.is_empty() {
        None
    } else {
        Some(argument.to_owned())
    };
    loop {
        let interactive = direct.is_none();
        let choice = if let Some(argument) = direct.take() {
            argument
        } else {
            let display = crate::display_commands::load(session)?;
            let saved = paths.read_config()?;
            let presentation = crate::terminal::presentation::Presentation::load(paths)?;
            command_eprintln!(
                "Language: {} (auto|en|zh) · Color scheme: {} (default|e-ink) · Tool display: {} (default|compact)",
                deepseek_code_core::config::ui_language::display_value(saved.language.as_deref()),
                presentation.color_scheme(),
                presentation.tool_display()
            );
            command_eprintln!("Settings | {}\nProvider: {} | Model: {}\nSearch: {} | WebFetch proxy: {} | Shell: {}\nPermissions: {} | Theme: {} | Color: {} | Focus: {} | Renderer: {}\nprovider | model | language | permissions | theme | color | color-scheme | tool-display | focus | output-style | statusline | tui | effort | autocompact | compact-reminder | search | fetch-proxy | shell\nChoose a setting, or enter done to return.", paths.data_dir.display(), session.binding_state().provider_id, session.binding_state().model, search_status(&saved.deepseek_search), fetch_proxy_status(&saved.web_fetch), shell_status(&paths.data_dir), session.permission_mode(), display.theme, display.color, display.focus, display.tui);
            command_eprintln!("Assistant name: {}\n{} [NAME|clear]", assistant_name::load(&paths.data_dir)?, assistant_name::KEY);
            command_eprintln!("Memory prompt switches: {}\nmemory [global|project|team|session|profile [on|off]]", memory_status(paths, &session.id, None)?);
            ask(input, "Setting").await?
        };
        if matches!(choice.as_str(), "" | "done" | "exit") {
            return Ok(());
        }
        let (setting, value) = choice
            .split_once(char::is_whitespace)
            .unwrap_or((&choice, ""));
        let setting = if setting == "assistant-name" { assistant_name::KEY } else { setting };
        if let Some(field) = setting.strip_prefix("superAgent.agents.") {
            deepseek_code_core::super_agent::SuperAgentConfig::set_member(
                &crate::services::context(paths)?,
                field,
                value,
            )?;
            command_eprintln!("Updated {setting}");
            if interactive {
                continue;
            }
            return Ok(());
        }
        ensure!(
            [
                "provider",
                "model",
                "language",
                "permissions",
                "theme",
                "color-scheme",
                "tool-display",
                "color",
                "focus",
                "output-style",
                "statusline",
                "tui",
                "effort",
                "autocompact",
                "compact-reminder",
                "compact-min",
                "search",
                "fetch-proxy",
                "fetch-playwright",
                "shell",
                assistant_name::KEY,
                "memory",
            ]
            .contains(&setting),
            "Unknown setting"
        );
        let value = if value.trim().is_empty()
            && !matches!(setting, "provider" | "model" | "search" | "fetch-proxy" | "fetch-playwright" | "shell" | "memory" | assistant_name::KEY)
        {
            ask(
                input,
                &format!("{setting} value (blank uses command default)"),
            )
            .await?
        } else {
            value.trim().to_owned()
        };
        if matches!(setting, "provider" | "model") {
            Box::pin(handle(
                &format!("/{setting} {value}"),
                paths,
                session,
                input,
            ))
            .await?;
        } else if setting == "language" {
            let saved_value = set_language(paths, &value)?;
            command_eprintln!("Language: {saved_value}");
        } else if matches!(setting, "color-scheme" | "tool-display") {
            crate::terminal::presentation::set(paths, setting, &value)?;
        } else if setting == "memory" {
            let words = value.split_whitespace().collect::<Vec<_>>();
            match words.as_slice() {
                [] => command_eprintln!("{}", memory_status(paths, &session.id, None)?),
                [scope] | [scope, "on" | "off"] if matches!(*scope, "global" | "project" | "team" | "session" | "profile") => {
                    if let Some(state) = words.get(1) {
                        config::set_memory_switch(paths, scope, *state == "on")?;
                    }
                    command_eprintln!("{}", memory_status(paths, &session.id, Some(scope))?);
                }
                _ => bail!("Usage: /config memory [global|project|team|session|profile [on|off]]"),
            }
        } else if setting == assistant_name::KEY {
            let argument = (!interactive || !value.is_empty()).then_some(value.as_str());
            configure_assistant_name(paths, input, argument).await?;
        } else if setting == "search" {
            search_config(&value, paths, input).await?;
        } else if setting == "fetch-proxy" {
            fetch_proxy(&value, paths, input).await?;
        } else if setting == "fetch-playwright" {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                let enabled = deepseek_code_core::config::web_fetch::load_settings(&paths.data_dir)?
                    .effective_playwright_fallback();
                command_eprintln!("WebFetch Playwright fallback: {}", if enabled { "on" } else { "off" });
            } else {
                let enabled = match trimmed.to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" => true,
                    "off" | "false" | "0" => false,
                    _ => bail!("Usage: /config fetch-playwright [on|off]"),
                };
                deepseek_code_core::config::web_fetch::set_playwright_fallback(&paths.data_dir, enabled)?;
                command_eprintln!("WebFetch Playwright fallback: {}", if enabled { "on" } else { "off" });
            }
        } else if setting == "shell" {
            configure_shell(&value, paths, input).await?;
        } else if setting == "statusline" {
            crate::statusline_commands::handle(&value, session, input).await?;
        } else if setting == "permissions" {
            if value.is_empty() {
                command_eprintln!("Permission mode: {}", session.permission_mode());
            } else {
                session.set_permission_mode(&value).await?;
            }
        } else if matches!(setting, "effort" | "autocompact" | "compact-reminder" | "compact-min") {
            crate::session_commands::handle(&format!("/{setting}"), &value, paths, session).await?;
        } else {
            crate::display_commands::handle(&format!("/{setting}"), &value, paths, session).await?;
        }
        if !interactive {
            return Ok(());
        }
    }
}

fn format_model_picker_entry(
    provider_id: &str,
    model: &deepseek_code_core::config::ModelConfig,
    effort: &str,
    is_current: bool,
) -> crate::terminal::picker::Entry {
    let base = format!("{provider_id}:{}({effort})", model.id);
    crate::terminal::picker::Entry {
        title: if is_current {
            format!("{base} \u{2714}")
        } else {
            base
        },
        detail: if model.name.is_empty() || model.name == model.id {
            String::new()
        } else {
            model.name.clone()
        },
    }
}

fn filtered_position(
    entries: &[crate::terminal::picker::Entry],
    query: &str,
    target_entry: usize,
) -> usize {
    let q = query.to_lowercase();
    entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            q.is_empty()
                || entry.title.to_lowercase().contains(&q)
                || entry.detail.to_lowercase().contains(&q)
        })
        .position(|(idx, _)| idx == target_entry)
        .unwrap_or(0)
}

#[cfg(test)]
mod model_picker_tests {
    use super::*;
    use deepseek_code_core::config::ModelConfig;

    fn model(id: &str, name: &str) -> ModelConfig {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": name,
            "enabled": true,
            "supports_tools": true,
            "supports_streaming": true
        }))
        .unwrap()
    }

    #[test]
    fn model_picker_entry_formats_provider_model_effort_and_checkmark() {
        let astra = model("gpt-6.2-astra", "gpt-6.2-astra");
        let current = format_model_picker_entry("java-llm-proxy", &astra, "default", true);
        assert_eq!(current.title, "java-llm-proxy:gpt-6.2-astra(default) \u{2714}");
        assert!(current.detail.is_empty());

        let high = format_model_picker_entry("java-llm-proxy", &astra, "high", false);
        assert_eq!(high.title, "java-llm-proxy:gpt-6.2-astra(high)");

        let named = model("deepseek-chat", "DeepSeek Chat");
        let other = format_model_picker_entry("deepseek", &named, "medium", false);
        assert_eq!(other.title, "deepseek:deepseek-chat(medium)");
        assert_eq!(other.detail, "DeepSeek Chat");
    }

    #[test]
    fn model_picker_filtered_position_tracks_selected_entry_across_effort_redraws() {
        let entries = vec![
            format_model_picker_entry("deepseek", &model("deepseek-chat", ""), "default", false),
            format_model_picker_entry("java-llm-proxy", &model("gpt-6.2-astra", ""), "default", true),
            format_model_picker_entry("java-llm-proxy", &model("gpt-5", ""), "default", false),
        ];
        // Searching "java-llm-proxy" filters to entries [1, 2]; entry 2 is at filtered index 1.
        assert_eq!(filtered_position(&entries, "java-llm-proxy", 1), 0);
        assert_eq!(filtered_position(&entries, "java-llm-proxy", 2), 1);
        assert_eq!(filtered_position(&entries, "astra", 1), 0);
        assert_eq!(filtered_position(&entries, "", 2), 2);
    }
}
