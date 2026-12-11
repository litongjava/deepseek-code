---
name: Lark CLI needs an event receiver
description: A configured app and a successful token exchange do not prove the CLI is receiving Lark messages.
---

## Symptom

The IM daemon listed Lark as configured, but a private message to the bot produced no reply, even with working credentials.

## Cause

The channel fetched a tenant access token and then waited for cancellation. The Desktop webhook delivered events only to the Desktop hub; the CLI had no event receiver of its own.

## Fix

For CLI listeners, open the platform's WebSocket for each configured app, decode and acknowledge its event frames, and forward user messages to the CLI hub. Use complete text replies on this path rather than trying to patch a plain-text message as a card. Keep the Desktop webhook separate.

## Verification

`cargo test --offline --locked -p deepseek-code-im` exercised local WebSocket discovery, fragmented events, ACKs, reconnect and cancellation. A separate hub test checked the outgoing account, chat ID and complete reply text against a local HTTP peer. A production Lark app reached the connected state after the WSS handshake with the built CLI. This confirms connectivity, not message subscription or delivery; test `/help` in a private chat before testing a model prompt.
