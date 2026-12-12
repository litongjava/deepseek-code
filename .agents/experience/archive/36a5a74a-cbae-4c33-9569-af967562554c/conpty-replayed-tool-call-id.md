---
name: conpty-replayed-tool-call-id
description: A ConPTY mock's original tool-call ID can differ from the ID replayed into the next request, so result assertions must use the replayed assistant ID.
---

## Symptom

The mock returns a `CompactContext` call as `call-compact`, and a later request visibly contains `Compaction queued.`, but the harness reports that no tool result exists when it filters for `call-compact`.

## Cause

The engine can rewrite the provider-supplied tool-call ID when it persists and replays the assistant call. The original mock ID is not a stable join key for the next request.

## Fix

Collect IDs from assistant `tool_calls` whose function name is `CompactContext` in the captured requests, then match `role == "tool"` results by those replayed `tool_call_id` values. Do not hard-code the fixture's original ID.

## Verification

`python temp/compact-context-reminder-e2e/run.py target/release/dcl.exe` passed against the release build. `temp/compact-context-reminder-e2e/out/summary.json` records the resident tool, default/custom reminder thresholds, and the matched `Compaction queued.` result.
