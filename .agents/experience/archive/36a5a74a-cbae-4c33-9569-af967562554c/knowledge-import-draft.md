---
name: knowledge-import-draft
description: The Knowledge panel paste editor closed as soon as the user entered Markdown.
---

## Symptom
Opening Import displayed a textarea, but pasting Markdown made both the textarea and its submit button disappear.

## Cause
The panel rendered the editor only when the draft equaled the sentinel string `paste`. The first change replaced that string with the user's text.

## Fix
Represent a closed editor with `null`; every string, including an empty draft or the literal word `paste`, represents an open editor. Submit the content, not a path, and close the editor after import succeeds.

## Verification
`src/components/KnowledgePanel.test.tsx` checks that empty submission is disabled and that the pasted text reaches the Bridge. In Chrome against an isolated `dc-server`, the imported note remained after refresh and deleting a different note.
