---
name: compaction-replay-browser-catalog
description: Check Browser availability when a text summary or post-compaction token estimate disagrees with the corresponding main request only on a dsb host.
---

## Symptom
The first differing tool in the captured main and summary requests was Browser, immediately after Bash. Re-compacting across Responses models also undercounted the retained prefix.

## Cause
`c75af313` probed dsb health on submit but skipped it when `QueryEngine::prepare_turn` reconstructed a normal request for summary replay without a captured header.

## Fix
Use the same health-only probe on both paths. A saved completed request header still takes precedence over reconstruction. Never start a browser task to estimate or compact a request.

## Verification
On a host with reachable dsb, the byte-for-byte Chat, Responses and Anthropic prefix checks in `compaction_cache_prefix` and `compaction_history`, and the retained-token check in `cross_model_native_compaction`, passed without changing the assertions.
