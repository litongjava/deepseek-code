---
name: consolidated-test-binary-self-spawn-names
description: Merging test files into one binary breaks self-spawn helpers that pass `--exact <bare_test_name>`; they need the `module::test` name, and `module_path!()` inside a `#[path]` module resolves to the binary's group module.
---

## Symptom

After moving `crates/core/tests/*.rs` into themed binaries (`tests/<group>/main.rs` + `mod <file>;`), tests that re-execute their own binary failed in two ways:

- `mcp_control::restart_reaches_existing_process_and_acknowledges_real_restart` and `post_content_recovery::...receiver_close...` panicked because the child process exited successfully without running anything.
- `session_db_delivery`, `session_db_lifecycle`, `session_db_projection` and `session_db_resume_parity` printed a nested `running 0 tests ... FAILED`, and the `session_db` group looked hung on lifecycle tests that wait for a child handshake file.

## Cause

Those helpers spawn `std::env::current_exe()` with `--exact <name>` and rely on the test name being the bare function name. Inside a consolidated binary every test is now `<file>::<test>`, so `--exact process_worker` matches nothing; libtest exits 0, and the parent either sees a clean exit or waits for a handshake that never happens.

`module_path!()` is not a drop-in fix: the merged files are included with `#[path = "<group>/<file>.rs"] mod <file>;`, so `module_path!()` inside them is the outer group module (`mcp_tools`), not `<file>`. That produced `mcp_tools::restart_...`, which also matches nothing.

## Fix

Pass the full name `<file>::<helper>` as a literal (`"session_db_lifecycle::subprocess"`), or format it from a literal module name (`format!("session_db_projection::{NAME}")`). Do not use `module_path!()` in `#[path]`-included test modules for this.

## Verification

`cargo test --locked -p deepseek-code-core --test mcp_tools -- --test-threads=1` (22 passed) and `--test engine_failure` (50 passed) after the literal-name fix; `--test session_db` reached 119 passed with only two unrelated pre-existing failures, and the nested `running 0 tests ... FAILED` lines disappeared.
