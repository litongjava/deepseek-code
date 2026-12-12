//! A turn from start to finish: context, queued input, hooks and recovery.
use super::*;

/// Continuations requested in one turn after responses cut off by the output limit.
pub(super) const MAX_OUTPUT_RECOVERIES: usize = 3;

pub(super) fn output_limit_resume(limit: u32) -> String {
    format!("Output token limit hit ({limit} tokens); any tool call in that response was incomplete and did not run. Resume directly \u{2014} no apology, no recap of what you were doing. Pick up mid-thought if that is where the cut happened. Break remaining work into smaller pieces, e.g. create a large file in parts with smaller editing calls.")
}

pub(super) fn output_limit_notice(limit: u32, attempt: usize) -> EngineEvent {
    EngineEvent::BudgetWarning {
        message: format!("Output reached the {limit}-token limit; asking the model to continue ({attempt}/{MAX_OUTPUT_RECOVERIES})."),
        usage: limit as u64,
        limit: limit as u64,
    }
}

impl ToolLoopExecutor {
    pub(super) async fn stop_hook(&mut self, text: &str) -> Result<Option<String>> {
        use crate::services::tool_hooks::HookEvent;
        let Some(hooks) = &self.hooks else {
            return Ok(None);
        };
        let mut payload =
            json!({"stop_hook_active":self.stop_hook_active,"last_assistant_message":text});
        let (event, session) = if let Some((parent, agent_type)) = &self.subagent_hook_context {
            payload["agent_id"] = json!(self.conv_id);
            payload["agent_type"] = json!(agent_type);
            (HookEvent::SubagentStop, parent.as_str())
        } else {
            (
                HookEvent::Stop,
                self.conv_id.as_deref().unwrap_or("unknown"),
            )
        };
        let outcome = hooks.run(event, session, payload).await?;
        for warning in outcome.warnings {
            tracing::warn!("{event:?} hook: {warning}");
        }
        if outcome.prevent_continuation {
            if let (Some(db), Some(id)) = (&self.goal_db, &self.conv_id) {
                crate::services::goal_proposals::discard(db, id)?;
                if let Some(goal) = crate::services::session_goals::active(db, id)? {
                    crate::services::session_goals::pause(
                        db,
                        id,
                        &goal.id,
                        "Stop hook prevented continuation",
                    )?;
                }
            }
            return Ok(None);
        }
        if outcome.blocked {
            self.stop_hook_blocks = self.stop_hook_blocks.saturating_add(1);
            let cap = crate::services::session_goals::stop_cap();
            let shared = match (&self.goal_db, &self.conv_id) {
                (Some(db), Some(id)) => crate::services::session_goals::block(db, id, None, cap)?,
                _ => None,
            };
            if !shared.unwrap_or_else(|| {
                crate::services::session_goals::within_stop_cap(self.stop_hook_blocks, cap)
            }) {
                tracing::warn!(
                    "{event:?} consecutive block cap reached; send a message to continue"
                );
                return Ok(None);
            }
            self.stop_hook_active = true;
            return Ok(Some(format!(
                "The configured {event:?} hook requires follow-up before finishing: {}",
                outcome.reason
            )));
        }
        Ok(None)
    }

    pub(super) fn restore_plan_boundary(&mut self) -> Result<Option<String>> {
        let Some((id, shard)) = self.pending_plan_reset.take() else {
            return Ok(None);
        };
        self.reload_history(&shard)?;
        anyhow::ensure!(
            self.context_boundary_id.as_deref() == Some(&id),
            "Approved plan boundary changed before replay"
        );
        self.tool_order = 0;
        self.stop_hook_active = false;
        Ok(Some(id))
    }

    pub(in crate::native_engine) async fn publish_context_reset(
        &mut self,
        boundary_id: String,
        reason: ContextResetReason,
    ) -> Result<()> {
        let sender = self.event_tx.clone();
        let event = sender
            .reserve()
            .await
            .map_err(|_| anyhow!("Context reset event receiver closed"))?;
        let next = match (
            self.session_search_storage(),
            self.parent_message_id.as_deref(),
        ) {
            (Some(history), Some(previous)) => {
                Some(history.rollover_segment(previous, &boundary_id)?)
            }
            _ => None,
        };
        self.parent_message_id = next.clone();
        self.replay_snapshots.clear();
        event.send(EngineEvent::ContextReset {
            session_id: self.conv_id.clone().unwrap_or_default(),
            boundary_id,
            assistant_id: next,
            reason,
        });
        Ok(())
    }

    pub(in crate::native_engine) async fn publish_input_segment_rollover(
        &mut self,
        full_text: &mut String,
    ) -> Result<()> {
        let (Some(history), Some(previous)) = (
            self.session_search_storage(),
            self.parent_message_id.clone(),
        ) else {
            return Ok(());
        };
        if let Some(ExecutorHistory::Session(shard)) = self.executor_history.clone() {
            self.flush_replay_segment(
                &shard,
                (!full_text.is_empty()).then_some(full_text.as_str()),
            )?;
        }
        let sender = self.event_tx.clone();
        let event = sender
            .reserve()
            .await
            .map_err(|_| anyhow!("Segment rollover event receiver closed"))?;
        let next = history.rollover_segment_after_input(&previous)?;
        self.parent_message_id = Some(next.clone());
        self.replay_snapshots.clear();
        self.tool_order = 0;
        full_text.clear();
        event.send(EngineEvent::SegmentRollover {
            session_id: self.conv_id.clone().unwrap_or_default(),
            assistant_id: Some(next),
        });
        Ok(())
    }

    pub(super) fn record_request_usage<M: serde::Serialize>(
        &mut self,
        snapshot: &Value,
        sent_messages: &[M],
    ) {
        let reported =
            crate::request_usage::RequestTokens::from_snapshot(snapshot).input_including_cache();
        let window_tokens = sent_messages
            .iter()
            .map(serde_json::to_value)
            .collect::<serde_json::Result<Vec<_>>>()
            .ok()
            .map(|rows| TokenCounter::estimate(&rows) as u64);
        if let Some(cu) = snapshot.get("contextUsage").filter(|v| v.is_object()) {
            let overhead = cu["instructions"]["estimated_tokens"]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(cu["tools"]["estimated_tokens"].as_u64().unwrap_or(0))
                .saturating_add(
                    cu["output_schema"]["estimated_tokens"]
                        .as_u64()
                        .unwrap_or(0),
                );
            self.last_request_overhead_tokens = overhead;
            if let Some(tokens) = reported.filter(|&tokens| tokens > 0) {
                self.last_reported_input_tokens = Some(tokens);
                self.last_request_message_tokens =
                    window_tokens.or_else(|| cu["history"]["estimated_tokens"].as_u64());
            }
        } else if let Some(tokens) = reported.filter(|&tokens| tokens > 0) {
            self.last_reported_input_tokens = Some(tokens);
            self.last_request_message_tokens = window_tokens;
        }
    }

    pub(super) fn session_search_storage(&self) -> Option<ExecutorHistory> {
        self.executor_history.clone().or_else(|| {
            let db = self.goal_db.as_ref()?;
            db.executor_history(self.conv_id.as_deref()?).ok()
        })
    }

    /// Messages queued during the turn; only read after tool results, so a
    /// final answer is never interrupted.
    pub(super) async fn deliver_queued_inputs(
        &mut self,
        after_tool_results: bool,
    ) -> Result<Vec<crate::services::input_queue::DeliveredInput>> {
        if !after_tool_results {
            return Ok(Vec::new());
        }
        let Some(owner) = self.turn_delivery.upgrade() else {
            return Ok(Vec::new());
        };
        let inputs = owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .poll_turn(false, 8)?;
        for input in &inputs {
            let _ = self
                .event_tx
                .send(EngineEvent::QueuedInput(input.clone()))
                .await;
        }
        Ok(inputs)
    }

    /// A tool poll may have committed a steer just before its WAL flush or
    /// directory acknowledgement timed out. The same owner finishes that handoff.
    pub(super) async fn finish_deferred_steers(&mut self, can_continue: bool) -> Result<bool> {
        let Some(owner) = self.turn_delivery.upgrade() else {
            return Ok(false);
        };
        let deadline = tokio::time::Instant::now() + crate::db::session_store::WRITE_DEADLINE;
        while owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .has_deferred_steer()
        {
            anyhow::ensure!(
                can_continue,
                "Cannot deliver an admitted steer within the iteration limit"
            );
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "Timed out delivering an admitted steer"
            );
            let inputs = self.deliver_queued_inputs(true).await?;
            if !inputs.is_empty() {
                return Ok(true);
            }
            tokio::task::yield_now().await;
        }
        Ok(false)
    }

    pub(super) fn drain_approval_notes(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .approval_notes
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    pub(super) fn drain_peer_messages(&mut self) -> Result<Vec<String>> {
        let limit = 32usize.saturating_sub(self.message_deliveries);
        let messages = if let Some(owner) = self.turn_delivery.upgrade() {
            owner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .poll_turn(true, limit)?
                .into_iter()
                .map(|input| input.text)
                .collect()
        } else {
            Vec::new()
        };
        self.message_deliveries += messages.len();
        Ok(messages)
    }

    pub async fn execute(&mut self) -> Result<(String, Option<String>)> {
        let result = self.execute_inner().await;
        if let Err(error) = &result {
            // Startup can fail before execute_scoped emits any events. Always
            // report the actual failure rather than silently closing the channel.
            // `{:#}` would print every raw source, including provider URLs; use
            // the sanitized diagnostic instead.
            let message = format!(
                "Engine execution failed: {}",
                crate::performance::request_diagnostic(error)
            );
            tracing::error!(module = "ToolLoop", "{}", message);
            let _ = self.event_tx.send(EngineEvent::Error(message)).await;
            let _ = self
                .event_tx
                .send(EngineEvent::MessageStop {
                    full_text: String::new(),
                    stop_reason: Some("error".to_string()),
                })
                .await;
        }
        result
    }

    async fn execute_inner(&mut self) -> Result<(String, Option<String>)> {
        // Ownership belongs to this executor for its whole lifetime, not just
        // this future: the engine may keep the executor while it performs the
        // cleanup after MessageStop. A host that already acquired shares the
        // same lease; otherwise the attempt acquires it here, before any model
        // work. The field is intentionally never taken, so cancellation of
        // this future or the outer task still releases it by dropping the
        // executor.
        if self.executor_history.is_none() {
            if let (Some(db), Some(id)) = (&self.goal_db, self.conv_id.as_deref()) {
                self.executor_history = db.listed_history(id)?;
            }
        }
        if self.execution_lease.is_none() {
            if let Some(history) = &self.executor_history {
                self.execution_lease = history.execution_lease()?.map(std::sync::Arc::new);
            }
        }
        let mut async_hook_guard = crate::services::async_hooks::TurnGuard(self.conv_id.clone());
        if self.require_hook_wake {
            let root = self
                .search_config_path
                .as_deref()
                .and_then(crate::data_layout::data_root_of)
                .ok_or_else(|| anyhow!("Missing hook wake root"))?;
            let session = self.conv_id.as_deref().unwrap_or_default();
            anyhow::ensure!(
                crate::services::async_hooks::has_pending_wake(root, session),
                "No pending hook wake remains"
            );
            let incoming = crate::services::async_hooks::drain_wake(root, session);
            anyhow::ensure!(!incoming.is_empty(), "Hook wake already consumed");
            self.messages.extend(incoming.into_iter().map(|content| json!({"role":"user","content":format!("<system-reminder>\n{content}\n</system-reminder>")})));
            self.require_hook_wake = false;
        }
        // A previous invocation may have been dropped while executing a manual
        // skill. Explicit invocation authority never carries into the next turn.
        self.manual_skill_active = false;
        *self
            .permission_interrupted
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        self.approved_call = None;
        if let Some(boundary_id) = self.restore_plan_boundary()? {
            self.publish_context_reset(boundary_id, ContextResetReason::PlanApproval)
                .await?;
        }
        // The OS lock is scoped to this future: cancellation/crash releases it.
        let (_turn_wal, turn_delivery) =
            if let Some(ExecutorHistory::Session(shard)) = &self.executor_history {
                let lease = self
                    .execution_lease
                    .clone()
                    .context("Turn delivery requires execution ownership")?;
                let wal = shard.hold_turn_wal(lease.clone())?;
                let delivery = shard.delivery_under_lease(lease)?;
                (
                    wal,
                    Some(std::sync::Arc::new(std::sync::Mutex::new(delivery))),
                )
            } else {
                (None, None)
            };
        self.turn_delivery = turn_delivery
            .as_ref()
            .map(std::sync::Arc::downgrade)
            .unwrap_or_default();
        self.message_deliveries = 0;
        self.child_resumes.store(0, Ordering::Relaxed);
        if self.require_pending_peer_message {
            // The inbox poll defers for up to 250 ms when the host holds the writer and
            // then reports nothing. This resume exists because a message is queued, so
            // retry briefly instead of treating one busy window as "no message".
            let mut incoming = self.drain_peer_messages()?;
            for _ in 0..20 {
                if !incoming.is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                incoming = self.drain_peer_messages()?;
            }
            anyhow::ensure!(
                !incoming.is_empty(),
                "No trusted pending peer message remains; needs_resume"
            );
            self.reload_session_history()?;
            self.require_pending_peer_message = false;
        }

        self.restore_request_context().await?;
        let mut directories = self.allowed_directories.clone();
        if let (Some(manager), Some(conv)) = (&self.permission_manager, self.conv_id.as_deref()) {
            directories.extend(manager.session_directories(conv));
        }
        let context = self
            .search_config_path
            .as_deref()
            .and_then(crate::data_layout::data_root_of)
            .map(|root| (root.to_path_buf(), self.conv_id.clone().unwrap_or_default()));
        let history = self.session_search_storage();
        let (mut options, recorded_parent) = match &history {
            Some(storage) => super::super::request_options::RequestOptions::with_recording_parent(
                storage,
                self.conv_id.as_deref(),
                if self.delegation_depth > 0 {
                    "subagent"
                } else {
                    "main"
                },
            ),
            None => (
                super::super::request_options::RequestOptions::for_session(self.conv_id.as_deref()),
                None,
            ),
        };
        let parent_session = recorded_parent.or_else(|| {
            if matches!(history, Some(ExecutorHistory::Session(_))) {
                return None;
            }
            let session = self.conv_id.as_deref()?;
            let root = crate::data_layout::data_root_of(self.search_config_path.as_deref()?)?;
            let dir =
                crate::services::background_sessions::worker_directory(root, session).ok()??;
            let job = crate::services::background_sessions::read_job(&dir).ok()?;
            (job.parent_session_id != session).then_some(job.parent_session_id)
        });
        // In-process children can inherit the parent's binding, not its socket.
        if self.delegation_depth > 0 {
            options.purpose = "subagent".into();
        } else if let Some(pool) = self.provider.codex_pool() {
            options.codex_pool = pool;
        }
        let mut sockets = super::super::codex_websocket::Turn::new(&options);
        self.openai_client.request_options = options.clone();
        self.anthropic_client.request_options = options;
        let main_turn = self.delegation_depth == 0 && parent_session.is_none();
        let identity =
            super::super::request_identity::TurnIdentity::new(self.conv_id.clone(), parent_session)
                .with_cache_scope(self.prompt_cache_scope.clone());
        let result = identity
            .scope(crate::performance::retry_events::scope(
                self.event_tx.clone(),
                crate::tools::background_shell::scope(
                    context,
                    crate::tools::path_scope::with_permissions(
                        self.permission_manager.clone(),
                        crate::tools::path_scope::scope(
                            directories,
                            crate::services::memory_files::prompt::REMOVED_WORKSPACE
                                .scope(Default::default(), self.execute_scoped(main_turn)),
                        ),
                    ),
                ),
            ))
            .await;
        if result.is_ok() {
            async_hook_guard.0 = None;
        }
        if result.as_ref().is_ok_and(|(_, reason)| {
            !matches!(
                reason.as_deref(),
                Some("cancelled" | "interrupted" | "error" | "failed" | "stream_error")
            )
        }) {
            sockets.completed();
        }
        result
    }

    pub(super) fn drain_async_hook_messages(&self) -> Vec<String> {
        let session = self.conv_id.as_deref().unwrap_or_default();
        let mut messages = crate::services::async_hooks::drain(session);
        if let Some(root) = self
            .search_config_path
            .as_deref()
            .and_then(crate::data_layout::data_root_of)
        {
            messages.extend(crate::services::async_hooks::drain_shared(root, session));
        }
        messages
    }

    /// Takes the warnings the monitor queued while this turn ran. It runs only
    /// inside active turn iterations and never feeds the idle input queue, so an
    /// unattended session cannot be woken by host load.
    pub(super) async fn drain_resource_alerts(&self) -> Vec<crate::services::resource_monitor::ResourceAlert> {
        let Some(monitor) = &self.resource_monitor else {
            return Vec::new();
        };
        let alerts = monitor.drain_alerts();
        for alert in &alerts {
            let _ = self
                .event_tx
                .send(EngineEvent::ResourceAlert(alert.clone()))
                .await;
        }
        alerts
    }

    pub(super) fn refresh_provider(&mut self) -> Result<()> {
        let (provider, selector) = self.provider.current_selection()?;
        self.provider = provider;
        if let Some(selector) = selector {
            self.model_selector = selector;
        }
        Ok(())
    }

    pub(super) fn prepare_model_input(&mut self) -> Result<()> {
        let mut messages = std::mem::take(&mut self.messages);
        let result = self.project_history(&mut messages);
        if result.is_ok() {
            self.auto_history = messages.clone();
        }
        self.messages = messages;
        result
    }

    pub(in crate::native_engine) async fn restore_request_context(&mut self) -> Result<()> {
        if self
            .permission_manager
            .as_ref()
            .is_some_and(|pm| pm.get_mode() == crate::permissions::PermissionMode::PlanMode)
        {
            if let (Some(root), Some(session)) = (
                self.search_config_path
                    .as_deref()
                    .and_then(crate::data_layout::data_root_of),
                self.conv_id.as_deref(),
            ) {
                let path = crate::services::plans::path(root, session)?;
                self.system_prompt.get_or_insert_with(String::new).push_str(&format!("\nWhile planning mode is active, the only writable plan file for this session is: {}. Use its exact absolute path. Shell commands follow the Plan shell policy; CodeGraph initialization and index refresh are allowed for the current project or external reference directories, including generated index files. Direct project editing tools remain blocked until plan approval.\n", path.display()));
            }
        }

        if !self.durable_user_input {
            if let (Some(root), Some(session)) = (
                self.search_config_path
                    .as_deref()
                    .and_then(crate::data_layout::data_root_of),
                self.conv_id.as_deref(),
            ) {
                self.durable_user_input =
                    crate::services::background_sessions::worker_directory(root, session)?
                        .is_some();
            }
        }
        // MCP discovery is a live external exchange, so execution ownership and
        // authority checks must succeed before any SDK/stdio server is contacted.
        if let Some(history) = self.session_search_storage() {
            history.restore(&mut self.messages)?;
        }
        Box::pin(self.refresh_mcp_tools()).await?;
        // A tool loaded earlier in this session stays available; the current
        // settings still decide whether it may come back. The durable rows are
        // read first so their load order wins over a display-only message
        // window that may start in the middle of the session.
        self.restore_persisted_loaded_tools()?;
        self.restore_loaded_tools();
        self.exposed_tools = None;
        self.prepare_model_input()
    }

    /// Tiered compression for a live window that has no durable transcript.
    /// Durable windows are compressed from the same session view in replay.
    fn compress_history(&mut self) {
        let threshold = crate::config::OrchestrationConfig::token_threshold();
        if !crate::services::compaction::native::supports(&self.provider)
            && TokenCounter::exceeds_threshold(&self.messages, threshold)
        {
            self.messages = crate::memory::TieredCompressor::new().compress(&self.messages);
        }
        let safety_margin = 0.85;
        let safe_limit = self
            .provider
            .model
            .context_window
            .map(|n| (n as f64 * safety_margin) as usize)
            .unwrap_or_else(|| {
                TokenCounter::get_safe_limit(&self.provider.model.id, safety_margin)
            });
        if !crate::services::compaction::native::supports(&self.provider)
            && TokenCounter::estimate(&self.messages) > safe_limit
        {
            self.messages = crate::memory::TieredCompressor::new().compress_progressive(
                &self.messages,
                safe_limit,
                TokenCounter::estimate,
            );
        }
    }

    pub(in crate::native_engine) fn apply_reasoning_prompt(&mut self) {
        use crate::permissions::PermissionMode::*;

        self.deep_confirmation_rule = (self.reasoning_mode == ReasoningMode::Deep).then(|| {
            let mode = self.permission_manager.as_ref().map(|m| m.get_mode()).unwrap_or_default();
            let ask = match mode {
                AskPermissions | AcceptEdits | PlanMode => self.permission_host_available,
                Auto | BypassPermissions | DontAsk => false,
            };
            if ask {
                "For any destructive operations, you MUST ask for user confirmation before proceeding."
            } else {
                "There is no confirmation step in this mode: do not run destructive operations the task does not require; when one is required, state it in your final report."
            }
        });
    }

    pub(super) async fn execute_scoped(&mut self, main_turn: bool) -> Result<(String, Option<String>)> {
        let conv_id = self.conv_id.clone().unwrap_or_default();
        tracing::info!(
            module = "ToolLoop",
            "[E1] execute ENTRY: conv_id={}, messages_count={}, provider={}",
            conv_id,
            self.messages.len(),
            self.provider.provider.id
        );

        if self.executor_history.is_none() {
            self.compress_history();
        }

        // 提取最后一条用户消息用于记忆检索
        tracing::info!(module = "ToolLoop", "[E3] Extracting last user message...");
        let last_user_msg = self
            .messages
            .iter()
            .rev()
            .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
            .and_then(|m| m.get("content"))
            .map(|content| {
                if let Some(text) = content.as_str() {
                    return text.to_string();
                }
                content
                    .as_array()
                    .map(|blocks| {
                        blocks
                            .iter()
                            .filter_map(|block| block.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        tracing::info!(
            module = "ToolLoop",
            "[E3] Last user msg len={}",
            last_user_msg.len()
        );

        if let Some(ref prefetch) = self.prefetch_engine {
            let msg = last_user_msg.clone();
            let prefetch_clone = prefetch.clone();
            tokio::spawn(async move {
                prefetch_clone.prefetch_for_message(&msg).await;
            });
        }

        tracing::info!(
            module = "ToolLoop",
            "[E6] API format: {:?}",
            self.provider.provider.api_format
        );

        let user_skill = self.prepare_user_skill().await;
        let api_request = matches!(user_skill, Ok(None));
        // A skill answered without a model request is the whole logical
        // response. Requests answered by a provider emit their start inside the
        // loop, once per response rather than once per stream chunk.
        if matches!(user_skill, Ok(Some(_))) {
            let _ = self
                .event_tx
                .send(EngineEvent::MessageStart {
                    model: self.provider.model.id.clone(),
                })
                .await;
        }
        let gate = self.compaction_gate.clone();
        let loop_result = match user_skill {
            Err(error) => Err(error),
            Ok(Some(text)) => Ok((text, Some("end_turn".into()))),
            Ok(None) => match self.provider.provider.api_format {
                ApiFormat::Anthropic => {
                    tracing::info!(module = "ToolLoop", "[E6.1] Starting Anthropic loop...");
                    self.execute_anthropic_loop(&gate).await
                }
                ApiFormat::OpenAI => {
                    tracing::info!(module = "ToolLoop", "[E6.2] Starting OpenAI loop...");
                    self.execute_openai_loop(&gate).await
                }
            },
        }
        .map_err(|error| {
            if crate::performance::is_context_overflow(&error) {
                if let Some(stop) = gate.provider_rejection() {
                    return stop;
                }
            }
            error
        });

        if api_request {
            let failure = match &loop_result {
                Err(error) => Some(crate::performance::request_diagnostic(error)),
                Ok((text, reason))
                    if matches!(reason.as_deref(), Some("stream_error" | "error" | "failed")) =>
                {
                    Some(text.clone())
                }
                _ => None,
            };
            if let (Some(error), Some(hooks)) = (failure, &self.hooks) {
                if !self.event_tx.is_closed()
                    && self
                        .permission_interrupted
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_none()
                {
                    let payload = json!({"error":crate::services::lifecycle_events::api_error_kind(&error),"error_details":error});
                    if let Err(error) = hooks
                        .run(
                            crate::services::tool_hooks::HookEvent::StopFailure,
                            &conv_id,
                            payload,
                        )
                        .await
                    {
                        tracing::warn!("StopFailure hook: {error:#}");
                    }
                }
            }
        }
        let loop_result = loop_result.and_then(|(mut text, stop_reason)| {
            if let Some(schema) = &self.response_schema {
                if !matches!(
                    stop_reason.as_deref(),
                    Some(
                        "stream_error"
                            | "error"
                            | "interrupted"
                            | "failed"
                            | "cancelled"
                            | "max_iterations"
                            | "max_tokens"
                            | "length"
                            | "incomplete"
                    )
                ) {
                    crate::structured_output::validate_result(schema, &text)?;
                    // Hand back the bare JSON even when the model fenced it.
                    text = crate::structured_output::strip_code_fence(&text).to_string();
                }
            }
            Ok((text, stop_reason))
        });
        // Once per writable main turn, after all tool writes but before the host
        // can close the stream on MessageStop. Children never schedule children.
        let completed = loop_result.as_ref().is_ok_and(|(_, reason)| {
            matches!(reason.as_deref(), None | Some("stop" | "end_turn" | "stop_sequence" | "completed"))
        });
        if main_turn && completed && !self.event_tx.is_closed() && self.ensure_permission_continuation().is_ok() {
            if let Err(error) = Box::pin(self.maintain_memory()).await {
                tracing::warn!(%error, "Automatic memory maintenance skipped");
            }
        }
        match &loop_result {
            Ok((full_text, stop_reason)) => {
                tracing::info!(
                    module = "ToolLoop",
                    "[E6] API loop COMPLETED, full_text_len={}",
                    full_text.len()
                );
                let _ = self
                    .event_tx
                    .send(EngineEvent::MessageStop {
                        full_text: full_text.clone(),
                        stop_reason: stop_reason.clone(),
                    })
                    .await;
                tracing::info!(module = "ToolLoop", "[E7] MessageStop sent (success)");
            }
            Err(_) => {} // execute() reports failures, including startup errors.
        }

        loop_result
    }

    pub(super) fn get_workspace_cwd(&self) -> &str {
        self.fallback_cwd.as_deref().unwrap_or(&self.workspace_cwd)
    }
}
