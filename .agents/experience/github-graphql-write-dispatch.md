---
name: GitHub writes without a gh subcommand
description: Keep GraphQL-only mutations on the GitHub write path without adding them to the shell rewrite table.
---

## Symptom

A debug build would panic before submitting a new GitHub mutation if the operation had no matching plain `gh` subcommand.

## Cause

The dispatcher asserted that every write had a `canonical_gh_command`. That mapping identifies literal shell commands such as `gh pr comment`; it is not the list of approved GitHub tool operations. `gh api graphql` can read or write and cannot be mapped to one mutation.

## Fix

Dispatch known non-read operations to the single-attempt write path without requiring a shell mapping. Keep GraphQL-only writes out of both the read list and the covered shell command table.

## Verification

`cargo test --locked -p deepseek-code-core --lib tools::github` exercises reply, resolve and unresolve through the real dispatcher with fake `gh`. `thread_reply_transport_failure_is_unknown_and_never_retried` counts one invocation on transport failure; `only_read_operations_are_classified_as_reads` checks the approval classification.
