---
name: deep-reasoning-confirmation-host
description: A Deep turn tells the model to ask for destructive-operation confirmation in bypass mode or with no answering host.
---

## Symptom

Even `dcl --yolo --print` sent a Deep reasoning instruction requiring user confirmation before a destructive operation.

## Cause

The model loops appended the same instruction for every Deep turn without checking the permission manager or the host capability used by `AskUserQuestion`. Print mode alone cannot distinguish an unattended run from an SDK host that can answer.

## Fix

Snapshot the rule at turn entry, before protocol continuations. Only `ask`, `accept-edits`, and `plan` with an answering host request confirmation. Render the snapshot in the uncached tail without mutating the base prompt: a later turn can replace the rule, and switching protocols cannot append it twice. Tool approval policy is independent.

## Verification

Core tests `deep_confirmation_rule_matches_each_permission_mode_and_host` and `deep_confirmation_rule_changes_only_the_next_turn_tail` cover all six modes with and without a host, an in-flight mode change, and identical cached prefixes across turns. CLI test `sdk::deep_confirmation_rule_reaches_print_and_sdk_hosts` inspects real Chat Completions requests to a loopback mock from plain print, yolo print, and SDK hosts with and without `canUseTool`.
