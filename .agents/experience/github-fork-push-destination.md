---
name: Push PR branches to the gh head repository
description: A fork's origin can use a different protocol or proxy from the signed-in GitHub host.
---

## Symptom

A PR targets the upstream repository, but pushing the local branch to `origin` fails, or the PR names a branch in the upstream repository instead of the fork.

## Cause

The target of the PR, the repository that owns its head and the local remote's transport URL are three different things. A configured `origin` URL is not evidence of the host or protocol selected by `gh`.

## Fix

Resolve both repositories with `gh`. Use the head repository and its host's `git_protocol` for push approval and the push URL; use the target for PR lookup and creation. Send a fully qualified Git refspec without force, and qualify a cross-owner PR head separately as `owner:branch`.

## Verification

`create_qualifies_fork_and_pushes_before_submission_over_ssh_or_https` maps only the expected URL to a local bare repository, disables network transports and checks its SHA at submission. `create_refuses_non_fast_forward_and_never_forces_or_creates` verifies a rejected push preserves the bare ref and submits no PR.
