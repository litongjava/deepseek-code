---
name: cli-builtin-provider-live-fixture
description: A CLI built-in provider smoke test needs a complete saved provider fixture; temporary CLI URL/format flags do not populate catalog models.
---

## Symptom

A newly added built-in provider passes catalog tests, but a one-shot CLI smoke test fails before HTTP with `Selected provider does not contain enabled model`, or an isolated hand-written config reports missing fields such as `supports_web_search`.

## Cause

`--provider` with a fresh data directory does not instantiate the embedded catalog entry. The provider must already exist in `<data>/config/config.json` with the selected enabled model. `ProviderConfig` and `ModelConfig` also have required serialized fields without defaults. Passing `--base-url` or `--api-format` during selection clears `builtin_id`, which accidentally switches the test away from the native catalog transport.

## Fix

Create an isolated provider configuration with the model ID, enabled state, protocol, token limits, required cost/web-search fields, and `settings.builtinId`. Put the credential only in the environment variable named by `settings.apiKeyEnv` or `--api-key-env`. Select the saved provider and model without URL/format override flags.

## Verification

Run the focused catalog and CLI preset tests, build `deepseek-code-cli`, then execute a one-shot prompt using the isolated data directory. For the MoArk fixture, the native built-in transport returned the requested `MOARK_CLI_OK` marker; no credential was stored in the fixture.
