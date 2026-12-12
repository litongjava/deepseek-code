---
name: conpty-submit-fixture-draft
description: A ConPTY fixture can leave a prompt in the idle editor when it writes the draft and carriage return together.
---

## Symptom
The WebFetch permission integration test timed out waiting for the menu. The last frame still showed the full draft in the idle input box.

## Cause
Writing `Fetch fixture\r` as one input chunk did not produce a separate submit action.

## Fix
Write the draft, wait for the editor row to display it, then send `\r` separately, as in the prompt submission stability tests. Match the active input row, not the entire screen: a repeated slash command can match its previous echo. For an unbracketed tmux input stream, send keys at typing speed and leave a pause before Enter so it is not treated as the last character of a paste.

## Verification
`cargo test --locked -p deepseek-code-cli --test worker_sessions prompt_submit_stability::web_fetch_http_prompt` passed all three tests on Windows, including six interactive ConPTY selections. On macOS a real tmux session submitted `/favorite` twice, closed `/agents`, and opened `/subagents`; the fixture verified both saved files and the selected child's transcript.

In a fresh macOS workspace, the installed CLI also left `/tools` in the draft when the driver sent it at the welcome banner. Waiting for the interactive editor and the full draft before pressing Enter opened the Built-in tab. The same driver then submitted `/mcp enable probe` and observed `connected · 1 tool` in `/mcp`.
