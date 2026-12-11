use super::*;
use serde_json::{json, Value};

mod http;

// Field/model subset of https://models.dev/api.json. The OpenRouter limit is
// deliberately omitted. The upstream Google entry, like Cohere, has no API URL.
const FIXTURE: &str = include_str!("tests/api.json");

#[test]
fn maps_adapter_to_wire_protocol_provider_type_and_api_format() {
    let mut raw: Value = serde_json::from_str(FIXTURE).unwrap();
    raw["google"]["api"] = json!("https://generativelanguage.googleapis.com/v1beta");
    let providers = parse::providers(&serde_json::to_vec(&raw).unwrap()).unwrap();
    for (id, wire, provider_type, format) in [
        ("above", "openai-completions", "openai", ApiFormat::OpenAI),
        (
            "openrouter",
            "openai-completions",
            "openai",
            ApiFormat::OpenAI,
        ),
        (
            "minimax",
            "anthropic-messages",
            "anthropic",
            ApiFormat::Anthropic,
        ),
        ("infer", "openai-responses", "responses", ApiFormat::OpenAI),
        (
            "google",
            "google-generative-ai",
            "gemini",
            ApiFormat::OpenAI,
        ),
    ] {
        let p = providers.iter().find(|p| p.id == id).unwrap();
        assert_eq!(p.protocol.wire_protocol(), wire);
        assert_eq!(serde_json::to_value(p.protocol).unwrap(), wire);
        assert_eq!(p.protocol.provider_type(), provider_type);
        assert_eq!(p.protocol.api_format(), format);
    }
    let google = providers.iter().find(|p| p.id == "google").unwrap();
    assert_eq!(google.key_env.as_deref(), Some("GOOGLE_API_KEY"));
}

#[test]
fn skips_missing_api_and_dedicated_sdks_even_with_an_api_url() {
    let mut raw: Value = serde_json::from_str(FIXTURE).unwrap();
    for npm in [
        "@ai-sdk/azure",
        "@ai-sdk/google-vertex",
        "@ai-sdk/google-vertex/anthropic",
        "@ai-sdk/amazon-bedrock",
        "ai-gateway-provider",
        "@ai-sdk/cohere",
    ] {
        raw["cohere"]["npm"] = json!(npm);
        raw["cohere"]["api"] = json!("https://example.com/v1");
        let providers = parse::providers(&serde_json::to_vec(&raw).unwrap()).unwrap();
        assert!(
            !providers
                .iter()
                .any(|p| matches!(p.id.as_str(), "google" | "cohere" | "merge-gateway")),
            "{npm}"
        );
    }
}

#[test]
fn retains_all_text_models_sorted_by_id_and_optional_limits() {
    let providers = parse::providers(FIXTURE.as_bytes()).unwrap();
    let get = |id: &str| providers.iter().find(|p| p.id == id).unwrap();
    let minimax = get("minimax");
    assert_eq!(
        minimax.doc.as_deref(),
        Some("https://platform.minimax.io/docs/guides/quickstart")
    );
    assert_eq!(minimax.base_url, "https://api.minimax.io/anthropic/v1");
    let models = &minimax.models;
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "MiniMax-M2.1");
    assert!(!models[0].input_image);
    assert_eq!(models[1].name, "MiniMax-M3.1-Flash");
    assert!(models[1].input_image && models[1].reasoning && models[1].tool_call);
    assert_eq!(
        (models[1].context, models[1].max_output),
        (Some(1000000), Some(524288))
    );
    assert_eq!(get("nvidia").models.len(), 1);
    assert_eq!(get("nvidia").models[0].id, "moonshotai/kimi-k3.1-pro");
    let model = &get("openrouter").models[0];
    assert!(!model.tool_call && !model.reasoning);
    assert_eq!((model.context, model.max_output), (None, None));
}

#[test]
fn excludes_ids_and_normalized_hosts_then_sorts_by_name() {
    let catalog = Catalog {
        providers: parse::providers(FIXTURE.as_bytes()).unwrap(),
        fetched_at: 0,
        stale: false,
    };
    let exclude = [
        "MINIMAX",
        "https://OPENROUTER.AI.:443/other",
        "integrate.api.nvidia.com",
        "other.api.above.dev",
    ]
    .map(String::from)
    .into();
    let result = third_party(&catalog, &exclude);
    assert_eq!(
        result.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
        ["above", "infer"]
    );
}
