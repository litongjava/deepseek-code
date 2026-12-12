---
name: Shell-specific environment assignments in the GitHub permission matrix
description: A GitHub write case can yield DefaultPrompt in PowerShell when the test sends a Bash assignment prefix.
---

## Symptom

`github_shell_writes_follow_the_mode_matrix` expected `GitHubWrite` for `GH_REPO=o/r gh issue create -t x` but got `DefaultPrompt` in ask mode.

## Cause

The matrix sent the same command to both shell matchers. Bash treats the first word as an environment assignment for `gh`; PowerShell treats it as the command name, so it does not invoke `gh`.

## Fix

Keep the Bash spelling and use `$env:GH_REPO='o/r'; gh issue create -t x` for PowerShell. Include the shell in assertion messages so a failing case identifies the syntax under test. The matcher needs no change.

## Verification

`cargo test --locked -p deepseek-code-core --lib permissions` exercises the two spellings in all six permission modes.
