---
name: profile-memory-applypatch
description: A GPT session can read its profile but its only file editing tool is denied when saving a preference.
---

## Symptom
After a successful Read of an empty profile, a single Update File adding the first preference was denied. The error recommended Edit, Write and the unadvertised MultiEdit alias.

## Cause
GPT sessions default to ApplyPatch. The profile prompt and both managed-memory checks assumed Edit/Write; the existing managed patch executor implemented deletion of indexed entries, not profile updates.

## Fix
Accept one Add File or Update File for the profile, plan the change against the managed file's bytes and pass the result to the version-checked profile writer. Reject Add explicitly when profile bytes already exist: the general workspace planner supports add-as-replacement, and a previous successful add already saved a matching receipt. Keep profile delete, move and mixed patches disallowed. Describe both editing tool sets in the profile prompt and support ordered replacements via Edit.

## Verification
`cargo test --locked -p deepseek-code-cli --test tools_cli memory_files::gpt_updates_empty_profile_with_apply_patch -- --exact` exercises the GPT tool list, empty Read, update, second Read and persisted bytes with a local mock. The core `profile_patch` tests cover create-only Add File, conflicts, read-only mode, limits and refusal of unsupported operations without changing the files.
