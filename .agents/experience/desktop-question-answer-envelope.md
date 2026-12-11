---
name: Desktop multi-choice answer envelope
description: A correct Desktop checkbox submission can still reach the model as a stringified question-to-answer map rather than the CLI answer string.
---

## Symptom

The dialog posts the right value for the question, but the tool result contains an extra JSON object inside the answer string.

## Cause

The Desktop answer endpoint accepts an `answers` map. The native engine asks one question per event, so its waiter expects the value of that question, not the serialized map. Plan approval, in contrast, needs its structured JSON response.

## Fix

At the Bridge boundary, use the registered request's multi-select flag and question text to extract the string. Keep plan approval and existing single-select transport unchanged. Do not parse JSON-looking text in the shared waiter: the CLI and IM already send ordinary strings.

## Verification

`multi_select_waiter_receives_the_answer_not_the_desktop_envelope` checks the value and rejects a missing question key. A browser turn through `dc-server` and a loopback model confirmed that selecting C before A delivers `A, C` in the model's tool result; picks plus text and an empty submission delivered their literal CLI strings too.
