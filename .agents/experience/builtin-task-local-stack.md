---
name: builtin-task-local-stack
description: A built-in tool overflows the stack in a core debug test, SDK child agent or private ToolScript worker.
---

## Symptom

`bash_coaching_is_a_separate_reminder_on_both_protocols` aborted the entire core library test process at the repository's 16 MiB stack setting.

In CLI SDK tests the same bug had two signatures. Three owned-child tests saw EOF before the SDK result; six ToolScript tests timed out waiting for a result, a second approval, or the next frame. In the approval cases the first approval request arrived normally.

## Cause

`run_builtin_inner_with_id` passed `execute_builtin_tool` by value through five nested task-local scopes. In the Linux debug build, `rustc -Zprint-type-sizes` showed a 43,400-byte tool future and a 1,392,904-byte outer scope. Boxing only the outer scope did not avoid the stack temporaries used to construct it.

`053310ff` added the brush todo scope inside the brush MCP scope. The CLI printed the child-agent thread's stack overflow, but `toolscript_job::start_bound_job` redirects the private worker's stderr to null. An aborted worker could therefore look like an unanswered SDK approval.

## Fix

Heap-pin the tool body before handing it to `approved_auto_call`. Keep the same scope order and pin the smaller outer future locally so the sandbox question loop can poll it repeatedly.

## Verification

With `RUST_MIN_STACK` and `DEEPSEEK_CODE_SANDBOX_MODE` unset in the invoking environment, `cargo test --locked -p deepseek-code-core --lib -- coaching` passed all 19 matches, including the two-protocol regression. On x86-64, the debug poll function's local stack reservation fell from `0x2a2d10` to `0x12ce0` bytes (`objdump -d` on `run_builtin_inner_with_id`'s async closure).

The same nine exact `sessions_misc` SDK cases passed on `504db6ba`, failed on its child `053310ff`, and still failed on `8dd97b1f`. The same test driver selected each build through `CLAUDE_SDK_TEST_EXE`. For diagnosis, `DEEPSEEK_CODE_TOOLSCRIPT_WORKER_EXE` pointed to a wrapper that only redirected stderr and exec'd that same binary. Each failing run showed three `dcl-worker` overflows and six private-worker `main` overflows. With the inner boxing in `a1526ef6`, the ordinary `cargo test --locked -p deepseek-code-cli --test sessions_misc sdk::` passed all 139 tests without the wrapper.
