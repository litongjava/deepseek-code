---
name: stream-timeout-after-empty-delta
description: An HTTP 200 stream stalls after a handshake or empty delta, but the turn fails without spending its retry budget.
---

## Symptom

A transient body timeout ends the turn after one POST. The diagnostic can say both `content_started=false` and `data that cannot be replayed`.

## Cause

The built-in decoder checks raw SSE events before normalization. An empty Responses output item or text delta could close its replay window even though it produced no text, reasoning or tool call. Direct transports used the same narrow prelude classifier on wire events. An unfinished keep-alive comment was also treated like an unfinished data frame. Moving the idle deadline to body reads did not change these decisions.

## Fix

Recognize empty protocol events in both the raw and normalized checks. Distinguish split SSE comments and headers from partial data; bound buffered complete handshakes without arming the post-content deadline. Keep terminal markers, opaque content and partial data frames protected. Reuse the normal retry budget, identity and cancellable wait.

## Verification

`cargo test --locked -p deepseek-code-cli --test diagnostics api_failure_diagnostics::prelude_stall_`: all three tests failed at the one-versus-two POST assertion on the unchanged product. With the fix, Chat (built-in and direct), Responses and direct Anthropic each make two POSTs and persist one assistant answer. `api_failure_diagnostics::stream_timeout_uses_idle_configuration_for_all_model_transports` checks the opposite boundary: after text, each transport retains it and fails after one POST by default.
