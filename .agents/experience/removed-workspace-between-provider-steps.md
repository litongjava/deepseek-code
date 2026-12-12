---
name: Worktree removed between provider requests
description: A tool removes the workspace or an --add-dir root and the next provider request fails folder validation.
---

## Symptom

After Bash removes the session's worktree or an added directory, the next provider request is not sent. The turn fails with “Folder must be an existing absolute directory”. Changing directory in the shell does not prevent it.

## Cause

Both provider loops refresh resident memory indexes between requests. Building that prompt context and reloading history resolve the live project binding, including the strict canonical-folder check used at admission. The saved shell cwd is not a replacement project binding. The original primary-only recovery missed an added root because the working directory still existed. The tool path scope also holds a turn-start snapshot, separate from the executor's roots.

## Fix

Keep the saved binding unchanged. Between provider requests, suspend project memory for the incomplete binding and add one user-role reminder per lost root. Only a removed primary gets the saved shell cwd or nearest surviving ancestor as a tool default. Exclude missing or redirected added roots without replacing them. Check trust even for excluded folders and check canonical identity before using or forwarding cached roots. Keep launch and executing resume strict; interactive history inspection stays read-only for missing folders.

## Verification

`cargo test --locked -p deepseek-code-cli --test tools_cli -- removed_workspace` checks saved Bash cwd on OpenAI, an ancestor on Anthropic, relative Read and Bash pwd, one reminder and successful final text, strict resume, and a new invocation with missing `-C`. These tests use empty fixture directories; a workspace-write bind mount cannot be unlinked from inside its own sandbox.

The `removed_add_dir` filter in the same target covers both protocols, surviving reads, parent and symlink denials in `dontAsk`, saved folder order and trust, missing `--add-dir` at launch and strict resume. Core `--lib -- removed_add_dir inspection_tests` covers redirected ancestors, trust and the read-only inspection boundary.
