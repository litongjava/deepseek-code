---
name: config-set-qualified-model
description: Selecting an existing provider with dcl config set model created a keyless cli provider and double-qualified the saved model.
---

## Symptom
`config set model provider::model` reported success but the next `--print` failed for lack of an API key, even though the named provider had credentials.

## Cause
The setter treated the entire selection as a bare CLI model ID and prefixed it with `cli::`. Editing a CLI provider field could also pass a qualified preference directly to the model template.

## Fix
Share startup's provider split, literal ID and alias handling, and `[1m]` resolution. Check the enabled catalog without requiring a live key and use `save_default_model` alone for an existing selection. Seed CLI provider edits with a bare ID and leave preferences untouched.

## Verification
`cargo test --locked -p deepseek-code-cli --test tools_cli standalone::config_set_model_routes_print_to_the_saved_provider -- --exact` reproduced the failure before the fix and then confirmed the next process sent the bare model ID to the local mock without a model override. The `config::set_model_tests` unit tests compare file bytes, check disabled and missing entries, and cover aliases and CLI-only settings.
