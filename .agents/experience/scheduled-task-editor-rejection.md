---
name: scheduled-task-editor-rejection
description: A rejected scheduled-task create or update empties the editor although the stored task did not change.
---

## Symptom
An invalid cron or member-only restriction left the open editor blank and reset its type to prompt.

## Cause
The modal treated a void save callback as success and immediately cleared six fields. The parent caught the asynchronous rejection and showed a native alert, so the editor never saw the failure.

## Fix
Mount one editor per draft. Pass the save promise back to it, keep its state on rejection, and render the server error there. The parent closes the editor only when the write succeeds.

## Verification
The two `retains the draft` cases in `src/components/SettingsPage.test.tsx` failed on the cleared name before the fix. Afterward they checked all six fields, inline rather than native errors, a corrected retry, and a fresh empty editor after success.
