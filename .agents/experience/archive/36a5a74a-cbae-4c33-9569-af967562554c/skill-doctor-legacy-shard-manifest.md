---
name: skill-doctor-legacy-shard-manifest
description: A pre-v17 session shard has a table named manifest. Checking the new table name before migration can stop skill statistics for every session.
---

## Symptom

`/skill-doctor` failed with `no such table: deepseek_code_manifest` instead of displaying statistics, even when other sessions had readable skill activity.

## Cause

Version 17 renamed session tables. The normal upgrade path checked shard identity before migration but queried the v17 table name on older files. A damaged current shard missing that table produced the same SQLite error. The statistics scan aborted at the first failed shard.

## Fix

Resolve the manifest name from the shard's schema version before checking store UUID, session ID and incarnation. For statistics, read each selected incarnation without upgrading or recovering it, keep healthy totals, and warn when a shard could not be read. Directory failures and cancellation are errors, not empty usage.

## Verification

The `usage_shard_tests` core tests cover a genuine v16 layout, upgrade with identity preserved, a current shard with its manifest removed beside a healthy skill invocation, cancellation, and a broken global directory. The CLI `incomplete_usage_warns_and_does_not_recommend_disabling_skills` test checks the warning instead of a misleading recommendation.
