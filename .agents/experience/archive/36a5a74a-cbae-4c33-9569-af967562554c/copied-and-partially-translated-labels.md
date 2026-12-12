---
name: Distinguish copied English labels from untranslated verbs
description: Use when complete locale catalogs pass key and placeholder checks but panels still contain English controls.
---

## Symptom

The Japanese and Arabic Usage panels showed “Messages”. Swarm instructions contained an English “Enter” beside a translated object. No translation key was missing.

## Cause

Key and parameter parity accepts an English value copied into a target dictionary. An equality check alone misses partial translations too: the seed helper protects `Enter` as a keyboard key even when it is an imperative verb. Running the missing-key merger alone preserves both mistakes.

## Fix

Compare the actual non-English dictionaries with English, not the runtime fallback. Exempt exact technical labels, format-only strings and legitimate language-specific spellings, not whole namespaces or sentences containing brands. Translate complete instructions and interpolate the localized action. Preserve actual keyboard chords, identifiers and brand names when regenerating text.

## Verification

`src/locales/languages.test.ts` reported identical English values in all 19 target catalogs before repair. The two rendered cases in `src/components/SwarmCollaboration.language.test.tsx` failed even though the original Japanese and Arabic swarm strings were not identical to English. Both suites passed after repair.
