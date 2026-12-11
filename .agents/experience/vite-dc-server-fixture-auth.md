---
name: vite-dc-server-fixture-auth
description: When testing Desktop settings via Vite and an isolated dc-server, a healthy Bridge can still return 401 because the proxy and dc-server use different token paths.
---

## Symptom
The Vite development URL returns a healthy `/api/health`, but `/api/providers/third-party?refresh=0` reports an invalid or missing API key even when the fixture cache exists.

## Cause
Health is public. Vite reads `dev-bridge-key` at the root of its data directory, while standalone `dc-server --no-accounts` accepts the access token from its `state/server-token`. The Bridge's per-process debug key is not that token.

## Fix
For an isolated browser test, give Vite its own fixture directory and link that directory's `dev-bridge-key` to the test server's `state/server-token`. Start both services on loopback. Do not change the user's data directory or put a token in the browser, screenshot or test report.

## Verification
A request through Vite to `/api/providers/third-party?refresh=0` returned the 20 entries in the filtered fixture. In the running settings page, selecting and saving a Gemini entry persisted its model protocols and reduced the directory to 19 entries. This verifies the Vite/standalone-server setup, not native WebView authentication.
