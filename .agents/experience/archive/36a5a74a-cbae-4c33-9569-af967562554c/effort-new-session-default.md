---
name: effort-new-session-default
description: Interactive effort was saved only with the conversation, so a fresh dcl process did not inherit it.
---

## Symptom

After `/effort high`, resuming the same conversation shows `high` but starting a new conversation returns to the model default.

## Cause

`cli.session` in the session shard belongs to one conversation. Fresh sessions do not read another shard, and `--effort` is a launch override, not a user preference.

## Fix

Remember confirmed interactive changes (slash command, effort shortcut, model picker) in `config/cli.json` as well as the current conversation. Seed only a newly created conversation, and only without an explicit launch effort. `/effort default` clears the remembered choice. SDK session changes and merely opening or resuming a session do not rewrite the CLI default.

## Verification

`cargo test --locked -p deepseek-code-cli --bin dcl interactive_effort_is_remembered_only_for_new_sessions_without_a_flag` covers new, overridden, reset and resumed sessions. In a macOS PTY with an isolated data directory, setting `high`, restarting, using the model picker and the shortcut, resetting, and resuming the original session gave the expected labels. A loopback Chat Completions endpoint received `high`, a one-shot `low`, `high` again, `max` after the shortcut, and no `reasoning_effort` after reset.
