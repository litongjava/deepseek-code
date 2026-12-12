---
name: cleared-tool-result-recovery
description: Preserve a readable output_file when an already delivered tool result is replaced during fallback, replay or summary preparation.
---

## Symptom
An old tool output was legitimately removed from a request but the placeholder provided no file to read. A literal occurrence of the marker inside a search result or source excerpt is not evidence of removal.

## Cause
The microcompact row and slot cursors and the pressure fallback replaced content directly. Archived results used a different formatter with a ContextSearch hint. Neither path guaranteed a saved copy for an ordinary result above 1,000 bytes but below the normal preview limit.

## Fix
Save the content before replacing it, using `save_output_in` under the owning data root. Keep strings verbatim, serialize typed blocks as JSON, and use the stored output for archived calls. Append the stable path to the same tool result. On a write failure keep the content and do not advance the fallback cursor. Account for the path without writing files from a usage query.

## Verification
Both `compaction_history::anthropic_compaction_clears_only_recoverable_successful_blocks` and `native_compaction::compaction_consolidates_only_archived_rows_and_search_recovers_the_original` failed on the missing path before the change, then read back the expected bytes from the local gateway requests. `cargo test --locked -p deepseek-code-core --lib -- microcompact_tests:: active_history saved_tool_outputs_are_read_only` covers replay, failure, size and access boundaries. For live traffic check the beginning of each `function_call_output.output` by first main-request `call_id`, not a substring of the serialized body.
