---
name: CodeGraph Read hints must use the model's preview
description: Track only visible numbered source ranges, separately from the evidence that authorizes edits.
---

## Symptom
After CodeGraph showed parts of a file, Read returned the whole file with no indication of which lines repeated the exploration.

## Cause
The existing MCP bookkeeping used the full tool response to validate read-before-edit. It recorded a file stamp, not which lines reached the model. The model's preview can omit whole source blocks or clip a block across a file boundary.

## Fix
Collect numbered ranges after MCP or Bash output is prepared for the model. Keep those ranges in session memory, expire them on edits, and append advice to a successful text Read without changing its source lines or granting write access.

## Verification
`cargo test --locked -p deepseek-code-core --lib -- codegraph file_state::` covers gaps, clipped previews, overlap, edits and session isolation. The Bash preview fixture needs a data root: without one, the executor deliberately returns the whole stream and no clipping is exercised.
