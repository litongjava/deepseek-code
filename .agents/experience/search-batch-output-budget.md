---
name: Keep small groups visible in batch search previews
description: Budget Grep and Glob previews per group without losing paginated results or the saved-output path.
---

## Symptom
A large search can push another group's error or short answer out of a batch preview, even when that answer is only one line.

## Cause
A single head/tail preview of the joined output does not know where groups start and end. Saving that preview instead of the joined pages loses omitted matches.

## Fix
Save the ordered, paginated sections before shortening them. Reserve space for the saved-output note and separators, fit short sections first, and share the remaining bytes among long sections. Mark each cut by group number and display the groups in request order.

## Verification
`tools::search::batch_tests::shared_budget_names_cut_groups_and_saves_full_pages` checks the model-visible byte limit, both cut markers, the short middle group, and byte-for-byte recovery of all three pages from the saved file.
