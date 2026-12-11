---
name: GitHub PR view branch fields
description: The PR creation confirmation needs flat branch fields explicitly requested from gh pr view.
---

## Symptom

The PR exists, but the follow-up read for `pr_create` returns empty branch names and head SHA.

## Cause

REST objects use `head.ref`, `base.ref`, and `head.sha`. The confirmation uses `gh pr view --json`, which exports flat fields and returns only fields requested on the command line. Testing a REST object alone misses both mismatches.

## Fix

Request `headRefName`, `baseRefName`, and `headRefOid` on the view. Map each flat field and its REST equivalent to the same output key. Use the normalized fields for the create confirmation, not the entire view including the submitted body.

## Verification

`cargo test --locked -p deepseek-code-core --lib tools::github` includes `pr_create_returns_only_confirmation_fields_from_gh_view`, which checks both the fake view's requested fields and the exact create result.
