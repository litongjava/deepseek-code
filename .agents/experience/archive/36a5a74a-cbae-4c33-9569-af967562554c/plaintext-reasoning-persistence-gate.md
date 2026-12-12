---
name: plaintext-reasoning-persistence-gate
description: Plaintext-only Responses reasoning was never persisted across turns because the snapshot gate required encrypted_content.
---

## Symptom

Kimi and DeepSeek reasoning is visible during a turn but disappears after the next user message. Session rows have `messages.thinking` text, yet `message_trajectory.requests_json` has no `providerReasoning`; switching to a model that accepts plaintext still sends nothing.

## Cause

`RequestTrace::set_provider_reasoning` and `runtime::valid_trajectory_provider_reasoning` accepted only `type == "reasoning"` items with non-blank `encrypted_content`. Providers that return a plaintext `summary` only (cli-proxy-api Kimi, DeepSeek) produced no persisted envelope. Even when an envelope existed, `conversation_input` computed `issued_here` first and dropped the whole item on a model switch before consulting the plaintext-capable `has_replayable_responses_reasoning`.

## Fix

Share one predicate: an item is replayable when it has non-blank `encrypted_content` or non-blank `summary`/`content` text. Both persistence and trajectory validation use it. Replay keeps same-issuer items verbatim; for a foreign issuer it strips `encrypted_content` **and `id`** and sends the plaintext parts only when the target model's `reasoning_replay` is `plaintext` or `both`. The ID must go too: Codex-style Responses upstreams resolve reasoning IDs server-side and reject a foreign one with `Item with id 'rs_...' not found. Items are not persisted when store is set to false` (HTTP 404), even though a single synthetic ID may slip through. The capability is inferred from the model name (`gpt-4.1`/`gpt-4o`/`gpt-5`/`gpt-6`/`o1`/`o3`/`o4`/`codex`/`chatgpt` → `both`, everything else → `plaintext`) and can be overridden per model with `none`/`encrypted`/`plaintext`/`both`. No schema change: the existing per-request envelope is already one protocol record and is copied by fork/export/import; `messages.thinking` stays as the display projection.

## Verification

`cargo test --locked -p deepseek-code-core --lib native_engine::reasoning::tests`, `--lib native_engine::request_trace::tests`, `--lib native_engine::provider_runtime::tests`, `--lib runtime::model_history_step_replay_tests`, and `--test compaction responses_cross_turn_reasoning::` cover plaintext persistence, same-model replay, model-switch replay with `encrypted_content`/`id` absent, and the `encrypted`/`none` drop paths.

Live end-to-end with the rebuilt CLI (session `ca03b4db-78d1-4491-980f-d0658e3c9a88`):

1. Two `cpa::kimi-k3.1-pro` turns persisted 3 summary-only envelopes (0 encrypted); the next Kimi turn replayed them and returned 200.
2. A `deepseek-v4.1-flash --effort max` puzzle turn produced 3.4k reasoning tokens and persisted 2 envelopes; the following Kimi turn replayed 5 items (3 Kimi with IDs, 2 DeepSeek without), and the following DeepSeek turn replayed 6 (3 Kimi without IDs, 3 DeepSeek with IDs). Both 200.
3. Switching into `gpt-6.2-astra` with 7 foreign items and their IDs returned 404 `Item with id ... not found`; the same body with IDs stripped returned 200. After the ID-stripping fix, the Astra request carried 7 ID-less items and returned 200, and the switch back to DeepSeek (7 items; 3 own with IDs, 4 foreign without) returned 200.
4. Direct probes: Kimi, DeepSeek, and Astra all accept plaintext reasoning items without IDs; Astra rejects foreign IDs once the history carries them.
5. Astra's own reasoning depends on effort: `high`/`xhigh` returns zero reasoning events and zero reasoning tokens on this Codex endpoint, but `max` returned 1410 reasoning tokens, 3 output items each with `encrypted_content` (~9 KB) and a plaintext `summary`. The 3 items persisted with both fields; the next same-model Astra turn replayed them verbatim (3 IDs, 3 encrypted blobs, 26 KB total, HTTP 200), and the following DeepSeek turn received the same 3 summaries with `encrypted_content` and `id` stripped (HTTP 200).
6. Fresh session (`9a13a1ef-6216-466c-9b28-4e6457114cd4`): a Kimi turn persisted 2 summary-only envelopes, and the following Astra turn carried both items with IDs stripped and no encrypted blob; both turns exited 0 with correct answers.
7. Kimi → Astra (`--effort max`) in the same session: the request carried 9 reasoning items — 4 Astra-owned with IDs and encrypted blobs (31,652 chars total) replayed verbatim, 5 foreign items stripped to plaintext. HTTP 200, 774 reasoning tokens, and the response persisted 2 new encrypted+summary items.
