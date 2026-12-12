---
name: Codex WebSocket tool-loop continuation
description: Verify a dcl continuation against the complete replay prefix, not the last tool result alone.
---

## Symptom

In a real dcl loop an incremental request following a Read can contain more than one item. An assertion that the final input item is a function_call_output fails even with a correct previous_response_id.

## Cause

dcl replays native reasoning and function_call items and can append a reminder after the tool result. The server already has its previous output, but does not have the reminder. Sending only the final item would drop the tool result; sending only the tool result would lose the reminder.

## Fix

Compare every non-input property and strip exactly the prior logical input followed by the server output. Preserve the whole remaining slice, including any reminders. Do not discard changed call IDs, arguments or reasoning when matching the prefix. Keep the full logical request in the recorder so the prefix can be checked independently of the sender.

## Verification

`cargo test --locked -p deepseek-code-cli --test diagnostics codex_websocket:: -- --nocapture` ran five real Read calls against the local dual-protocol fixture. All five follow-ups matched the exact suffix; the fourth request had two new items. Forced HTTP and proxied HTTP produced equivalent SDK content, tool links and usage.
