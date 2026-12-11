---
name: Brush rg reported missing without a PATH executable
description: When the startup environment or a Bash error recommends installing rg even though Brush provides it.
---

## Symptom

The environment reminder says to install `rg` on a host that can already run `rg` in Brush. A command-not-found diagnostic quoted by a script can produce the same misleading advice.

## Cause

A PATH probe sees external executables, not Brush built-ins. Also, an individual Bash call can explicitly select a different shell from the configured default.

## Fix

Use the configured shell for the startup probe and the actual shell in the Bash error result for per-command advice. Skip Brush's `rg` before recording a command as already reported, so a later external-shell failure can still prompt once.

## Verification

Run the core `missing_programs_line` filters with an injected empty directory as PATH. The CLI `bash_rg_missing_command_reminder_uses_the_shell_that_ran` test supplies identical diagnostics from Brush and external Bash in one session and checks the tool outputs sent to the provider.
