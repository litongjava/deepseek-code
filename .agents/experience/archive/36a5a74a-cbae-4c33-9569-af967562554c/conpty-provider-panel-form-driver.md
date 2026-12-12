---
name: conpty-provider-panel-form-driver
description: drive_dcl.py cannot drive multi-field forms because every text step is followed by Enter; use separate Win32 key events.
metadata:
  type: project
---

## Symptom

Driving `/provider` and an add-connection form through the bundled PTY harness
(`scripts/drive_dcl.py`) either opens the wrong slash-command completion or submits the
form after typing only one field.

## Cause

`drive_dcl.py` sends a text step and then an Enter key as one step. That is right for
page commands such as `/skills`, but a connection form needs text and Tab/Enter as
independent actions. ConPTY also runs the app in Win32 input mode, so raw `\r`, bare
`\x1b`, and `\t` do not map to Enter, Esc, and Tab.

## Fix

Use the Win32 key sequences from `references/pty-harness.md` and send them separately
from text. Dismiss the slash-command completion with a Win32 Esc before the first Enter,
and address each form field with Tab before typing. For Ctrl+S use
`Cs=8` (left control), not `Cs=2`; `2` inserts a plain `s` into the focused field.
Keep the data directory and endpoint mock-only.

## Verification

A disposable ConPTY driver under `temp/moark-panel-e2e/` opened the MoArk preset form,
asserted `protocol  OpenAI`, changed it to `OpenAI Responses`, cleared the preset
address, entered a loopback `/v1` URL and a 40-character literal token, selected
`GLM-5.3`, and saved with Ctrl+S. The mock received `/v1/models` with the literal Bearer
token. The saved config contained `openai-responses` and the overview rendered
`OpenAI Responses` with aligned host, model-count, and key columns.
