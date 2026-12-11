---
name: provider-catalog-panel-input
description: The provider panel reads keys only between handlers; a status draw does not make an awaited catalog load responsive.
---

## Symptom

A model-list style handler can draw a loading message, but the panel cannot process filtering or cancellation while that handler awaits the catalog.

## Cause

The `/provider` event loop awaits the key handler before reading the next event. Awaiting network work inside that handler blocks input even on a multi-threaded runtime.

## Fix

Keep the catalog task in the panel's loading state. Inherit the foreground scope when spawning it, draw the loading row, and collect its result only when the handle is finished. Dropping the loading state aborts the outstanding task.

## Verification

`cargo test --locked -p deepseek-code-cli --bin dcl provider_panel` includes `pending_load_allows_filtering_then_shows_error_collapsed` (a gated load, input before completion, error on the collapsed row) and `closing_pending_section_cancels_load` (the pending task's channel closes). Neither test needs a network request.
