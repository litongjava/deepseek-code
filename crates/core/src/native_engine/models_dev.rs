//! Shared discovery catalog for third-party providers. Loading it never contacts a provider.
use super::provider_manager::ApiFormat;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

mod cache;
mod parse;
#[cfg(test)]
mod tests;

pub use cache::load;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Catalog {
    pub providers: Vec<ThirdPartyProvider>,
    /// Unix seconds of the last successful fetch or revalidation.
    pub fetched_at: u64,
    /// A refresh failed and this is the last usable snapshot.
    pub stale: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ThirdPartyProvider {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub protocol: Protocol,
    /// Suggested environment variable name, never its value.
    pub key_env: Option<String>,
    pub doc: Option<String>,
    pub models: Vec<ThirdPartyModel>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ThirdPartyModel {
    pub id: String,
    pub name: String,
    pub context: Option<u32>,
    pub max_output: Option<u32>,
    pub input_image: bool,
    pub reasoning: bool,
    pub tool_call: bool,
}

/// Serializes as the wire protocol stored in `ModelConfig.api`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
    OpenaiCompletions,
    OpenaiResponses,
    AnthropicMessages,
    GoogleGenerativeAi,
}

impl Protocol {
    pub fn wire_protocol(self) -> &'static str {
        match self {
            Self::OpenaiCompletions => "openai-completions",
            Self::OpenaiResponses => "openai-responses",
            Self::AnthropicMessages => "anthropic-messages",
            Self::GoogleGenerativeAi => "google-generative-ai",
        }
    }

    /// `ProviderConfig.provider_type` (also used by the CLI protocol selector).
    pub fn provider_type(self) -> &'static str {
        match self {
            Self::OpenaiCompletions => "openai",
            Self::OpenaiResponses => "responses",
            Self::AnthropicMessages => "anthropic",
            Self::GoogleGenerativeAi => "gemini",
        }
    }

    pub fn api_format(self) -> ApiFormat {
        match self {
            Self::AnthropicMessages => ApiFormat::Anthropic,
            _ => ApiFormat::OpenAI,
        }
    }
}

fn host(value: &str) -> Option<String> {
    let url = if value.contains("://") {
        reqwest::Url::parse(value)
    } else {
        reqwest::Url::parse(&format!("https://{value}"))
    };
    Some(
        url.ok()?
            .host_str()?
            .trim_end_matches('.')
            .to_ascii_lowercase(),
    )
}

/// Exclude provider IDs, host names or base URLs. Host matching is exact and
/// ignores case, scheme, port and path; it does not hide sibling subdomains.
pub fn third_party(catalog: &Catalog, exclude: &HashSet<String>) -> Vec<ThirdPartyProvider> {
    let ids: HashSet<_> = exclude
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    let hosts: HashSet<_> = exclude.iter().filter_map(|s| host(s.trim())).collect();
    let mut providers: Vec<_> = catalog
        .providers
        .iter()
        .filter(|p| {
            !ids.contains(&p.id.to_ascii_lowercase())
                && !host(&p.base_url).is_some_and(|h| hosts.contains(&h))
        })
        .cloned()
        .collect();
    providers.sort_by_cached_key(|p| (p.name.to_lowercase(), p.id.clone()));
    providers
}
