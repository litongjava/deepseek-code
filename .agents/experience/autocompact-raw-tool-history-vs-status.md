---
name: autocompact-raw-tool-history-vs-status
description: Reconcile a pre-turn auto-compact estimate far above the CLI status bar when the main request used a tool preview but session history retained the full output.
---

## Symptom
The CLI starts auto-compaction at an estimated 227,409 tokens against a 206,400 threshold while the status bar still shows 133.6k/258k.

## Cause
The status bar preferred the latest main request's reported input, including cache. Before a new turn, `prepare_turn` instead counted stored message and tool bytes since the latest boundary and divided by three. Ordinary tool results can be much larger than their model previews. The native Responses compaction branch also normalized durable rows without applying the ordinary preview used on the main request.

## Fix
Use `context_usage::active_history_tokens` for idle status and pre-turn decisions. Anchor on the completed main request for this model, provider and boundary, then estimate only its final response, new tool results and later messages. An assistant row may span multiple requests. Without measured input, prefer the transport estimate, then estimate model-visible history. Apply `preview_large_results` before native row normalization removes tool occurrence IDs. Preserve short structured results, already projected outputs and the full local transcript.

## Verification
`inspect_dcl.py requests` and SQLite identified 133,591 main input tokens, followed by 205,711 native compaction input tokens. Nine active rows and 54 tool calls totaled 682,225 bytes, reproducing 227,409. One TaskGet result occupied 14,165 bytes in the main request and 227,064 bytes in storage and compaction. The last step had 1,897 text bytes and no new tools or later messages, giving a reconstructed 134,224 tokens, below 206,400. `pre_turn_context_uses_cached_input_and_only_new_history` and `pre_turn_and_native_compaction_keep_the_taskget_preview` failed before the fix and passed afterward. The latter compares the same call ID across two real CLI main requests and a manual native compaction against a local gateway and verifies the stored result is intact.
