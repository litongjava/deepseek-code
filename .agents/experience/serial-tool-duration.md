---
name: Serial tool rows include an earlier call's runtime
description: When a fast call in a multi-tool response has nearly the same duration as the slow call before it.
---

## Symptom

A fast tool row and its saved timing both show the preceding slow call's elapsed time. The tools still execute in the right order.

## Cause

OpenAI and Anthropic announce tool occurrences before the scheduler runs them. When the executor did not send `ToolBodyDuration`, the CLI fell back to timing from that announcement. Only the parallel builtin path supplied the more precise event.

## Fix

Measure each builtin where it runs. For inline tools such as `TodoWrite` and `ToolLoad`, capture the time in dispatch: their bodies have already returned by the time the scheduler sees `CallStep::Finished`. Deliver the measured duration under the occurrence ID before `ToolUseDone`; do not move the start announcements or change batching.

## Verification

`cargo test --locked -p deepseek-code-core --lib parallel_tool` exercises the emitted durations and next-request result order for both protocols. On Unix, `serial_tool_durations_exclude_earlier_calls_on_both_protocols` uses slow Bash followed by Write and ToolLoad; `parallel_tool_durations_measure_each_body` covers slow Bash alongside Read.
