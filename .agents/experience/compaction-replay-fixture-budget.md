---
name: compaction-replay-fixture-budget
description: Diagnose native Responses history versus a single Conversation JSON summary in the twelve-Read replay test.
---

## Symptom
After a tool schema change, native compaction sent 27 input items, but the summary fallback sent only a user instruction containing `Conversation JSON:`.

## Cause
`bd09f132` increased the Grep/Glob catalog and prompt. The same history's whole-request estimate rose from 55,200 to 56,235 tokens, crossing the 55,576 input budget of the 64k fixture. The planner correctly switched to text recovery instead of replaying the typed prefix.

## Fix
Size the fixture for both thresholds. Use a 128k window and pad the assistant to just over half the window at three bytes per token. This keeps microcompaction pressure while leaving space for the catalog, reminders, summary instruction and output reserve. Keep the full history equality and original tool-output assertions.

## Verification
The exact CLI test passed at `4a6d4f75` and failed at `bd09f132` and `a43971f0`. With the adjusted fixture, `cargo test --locked -p deepseek-code-cli --test sessions_misc compaction_summary_stream::manual_` passed all three tests.
