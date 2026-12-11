---
name: models-dev-wire-protocol
description: When consuming the shared models.dev catalog, the runtime ApiFormat alone cannot identify Responses or Gemini. The catalog protocol maps separately to the saved provider type and model wire protocol.
---

## Symptom
Mapping a catalog entry using only `ApiFormat` gives OpenAI Chat Completions, OpenAI Responses, and Gemini the same value, even though they send different requests.

## Cause
The runtime `ApiFormat` has two variants. The provider settings and CLI selector also use `ProviderConfig.provider_type`, and `ModelConfig.api` holds the more specific wire protocol.

## Fix
Use the shared catalog entry's `protocol.provider_type()` for the saved provider type and `protocol.wire_protocol()` for `ModelConfig.api`. The serialized `protocol` is the same wire string. Use `protocol.api_format()` only when the target actually expects the runtime enum.

## Verification
`cargo test --locked -p deepseek-code-core --lib models_dev` includes `maps_adapter_to_wire_protocol_provider_type_and_api_format`, which checks all four wire strings, their serialized values, provider types, and runtime formats. It tests core mappings, not a frontend save or a provider request.
