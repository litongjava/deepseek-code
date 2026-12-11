---
name: declined-sdk-question
description: When an SDK question denial ends a print turn instead of reaching the model as a tool result.
---

## Symptom

A stream-json host replied `deny` to `can_use_tool` for `AskUserQuestion`. The CLI emitted an error result and exited 1 before the model could write its final report.

## Cause

`Permissions::respond` sent an error to the question waiter for every denial. The CLI's turn loop propagated that error before the engine could finish the tool call. Plain print also filtered the tool out of both catalogs rather than handling an unavailable answer.

## Fix

Represent ordinary refusal as an absent answer, not user text or a turn error. Release only that question's waiter; when there is no host, skip creating it. The executor returns any answers collected so far and tells the model to decide within the task's instructions. Leave interrupts, malformed responses and permission decisions on their own paths.

## Verification

`cargo test --locked -p deepseek-code-cli --test sessions_misc -- unanswered_question sdk_question_answers` checks actual child processes: paired model-visible tool results, stable tool definitions, final text and exit 0 for unavailable answers, and a cancelled turn with no follow-up request for both forms of explicit SDK interrupt.
