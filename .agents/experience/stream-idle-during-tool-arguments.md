---
name: stream-idle-during-tool-arguments
description: A Responses call reports a 90-second stall while its raw recording continues to receive function argument deltas.
---
## Symptom

A long tool call stopped with `provider stream stalled for 90s without new bytes`, even though the proxy and request recorder were receiving argument deltas.

## Cause

`stream_retry::attempts_with_budget` timed the next **normalized** SSE chunk after content started. The Responses decoder emits a start marker, then waits for the completed tool item rather than forwarding its argument fragments. Chat forwards argument deltas, but neither decoder emits an unfinished SSE frame or a keep-alive comment.

## Fix

Arm the deadline at the existing content-exposure boundary; time each read of nonempty HTTP body bytes before normalization or UTF-8 assembly. Preserve the decoder's terminal observation and the retry layer's attempt count when reporting a true stall.

## Verification

`cargo test --locked -p deepseek-code-core --lib native_engine::stream_retry::idle_tests::` drives the real tool loop against local Responses and Chat servers. Before the fix both active streams hit the idle error; afterwards each Read runs once and the turn finishes. Silence after text still fails on both protocols without retrying.
