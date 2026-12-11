---
name: Worktree removed between provider requests
description: When a successful tool removes the workspace but the provider never gets to send its final report.
---

## Symptom

After Bash removes the session's worktree, the next provider request is not sent. The turn fails with “Folder must be an existing absolute directory”. Changing directory in the shell does not prevent it.

## Cause

Both provider loops refresh resident memory indexes between requests. Building that prompt context and reloading history resolve the live project binding, including the strict canonical-folder check used at admission. The saved shell cwd is not a replacement project binding.

## Fix

Keep the workspace binding and permission roots unchanged. In an admitted turn, select the saved shell cwd or nearest surviving ancestor for tool defaults, suspend missing-project memory for that turn, and add one user-role system reminder before the next request. Keep launch and resume strict.

## Verification

`cargo test --locked -p deepseek-code-cli --test tools_cli -- removed_workspace` checks saved Bash cwd on OpenAI, an ancestor on Anthropic, relative Read and Bash pwd, one reminder and successful final text, strict resume, and a new invocation with missing `-C`. These tests use empty fixture directories; a workspace-write bind mount cannot be unlinked from inside its own sandbox.
