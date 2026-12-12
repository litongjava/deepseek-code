---
name: scheduled-tasks-web
description: Settings hid scheduled tasks in browsers even though dc-server already ran the scheduler.
---

## Symptom
The Tasks tab asked for the Desktop app instead of showing the server's scheduled tasks.

## Cause
The tab gated both loading and rendering on native Desktop, and the six task commands had no HTTP fallback. This was a missing transport, not a missing scheduler: `dc-server` starts the same core scheduler as Desktop, once per opened tenant in account mode.

## Fix
Use the authenticated `/api/scheduled-tasks` routes with the current Bridge's stores and data directory. Toggle via the partial update command. Do not start another polling loop in the router or browser.

## Verification
`crates/server/tests/accounts/scheduled_tasks.rs` covers persistence, run output and history, invalid input, missing IDs, authentication and tenant isolation. In headless Chrome against an isolated `dc-server`, a task opened in the editor, ran once with the UI closed, and could be disabled and deleted.
