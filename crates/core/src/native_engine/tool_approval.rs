use super::*;
use crate::native_engine::permission_response::{Pending, PermissionResponse};

pub(super) struct ExactApproval {
    pub tool: String,
    pub input: Value,
    pub id: String,
    pub pre_tool_hook: bool,
}

/// Starts the error of a turn the user stopped by rejecting a tool.
const PERMISSION_INTERRUPTED: &str = "Tool permission interrupted the turn: ";

impl ToolLoopExecutor {
    pub(crate) fn with_permission_mailbox(
        mut self,
        mailbox: crate::native_engine::permission_response::Mailbox,
    ) -> Self {
        self.permission_mailbox = mailbox;
        self
    }

    pub(super) fn refresh_member_policy(&self) -> Result<bool> {
        let Some(router) = &self.member_router else {
            return Ok(false);
        };
        self.permission_manager
            .as_ref()
            .context("Missing member permission manager")?
            .refresh_member_policy(
                router,
                self.conv_id.as_deref().context("Missing member session")?,
            )
            .context("Cannot read current Router permission policy")
    }

    pub(super) fn recheck_member_approval(&self) -> Result<()> {
        anyhow::ensure!(
            !self.refresh_member_policy()?,
            "Router permission policy changed during review; request approval again"
        );
        Ok(())
    }

    pub(super) fn permission_hard_denial(&self, tool: &str, input: &Value) -> Option<String> {
        self.permission_hard_denial_for(tool, input, false)
    }

    /// Runtime plan gate for Super Agent Coders. It is independent of the
    /// permission mode, so switching the parent mode cannot authorize a write
    /// before the task's current plan is approved.
    fn super_agent_plan_gate(&self, tool: &str, input: &Value) -> Option<String> {
        if self.super_agent_member != Some(crate::super_agent::MemberRole::Coder) {
            return None;
        }
        if !matches!(
            tool,
            "Write" | "Edit" | "MultiEdit" | "NotebookEdit" | "ApplyPatch" | "Bash"
        ) || self.is_plan_document_tool(tool, input)
        {
            return None;
        }
        let runtime = self.super_agent.as_ref()?;
        let session = self.conv_id.as_deref()?;
        let Ok(Some((task_id, crate::super_agent::MemberRole::Coder))) =
            crate::super_agent::role::membership(&runtime.db, session)
        else {
            return None;
        };
        let store = runtime.store();
        let Ok(Some(task)) = store.get_task(&task_id) else {
            return None;
        };
        let Ok(approvals) = store.approvals(&task_id) else {
            return None;
        };
        let approved = approvals.iter().any(|approval| {
            approval.request_type == crate::super_agent::ApprovalType::Plan
                && approval.status == crate::super_agent::ApprovalStatus::Approved
                && approval.task_spec_version == task.spec_version
                && approval.permission_policy_version == task.permission_policy_version
        });
        if approved {
            None
        } else {
            Some(
                "Coder execution is blocked until the host approves the current task plan; \
                 investigate, then submit the plan with CrpSubmit(kind=\"plan\")"
                    .into(),
            )
        }
    }

    pub(super) fn super_agent_hard_denial(&self, tool: &str, input: &Value) -> Option<String> {
        // Router sessions never change business code. The plan document keeps
        // its separate checked scope, which is the documented exception.
        if tool != "SandboxNetwork"
            && !self.is_plan_document_tool(tool, input)
            && (self.super_agent_role.is_router())
            && crate::super_agent::crp::is_forbidden_router_tool(tool)
        {
            return Some(
                "Router sessions cannot edit business code; delegate the change to a Coder task"
                    .into(),
            );
        }
        // A Coder may investigate and write its plan document while planning,
        // but business writes and shell commands stay blocked until the host
        // has approved the plan for the current specification and permission
        // policy. A parent permission-mode change cannot bypass this gate.
        self.super_agent_plan_gate(tool, input)
    }

    /// In the `read-only` sandbox mode dcl's own file tools may not change
    /// files either, or the mode would mean nothing. The session's plan
    /// document is dcl's own state and stays writable.
    pub(super) fn sandbox_file_change_denial(&self, tool: &str, input: &Value) -> Option<String> {
        if !matches!(
            tool,
            "Write"
                | "Edit"
                | "MultiEdit"
                | "NotebookEdit"
                | "ApplyPatch"
                | "SearchReplace"
                | "GlobReplace"
                | "McpInstall"
                | "Delete"
        ) || self.is_plan_document_tool(tool, input)
        {
            return None;
        }
        let root = self
            .search_config_path
            .as_deref()
            .and_then(crate::data_layout::data_root_of)?;
        let mode = self
            .permission_manager
            .as_ref()
            .map(|manager| manager.get_mode())
            .unwrap_or_default();
        crate::tools::sandbox::forbids_file_changes(
            root,
            std::path::Path::new(&self.workspace_cwd),
            mode,
        )
        .then(|| {
            format!(
                "The sandbox is read-only (sandbox.mode = read-only): {tool} cannot change files. \
                 Ask the user to switch the sandbox to workspace-write (/config or --sandbox)."
            )
        })
    }

    pub(super) fn permission_hard_denial_for(
        &self,
        tool: &str,
        input: &Value,
        pre_tool_hook: bool,
    ) -> Option<String> {
        if let Some(reason) = self.super_agent_hard_denial(tool, input) {
            return Some(reason);
        }
        // A sandboxed command's host question belongs to its Bash call, which
        // already passed this check.
        if tool != "SandboxNetwork"
            && self
                .allowed_tools
                .as_ref()
                .is_some_and(|tools| !tools.iter().any(|name| name == tool))
        {
            return Some("Tool is not allowed by this agent definition".into());
        }
        let memory_target = match self.memory_target(tool, input) {
            Ok(target) => target,
            Err(error) => return Some(error.to_string()),
        };
        if memory_target.is_none() {
            if let Some(reason) = self.sandbox_file_change_denial(tool, input) {
                return Some(reason);
            }
        }
        let manager = self.permission_manager.as_ref()?;
        if self.member_router.is_some() && manager.router_mode(self.conv_id.as_deref()?).is_none() {
            return Some("Router permission policy has not been admitted".into());
        }
        let context = crate::permissions::PermissionContext {
            mcp_read_only: self.mcp_read_only_tools.contains(tool),
            tool_name: tool.into(),
            tool_input: memory_target
                .as_ref()
                .map(|name| self.memory_permission_input(input, name))
                .unwrap_or_else(|| input.clone()),
            conversation_id: self.conv_id.clone().unwrap_or_default(),
            user_id: None,
            workspace_path: Some(self.workspace_cwd.clone()),
        };
        let result = if memory_target.is_some() {
            manager.check_memory_document_permission(&context)
        } else if self.is_plan_document_tool(tool, input) {
            manager.check_plan_document_permission(&context)
        } else {
            let decision = self.evaluate_tool_permission(manager, &context);
            if matches!(decision.result, PermissionResult::Denied(_))
                && matches!(decision.origin, crate::permissions::DecisionOrigin::DefaultPrompt | crate::permissions::DecisionOrigin::NetworkBoundary)
                && crate::permissions::PermissionManager::http_fetch_url(&context)
                    .is_some_and(|url| self.http_grant(&url.origin().ascii_serialization()).is_ok_and(|grant| grant.is_some()))
            {
                PermissionResult::Granted
            } else if pre_tool_hook && decision.origin == crate::permissions::DecisionOrigin::DefaultPrompt
            {
                PermissionResult::Granted
            } else {
                decision.result
            }
        };
        match result {
            PermissionResult::Denied(reason) => Some(reason),
            _ => None,
        }
    }

    /// A rejection inside a child this turn waits for stops this turn too, as if
    /// the user had rejected one of its own tools. Otherwise the model sees an
    /// ordinary failure and asks for the same thing through another tool.
    pub(super) fn adopt_child_interruption(&self, error: &anyhow::Error) {
        let error = format!("{error:#}");
        if let Some((_, reason)) = error.split_once(PERMISSION_INTERRUPTED) {
            *self
                .permission_interrupted
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(reason.to_owned());
        }
    }

    pub(super) fn ensure_permission_continuation(&self) -> Result<()> {
        if let Some(reason) = &*self
            .permission_interrupted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
        {
            anyhow::bail!("{PERMISSION_INTERRUPTED}{reason}");
        }
        Ok(())
    }

    pub(super) async fn validate_approved_input(&self, tool: &str, input: &Value) -> Result<()> {
        self.validate_approved_input_for(tool, input, false).await
    }

    pub(super) async fn validate_approved_input_for(
        &self,
        tool: &str,
        input: &Value,
        pre_tool_hook: bool,
    ) -> Result<()> {
        self.validate_approved_input_with_edit_grant(tool, input, pre_tool_hook, false)
            .await
    }

    async fn validate_approved_input_with_edit_grant(
        &self,
        tool: &str,
        input: &Value,
        pre_tool_hook: bool,
        edit_grant: bool,
    ) -> Result<()> {
        anyhow::ensure!(input.is_object(), "Approved tool input must be an object");
        let mut schema = self
            .tool_definitions()?
            .into_iter()
            .find(|definition| definition.name == tool)
            .map(|definition| definition.input_schema);
        // Not a model tool: the host a sandboxed command wants to reach.
        if tool == "SandboxNetwork" {
            schema = Some(
                json!({"type":"object","properties":{"host":{"type":"string"},"url":{"type":"string"}},"required":["host","url"],"additionalProperties":false}),
            );
        }
        if schema.is_none() {
            if let Some(registry) = &self.mcp_registry {
                schema = registry
                    .get_all_tools()
                    .await?
                    .into_iter()
                    .find(|definition| definition.name == tool)
                    .map(|definition| definition.input_schema);
            }
        }
        let schema =
            schema.ok_or_else(|| anyhow!("Tool schema unavailable for approved input: {tool}"))?;
        crate::structured_output::validate_result(&schema, &input.to_string())
            .map_err(|error| anyhow!("Invalid approved tool input: {error}"))?;
        let paths_to_validate: Vec<&str> = if tool == "Read" {
            crate::tools::read::requested_paths(input)
        } else if matches!(tool, "Grep" | "Glob") {
            input["searches"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_else(|| std::slice::from_ref(input))
                .iter()
                .filter_map(|entry| entry["path"].as_str())
                .collect()
        } else {
            let path_keys: &[&str] = match tool {
                "Write" | "Edit" | "MultiEdit" => &["file_path"],
                "NotebookEdit" => &["notebook_path", "path"],
                "ListDir" => &["path"],
                "Bash" | "Shell" => &["cwd"],
                "LSP" | "lsp" => &["filePath", "path"],
                "worktree" | "EnterWorktree" => &["path", "name"],
                _ => &[],
            };
            path_keys
                .iter()
                .filter_map(|key| input.get(*key).and_then(Value::as_str))
                .collect()
        };
        for path in paths_to_validate {
            if edit_grant && crate::permissions::PermissionManager::is_file_edit_tool(tool) {
                continue;
            }
            // The exact session plan document has a separate checked runtime-data scope.
            if self.memory_target(tool, input)?.is_some()
                || self.is_plan_document_tool(tool, input)
                || self.permission_manager.as_ref().is_some_and(|manager| {
                    manager.get_mode() == crate::permissions::PermissionMode::BypassPermissions
                        || (manager.get_mode() != crate::permissions::PermissionMode::PlanMode
                            && crate::permissions::PermissionManager::is_file_edit_tool(tool)
                            && self
                                .conv_id
                                .as_deref()
                                .is_some_and(|session| manager.edit_session_allowed(session)))
                        || (manager.get_mode() == crate::permissions::PermissionMode::Auto
                            && matches!(
                                tool,
                                "Read"
                                    | "Glob"
                                    | "Grep"
                                    | "ListDir"
                                    | "Write"
                                    | "Edit"
                                    | "MultiEdit"
                                    | "NotebookEdit"
                            ))
                        || (manager.get_mode() == crate::permissions::PermissionMode::PlanMode
                            && matches!(tool, "Read" | "Glob" | "Grep" | "ListDir"))
                })
                || (tool == "Read"
                    && crate::tools::screenshot_file::readable(std::path::Path::new(path)))
            {
                continue;
            }
            validate_workspace_path(path, &self.workspace_cwd, &self.allowed_directories)?;
        }
        if let Some(reason) = self.permission_hard_denial_for(tool, input, pre_tool_hook) {
            anyhow::bail!("Permission denied for approved input: {reason}");
        }
        Ok(())
    }

    pub(super) async fn request_tool_approval(
        &self,
        tool: &str,
        input: &Value,
        id: &str,
    ) -> Result<Value> {
        self.request_tool_approval_with(tool, input, id).await
    }

    pub(super) async fn request_tool_approval_with(
        &self,
        tool: &str,
        input: &Value,
        id: &str,
    ) -> Result<Value> {
        // Hook execution holds a substantial async state machine. Keep it out
        // of every enclosing tool/model-loop future on Windows debug stacks.
        Box::pin(self.request_tool_approval_inner(tool, input, id, false)).await
    }

    pub(super) async fn request_hook_approval_with(
        &self,
        tool: &str,
        input: &Value,
        id: &str,
    ) -> Result<Value> {
        Box::pin(self.request_tool_approval_inner(tool, input, id, true)).await
    }

    async fn request_tool_approval_inner(
        &self,
        tool: &str,
        input: &Value,
        id: &str,
        hook_asks: bool,
    ) -> Result<Value> {
        if let Some(bridge) = &self.toolscript_approval {
            return self
                .request_toolscript_approval(bridge, tool, input, id, hook_asks)
                .await;
        }
        // All approval hosts receive the same concrete destination. The GitHub
        // tool checks this summary again before a push, even if gh changed hosts.
        let push_input;
        let input =
            if tool == "GitHub" && input["operation"] == "pr_create" && input["push"] == true {
                push_input = Box::pin(crate::tools::github::push_approval_input(
                    &self.workspace_cwd,
                    input,
                ))
                .await?;
                &push_input
            } else {
                input
            };
        let reviewed_policy = self
            .permission_manager
            .as_ref()
            .map(|manager| manager.policy_snapshot());
        let request_id = uuid::Uuid::new_v4().to_string();
        let mut typed_rx = crate::native_engine::permission_response::register(
            &self.permission_mailbox,
            &request_id,
        )
        .await;
        let _typed = Pending {
            mailbox: self.permission_mailbox.clone(),
            request_id: request_id.clone(),
        };
        // Compatibility for existing terminal/Desktop hosts; questions have only this channel.
        let (text_tx, text_rx) = oneshot::channel();
        self.answer_waiters
            .lock()
            .await
            .insert(request_id.clone(), text_tx);
        let _text = PermissionWaiterGuard {
            waiters: self.answer_waiters.clone(),
            request_id: request_id.clone(),
        };
        crate::native_engine::permission_response::register_owner(
            &request_id,
            self.conv_id.as_deref().unwrap_or_default(),
            id,
            "permission",
            input.clone(),
            None,
            None,
            None,
        );
        crate::native_engine::permission_response::set_owner_tool(&request_id, tool);
        crate::native_engine::permission_response::set_toolscript_origin(
            &request_id,
            self.approval_origin.clone(),
        );
        if let Some(hooks) = &self.hooks {
            if let Err(error) = hooks.run(crate::services::tool_hooks::HookEvent::Notification,
                self.conv_id.as_deref().unwrap_or_default(),
                json!({"message":format!("DeepSeek Code needs your permission to use {tool}"),"notification_type":"permission_prompt"})).await {
                tracing::warn!("Notification hook: {error:#}");
            }
        }
        if self.permission_host_available {
            self.event_tx
                .send(EngineEvent::ToolPermission {
                    request_id: request_id.clone(),
                    tool_use_id: id.into(),
                    tool_name: tool.into(),
                    input: input.clone(),
                })
                .await
                .map_err(|_| anyhow!("Approval host disconnected"))?;
        }
        let hooks = self.hooks.clone();
        let session = self.conv_id.clone().unwrap_or_default();
        let manager = self.permission_manager.clone();
        let hook = async {
            let Some(hooks) = hooks else {
                return None;
            };
            use crate::services::tool_hooks::{HookEvent, HookPermissionResponse};
            let outcome = match hooks.run(HookEvent::PermissionRequest, &session,
                json!({"tool_name":tool,"tool_input":input,"tool_use_id":id,"permission_suggestions":[]})).await {
                Ok(outcome) => outcome,
                Err(error) => { tracing::warn!("PermissionRequest hook failed: {error:#}"); return None; }
            };
            for warning in outcome.warnings {
                tracing::warn!("PermissionRequest hook: {warning}");
            }
            match outcome.permission_response? {
                HookPermissionResponse::Deny { message, interrupt } => {
                    Some(PermissionResponse::Deny { message, interrupt })
                }
                HookPermissionResponse::Allow {
                    updated_input,
                    updated_permissions,
                } => {
                    let commit = match updated_permissions {
                        None => None,
                        Some(value) => {
                            let Some(manager) = manager else {
                                return None;
                            };
                            let updates = Arc::new(
                                crate::services::permission_updates::Updates::new(manager, session),
                            );
                            match updates.prepare(&value) {
                                Ok(commit) => Some(commit),
                                Err(error) => {
                                    tracing::warn!("PermissionRequest update rejected: {error:#}");
                                    return None;
                                }
                            }
                        }
                    };
                    Some(PermissionResponse::Allow {
                        updated_input,
                        commit,
                        note: None,
                    })
                }
            }
        };
        let local_fetch = tool == "WebFetch"
            && crate::permissions::web_fetch::requires_local_approval(
                input["url"].as_str().unwrap_or_default(),
            );
        let mut granted_by_mode = false;
        let response = async {
            tokio::pin!(hook);
            let mut text_rx = text_rx;
            let mut hook_done = false;
            let mut text_done = false;
            loop {
                tokio::select! {
                    biased;
                    response = &mut typed_rx => break response.map_err(|_| anyhow!("Tool approval cancelled")),
                    decision = &mut hook, if !hook_done => {
                        hook_done = true;
                        if let Some(decision) = decision {
                            let _ = crate::native_engine::permission_response::respond(&self.permission_mailbox, &request_id, decision).await;
                        } else if !self.permission_host_available {
                            // Headless runs have nobody to ask. Deny the call like an unanswered
                            // prompt so the model can continue, instead of aborting the turn.
                            let message = if local_fetch {
                                "Local WebFetch was not granted: no approval host is available in this session.".into()
                            } else { format!(
                                "Permission to use {tool} was not granted: this non-interactive run has no approval host."
                            ) };
                            let _ = crate::native_engine::permission_response::respond(
                                &self.permission_mailbox,
                                &request_id,
                                PermissionResponse::Deny { message, interrupt: false },
                            )
                            .await;
                        }
                    },
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {
                        self.sync_parent_permission_mode();
                        // Bypass grants this call like any other, including a
                        // local WebFetch after the mode changed mid-prompt.
                        if self.member_router.is_none() && self.permission_manager.as_ref().is_some_and(|manager| manager.get_mode() == crate::permissions::PermissionMode::BypassPermissions) {
                            granted_by_mode = true;
                            break Ok(PermissionResponse::Allow { updated_input: None, commit: None, note: None });
                        }
                    },
                    answer = &mut text_rx, if !text_done => {
                        text_done = true;
                        let answer = answer.map_err(|_| anyhow!("Tool approval cancelled"))?;
                        let _ = crate::native_engine::permission_response::respond(&self.permission_mailbox, &request_id, PermissionResponse::Text(answer)).await;
                    }
                }
            }
        };
        let response = if self.durable_user_input {
            response.await?
        } else {
            timeout(Duration::from_secs(300), response)
                .await
                .map_err(|_| anyhow!("Tool approval timed out"))??
        };
        let response = if let PermissionResponse::Text(answer) = response {
            if matches!(
                answer.trim().to_lowercase().as_str(),
                "yes"
                    | "y"
                    | "allow"
                    | "ok"
                    | "continue"
                    | "proceed"
                    | "approved"
                    | "always_allow"
                    | "是"
                    | "允许"
                    | "确认"
                    | "继续"
                    | "同意"
                    | "好的"
                    | "可以"
            ) {
                let commit: Option<crate::native_engine::permission_response::Commit> =
                    if answer.trim().eq_ignore_ascii_case("always_allow") {
                        self.permission_manager.clone().map(|manager| {
                            let tool = tool.to_owned();
                            let session = self.conv_id.clone().unwrap_or_default();
                            Box::new(move || manager.change_policy(&session, || {
                                manager.set_tool_permission(
                                    &tool,
                                    crate::permissions::ToolPermission {
                                        tool_name: tool.clone(),
                                        allowed: true,
                                        requires_confirmation: false,
                                        scope: crate::permissions::PermissionScope::Global,
                                        level: crate::permissions::PermissionLevel::Execute,
                                    },
                                );
                                Ok(())
                            }))
                                as crate::native_engine::permission_response::Commit
                        })
                    } else {
                        None
                    };
                PermissionResponse::Allow {
                    updated_input: None,
                    commit,
                    note: None,
                }
            } else {
                PermissionResponse::Deny {
                    message: "User denied the operation".into(),
                    interrupt: false,
                }
            }
        } else {
            response
        };
        let edit_grant = matches!(&response, PermissionResponse::AllowEditsForSession { .. });
        let response = match response {
            PermissionResponse::AllowEditsForSession {
                updated_input,
                note,
            } => {
                anyhow::ensure!(
                    crate::permissions::PermissionManager::is_file_edit_tool(tool),
                    "Session edit approval is unavailable for this tool"
                );
                let manager = self
                    .permission_manager
                    .clone()
                    .ok_or_else(|| anyhow!("Session permission manager unavailable"))?;
                let session = self
                    .conv_id
                    .clone()
                    .ok_or_else(|| anyhow!("Session identity unavailable"))?;
                PermissionResponse::Allow {
                    updated_input,
                    note,
                    commit: Some(Box::new(move || {
                        manager.change_session_grant(&session, "Edit", true)
                    })),
                }
            }
            PermissionResponse::AllowBashForSession {
                updated_input,
                note,
            } => {
                let actual = updated_input
                    .as_ref()
                    .filter(|value| !value.as_object().is_some_and(|fields| fields.is_empty()))
                    .unwrap_or(input);
                anyhow::ensure!(
                    crate::native_engine::permission_response::can_allow_bash_session(tool, actual),
                    "Session Bash approval excludes dangerous or invalid commands"
                );
                let manager = self
                    .permission_manager
                    .clone()
                    .ok_or_else(|| anyhow!("Session permission manager unavailable"))?;
                let session = self
                    .conv_id
                    .clone()
                    .ok_or_else(|| anyhow!("Session identity unavailable"))?;
                PermissionResponse::Allow {
                    updated_input,
                    note,
                    commit: Some(Box::new(move || {
                        manager.change_session_grant(&session, "Bash", true)
                    })),
                }
            }
            other => other,
        };
        match response {
            PermissionResponse::Text(_)
            | PermissionResponse::AllowBashForSession { .. }
            | PermissionResponse::AllowEditsForSession { .. } => unreachable!("answer normalized"),
            PermissionResponse::Deny { message, interrupt } => {
                if interrupt {
                    *self
                        .permission_interrupted
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()) = Some(message.clone());
                }
                anyhow::bail!("{message}");
            }
            PermissionResponse::Allow {
                updated_input,
                commit,
                note,
            } => {
                let actual = match updated_input {
                    Some(Value::Object(fields)) if fields.is_empty() => input.clone(),
                    Some(updated) => updated,
                    None => input.clone(),
                };
                self.recheck_member_approval()?;
                if matches!(tool, "EnterPlanMode" | "ExitPlanMode") {
                    anyhow::ensure!(actual == *input, "Plan transitions require their original reviewed input and dedicated plan choice");
                }
                if edit_grant {
                    self.validate_approved_input_with_edit_grant(tool, &actual, false, true)
                        .await?;
                } else {
                    self.validate_approved_input(tool, &actual).await?;
                }
                anyhow::ensure!(
                    self.permission_manager
                        .as_ref()
                        .map(|manager| manager.policy_snapshot())
                        == reviewed_policy
                        || (granted_by_mode
                            && self
                                .permission_manager
                                .as_ref()
                                .is_some_and(|manager| manager.get_mode()
                                    == crate::permissions::PermissionMode::BypassPermissions)),
                    "Permission policy changed during review; request approval again"
                );
                if let Some(commit) = commit {
                    commit()?;
                }
                // A policy patch cannot override explicit deny or a changed plan boundary.
                if let Some(reason) = self.permission_hard_denial(tool, &actual) {
                    anyhow::bail!("{reason}");
                }
                if let Some(note) = note.filter(|note| !note.trim().is_empty()) {
                    self.approval_notes
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .push(note);
                }
                Ok(actual)
            }
        }
    }

    pub(super) async fn execute_ask_user_confirmation(
        &mut self,
        tool: &str,
        input: &Value,
        id: &str,
        message: &str,
    ) -> (Value, String, bool) {
        match self
            .prepare_after_confirmation(tool, input, id, message)
            .await
        {
            CallStep::Finished(result) => result,
            CallStep::Builtin(actual, approved) => {
                self.run_prepared_builtin(tool, &actual, id, approved)
                    .await
                    .0
            }
        }
    }

    /// Asks the user, then re-checks the approved arguments; a builtin is left to run.
    pub(super) async fn prepare_after_confirmation(
        &mut self,
        tool: &str,
        input: &Value,
        id: &str,
        message: &str,
    ) -> CallStep {
        self.prepare_after_confirmation_with(tool, input, id, id, message, &mut None)
            .await
    }

    pub(super) async fn prepare_after_confirmation_with(
        &mut self,
        tool: &str,
        input: &Value,
        id: &str,
        provider_id: &str,
        message: &str,
        body_start: &mut Option<std::time::Instant>,
    ) -> CallStep {
        let actual = match self.request_tool_approval_with(tool, input, id).await {
            Ok(actual) => actual,
            Err(error) => {
                return CallStep::Finished((
                    input.clone(),
                    format!("Tool approval failed: {error:#} ({message})"),
                    true,
                ))
            }
        };
        self.approved_call = Some(ExactApproval {
            tool: tool.into(),
            input: actual.clone(),
            id: id.into(),
            pre_tool_hook: false,
        });
        let result =
            Box::pin(self.dispatch_tool_call(tool, &actual, id, provider_id, body_start)).await;
        self.approved_call = None;
        result
    }
}

fn validate_workspace_path(path: &str, cwd: &str, additional: &[std::path::PathBuf]) -> Result<()> {
    use std::path::{Path, PathBuf};
    let raw = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        Path::new(cwd).join(path)
    };
    // Resolve existing symlinks before adding missing filename components. Lexically
    // stripping '..' before canonicalization would misinterpret symlink/../ paths.
    let mut current = raw;
    let mut suffix = Vec::new();
    let resolved = loop {
        if let Ok(parent) = current.canonicalize() {
            let mut resolved = parent;
            for component in suffix.iter().rev() {
                resolved.push(component);
            }
            break resolved;
        }
        let Some(std::path::Component::Normal(component)) = current.components().next_back() else {
            anyhow::bail!(
                "Cannot resolve approved path with a missing parent or traversal component"
            );
        };
        suffix.push(component.to_owned());
        anyhow::ensure!(current.pop(), "Cannot resolve approved path");
    };
    let roots = std::iter::once(PathBuf::from(cwd)).chain(additional.iter().cloned());
    anyhow::ensure!(
        roots
            .filter_map(|root| root.canonicalize().ok())
            .any(|root| resolved.starts_with(root)),
        "Approved input path is outside this session's allowed workspace directories"
    );
    Ok(())
}

#[cfg(test)]
#[path = "tests/tool_approval_tests.rs"]
mod tests;
