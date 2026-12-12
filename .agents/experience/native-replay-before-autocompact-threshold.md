---
name: native-replay-before-autocompact-threshold
description: Identify a native compact request after the CLI admitted the new prompt below its auto-compact threshold, even when large tool previews match.
---

## Symptom
The next turn starts with `/responses/compact` although the previous main input plus the reply is below the configured auto-compact threshold. The operation is marked `auto`.

## Cause
After CLI admission, `QueryEngine::prepare_turn` checked the unrendered transcript, including full stored tool results. Its local budget error entered the same recovery path as a provider rejection. Separately, `replay_window` could start a native cut on the first iteration above 70% of 90% of the window even below the configured threshold. A compact request alone does not identify which check fired; inspect the preceding request attempt and whether a main POST actually occurred.

## Fix
For a durable CLI turn, let CLI admission handle the soft threshold. Enforce capacity on the rendered first request, using measured input for the same model, provider and boundary plus growth in the comparable transport subtotals. Unknown items can invalidate the complete estimate without invalidating those subtotals. Keep local budget and provider rejection messages distinct. Reapply a saved microcompact cursor and render ordinary output previews on native cuts; if the copy is still oversized, fit older delivered outputs, not the pending batch.

## Verification
`inspect_dcl.py requests`, request attempts and SQLite showed 177,834 main input tokens plus 17,972 reply bytes (183,825 estimated vs 206,400). The next attempt failed locally before any main POST. The same diagnostic followed 116,476 and 194,726 main input tokens. CLI mock-gateway tests `pre_turn_and_native_compaction_keep_the_taskget_preview`, `first_replay_respects_the_cli_threshold` and `compact_replays_cleared_results_and_bounds_oversized_tool_history` exercise the two checks, preserved previews and real local overflow separately.
