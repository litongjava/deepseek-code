---
name: legacy-completed-todo-resume
description: A restart can show completed Todos from an older build even after new writes automatically clear the list.
---

## Symptom
Resuming an older session restored an all-completed checklist above its footer, and a new TodoRead returned the same items.

## Cause
The old session had a nonempty completed array in task storage. Resume did not issue a new TodoWrite. The transcript independently reconstructed footer rows from recorded tool events.

## Fix
Treat an all-completed array as empty in both durable read paths and omit all-completed pinned rows during footer rendering. Preserve mixed lists, the original database row on read, and historical tool calls.

## Verification
`legacy_completed_todos_read_as_empty_without_rewriting_storage` seeds the old SQLite row directly and checks both readers and the unchanged row. `legacy_completed_list_and_empty_list_add_no_footer_rows` checks the resulting footer text independently of storage.
