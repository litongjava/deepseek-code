---
name: request-file-editing-guidance
description: The system prompt recommended a file editor missing from the same request's tool schema.
---

## Symptom
In a GPT session the memory and planning instructions recommended an editor that the model could not call. The profile instructions listed both editing styles regardless of the tools on the request.

## Cause
The built-in prose was composed before the executor applied the session's edit profile, loading settings and agent restrictions. Cache-block recognition also compared the code section against the unrendered Markdown verbatim.

## Fix
Keep one host-owned file editing slot in the built-in code section. Fill it from the same tool list used to build the provider request; leave appended and replacement instructions alone. Recognize each rendered variant when splitting cached blocks. Keep single-file profile operations distinct from indexed memory, where patches support deletion only.

## Verification
`file_editing_guidance_tracks_the_request_tools_and_cache_boundaries` compares schema names with prompt words for five tool sets, checks repeated requests, and reconstructs the complete prompt from its cache blocks. `memory_files::gpt_updates_empty_profile_with_apply_patch` checks the actual GPT chat requests and the saved profile bytes.
