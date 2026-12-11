use super::{Protocol, ThirdPartyModel, ThirdPartyProvider};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Provider {
    id: String,
    name: String,
    api: Option<String>,
    npm: Option<String>,
    #[serde(default)]
    env: Vec<String>,
    doc: Option<String>,
    models: BTreeMap<String, Model>,
}

#[derive(Deserialize)]
struct Model {
    id: String,
    name: String,
    limit: Option<Limit>,
    #[serde(default)]
    modalities: Modalities,
    #[serde(default)]
    reasoning: bool,
    #[serde(default)]
    tool_call: bool,
}

#[derive(Deserialize)]
struct Limit {
    context: Option<u32>,
    output: Option<u32>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Modalities {
    input: Vec<String>,
    output: Vec<String>,
}

fn protocol(npm: Option<&str>) -> Option<Protocol> {
    Some(match npm.unwrap_or_default() {
        "@ai-sdk/anthropic" => Protocol::AnthropicMessages,
        "@ai-sdk/google" => Protocol::GoogleGenerativeAi,
        "@ai-sdk/openai" => Protocol::OpenaiResponses,
        // These require a vendor endpoint, signing, or gateway SDK rather than
        // an ordinary API key and OpenAI-compatible base URL.
        "@ai-sdk/azure"
        | "@ai-sdk/amazon-bedrock"
        | "@ai-sdk/cohere"
        | "@ai-sdk/gateway"
        | "ai-gateway-provider"
        | "merge-gateway-ai-sdk-provider"
        | "gitlab-ai-provider"
        | "watsonx-ai-provider"
        | "@jerome-benoit/sap-ai-provider-v2"
        | "@qvac/ai-sdk-provider" => return None,
        vertex if vertex.starts_with("@ai-sdk/google-vertex") => return None,
        // Includes @ai-sdk/openai-compatible and third-party wrappers for the
        // same wire protocol (e.g. OpenRouter) advertising an explicit API.
        _ => Protocol::OpenaiCompletions,
    })
}

pub(super) fn providers(bytes: &[u8]) -> Result<Vec<ThirdPartyProvider>> {
    let raw: BTreeMap<String, Provider> =
        serde_json::from_slice(bytes).context("Invalid models.dev catalog JSON")?;
    Ok(raw
        .into_values()
        .filter_map(|p| {
            let base_url = p.api.filter(|s| !s.trim().is_empty())?;
            let protocol = protocol(p.npm.as_deref())?;
            let mut models: Vec<_> = p
                .models
                .into_values()
                .filter(|m| m.modalities.output.iter().any(|kind| kind == "text"))
                .map(|m| ThirdPartyModel {
                    id: m.id,
                    name: m.name,
                    context: m.limit.as_ref().and_then(|l| l.context),
                    max_output: m.limit.and_then(|l| l.output),
                    input_image: m.modalities.input.iter().any(|kind| kind == "image"),
                    reasoning: m.reasoning,
                    tool_call: m.tool_call,
                })
                .collect();
            models.sort_unstable_by(|a, b| a.id.cmp(&b.id));
            Some(ThirdPartyProvider {
                id: p.id,
                name: p.name,
                base_url,
                protocol,
                key_env: p.env.into_iter().next(),
                doc: p.doc,
                models,
            })
        })
        .collect())
}
