---
name: test-source-inventory-embeds-test-paths
description: Moving integration-test files also requires renaming their rows in crates/core/tests/storage_inventory/allow.tsv and the scanner's own self-exclusion path.
---

## Symptom

After moving `crates/core/tests/session_db_inventory.rs` to `tests/session_db/session_db_inventory.rs`, the merged `session_db` target failed:

- `session_db_inventory::raw_store_access_is_accounted_for_in_tracked_source` reported every allowance row for a moved test as obsolete/unknown, and
- `session_resolver_inventory::logical_session_resolvers_have_reviewed_call_sites` reported the moved files as unbaselined.

## Cause

Both inventory tests hash matching lines per tracked path and compare them with a checked-in manifest. `crates/core/tests/storage_inventory/allow.tsv` stores the test file paths themselves, and `session_db_inventory.rs` skips its own path by the literal old name. Moving files invalidates both.

## Fix

Rename the path column of every moved row in `allow.tsv` (30 rows for the round-04 move), keep the counts/hashes unchanged, and update the `path == "crates/core/tests/..."` self-exclusion in the scanner. `resolvers.tsv` held no test paths, so it needed no change.

## Verification

`cargo test --locked -p deepseek-code-core --test session_db session_db_inventory::` and `--test session_store session_resolver_inventory::` then reported no new violations; a reimplementation of the scan over `git ls-tree HEAD` and over `git ls-files` produced the identical 10 pre-existing violations, so the rename introduced no drift.
