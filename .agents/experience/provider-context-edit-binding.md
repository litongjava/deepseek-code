---
name: provider-context-edit-binding
description: Editing the selected model's context budget in /provider requires publishing the change to the active session binding as well as saving the provider configuration.
---

## Symptom

The provider list can show a new context budget while an already open session still resolves the old limit.

## Cause

Saving the provider configuration does not advance the session binding generation. `Session::refresh_binding` skips an unchanged generation unless the session is observation-only.

## Fix

After saving, match both provider and model IDs against the active binding. Clone the current snapshot, change only `context_window`, and call `publish_selection` so other session overrides survive. Do not switch to a model merely because it was edited.

## Verification

`model_context_edit_refreshes_only_the_active_binding` checks the resolved window after setting and clearing it, and an unchanged generation for other providers and models. `context_edit_saves_only_filtered_model_and_preserves_selection_on_cancel` checks the saved configuration and selection. Windows ConPTY also confirmed a saved 258000-token budget after restart with the original 8192-token output limit.
