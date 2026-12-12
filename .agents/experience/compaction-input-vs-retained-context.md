---
name: compaction-input-vs-retained-context
description: Diagnose a completion notice showing more tokens than the selected model window even though the preceding main request fit.
---

## Symptom
The CLI shows a 337.5k starting estimate on a 258k model after a 116,476-token main request.

## Cause
The native compaction endpoint received a rebuilt history, not the last main input. The notice subtracted compact instructions from that endpoint's usage and added the system prompt and tools from a hypothetical main request. The result measured neither request. The recorded transcript estimate is a third value, computed before model rendering.

## Fix
Keep `CompactionWire` input unchanged. Label the compact input separately from the estimated retained continuation, prefix estimates with `~`, and keep the transcript estimate basis explicit in recordings. Never clamp measured input to the main model window.

## Verification
For the recorded operation the arithmetic was 312,554 − 102 + 10,699 + 14,365 = 337,516. The CLI mock-gateway test `overflow_reports_compact_usage_not_a_synthetic_main_window` simulated a main HTTP 400 and a compact response reporting 312,554 input tokens; the boundary and completion notice retained that measurement without adding main overhead.
