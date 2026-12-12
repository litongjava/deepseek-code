---
name: pressure-window-clears-first-tool-delivery
description: Distinguish an unseen tool output cleared on its first main request from normal old-result cleanup after native compaction.
---

## Symptom
The last `function_call_output` already says `[Old tool result content cleared to save context]` on its first trip to the model. The next request can hit nearly the entire cache and still omit fresh tool results.

## Cause
`maybe_mid_turn_auto_compact` uses reported input plus the estimated change. `replay_window` separately checks the local history estimate against the model window minus the output budget. After native compaction the protected exchange can have no earlier prefix to summarize. In that branch `fit_pressure_window` calls `clear_tool_results` on the whole request copy. The string test is more than 1,000 UTF-8 bytes, with no age or first-delivery check. The recent-result protection in `microcompact::replay` does not apply. The local transcript can remain intact.

## Fix
Join the tool's `provider_call_id` to the **first subsequent main input**, not the later compaction input. A cache recovery does not demonstrate successful delivery. Reuse reported input plus the message delta when deciding if the active window fits. Trigger mid-turn compaction before the output reserve is consumed. In the fallback, do not advance either cursor past the last assistant row: a whole parallel batch can be unseen, even after a steer. Preview a single oversized result rather than replacing it with the old-result marker.

## Verification
`cargo test --locked -p deepseek-code-core --test compaction -- codex_pressure_after_native_boundary anthropic_summary_failure_preserves` checks both calibrated capacity decisions and first delivery of an eleven-call parallel batch after summary failure. `--lib microcompact_tests::` covers slot cursors, pressure and typed blocks.

`inspect_dcl.py requests` with `--prefix-diff 53 54` found identical instructions and tools but a changed `input[16]`. Read-only session and proxy queries found 53 previously visible outputs replaced and two new, successful Bash and Grep results replaced immediately. Both stayed placeholders through the last main request before compaction, and both had content in the later compact request. The next main request reused all 216 preceding input items yet also cleared a new Read result.
