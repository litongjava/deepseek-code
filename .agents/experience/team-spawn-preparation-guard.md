---
name: team-spawn-preparation-guard
description: A cancelled or failed TeamSpawn can leave a teammate active even before any child reaches the provider.
---

## Symptom
The team file still marks a member active after TeamSpawn returns an error or its caller drops the future.

## Cause
Registration writes the active member before the loop prepares subsequent children. A guard created only inside the eventual `join_all` cannot clean up earlier registrations if preparation does not reach that point.

## Fix
Create `MemberGuard` immediately after `register_member`, before binding the session. Move that guard with the child into execution.

## Verification
With the old product, `failed_team_preparation_releases_already_registered_members` failed at `!alpha.is_active` after the second agent type was rejected. With the guard, that case, cancellation after both HTTP requests arrive, and successful concurrent completion all pass. A fixed wall-clock delay cannot distinguish preparation from execution.
