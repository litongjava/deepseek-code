---
name: conpty-mock-title-request-sequence
description: A ConPTY mock that numbers every model request as part of the main turn can skip ToolLoad because dcl sends a separate title-generation request first.
---

## Symptom
A scripted interactive sequence expects ToolLoad followed by CompactContext, but the main turn receives CompactContext immediately and returns `CompactContext is not loaded`.

## Cause
The first captured `/v1/chat/completions` request asks for a two-to-five-word conversation title. Counting that response as the first main-turn response makes the mock return the CompactContext call on the next request, before ToolLoad has run.

## Fix
Detect the title prompt (`Name the topic ...`) and answer it with a plain title. Count only non-title requests when sequencing main-turn tool calls, and locate the resulting tool output by its tool-call ID rather than a fixed request index.

## Verification
With this distinction in `temp/compact-context-error-e2e/run.py`, the installed `D:\bin\dcl.exe` completed ToolLoad, attempted CompactContext at 0% context, and returned the full queue-compaction plus 30% validation error chain through ConPTY. The saved mock request and `out/tool-result.txt` contain the asserted output.
