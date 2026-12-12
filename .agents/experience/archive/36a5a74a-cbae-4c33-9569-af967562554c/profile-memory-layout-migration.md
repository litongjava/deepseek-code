---
name: profile-memory-layout-migration
description: A prepopulated root memory/profile must survive v2 layout migration even when legacy memory siblings exist.
---

## Symptom
A fresh CLI using a preseeded profile can inject an empty profile after startup instead of the Markdown the user supplied.

## Cause
The old layout migration moved the entire root `memory/` directory to `data/memory/`. The profile is a current root entry, not part of that legacy tree.

## Fix
Reserve `memory/profile/` in the host layout. Plan moves for its legacy siblings without relocating the profile, including when resuming an old whole-directory move. Keep the root profile out of leftover diagnostics.

## Verification
Start the real CLI with an isolated data root containing both `memory/profile/MEMORY.md` and `memory/global/MEMORY.md`. Inspect the recorded first request for the profile marker immediately before the date. Confirm the global file moved to `data/memory/global/` without changing its bytes and that the CLI can edit the profile at its original path.

The same migration rule applies to `knowledge/favorites/`: keep it at the root while moving legacy siblings into `data/knowledge/`. The foundation regression `data_layout::tests::favorite_survives_legacy_knowledge_move_and_restart` exercises a saved whole-directory move and a second startup.
