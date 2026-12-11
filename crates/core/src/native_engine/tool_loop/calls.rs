//! One batch of tool calls: scheduling, preparation, completion and the text kept for the model.
use super::*;
use std::time::Instant;

async fn timed<T>(run: impl std::future::Future<Output = T>) -> (T, Duration) {
    let start = Instant::now();
    let result = run.await;
    (result, start.elapsed())
}

/// Consecutive concurrency-safe calls form one batch; any other call is a batch of its own.
pub(super) fn tool_batches(calls: &[PendingToolCall]) -> Vec<&[PendingToolCall]> {
    let mut batches = Vec::new();
    let mut start = 0;
    for index in 1..=calls.len() {
        if index == calls.len() || !(calls[index - 1].concurrent && calls[index].concurrent) {
            batches.push(&calls[start..index]);
            start = index;
        }
    }
    batches
}

/// Like the reference CLI's DEEPSEEK_CODE_MAX_TOOL_USE_CONCURRENCY, default 10.
pub(super) fn max_tool_concurrency() -> usize {
    std::env::var("DEEPSEEK_CODE_MAX_TOOL_USE_CONCURRENCY")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(10)
}

pub(super) fn compact_tool_output(tool_name: &str, output: &str) -> String {
    let cleaned = model_tool_output(tool_name, output);
    let output = cleaned.as_str();
    match tool_name {
        "Edit" | "Write" | "MultiEdit" => {
            if output.len() > 500 {
                let safe_end = output
                    .char_indices()
                    .take(500)
                    .last()
                    .map(|(idx, ch)| idx + ch.len_utf8())
                    .unwrap_or(0);
                crate::performance::placeholder_preview::prefix(
                    output,
                    safe_end,
                    &format!("... (truncated, {} bytes total)", output.len()),
                )
            } else {
                output.to_string()
            }
        }
        _ => output.to_string(),
    }
}

impl ToolLoopExecutor {
    pub(crate) async fn execute_tool_call(
        &mut self,
        name: &str,
        input: &Value,
        id: &str,
    ) -> (Value, String, bool) {
        self.execute_tool_call_with(name, input, id, id).await.0
    }

    /// `id` is the occurrence identity used by events, persistence, hooks and
    /// permission prompts; `provider_id` stays the provider's raw id for
    /// outgoing protocol provenance.
    async fn execute_tool_call_with(
        &mut self,
        name: &str,
        input: &Value,
        id: &str,
        provider_id: &str,
    ) -> ((Value, String, bool), Duration) {
        let prepared = Box::pin(self.prepare_tool_call_with(name, input, id, provider_id)).await;
        let (ran, elapsed) = match prepared.step {
            CallStep::Builtin(input, _) if name == "CrpRunTest" => {
                let start = Instant::now();
                let result = match self.super_agent.clone() {
                    Some(runtime) => {
                        crate::super_agent::tester::submission::run(&runtime, self, input.clone())
                            .await
                    }
                    None => Err(anyhow::anyhow!("Use the assigned Tester session")),
                };
                let failed = result.is_err();
                (
                    (
                        input,
                        result
                            .map(|v| v.to_string())
                            .unwrap_or_else(|e| format!("Error: {e:#}")),
                        failed,
                    ),
                    start.elapsed(),
                )
            }
            CallStep::Finished(result) => (result, prepared.inline_duration),
            CallStep::Builtin(input, approved) => {
                self.run_prepared_builtin(name, &input, id, approved).await
            }
        };
        let result = self
            .complete_tool_call_with(name, id, prepared.pre_contexts, ran)
            .await;
        (result, elapsed)
    }

    /// Runs a call the host decided on, such as a bundled skill that drives
    /// Workflow. The switches still decide what the model may discover.
    pub(in crate::native_engine) async fn execute_host_tool(
        &mut self,
        name: &str,
        input: &Value,
        id: &str,
    ) -> (Value, String, bool) {
        let previous = self.host_tool.replace(name.to_owned());
        let ran = Box::pin(self.execute_tool_call(name, input, id)).await;
        self.host_tool = previous;
        ran
    }

    /// Runs the given calls in order, with each run of consecutive
    /// concurrency-safe calls executing together, like the reference CLI.
    /// Hooks, permission prompts and result bookkeeping stay serial; only the
    /// tool bodies overlap. Results follow the order of the calls.
    pub(super) async fn execute_tool_batch(
        &mut self,
        calls: &[PendingToolCall],
    ) -> Vec<(Value, String, bool)> {
        let mut results = self.run_tool_batch(calls).await;
        if let Some(hints) = &mut self.knowledge_hints {
            for (call, (input, output, failed)) in calls.iter().zip(&mut results) {
                if *failed {
                    continue;
                }
                for line in hints.for_result(
                    std::path::Path::new(&self.workspace_cwd),
                    &call.name,
                    input,
                    output,
                ) {
                    output.push('\n');
                    output.push_str(&line);
                    if let Some(content) = self.mcp_outputs.get_mut(&call.id) {
                        content.append_context(&line);
                    }
                }
            }
        }
        results
    }

    async fn run_tool_batch(&mut self, calls: &[PendingToolCall]) -> Vec<(Value, String, bool)> {
        let turn_cwd_guard = self.begin_turn_shell_cwd_batch(calls);
        if calls.len() < 2 || calls.iter().any(|call| call.name == "CrpRunTest") {
            let mut results = Vec::new();
            for call in calls {
                let (result, elapsed) = self
                    .execute_tool_call_with(&call.name, &call.input, &call.id, &call.provider_id)
                    .await;
                self.emit_tool_body_duration(&call.id, elapsed).await;
                results.push(result);
            }
            if let Some(guard) = turn_cwd_guard {
                guard.commit();
            }
            return results;
        }
        let mut prepared = Vec::with_capacity(calls.len());
        for call in calls {
            prepared.push(
                Box::pin(self.prepare_tool_call_with(
                    &call.name,
                    &call.input,
                    &call.id,
                    &call.provider_id,
                ))
                .await,
            );
        }
        let cwd = self.get_workspace_cwd();
        let mut pending = Vec::with_capacity(calls.len());
        let executor = &*self;
        for (call, prepared) in calls.iter().zip(&prepared) {
            pending.push(async move {
                let CallStep::Builtin(input, approved) = &prepared.step else {
                    return None;
                };
                Some(timed(executor.run_builtin(&call.name, input, &call.id, cwd, *approved)).await)
            });
        }
        let runs: Vec<_> = futures::stream::iter(pending)
            .buffered(max_tool_concurrency())
            .collect()
            .await;
        let mut results = Vec::with_capacity(calls.len());
        for ((call, prepared), run) in calls.iter().zip(prepared).zip(runs) {
            let (ran, elapsed) = match (prepared.step, run) {
                (CallStep::Finished(result), _) => (result, prepared.inline_duration),
                (CallStep::Builtin(input, _), Some((result, elapsed))) => {
                    let (output, failed) =
                        self.finish_builtin(&call.name, &input, &call.id, result);
                    ((input, output, failed), elapsed)
                }
                (CallStep::Builtin(_, _), None) => unreachable!("every prepared builtin ran"),
            };
            self.emit_tool_body_duration(&call.id, elapsed).await;
            results.push(
                self.complete_tool_call_with(&call.name, &call.id, prepared.pre_contexts, ran)
                    .await,
            );
        }
        if let Some(guard) = turn_cwd_guard {
            guard.commit();
        }
        results
    }

    async fn emit_tool_body_duration(&self, id: &str, elapsed: Duration) {
        let _ = self
            .event_tx
            .send(EngineEvent::ToolBodyDuration {
                tool_use_id: id.to_owned(),
                duration_ms: elapsed.as_millis() as u64,
            })
            .await;
    }

    pub(super) async fn run_prepared_builtin(
        &mut self,
        name: &str,
        input: &Value,
        id: &str,
        approved: bool,
    ) -> ((Value, String, bool), Duration) {
        let cwd = self.get_workspace_cwd().to_owned();
        let (result, elapsed) = timed(self.run_builtin(name, input, id, &cwd, approved)).await;
        let (output, failed) = self.finish_builtin(name, input, id, result);
        ((input.clone(), output, failed), elapsed)
    }

    /// Runs one ToolScript job through its durable owner.
    ///
    /// A background call returns the task id after admission. A foreground call
    /// waits a bounded time for the result without ever cancelling the script;
    /// if the wait elapses it returns the running task id instead.
    #[cfg(any(target_os = "android", target_os = "ios"))]
    pub(super) async fn execute_toolscript_tool(&mut self, input: &Value, id: &str) -> (Value, String, bool) {
        let failed = |message: String| (input.clone(), message, true);
        let source = input["source"].as_str().unwrap_or_default();
        if source.trim().is_empty() {
            return failed("ToolScript source is required.".into());
        }
        if source.len() > 64 * 1024 {
            return failed("ToolScript source exceeds the 64 KiB limit.".into());
        }
        let args = input.get("args").cloned().unwrap_or(Value::Null);
        let cancellation = crate::toolscript::Cancellation::new();
        match self.run_toolscript(source, &args, id, &cancellation).await {
            Ok(outcome) => (
                input.clone(),
                json!({
                    "status": "completed",
                    "value": outcome.value,
                    "logs": outcome.logs,
                    "calls_started": outcome.calls_started,
                    "calls_succeeded": outcome.calls_succeeded,
                    "calls_failed": outcome.calls_failed,
                })
                .to_string(),
                false,
            ),
            Err(error) => failed(format!("ToolScript failed: {error:#}")),
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub(super) async fn execute_toolscript_tool(&mut self, input: &Value, id: &str) -> (Value, String, bool) {
        let failed = |message: String| (input.clone(), message, true);
        let Some(root) = self
            .search_config_path
            .as_deref()
            .and_then(crate::data_layout::data_root_of)
            .map(std::path::Path::to_path_buf)
        else {
            return failed("ToolScript needs an interactive session data directory.".into());
        };
        let Some(session) = self.conv_id.clone() else {
            return failed("ToolScript needs a session.".into());
        };
        let source = input["source"].as_str().unwrap_or_default();
        if source.trim().is_empty() {
            return failed("ToolScript source is required.".into());
        }
        if source.len() > 64 * 1024 {
            return failed("ToolScript source exceeds the 64 KiB limit.".into());
        }
        let background = input["run_in_background"] == true;
        let mode = self
            .permission_manager
            .as_ref()
            .map(|manager| manager.get_mode())
            .unwrap_or(crate::permissions::PermissionMode::AskPermissions);
        let spec = crate::native_engine::toolscript_job::JobSpec {
            history: self
                .executor_history
                .as_ref()
                .and_then(ExecutorHistory::address),
            id: String::new(),
            session: session.clone(),
            workspace: self.workspace_cwd.clone(),
            assistant_id: self.parent_message_id.clone(),
            parent_tool_use_id: id.to_owned(),
            provider_id: self.provider.provider.id.clone(),
            model: self.provider.model.id.clone(),
            source: source.to_owned(),
            args: input.get("args").cloned().unwrap_or(Value::Null),
            data_dir: root.to_string_lossy().into_owned(),
            settings_path: self
                .search_config_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
            loaded_tools: self.loaded_tools.iter().cloned().collect(),
            edit_tool_profile: self.edit_tool_profile,
            reasoning: self.reasoning_mode.clone(),
            permission_mode: crate::services::session_permission_mode::name(mode).to_owned(),
            member_launch_rules: self
                .member_router
                .as_ref()
                .and(self.permission_manager.as_ref())
                .map(|m| m.launch_rules(&session))
                .unwrap_or_default(),
            allowed_tools: self.allowed_tools.clone(),
            exposed_tools: self
                .exposed_tools
                .as_ref()
                .map(|names| names.iter().cloned().collect()),
            source_sha256: ring::digest::digest(&ring::digest::SHA256, source.as_bytes())
                .as_ref()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
            // Foreground and background jobs share this owning frontend.
            interactive: self.permission_host_available,
        };
        let mut start = match crate::native_engine::toolscript_job::start_bound_job(
            &root,
            spec,
            Some(&self.provider),
        )
        .await
        {
            Ok(start) => start,
            Err(error) => return failed(format!("ToolScript could not start: {error:#}")),
        };
        if let Some(lease) = start.approval_host.take() {
            self.start_toolscript_approval_host(&start.directory, id, lease);
        }
        if background {
            return (
                input.clone(),
                json!({
                    "task_id": start.id,
                    "status": "running",
                    "message": "ToolScript is running in the background. To read its paged output, load TaskGet with ToolLoad (names: [\"TaskGet\"]), then call TaskGet with block:true to wait; TaskStop stops it.",
                })
                .to_string(),
                false,
            );
        }
        let deadline =
            tokio::time::Instant::now() + crate::native_engine::toolscript_job::FOREGROUND_WAIT;
        loop {
            let state = match crate::native_engine::toolscript_job::state(&start.directory) {
                Ok(state) => state,
                Err(error) => return failed(format!("ToolScript state is unreadable: {error:#}")),
            };
            if state.is_terminal() {
                let value = crate::native_engine::toolscript_job::terminal_output(
                    &start.directory,
                    &start.id,
                );
                return (
                    input.clone(),
                    serde_json::to_string(&value).unwrap_or_default(),
                    state.status != "completed",
                );
            }
            // A foreground response wait is not an approval timeout. Keep
            // its owning turn alive while the ordinary approval is pending.
            if tokio::time::Instant::now() >= deadline
                && !toolscript_approval::has_pending_request(&start.directory)
            {
                return (
                    input.clone(),
                    json!({
                        "task_id": start.id,
                        "status": state.status,
                        "message": "ToolScript is still running. To read its paged output, load TaskGet with ToolLoad (names: [\"TaskGet\"]); TaskStop stops it.",
                    })
                    .to_string(),
                    false,
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Whether a call only reads, so it may run alongside neighbouring calls.
    pub(super) fn is_concurrency_safe(&self, name: &str, input: &Value) -> bool {
        match name {
            // A batch can ask between entries (including HTTPS domain rules).
            // Isolate such calls; approved pages still overlap internally.
            "WebFetch" => !is_http_fetch_input(input) && !self.batch_may_prompt(input),
            "Read" | "Glob" | "Grep" | "ListDir" | "WebSearch" | "ToolLoad" => true,
            "Codex" | "ClaudeCode" | "DeepSeekCode" => {
                input["mode"].as_str().is_none_or(|mode| mode == "read-only")
            }
            "Bash" => {
                !self.skill_shell_active
                    && input["run_in_background"] != true
                    && input["command"]
                        .as_str()
                        .is_some_and(crate::permissions::shell_read_only::is_read_only)
                    && !self.sandbox_may_ask()
            }
            _ => false,
        }
    }

    /// PreToolUse hooks and every permission check, in call order. A call that
    /// is not a plain builtin finishes here.
    pub(super) async fn prepare_tool_call(&mut self, name: &str, input: &Value, id: &str) -> PreparedCall {
        self.prepare_tool_call_with(name, input, id, id).await
    }

    pub(super) async fn prepare_tool_call_with(
        &mut self,
        name: &str,
        input: &Value,
        id: &str,
        provider_id: &str,
    ) -> PreparedCall {
        let finished = |input: Value, output: String| PreparedCall {
            pre_contexts: None,
            step: CallStep::Finished((input, output, true)),
            inline_duration: Duration::ZERO,
        };
        // The retired duplicate plan entry fails before hooks, permission
        // prompts or dispatch, even if stale settings still enable it.
        if name == "plan_mode" {
            return finished(input.clone(), "Unknown tool: plan_mode".into());
        }
        if !input.is_object() {
            return finished(input.clone(), format!("Invalid {name} arguments: expected a complete JSON object; resend the call with all required fields. Tool was not executed."));
        }
        if let Some(violation) = self.loading_violation(name) {
            // Hidden Super schemas must still report the common hard gate.
            // Loaded tools keep their ordinary input-rewriting hook order.
            if let Some(reason) = self.super_agent_hard_denial(name, input) {
                return finished(input.clone(), format!("Permission denied: {reason}"));
            }
            return finished(input.clone(), violation);
        }
        if let Err(error) = self.refresh_member_policy() {
            return finished(input.clone(), format!("Permission denied: {error:#}"));
        }
        self.sync_parent_permission_mode();
        if let Some(cwd) = &self.fallback_cwd {
            if !crate::tools::is_shell_cwd_allowed(std::path::Path::new(cwd), &self.workspace_cwd) {
                return finished(input.clone(), format!(
                    "The fallback directory {cwd} is outside the session's allowed directories. Tool not executed."
                ));
            }
        }
        self.mcp_outputs.remove(id);
        if let Err(error) = self.ensure_permission_continuation() {
            return finished(input.clone(), error.to_string());
        }
        if self.pending_plan_reset.is_some() {
            return finished(input.clone(), "Tool skipped: the user cleared planning context. Request it again from the approved implementation context.".into());
        }
        use crate::services::tool_hooks::HookEvent;
        let Some(hooks) = self.hooks.clone() else {
            let mut start = None;
            let step =
                Box::pin(self.dispatch_tool_call(name, input, id, provider_id, &mut start)).await;
            return PreparedCall {
                pre_contexts: None,
                step,
                inline_duration: start.map_or(Duration::ZERO, |s| s.elapsed()),
            };
        };
        let session = self.conv_id.clone().unwrap_or_else(|| "unknown".into());
        let pre = match hooks
            .run(
                HookEvent::PreToolUse,
                &session,
                json!({"tool_name":name,"tool_input":input,"tool_use_id":id}),
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                return finished(
                    input.clone(),
                    format!("PreToolUse hook failed; tool not executed: {error:#}"),
                )
            }
        };
        if pre.blocked {
            return finished(
                input.clone(),
                format!("PreToolUse hook blocked tool: {}", pre.reason),
            );
        }
        let mut input = pre.updated_input.unwrap_or_else(|| input.clone());
        if pre.ask_permission
            && !self.permission_manager.as_ref().is_some_and(|manager| {
                manager.get_mode() == crate::permissions::PermissionMode::BypassPermissions
            })
        {
            if self.permission_manager.as_ref().is_some_and(|manager| {
                manager.get_mode() == crate::permissions::PermissionMode::DontAsk
            }) {
                return finished(
                    input,
                    "dontAsk mode: hook requested permission; tool was not executed".into(),
                );
            }
            let hook_decision = self
                .permission_manager
                .as_ref()
                .map(|pm| self.evaluate_tool_input(pm, name, &input).result)
                .unwrap_or(PermissionResult::Granted);
            if let PermissionResult::Denied(reason) = hook_decision {
                return finished(input, format!("Permission denied: {reason}"));
            }
            input = match self.request_hook_approval_with(name, &input, id).await {
                Ok(actual) => actual,
                Err(error) => {
                    return finished(input, format!("Hook requested permission: {error:#}"))
                }
            };
            self.approved_call = Some(tool_approval::ExactApproval {
                tool: name.into(),
                input: input.clone(),
                id: id.into(),
                pre_tool_hook: false,
            });
        }
        if pre.allow_permission
            && !pre.ask_permission
            && !matches!(
                name,
                "AskUserQuestion" | "AskUser" | "EnterPlanMode" | "ExitPlanMode"
            )
        {
            let can_replace_prompt = self.permission_manager.as_ref().is_none_or(|manager| {
                let decision = self.evaluate_tool_input(manager, name, &input);
                decision.origin == crate::permissions::DecisionOrigin::DefaultPrompt
                    || matches!(decision.result, PermissionResult::Granted)
            });
            if can_replace_prompt {
                if let Err(error) = self.validate_approved_input_for(name, &input, true).await {
                    return finished(input, format!("PreToolUse allow rejected: {error:#}"));
                }
                self.approved_call = Some(tool_approval::ExactApproval {
                    tool: name.into(),
                    input: input.clone(),
                    id: id.into(),
                    pre_tool_hook: true,
                });
            }
        }
        // Updated arguments pass through the complete normal permission path.
        let mut start = None;
        let step =
            Box::pin(self.dispatch_tool_call(name, &input, id, provider_id, &mut start)).await;
        let inline_duration = start.map_or(Duration::ZERO, |s| s.elapsed());
        self.approved_call = None;
        for warning in pre.warnings {
            tracing::warn!("PreToolUse hook: {warning}");
        }
        let pre_contexts = pre
            .additional_context
            .into_iter()
            .map(|context| format!("PreToolUse context: {context}"))
            .collect();
        PreparedCall {
            pre_contexts: Some(pre_contexts),
            step,
            inline_duration,
        }
    }

    /// PostToolUse hooks for a call that went through `prepare_tool_call`.
    pub(super) async fn complete_tool_call(
        &mut self,
        name: &str,
        id: &str,
        pre_contexts: Option<Vec<String>>,
        ran: (Value, String, bool),
    ) -> (Value, String, bool) {
        self.complete_tool_call_with(name, id, pre_contexts, ran)
            .await
    }

    pub(super) async fn complete_tool_call_with(
        &mut self,
        name: &str,
        id: &str,
        pre_contexts: Option<Vec<String>>,
        ran: (Value, String, bool),
    ) -> (Value, String, bool) {
        use crate::services::tool_hooks::HookEvent;
        let (Some(mut contexts), Some(hooks)) = (pre_contexts, self.hooks.clone()) else {
            self.record_codegraph_result(name, &ran.0, &ran.1, ran.2);
            return ran;
        };
        let session = self.conv_id.clone().unwrap_or_else(|| "unknown".into());
        let (actual, mut output, mut failed) = ran;
        let mut mcp_output = self.mcp_outputs.remove(id);
        if mcp_output.is_none() {
            for context in contexts.drain(..) {
                output.push('\n');
                output.push_str(&context);
            }
        }
        let event = if failed {
            HookEvent::PostToolUseFailure
        } else {
            HookEvent::PostToolUse
        };
        let mut payload = json!({"tool_name":name,"tool_input":actual,"tool_use_id":id});
        if failed {
            payload["error"] = json!(output);
            payload["is_interrupt"] = json!(false);
        } else {
            payload["tool_response"] = mcp_output
                .as_ref()
                .map(|value| value.content.clone())
                .unwrap_or_else(|| json!(output));
        }
        match hooks.run(event, &session, payload).await {
            Ok(post) => {
                if !failed {
                    if let (Some(content), Some(replacement)) =
                        (&mut mcp_output, &post.updated_mcp_tool_output)
                    {
                        content.replace(replacement);
                    }
                }
                for context in post.additional_context {
                    contexts.push(format!("{event:?} context: {context}"));
                }
                for warning in post.warnings {
                    tracing::warn!("{event:?} hook: {warning}");
                }
                if post.blocked {
                    contexts.push(format!(
                        "{event:?} hook requires attention: {}",
                        post.reason
                    ));
                    failed = true;
                }
            }
            Err(error) => {
                contexts.push(format!("{event:?} hook failed: {error:#}"));
                failed = true;
            }
        }
        if let Some(mut content) = mcp_output {
            for context in contexts {
                content.append_context(&context);
            }
            output = content.display();
            self.mcp_outputs.insert(id.to_owned(), content);
        } else {
            for context in contexts {
                output.push('\n');
                output.push_str(&context);
            }
        }
        self.record_codegraph_result(name, &actual, &output, failed);
        (actual, output, failed)
    }

    fn record_tool_usage(&self, tool_name: &str) {
        if let Some(tools) = &self.learning_tools {
            if let Ok(mut tools) = tools.lock() {
                if tools.len() < 256 {
                    tools.push(tool_name.to_string());
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn retained_tool_output(&self, tool_name: &str, output: &str) -> String {
        self.retained_tool_output_for_id(tool_name, output, None)
    }

    #[cfg(test)]
    pub(super) fn retained_tool_output_for_id(&self, name: &str, raw: &str, id: Option<&str>) -> String {
        self.unsaved_override(name, raw, id)
            .unwrap_or_else(|| self.ordinary_preview(name, raw, id))
    }

    pub(super) fn summary_enabled(&self, root: Option<&std::path::Path>) -> bool {
        crate::config::command_output::enabled(root, std::path::Path::new(self.get_workspace_cwd()))
    }

    fn unsaved_override(&self, name: &str, raw: &str, id: Option<&str>) -> Option<String> {
        let root = self
            .search_config_path
            .as_deref()
            .and_then(crate::data_layout::data_root_of);
        crate::db::model_results::result_override(
            name,
            raw,
            root,
            self.conv_id.as_deref().unwrap_or_default(),
            id,
            std::path::Path::new(self.get_workspace_cwd()),
        )
        .map(|v| v.text)
    }

    pub(super) fn ordinary_preview(&self, name: &str, raw: &str, id: Option<&str>) -> String {
        model_output::ordinary_preview(
            name,
            raw,
            id,
            self.search_config_path
                .as_deref()
                .and_then(crate::data_layout::data_root_of),
            std::path::Path::new(self.get_workspace_cwd()),
        )
    }

    pub(super) fn completed_model_text(
        &mut self,
        call: &PendingToolCall,
        input: &Value,
        output: &str,
        failed: bool,
    ) -> Result<String> {
        self.record_tool_usage(&call.name);
        let cwd = std::path::Path::new(self.get_workspace_cwd());
        let view = if let (Some(history), Some(message)) = (
            self.session_search_storage(),
            self.parent_message_id.as_deref(),
        ) {
            history
                .complete_model_result(message, &call.id, &call.name, input, output, failed, cwd)?
        } else {
            self.unsaved_override(&call.name, output, Some(&call.id))
        };
        let text = if let Some(text) = view {
            self.projected_results
                .record(&call.provider_id, &Value::String(text.clone()));
            text
        } else {
            self.ordinary_preview(&call.name, output, Some(&call.id))
        };
        if !failed && is_foreground_bash_call(&call.name, input) && text.contains("**Source Code**")
        {
            if let Some(command) = input["command"].as_str() {
                let raw = serde_json::from_str::<Value>(output).ok();
                let dir = raw
                    .as_ref()
                    .and_then(|v| v["cwd"].as_str())
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.shell_result_cwd());
                if let Some(project) =
                    codegraph_explore_project(command, std::path::Path::new(&dir))
                {
                    self.record_codegraph_view(&project, &text);
                }
            }
        }
        Ok(text)
    }

    pub(super) fn finish_mcp_output(
        &mut self,
        id: &str,
        name: &str,
        input: &Value,
        display: &str,
        failed: bool,
        content: Option<McpOutput>,
    ) -> Result<Option<McpOutput>> {
        let Some(mut content) = content else {
            return Ok(None);
        };
        let mut model = content.content.clone();
        if project_result_content(
            name,
            &mut model,
            self.search_config_path
                .as_deref()
                .and_then(crate::data_layout::data_root_of),
            self.conv_id.as_deref().unwrap_or_default(),
        ) {
            self.record_tool_usage(name);
            content.model_content = Some(model.clone());
        } else if !content.has_images() {
            self.record_tool_usage(name);
            self.retain_content(name, &mut model);
        }
        if let Some(history) = self.session_search_storage() {
            let started = std::time::Instant::now();
            if self.parent_message_id.is_none() {
                if let ExecutorHistory::Session(session) = &history {
                    self.parent_message_id = Some(session.write(|w| w.append("assistant", ""))?);
                }
            }
            history
                .save_mcp(
                    self.parent_message_id.as_deref(),
                    id,
                    &content,
                    display,
                    failed,
                )
                .map_err(|error| {
                    crate::db::write_boundary_context(
                        "save MCP tool output",
                        history.id(),
                        started,
                        error,
                    )
                })?;
        }
        content.content = model;
        if !failed && name == "mcp__codegraph__codegraph_explore" {
            let project = std::path::Path::new(&self.workspace_cwd)
                .join(input["projectPath"].as_str().unwrap_or(""));
            self.record_codegraph_view(&project, &content.openai_text());
        }
        Ok(Some(content))
    }

    /// Records files the model has seen and turns Read images into model image content.
    pub(super) fn finish_builtin(
        &mut self,
        tool_name: &str,
        tool_input: &Value,
        tool_use_id: &str,
        result: Result<Value>,
    ) -> (String, bool) {
        let mut value = match result {
            Ok(value) => value,
            Err(error) => {
                let error = error.to_string();
                let mut output = format!("Error: {error}");
                if tool_name == "Bash" {
                    self.bash_coaching.append_missing_command_notice(
                        &error, self.file_state.session.as_ref(), &mut output,
                    );
                }
                return (output, true);
            }
        };
        if tool_name == "Browser" {
            if let Value::String(text) = value {
                return (text, false);
            }
        }
        if matches!(
            tool_name,
            "Read" | "Edit" | "Write" | "MultiEdit" | "NotebookEdit"
        ) {
            if tool_name == "Read" {
                self.file_state.views.annotate(
                    std::path::Path::new(&self.workspace_cwd),
                    tool_input,
                    &mut value,
                );
            }
            if tool_name == "Read" && tool_input.get("files").is_some_and(Value::is_array) {
                if self.file_state.session.is_none() {
                    if let Some(entries) = value.get("files").and_then(Value::as_array) {
                        for entry in entries {
                            if entry["ok"].as_bool() == Some(true) {
                                if let Some(file_path) = entry["file_path"].as_str() {
                                    self.record_seen_file(file_path);
                                }
                            }
                        }
                    }
                }
            } else if let Some(file_path) = tool_input["file_path"]
                .as_str()
                .or_else(|| tool_input["notebook_path"].as_str())
            {
                if tool_name != "Read" || self.file_state.session.is_none() {
                    self.record_seen_file(file_path);
                }
                if tool_name != "Read" {
                    self.forget_codegraph_view(file_path);
                }
            }
        } else if tool_name == "ApplyPatch" && value["success"].as_bool() == Some(true) {
            if let Some(applied) = value.get("applied").and_then(Value::as_array) {
                for entry in applied {
                    for path in [entry["path"].as_str(), entry["destination"].as_str()]
                        .into_iter()
                        .flatten()
                    {
                        self.forget_codegraph_view(path);
                    }
                    if entry["action"].as_str() == Some("deleted") {
                        continue;
                    }
                    if let Some(path) = entry["destination"]
                        .as_str()
                        .or_else(|| entry["path"].as_str())
                    {
                        self.record_seen_file(path);
                    }
                }
            }
        }
        match take_read_image(tool_name, &mut value) {
            Some(Ok((text, content))) => {
                self.mcp_outputs.insert(tool_use_id.to_owned(), content);
                return (text, false);
            }
            Some(Err(error)) => return (error, true),
            None => {}
        }
        (
            serde_json::to_string_pretty(&value).unwrap_or_default(),
            false,
        )
    }
}
