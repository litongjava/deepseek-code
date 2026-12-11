---
name: Preserve the end of oversized GitHub Actions logs
description: Distinguish a bounded raw capture's retained suffix from a complete JSON response when summarizing failed jobs.
---

## Symptom

A failed job may produce more log bytes than the GitHub runner's raw capture limit. Rejecting it like truncated PR JSON loses the final error, while clipping from the start can return setup messages instead.

## Cause

`run_raw` retains head and tail bytes separated by an omission marker. This is unusable as a JSON document, but the end of stdout is still the real end of the log.

## Fix

For log text only, read from inside the retained suffix on overflow. Select lines from the end, strip terminal escapes and timestamp prefixes, then take a UTF-8-safe byte suffix. Keep the complete-document requirement for JSON reads.

## Verification

In `cargo test --locked -p deepseek-code-core --lib tools::github`, `oversized_log_keeps_real_utf8_suffix_within_byte_cap` checks a fake job log above 1 MiB with a multibyte final line. `failed_job_returns_clean_tail_of_500_lines` checks the exact cleaned lines at three line limits.
