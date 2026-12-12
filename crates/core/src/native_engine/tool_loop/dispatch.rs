//! Routing a call to the tool that handles it, and the read-before-edit records.
use super::*;

/// File paths passed to Read/Edit/Write/MultiEdit in either provider's history format.
fn collect_file_tool_paths(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Array(items) => items
            .iter()
            .for_each(|item| collect_file_tool_paths(item, out)),
        Value::Object(map) => {
            let file_tool = |name: &Value| {
                matches!(name.as_str(), Some("Read" | "Edit" | "Write" | "MultiEdit"))
            };
            if map.get("type").and_then(Value::as_str) == Some("tool_use")
                && map.get("name").is_some_and(file_tool)
            {
                if let Some(input) = map.get("input") {
                    for path in crate::tools::read::requested_paths(input) {
                        out.push(path.to_owned());
                    }
                }
            }
            if let Some(function) = map
                .get("function")
                .filter(|function| file_tool(&function["name"]))
            {
                let arguments = function["arguments"]
                    .as_str()
                    .and_then(|text| serde_json::from_str::<Value>(text).ok())
                    .unwrap_or_else(|| function["arguments"].clone());
                for path in crate::tools::read::requested_paths(&arguments) {
                    out.push(path.to_owned());
                }
            }
            map.values()
                .for_each(|item| collect_file_tool_paths(item, out));
        }
        _ => {}
    }
}

impl ToolLoopExecutor {
    #[cfg(test)]
    pub(super) fn execute_tool_call_inner<'a>(
        &'a mut self,
        tool_name: &'a str,
        tool_input: &'a Value,
        tool_use_id: &'a str,
        provider_id: &'a str,
    ) -> futures::future::BoxFuture<'a, CallStep> {
        Box::pin(async move {
            self.dispatch_tool_call(tool_name, tool_input, tool_use_id, provider_id, &mut None)
                .await
        })
    }

    pub(super) async fn dispatch_tool_call(
        &mut self,
        tool_name: &str,
        tool_input: &Value,
        _tool_use_id: &str,
        provider_id: &str,
        body_start: &mut Option<std::time::Instant>,
    ) -> CallStep {
        if let Err(error) = self.refresh_provider() {
            return CallStep::Finished((tool_input.clone(), error.to_string(), true));
        }
        // A batch has no single host for domain rules or dontAsk to evaluate.
        // Its builtin checks all hard gates and permissions on each single input.
        if tool_name == "WebFetch" && tool_input.get("urls").is_some() {
            return CallStep::Builtin(tool_input.clone(), false);
        }
        // Hard denials are enforced before any permission prompt. A pending
        // Super Agent plan approval, a Router edit, or an agent tool allowlist
        // must not become a user-confirmable prompt that could authorize it.
        // A pre-tool hook that already allowed this exact call keeps the
        // existing prompt-mode semantics, but not the hard gates above.
        let hook_allowed = self.approved_call.as_ref().is_some_and(|approval| {
            approval.pre_tool_hook
                && approval.tool == tool_name
                && approval.input == *tool_input
                && approval.id == _tool_use_id
        });
        if let Some(reason) = self.permission_hard_denial_for(tool_name, tool_input, hook_allowed) {
            return CallStep::Finished((
                tool_input.clone(),
                format!("Permission denied: {reason}"),
                true,
            ));
        }
        // Defense in depth: `prepare_tool_call` already rejects the retired
        // duplicate plan entry before hooks or permission checks, so a direct
        // call here must also fail without reaching legacy or task storage.
        if tool_name == "plan_mode" {
            return CallStep::Finished((
                tool_input.clone(),
                "Unknown tool: plan_mode".into(),
                true,
            ));
        }
        let canonical = crate::permissions::patterns::canonical_tool_name(tool_name);
        if self.allowed_tools.as_ref().is_some_and(|names| {
            !names
                .iter()
                .any(|name| name == tool_name || name == canonical)
        }) {
            return CallStep::Finished((
                tool_input.clone(),
                "Tool is not allowed by this agent definition".into(),
                true,
            ));
        }
        if self.read_only_shell && tool_name == "Bash" {
            let command = tool_input["command"].as_str().unwrap_or_default();
            let wants_background =
                tool_input["run_in_background"] == true || tool_input["detach"] == true;
            if wants_background || !crate::permissions::shell_read_only::is_read_only(command) {
                return CallStep::Finished((
                    tool_input.clone(),
                    "This agent can run read-only shell commands only (for example git log, git blame, ls, find, cat); this command was refused.".into(),
                    true,
                ));
            }
        }
        if crate::super_agent::tester::assignment::tester_tool(tool_name, tool_input) {
            let authority = self
                .super_agent
                .as_ref()
                .context("Use the assigned Tester session")
                .and_then(|runtime| {
                    crate::super_agent::tester::assignment::authorize_tool(
                        runtime, tool_name, tool_input,
                    )
                });
            if let Err(error) = authority {
                return CallStep::Finished((
                    tool_input.clone(),
                    format!("Permission denied: {error:#}"),
                    true,
                ));
            }
            match self
                .check_permission_with(tool_name, tool_input, _tool_use_id)
                .await
            {
                PermissionResult::Denied(reason) => {
                    return CallStep::Finished((
                        tool_input.clone(),
                        format!("Permission denied: {reason}"),
                        true,
                    ))
                }
                PermissionResult::RequiresConfirmation(message) => {
                    return self
                        .prepare_after_confirmation_with(
                            tool_name,
                            tool_input,
                            _tool_use_id,
                            provider_id,
                            &message,
                            body_start,
                        )
                        .await
                }
                PermissionResult::Granted => {}
            }
            if tool_name == "CrpRunTest" {
                return CallStep::Builtin(tool_input.clone(), true);
            }
        }
        if crate::super_agent::crp::handles(tool_name) {
            *body_start = Some(std::time::Instant::now());
            // Authority is verified from durable records inside the tool, so a
            // stale or forged call is rejected even if it bypassed the schema.
            let output = match &self.super_agent {
                Some(runtime) => {
                    match crate::super_agent::crp::execute(
                        runtime,
                        tool_name,
                        tool_input.clone(),
                        _tool_use_id,
                    ) {
                        Ok(value) => value.to_string(),
                        Err(error) => format!("Error: {error:#}"),
                    }
                }
                None => "Error: Super Agent tools are unavailable in this session".into(),
            };
            let is_error = output.starts_with("Error:");
            return CallStep::Finished((tool_input.clone(), output, is_error));
        }
        if self.is_plan_document_tool(tool_name, tool_input)
            || (self
                .permission_manager
                .as_ref()
                .is_some_and(|pm| pm.get_mode() == crate::permissions::PermissionMode::PlanMode)
                && matches!(tool_name, "Write" | "Edit"))
        {
            *body_start = Some(std::time::Instant::now());
            return CallStep::Finished(
                self.execute_plan_document(tool_name, tool_input, _tool_use_id)
                    .await,
            );
        }
        if matches!(tool_name, "EnterPlanMode" | "ExitPlanMode") {
            *body_start = Some(std::time::Instant::now());
            return CallStep::Finished(
                self.execute_plan_transition(tool_name, tool_input, _tool_use_id)
                    .await,
            );
        }
        if tool_name == "Agent" || (tool_name == "team" && tool_input["operation"] == "run") {
            match self
                .check_permission_with(tool_name, tool_input, _tool_use_id)
                .await
            {
                PermissionResult::Denied(reason) => {
                    return CallStep::Finished((
                        tool_input.clone(),
                        format!("Permission denied: {reason}"),
                        true,
                    ))
                }
                PermissionResult::RequiresConfirmation(message) => {
                    return self
                        .prepare_after_confirmation_with(
                            tool_name,
                            tool_input,
                            _tool_use_id,
                            provider_id,
                            &message,
                            body_start,
                        )
                        .await
                }
                PermissionResult::Granted => {}
            }
        }
        if tool_name == "team" && tool_input["operation"] == "run" {
            *body_start = Some(std::time::Instant::now());
            let result = Box::pin(self.execute_team(tool_input)).await;
            let failed = result.is_err();
            let output = match result {
                Ok(value) => value.to_string(),
                Err(error) => error.to_string(),
            };
            return CallStep::Finished((tool_input.clone(), output, failed));
        }
        if matches!(tool_name, "TeamCreate" | "TeamDelete" | "TeamSpawn") {
            match self
                .check_permission_with(tool_name, tool_input, _tool_use_id)
                .await
            {
                PermissionResult::Denied(reason) => {
                    return CallStep::Finished((
                        tool_input.clone(),
                        format!("Permission denied: {reason}"),
                        true,
                    ))
                }
                PermissionResult::RequiresConfirmation(message) => {
                    return self
                        .prepare_after_confirmation_with(
                            tool_name,
                            tool_input,
                            _tool_use_id,
                            provider_id,
                            &message,
                            body_start,
                        )
                        .await
                }
                PermissionResult::Granted => {}
            }
            *body_start = Some(std::time::Instant::now());
            let result = if tool_name == "TeamSpawn" {
                Box::pin(self.execute_team_spawn(tool_input)).await
            } else {
                match (
                    self.search_config_path
                        .as_deref()
                        .and_then(crate::data_layout::data_root_of),
                    self.conv_id.as_deref(),
                ) {
                    (Some(root), Some(session)) => crate::tools::teams::execute(
                        tool_name,
                        tool_input,
                        root,
                        session,
                        std::path::Path::new(&self.workspace_cwd),
                        Some(&self.provider.model.id),
                    ),
                    _ => Err(anyhow::anyhow!(
                        "Team tools require an active session and runtime directory"
                    )),
                }
            };
            let failed = result.is_err();
            let output = match result {
                Ok(value) => value.to_string(),
                Err(error) => error.to_string(),
            };
            return CallStep::Finished((tool_input.clone(), output, failed));
        }
        if tool_name == "ListAgents" {
            *body_start = Some(std::time::Instant::now());
            let result = match (
                self.search_config_path
                    .as_deref()
                    .and_then(crate::data_layout::data_root_of),
                self.conv_id.as_deref(),
            ) {
                (Some(root), Some(session)) => crate::services::session_messages::context(root)
                    .and_then(|context| {
                        crate::tools::agent_messages::list_agents(&context, session)
                    }),
                _ => Err(anyhow!("ListAgents needs an interactive session")),
            };
            return CallStep::Finished((
                tool_input.clone(),
                match &result {
                    Ok(value) => value.to_string(),
                    Err(error) => format!("Error: {error:#}"),
                },
                result.is_err(),
            ));
        }
        if tool_name == "SendMessage" && tool_input["notify_when_idle"] == true {
            return CallStep::Finished((
                tool_input.clone(),
                "Error: notify_when_idle is not supported by this runtime yet; send without it."
                    .into(),
                true,
            ));
        }
        // Like the reference CLI, a bare {to, message} is a send.
        let normalized_message;
        let tool_input = if tool_name == "SendMessage" && tool_input["operation"].is_null() {
            let mut input = tool_input.clone();
            input["operation"] = json!("send");
            if let Some(object) = input.as_object_mut() {
                object.remove("summary");
                object.remove("notify_when_idle");
            }
            normalized_message = input;
            &normalized_message
        } else {
            tool_input
        };
        if tool_name == "SendMessage" {
            match self
                .check_permission_with(tool_name, tool_input, _tool_use_id)
                .await
            {
                PermissionResult::Denied(reason) => {
                    return CallStep::Finished((
                        tool_input.clone(),
                        format!("Team message access denied: {reason}"),
                        true,
                    ))
                }
                PermissionResult::RequiresConfirmation(message) => {
                    return self
                        .prepare_after_confirmation_with(
                            tool_name,
                            tool_input,
                            _tool_use_id,
                            provider_id,
                            &message,
                            body_start,
                        )
                        .await
                }
                PermissionResult::Granted => {}
            }
            *body_start = Some(std::time::Instant::now());
            let result = match (
                self.search_config_path
                    .as_deref()
                    .and_then(crate::data_layout::data_root_of),
                self.conv_id.as_deref(),
            ) {
                (Some(root), Some(session)) => crate::services::session_messages::context(root)
                    .and_then(|context| {
                        crate::tools::agent_messages::execute_live(
                            &context,
                            session,
                            tool_input.clone(),
                        )
                    }),
                _ => Err(anyhow::anyhow!(
                    "Session-local message routing is unavailable"
                )),
            };
            let failed = result.is_err();
            let mut result = result;
            if matches!(
                tool_input["operation"].as_str(),
                Some("send" | "shutdown_request" | "shutdown_response" | "plan_approval_response")
            ) {
                if let Ok(value) = &mut result {
                    let targets: Vec<String> = value["delivered"]
                        .as_array()
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|item| item["session_id"].as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut resumes = Vec::new();
                    for recipient in targets {
                        let owned = {
                            let registry = self
                                .owned_children
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            registry.get(&recipient).is_some_and(|entry| {
                                Some(entry.parent.as_str()) == self.conv_id.as_deref()
                            })
                        };
                        if !owned {
                            continue;
                        }
                        match Box::pin(self.resume_owned_child(&recipient, None, true)).await {
                            Ok(resumed) => {
                                resumes.push(json!({"session_id":recipient,"status":"resumed_in_owner_turn","resume":resumed}));
                            }
                            Err(error) => {
                                resumes.push(json!({"session_id":recipient,"status":"needs_resume","reason":error.to_string()}));
                            }
                        }
                    }
                    if !resumes.is_empty() {
                        value["resumes"] = json!(resumes);
                        value["delivery"] = json!("resumed_in_owner_turn");
                    }
                }
            }
            let output = match result {
                Ok(value) => value.to_string(),
                Err(error) => error.to_string(),
            };
            return CallStep::Finished((tool_input.clone(), output, failed));
        }
        if tool_name == "Agent" {
            *body_start = Some(std::time::Instant::now());
            let normalized = if tool_name == "Agent" {
                delegation::normalize_agent_input(
                    tool_input,
                    self.delegation_depth == 0 && self.conv_id.is_some(),
                )
            } else {
                tool_input.clone()
            };
            let result =
                Box::pin(self.execute_delegated_invocation(&normalized, _tool_use_id)).await;
            let failed = result.is_err();
            let output = match result {
                Ok(value) => value.to_string(),
                Err(error) => {
                    self.adopt_child_interruption(&error);
                    format!("Delegation failed: {error}")
                }
            };
            return CallStep::Finished((tool_input.clone(), output, failed));
        }
        if tool_name == "AskUserQuestion" {
            *body_start = Some(std::time::Instant::now());
            return CallStep::Finished(
                self.execute_ask_user_question(tool_input, _tool_use_id)
                    .await,
            );
        }
        if tool_name == "CompactContext" {
            *body_start = Some(std::time::Instant::now());
            let result = (|| -> Result<String> {
                anyhow::ensure!(
                    self.compaction_requests_available(),
                    "CompactContext is only available in an interactive terminal session"
                );
                let keep = tool_input["keep"]
                    .as_str()
                    .context("CompactContext requires keep")?;
                let (used, window) = self.context_usage.context(
                    "CompactContext is only available in an interactive terminal session",
                )?;
                crate::services::compaction_requests::request(
                    &self
                        .session_search_storage()
                        .context("Compaction history unavailable")?,
                    self.conv_id.as_deref().unwrap(),
                    keep,
                    used,
                    window,
                )
            })();
            let failed = result.is_err();
            if !failed {
                self.compaction_queued = true;
            }
            return CallStep::Finished((
                tool_input.clone(),
                result.unwrap_or_else(|error| format!("{error:#}")),
                failed,
            ));
        }
        if tool_name == "Restart" {
            *body_start = Some(std::time::Instant::now());
            let result = (|| -> Result<String> {
                anyhow::ensure!(
                    self.compaction_requests_available(),
                    "Restart is only available in an interactive terminal session"
                );
                let reason = tool_input["reason"].as_str();
                crate::services::restart_requests::request(
                    &self
                        .session_search_storage()
                        .context("Restart storage unavailable")?,
                    self.conv_id.as_deref().unwrap(),
                    reason,
                    tool_input.get("auto_continue").map(|v| v.as_bool().context("auto_continue must be a boolean")).transpose()?.unwrap_or(false),
                )
            })();
            let failed = result.is_err();
            return CallStep::Finished((
                tool_input.clone(),
                result.unwrap_or_else(|error| format!("{error:#}")),
                failed,
            ));
        }
        if tool_name == "ProposeGoal" {
            *body_start = Some(std::time::Instant::now());
            let result = (|| -> Result<Value> {
                anyhow::ensure!(self.goal_proposals_available(), "ProposeGoal is only available in an attached local main session outside plan mode");
                crate::services::goal_proposals::propose(
                    self.goal_db.as_ref().unwrap(),
                    self.conv_id.as_deref().unwrap(),
                    self.search_config_path
                        .as_deref()
                        .unwrap()
                        .parent()
                        .unwrap(),
                    std::path::Path::new(&self.workspace_cwd),
                    self.permission_manager.as_ref().unwrap(),
                    tool_input,
                )
            })();
            let failed = result.is_err();
            return CallStep::Finished((
                tool_input.clone(),
                match result {
                    Ok(value) => value.to_string(),
                    Err(error) => error.to_string(),
                },
                failed,
            ));
        }

        let permission_result = self
            .check_permission_with(tool_name, tool_input, _tool_use_id)
            .await;
        match permission_result {
            PermissionResult::Denied(reason) => {
                return CallStep::Finished((
                    tool_input.clone(),
                    format!("Permission denied: {}", reason),
                    true,
                ));
            }
            PermissionResult::RequiresConfirmation(message) => {
                return self
                    .prepare_after_confirmation_with(
                        tool_name,
                        tool_input,
                        _tool_use_id,
                        provider_id,
                        &message,
                        body_start,
                    )
                    .await;
            }
            PermissionResult::Granted => {}
        }

        // Inline handlers below run here, not in the later builtin batch.
        *body_start = Some(std::time::Instant::now());
        if crate::tools::toolscript::is_toolscript(tool_name) {
            return CallStep::Finished(
                self.execute_toolscript_tool(tool_input, _tool_use_id).await,
            );
        }

        if tool_name == TOOL_LOAD_NAME {
            return CallStep::Finished(self.execute_tool_load(tool_input).await);
        }

        if tool_name == "McpInstall" {
            let result = match &self.mcp_registry {
                Some(registry) if self.delegation_depth == 0 && self.mode_override.is_none() =>
                    registry.install(tool_input, std::path::Path::new(&self.workspace_cwd)).await,
                _ => Err(anyhow!("McpInstall requires the main session's MCP manager")),
            };
            return CallStep::Finished(match result {
                Ok(value) => (tool_input.clone(), value.to_string(), false),
                Err(error) => (tool_input.clone(), format!("{error:#}"), true),
            });
        }

        if tool_name == crate::tools::context_search::NAME {
            let result = match self.session_search_storage() {
                Some(history) => {
                    let input = tool_input.clone();
                    tokio::task::spawn_blocking(move || history.search(input))
                        .await
                        .context("ContextSearch could not finish")
                        .and_then(|result| result)
                }
                None => Err(anyhow!("ContextSearch requires a stored session")),
            };
            let failed = result.is_err();
            return CallStep::Finished((
                tool_input.clone(),
                result.unwrap_or_else(|error| format!("Error: {error}")),
                failed,
            ));
        }

        if tool_name == "Workflow" {
            let result = if script_workflow::is_script(tool_input) {
                self.execute_script_workflow(tool_input).await
            } else {
                Box::pin(self.execute_workflow(tool_input)).await
            };
            return CallStep::Finished((
                tool_input.clone(),
                match &result {
                    Ok(value) => value.to_string(),
                    Err(error) => format!("Workflow failed: {error:#}"),
                },
                result.is_err(),
            ));
        }
        if crate::tools::session_worktree::is_worktree_tool(tool_name) {
            let result = match (
                self.search_config_path
                    .as_deref()
                    .and_then(crate::data_layout::data_root_of)
                    .map(std::path::Path::to_path_buf),
                self.conv_id.clone(),
            ) {
                (Some(root), Some(session)) => {
                    crate::tools::session_worktree::execute(
                        tool_name,
                        tool_input,
                        &root,
                        &session,
                        std::path::Path::new(&self.workspace_cwd),
                    )
                    .await
                }
                _ => Err(anyhow!("Worktree tools need an interactive session")),
            };
            return CallStep::Finished(match result {
                Ok((value, cwd)) => {
                    self.workspace_cwd = cwd.to_string_lossy().into_owned();
                    (tool_input.clone(), value.to_string(), false)
                }
                Err(error) => (tool_input.clone(), format!("Error: {error:#}"), true),
            });
        }
        if tool_name == "ScheduleWakeup" {
            let result = match (
                self.search_config_path
                    .as_deref()
                    .and_then(crate::data_layout::data_root_of),
                self.conv_id.as_deref(),
            ) {
                (Some(root), Some(session)) => crate::tools::wakeup::execute(
                    tool_input,
                    root,
                    session,
                    chrono::Utc::now().timestamp(),
                ),
                _ => Err(anyhow!("ScheduleWakeup needs an interactive session")),
            };
            return CallStep::Finished((
                tool_input.clone(),
                match &result {
                    Ok(value) => value.to_string(),
                    Err(error) => format!("Error: {error:#}"),
                },
                result.is_err(),
            ));
        }
        if crate::tools::cron_jobs::is_cron_tool(tool_name) {
            let result = match (
                self.search_config_path
                    .as_deref()
                    .and_then(crate::data_layout::data_root_of),
                self.conv_id.as_deref(),
            ) {
                (Some(root), Some(session)) => crate::tools::cron_jobs::execute(
                    tool_name,
                    tool_input,
                    &crate::tools::cron_jobs::Scope {
                        root,
                        session,
                        project: std::path::Path::new(&self.workspace_cwd),
                    },
                ),
                _ => Err(anyhow!("Scheduled jobs need an interactive session")),
            };
            return CallStep::Finished((
                tool_input.clone(),
                match &result {
                    Ok(value) => value.to_string(),
                    Err(error) => format!("Error: {error:#}"),
                },
                result.is_err(),
            ));
        }
        if crate::tools::tasks::is_task(tool_name) {
            let result = async {
                let root = self.search_config_path.as_deref().and_then(crate::data_layout::data_root_of).ok_or_else(|| anyhow!("Task runtime directory unavailable"))?;
                let session = self.conv_id.as_deref().ok_or_else(|| anyhow!("Task session unavailable"))?;
                let identity = crate::services::teams::identity(root, session)?;
                let payload = |task: &Value| {
                    let mut payload = json!({"task_id":task["id"],"task_subject":task["subject"],"task_description":task["description"]});
                    if let Some((team, teammate)) = &identity { payload["team_name"] = json!(team); payload["teammate_name"] = json!(teammate); }
                    payload
                };
                use crate::services::tool_hooks::HookEvent;
                if tool_name == "TaskCreate" {
                    let task = crate::tools::tasks::execute_for_session_async(tool_name, tool_input.clone(), root, session).await?;
                    if let Some(hooks) = &self.hooks {
                        let outcome = hooks.run(HookEvent::TaskCreated, session, payload(&task)).await?;
                        if outcome.blocked {
                            let id = task["id"].as_str().unwrap_or_default().to_owned();
                            let _ = crate::tools::tasks::execute_for_session_async("TaskUpdate", json!({"id":id,"status":"deleted"}), root, session).await;
                            anyhow::bail!("TaskCreated hook: {}", outcome.reason);
                        }
                    }
                    return Ok(task);
                }
                if tool_name == "TaskUpdate" && tool_input["status"] == "completed" {
                    let id = tool_input["id"].as_str().or_else(|| tool_input["taskId"].as_str()).ok_or_else(|| anyhow!("task id is required"))?.to_owned();
                    let existing = crate::tools::tasks::execute_for_session_async("TaskGet", json!({"id":id}), root, session).await?;
                    if existing["status"] != "completed" {
                        if let Some(hooks) = &self.hooks {
                            let outcome = hooks.run(HookEvent::TaskCompleted, session, payload(&existing)).await?;
                            if outcome.blocked {
                                return Ok(json!({"success":false,"taskId":id,"updatedFields":[],"error":format!("TaskCompleted hook: {}", outcome.reason)}));
                            }
                        }
                    }
                }
                let run = crate::tools::tasks::execute_for_session_async(
                    tool_name, tool_input.clone(), root, session,
                );
                self.retain_command_metadata(tool_name, _tool_use_id, None, run).await
            }.await;
            return CallStep::Finished((
                tool_input.clone(),
                match &result {
                    Ok(value) => value.to_string(),
                    Err(error) => format!("Task failed: {error:#}"),
                },
                result.is_err(),
            ));
        }

        if tool_name == "Skill" {
            let result = Box::pin(self.execute_skill_tool(tool_input)).await;
            // A skill the model ran inline is recorded for after a compaction; its
            // content is already in this tool result. Slash commands record theirs
            // in prepare_user_skill.
            if let Ok(value) = &result {
                if value["execution"] == "inline" && !self.manual_skill_active {
                    if let Some(skill) = skill_tool::invoked(value) {
                        if let Err(error) = self.attach_turn_entry(Vec::new(), Some(skill)) {
                            tracing::warn!(
                                module = "ToolLoop",
                                "Invoked skill was not recorded: {error:#}"
                            );
                        }
                    }
                }
            }
            return CallStep::Finished((
                tool_input.clone(),
                match &result {
                    Ok(value) => value.to_string(),
                    Err(error) => format!("Skill failed: {error:#}"),
                },
                result.is_err(),
            ));
        }

        if let Some(ref registry) = self.mcp_registry {
            let target = if crate::mcp::tool_executor::is_resource_tool(tool_name) {
                tool_input["server_id"].as_str().map(|id| id.strip_prefix("sdk:").unwrap_or(id))
            } else {
                crate::mcp::states::server_of(tool_name)
            };
            if let Some(server) = target {
                let state = match self
                    .search_config_path
                    .as_deref()
                    .and_then(crate::data_layout::data_root_of)
                {
                    Some(root) => {
                        let live_states = crate::mcp::states::load(root);
                        let active_mode = crate::modes::active_mode_for_workspace(
                            root,
                            Some(std::path::Path::new(&self.workspace_cwd)),
                        );
                        crate::modes::effective_mcp_state(&active_mode, &live_states, server)
                    }
                    None => crate::mcp::states::effective(&self.mcp_states, server),
                };
                if matches!(state, McpState::Off | McpState::UserOnly)
                    || !registry.is_server_active(server).await
                {
                    return CallStep::Finished((
                        tool_input.clone(),
                        format!("MCP server '{server}' was disabled; tool '{tool_name}' is unavailable."),
                        true,
                    ));
                }
            }
            if registry.is_mcp_tool(tool_name).await {
                let output_str;
                let mut is_error;
                let event_tx = self.event_tx.clone();
                let waiters = self.answer_waiters.clone();
                let tool_use_id = _tool_use_id.to_owned();
                let durable_user_input = self.durable_user_input;
                let owner_session = self.conv_id.clone().unwrap_or_default();
                let context = crate::mcp::elicitation::RequestContext {
                    hooks: self.hooks.clone(),
                    session: self.conv_id.clone().unwrap_or_default(),
                    ask: Arc::new(move |input| {
                        let event_tx = event_tx.clone();
                        let waiters = waiters.clone();
                        let tool_use_id = tool_use_id.clone();
                        let owner_session = owner_session.clone();
                        Box::pin(async move {
                            let request_id = uuid::Uuid::new_v4().to_string();
                            let (tx, rx) = oneshot::channel();
                            waiters.lock().await.insert(request_id.clone(), tx);
                            let _guard = PermissionWaiterGuard {
                                waiters,
                                request_id: request_id.clone(),
                            };
                            let mut input = input;
                            input["subtype"] = serde_json::json!("elicitation");
                            crate::native_engine::permission_response::register_owner(
                                &request_id,
                                &owner_session,
                                &tool_use_id,
                                "question",
                                input.clone(),
                                None,
                                None,
                                None,
                            );
                            event_tx.send(EngineEvent::AskUser {
                                request_id, tool_use_id, tool_input: input.clone(),
                                question: format!("MCP {}: {}\nSchema: {}\nEnter a JSON object to accept, or decline / cancel:", input["mcp_server_name"], input["message"], input["requested_schema"]),
                                options: vec![],
                            }).await.map_err(|_| anyhow!("Elicitation host closed"))?;
                            let answer = if durable_user_input {
                                rx.await
                            } else {
                                tokio::time::timeout(Duration::from_secs(300), rx)
                                    .await
                                    .map_err(|_| anyhow!("Elicitation timed out"))?
                            }
                            .map_err(|_| anyhow!("Elicitation cancelled"))?;
                            Ok(serde_json::from_str(&answer)?)
                        })
                    }),
                };
                let result = crate::mcp::elicitation::CONTEXT
                    .scope(
                        context,
                        registry.execute_with_provenance(tool_name, tool_input.clone()),
                    )
                    .await;
                match result {
                    Ok(result) => {
                        is_error = result.value["isError"].as_bool().unwrap_or(false);
                        if result.is_tool_call {
                            match McpOutput::from_transport(&result.value) {
                                Ok(content) => {
                                    output_str = content.display();
                                    self.mcp_outputs.insert(_tool_use_id.to_owned(), content);
                                }
                                Err(error) => {
                                    output_str = format!("Invalid MCP result: {error:#}");
                                    is_error = true;
                                }
                            }
                        } else {
                            output_str =
                                serde_json::to_string_pretty(&result.value).unwrap_or_default();
                        }
                    }
                    Err(e) => {
                        output_str = format!("Error: {}", e);
                        is_error = true;
                    }
                };
                return CallStep::Finished((tool_input.clone(), output_str, is_error));
            }
        }
        match self.memory_target(tool_name, tool_input) {
            Ok(Some(filename)) => {
                let result = self.file_memory.as_ref().unwrap().tool(
                    tool_name,
                    tool_input,
                    &filename,
                    self.memory_read_only(),
                );
                return CallStep::Finished(match result {
                    Ok(value) => (tool_input.clone(), value.to_string(), false),
                    Err(error) => (tool_input.clone(), format!("Memory error: {error:#}"), true),
                });
            }
            Err(error) => return CallStep::Finished((tool_input.clone(), error.to_string(), true)),
            Ok(None) => {}
        }
        if let Some(error) = self.unread_file_error(tool_name, tool_input) {
            return CallStep::Finished((tool_input.clone(), format!("Error: {error}"), true));
        }
        CallStep::Builtin(
            tool_input.clone(),
            self.approved_call.as_ref().is_some_and(|call| {
                !call.pre_tool_hook
                    && call.tool == tool_name
                    && call.input == *tool_input
                    && call.id == _tool_use_id
            }),
        )
    }

    fn file_key(&self, file_path: &str) -> std::path::PathBuf {
        let path = std::path::Path::new(file_path);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::path::Path::new(&self.workspace_cwd).join(path)
        };
        path.canonicalize().unwrap_or(path)
    }

    fn file_state_store(&self) -> Option<std::path::PathBuf> {
        let root = crate::data_layout::data_root_of(self.search_config_path.as_deref()?)?;
        Some(super::super::file_state::store(root, self.conv_id.as_deref()?))
    }

    pub(super) fn record_seen_file(&mut self, file_path: &str) {
        let key = self.file_key(file_path);
        let store = self.file_state_store();
        self.file_state.record(&key, store.as_deref());
    }

    pub(super) fn forget_codegraph_view(&self, file_path: &str) {
        self.file_state.views.forget(&self.file_key(file_path));
    }

    pub(super) fn record_codegraph_view(&self, project: &std::path::Path, preview: &str) {
        let root = project
            .ancestors()
            .find(|path| path.join(".codegraph").is_dir())
            .unwrap_or(project);
        self.file_state.views.record(root, preview);
    }

    pub(super) fn record_codegraph_result(&mut self, name: &str, input: &Value, output: &str, failed: bool) {
        if failed || name != "mcp__codegraph__codegraph_explore" {
            return;
        }
        let requested = self.file_key(input["projectPath"].as_str().unwrap_or(&self.workspace_cwd));
        let root = requested
            .ancestors()
            .find(|path| path.join(".codegraph").is_dir())
            .unwrap_or(&requested);
        let store = self.file_state_store();
        self.file_state
            .record_codegraph(root, output, store.as_deref());
    }

    /// Like the reference CLI, Edit, overwriting Write, and ApplyPatch require
    /// existing target files to have been read in this conversation and to be
    /// unchanged since.
    pub(super) fn unread_file_error(&mut self, tool_name: &str, tool_input: &Value) -> Option<String> {
        if !matches!(
            tool_name,
            "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "ApplyPatch"
        ) {
            return None;
        }
        let store = self.file_state_store();
        let history = || {
            let mut seen = Vec::new();
            collect_file_tool_paths(&Value::Array(self.messages.clone()), &mut seen);
            seen.iter().map(|path| self.file_key(path)).collect::<Vec<_>>()
        };
        if tool_name == "ApplyPatch" {
            let paths =
                crate::tools::apply_patch_tool::preflight_checked_paths(&self.workspace_cwd, tool_input)?;
            if paths.is_empty() {
                return None;
            }
            let history = history();
            for path in paths {
                if let Some(error) =
                    self.file_state
                        .check("Edit", &path, store.as_deref(), || history.clone())
                {
                    return Some(format!(
                        "{}: {error}",
                        crate::fs::display_paths(&path.to_string_lossy())
                    ));
                }
            }
            return None;
        }
        let file_path = tool_input["file_path"]
            .as_str()
            .or_else(|| tool_input["notebook_path"].as_str())?;
        let key = self.file_key(file_path);
        let history = history();
        self.file_state
            .check(tool_name, &key, store.as_deref(), || history)
    }
}
