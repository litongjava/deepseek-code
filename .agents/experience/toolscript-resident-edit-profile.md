---
name: toolscript-resident-edit-profile
description: A resident ApplyPatch was reported as not loaded by the durable ToolScript worker.
---

## Symptom
An OpenAI-family session could call ApplyPatch directly, but not from a script in the same request.

## Cause
The job inherited the exposed and explicitly loaded names but its executor used the legacy edit profile. In that profile ApplyPatch is on demand.

## Fix
Pass the launching executor's locked edit profile in the job spec. Keep the exposure snapshot, live settings and permission checks; do not mark every exposed tool as explicitly loaded.

## Verification
`cargo test --locked -p deepseek-code-cli --test sessions_misc responses_toolscript_can_call_resident_apply_patch_without_loading_it` checks the schema on a local Responses request and the file written by the real worker without loading ApplyPatch.
