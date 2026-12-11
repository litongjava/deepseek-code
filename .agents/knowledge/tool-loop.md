---
name: tool-loop
description: 修改双协议的工具调用、并发调度、耗时事件或结果提醒时读。
paths: crates/core/src/native_engine/tool_loop.rs, crates/core/src/native_engine/tool_loop/**
symbols: continue_openai, continue_anthropic, tool_batches, execute_tool_batch, dispatch_tool_call, execute_builtin_tool, CardHints::for_result
verified_at: a4cbfe6b3d2c8885e3b73001e784b5a3f5640194
---
## 职责

执行器把模型的一轮工具请求转成有序结果，再让模型继续作答。协议不同，但调度、权限和内置工具执行不能有两套语义。以下文件均在 `crates/core/src/native_engine/tool_loop/` 下。

## 入口与流程

1. `openai.rs::continue_openai` 和 `anthropic.rs::continue_anthropic` 解析各自协议的调用。`calls.rs::tool_batches` 只合并相邻且标为并发安全的调用；不安全的调用独占一批，不跨越它重排。
2. `execute_tool_batch` 委派给 `run_tool_batch`。单调用或含 `CrpRunTest` 的批次走串行路径。多调用的并行路径依次准备每次调用，只有获准执行的内置工具本体并发运行；并发数受 `max_tool_concurrency` 限制，结果按原顺序完成和记账。
3. 准备期间，`dispatch.rs::dispatch_tool_call` 处理硬拒绝、工具许可和各类专用分支。已处理的调用返回 `CallStep::Finished`；待执行的内置调用返回 `CallStep::Builtin`，执行阶段由 `builtins.rs::execute_builtin_tool` 及具体工具实现处理。
4. `execute_tool_batch` 收到结果后，只为成功结果调用 `project_knowledge/hints.rs` 的 `CardHints::for_result`。提示加在输出末尾；MCP 还要追加到模型可见的内容。协议循环按各自格式送回结果。
5. `questions.rs::execute_ask_user_question` 按题目收集答案；没有可应答的宿主，或 SDK 经 `QueryEngine::resume_with_question_answer` 关闭本题的发送端时，返回已收集的答案和一条无人可答的说明。说明不是用户答案。SDK 的显式中断走回合取消，不走这条返回路径。

## 不变量与坑

- `delegation.rs::execute_team_spawn` 先逐个准备并登记队员，再并发执行。`teams::register_member` 已写入活动状态，所以 `MemberGuard` 的生命周期须从登记开始，覆盖后续队员的准备错误和执行中的取消。
- `builtins.rs::run_builtin_inner_with_id` 要先把 `execute_builtin_tool` 的 future 放到堆上，再传入批准、权限、编辑会话和 brush 的任务局部作用域。只在最外层装箱不能限制构造这些嵌套 future 时的栈占用。
- `workspace_cwd` 是项目与权限的依据，不能随工具的默认目录改变。OpenAI 和 Anthropic 每步刷新记忆前都调用 `recover_removed_workspace`；`get_workspace_cwd` 只为本回合的工具选择临时 cwd。记忆索引刷新和历史重放都经 `memory_files/prompt.rs` 的 `memory_for_prompt`，不会把临时 cwd 当成项目记忆来源。
- `openai.rs::continue_openai` 读取的是归一化 SSE，不是网络活动：Responses 适配器 `provider_runtime/events.rs::State::responses` 在工具项完成时才交付参数。内容开始后的空闲期限由 `stream_retry.rs::BodyIdle` 在解码前按非空 HTTP 正文分块计时；不能用工具循环两次收到事件的间隔判断断流。
- 内容前的读取超时由 `stream_retry.rs::attempts_with_budget` 在同一请求内重试，不另建助手消息。内置适配器先在 `provider_runtime.rs::provider_decoder` 检查原始帧，再对归一化事件使用同一 `empty_prelude_value`；直连协议也用它检查 SSE。三种协议的空增量都不应触发内容后的恢复策略，终止标记、未知内容和未完成的数据行仍须保守处理。

`calls.rs::run_tool_batch` 在每个模型调用的 `ToolUseDone` 前按本地调用标识发出 `ToolBodyDuration`。内置工具在本体运行时计时；在 `dispatch_tool_call` 内完成的工具也要在执行时取耗时，不能到交付结果时再计时。CLI 的 `session.rs` 用同一数值显示工具行、保存耗时；不要用协议提前发出的 `ToolUseStart` 推算排队调用的执行时间。原始协议调用 ID 只用于协议配对。`coaching.rs` 的 `BashCoachingState::build_turn_reminder` 是独立提醒，不与单个结果末尾的知识卡提示混用。

## 改动时一起改

改调用或结果格式要同时核对两个协议的循环。改并行分类要同时看批次边界、串行准备和完成顺序；改提示要检查普通输出和 MCP 输出，以及恢复后是否重复。

## 测试

core 库过滤器 `parallel_tool_tests` 检查批次调度，`bash_coaching_is_a_separate_reminder_on_both_protocols` 检查独立提醒。`project_knowledge::tests::session` 检查提示上限和去重；CLI 的 `--test hooks_security experience::knowledge::` 检查双协议的工具结果和恢复。

修改内置工具的任务局部作用域时，CLI 的 `--test sessions_misc sdk::` 会在两种实际栈上执行工具：子代理使用 CLI 的 `dcl-worker` 线程；ToolScript 的独立进程从 `main` 进入 `toolscript_job::run_worker_from_env`。core 库测试不能替代这两条路径。
