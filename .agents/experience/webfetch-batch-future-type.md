---
name: webfetch-batch-future-type
description: A buffered WebFetch batch makes rustc overflow while proving that the engine turn future is Send.
---

## Symptom
Compiling core tests fails with E0275 on `tokio::spawn` in `engine_core.rs`, mentioning `Arc<OcrText>: Send`, before any test runs.

## Cause
The executor's concrete future included the buffered page jobs, their task-local scopes and the complete PDF/OCR future. `Box::pin` alone still exposes the concrete type to the caller's trait solver. This is a compile-time trait-depth issue, not an OCR failure or runtime stack overflow.

## Fix
Return a type-erased `BoxFuture` at the batch entry and box the per-page fetch future there. This bounds the `Send` proof locally without raising the whole crate's recursion limit.

## Verification
The core `web_fetch` filter builds the engine and exercises the buffered batch. The CLI `sessions_misc` filter `sdk::http_scopes::` exercises the same path through a real child process.
