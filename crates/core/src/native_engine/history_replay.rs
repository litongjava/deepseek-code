//! Rebuild provider input from the same session view used on resume.
use super::*;

const MID_TURN_CONTINUATION_FOCUS: &str = "This automatic compaction runs mid-turn while the assistant is actively executing a task. Preserve the user's original request and constraints, all files modified or inspected, key tool outputs and test/verification results so far, unresolved errors, and the exact next concrete step so the assistant can continue executing immediately without waiting for another user message.";

const NATIVE_MID_TURN_CONTINUATION_PROMPT: &str = "Context was automatically compacted mid-turn. Continue executing the current task immediately from where you left off without waiting for a new user prompt.";

/// A selection from the executor's canonical model history, before wire rendering.
pub(in crate::native_engine) struct CompactionHistory {
    rows: Vec<Value>,
    protected_input: Option<usize>,
    // Freeze the successful live step before reloading flushes its trajectory.
    request: Option<PreparedRequest>,
}

impl CompactionHistory {
    fn with_consolidated_rows<T>(
        mut self,
        shard: &crate::db::session_store::SessionDb,
        active: bool,
        consume: impl FnOnce(Vec<Value>, &crate::db::session_store::SessionRead<'_>) -> Result<T>,
    ) -> Result<T> {
        shard.read(|session| {
            crate::services::compaction::microcompact::consolidate(
                &mut self.rows,
                session,
                shard.data_dir(),
                active,
                self.protected_input,
            )?;
            self.rows.retain(|row| row["origin"] != "memory_change");
            consume(self.rows, session)
        })
    }
}

// Host-provided history can be absent from the shard. Keep any later live
// messages outside that snapshot and reattach them after in-flight compaction.
struct ExplicitHistory {
    source: CompactionHistory,
    rendered_len: usize,
}

// An in-flight boundary is already rendered. Replace only the host-owned row,
// not a matching quotation in its summary or retained conversation.
fn replace_live_reminders(
    rows: &mut Vec<Value>,
    boundary_len: &mut usize,
    reminder_row: &mut Option<usize>,
    reminders: &[String],
) -> Result<()> {
    if let Some(at) = reminder_row.take() {
        rows.remove(at);
        *boundary_len -= 1;
    }
    if let Some((offset, reminder)) =
        project_memory_context::boundary_reminders(reminders, &rows[0]["provider_content"])
    {
        let at = if offset == 0 { 0 } else { *boundary_len };
        rows.insert(at, serde_json::to_value(reminder)?);
        *reminder_row = Some(at);
        *boundary_len += 1;
    }
    Ok(())
}

pub(super) enum MidTurnCompact {
    /// Mid-turn auto-compact is active and checked; context is below threshold.
    Managed,
    /// Mid-turn auto-compact is disabled, unavailable, or in cooldown.
    Unmanaged,
    /// Lightweight microcompact cleared older tool results and brought context below threshold.
    Synced,
    /// Full mid-turn compaction committed a durable boundary and rolled over the assistant segment.
    Compacted,
    /// The host closed the event channel during compaction; abort the turn cleanly.
    Cancelled,
}

impl ToolLoopExecutor {
    fn fit_tool_results(&self, rows: &mut [Value], capacity: usize) {
        let root = match &self.executor_history {
            Some(ExecutorHistory::Session(shard)) => Some(shard.data_dir()),
            Some(ExecutorHistory::Shared(db, _)) => Some(db.data_dir()),
            None => self
                .search_config_path
                .as_deref()
                .and_then(crate::data_layout::data_root_of),
        };
        crate::services::compaction::microcompact::fit_tool_results(rows, capacity, root);
    }

    /// Keep the admitted instructions and tool call IDs in the next request.
    fn fit_admitted_inputs(&self, rows: &mut [Value], capacity: usize) -> Result<bool> {
        if TokenCounter::estimate(rows) <= capacity {
            return Ok(false);
        }
        self.fit_tool_results(rows, capacity);
        anyhow::ensure!(
            TokenCounter::estimate(rows) <= capacity,
            "Context overflow: the current turn's admitted inputs exceed the model window"
        );
        Ok(true)
    }

    pub(super) fn acknowledge_model_inputs(&mut self) -> Result<()> {
        if let Some(ExecutorHistory::Session(shard)) = &self.executor_history {
            shard.acknowledge_model_inputs(&self.pending_inputs)?;
        }
        self.pending_inputs.clear();
        Ok(())
    }

    pub(super) fn boundary_changed(&self) -> Result<bool> {
        match &self.executor_history {
            Some(ExecutorHistory::Session(shard)) => {
                Ok(shard.read(|r| r.boundary_id())? != self.context_boundary_id)
            }
            _ => Ok(false),
        }
    }

    pub(super) fn retain_replay_tool(
        &mut self,
        call: &PendingToolCall,
        input: &Value,
        output: &str,
        is_error: bool,
        request_id: Option<&str>,
    ) {
        let (Some(ExecutorHistory::Session(_)), Some(segment)) =
            (&self.executor_history, &self.parent_message_id)
        else {
            return;
        };
        let row = crate::db::message_repo::ToolCallRow {
            id: call.id.clone(),
            message_id: segment.clone(),
            name: call.name.clone(),
            input: Some(input.to_string()),
            output: Some(output.into()),
            is_error,
            sort_order: self.tool_order,
        };
        self.tool_order += 1;
        self.replay_tools.push(row);
        if let Some(request_id) = request_id {
            self.replay_request_links.insert(
                call.id.clone(),
                (request_id.to_owned(), Some(call.provider_id.clone())),
            );
        }
    }

    pub(super) fn retain_replay_snapshot(&mut self, snapshot: &Value) {
        if self.executor_history.is_none() || self.parent_message_id.is_none() {
            return;
        }
        let id = snapshot["id"].as_str().filter(|id| !id.is_empty());
        if let Some(id) = id {
            if let Some(existing) = self
                .replay_snapshots
                .iter_mut()
                .find(|entry| entry["id"].as_str() == Some(id))
            {
                *existing = snapshot.clone();
                return;
            }
        }
        self.replay_snapshots.push(snapshot.clone());
    }

    pub(super) fn flush_replay_segment(
        &mut self,
        shard: &crate::db::session_store::SessionDb,
        text: Option<&str>,
    ) -> Result<()> {
        let Some(segment) = &self.parent_message_id else {
            return Ok(());
        };
        let text = text.filter(|value| !value.is_empty());
        if self.replay_tools.is_empty() && self.replay_snapshots.is_empty() && text.is_none() {
            return Ok(());
        }
        let merged_snapshots = if self.replay_snapshots.is_empty() {
            None
        } else {
            let mut merged = shard
                .read(|r| r.requests(segment))?
                .as_array()
                .cloned()
                .unwrap_or_default();
            for snapshot in &self.replay_snapshots {
                if let Some(id) = snapshot["id"].as_str().filter(|id| !id.is_empty()) {
                    if let Some(existing) = merged
                        .iter_mut()
                        .find(|entry| entry["id"].as_str() == Some(id))
                    {
                        *existing = snapshot.clone();
                        continue;
                    }
                }
                merged.push(snapshot.clone());
            }
            Some(Value::Array(merged))
        };
        ExecutorHistory::Session(shard.clone()).save_segment(
            segment,
            crate::db::session_store::SegmentUpdate {
                text,
                tools: &self.replay_tools,
                request_links: Some(&self.replay_request_links),
                snapshots: merged_snapshots.as_ref(),
                ..Default::default()
            },
        )?;
        self.replay_tools.clear();
        self.replay_request_links.clear();
        self.replay_snapshots.clear();
        Ok(())
    }

    // The live loop appends complete tool exchanges. Keep its new rows with the
    // host boundary so subsequent admissions or pressure checks see that view.
    pub(super) fn retain_in_flight_additions<M: serde::Serialize>(
        &mut self,
        window: &[M],
    ) -> Result<()> {
        if self.in_flight_window.is_some() {
            for message in window
                .get(self.messages.len()..)
                .context("Live conversation lost its compacted prefix")?
            {
                self.messages.push(serde_json::to_value(message)?);
            }
        }
        Ok(())
    }

    pub(super) fn reload_history(
        &mut self,
        shard: &crate::db::session_store::SessionDb,
    ) -> Result<()> {
        self.reload_with_cut(shard, false, None).map(drop)
    }

    fn reload_with_cut(
        &mut self,
        shard: &crate::db::session_store::SessionDb,
        capture_cut: bool,
        snapshot: Option<&mut CompactionHistory>,
    ) -> Result<(
        Option<crate::db::session_store::CompactionWindow>,
        bool,
        Option<ExplicitHistory>,
    )> {
        self.flush_replay_segment(shard, None)?;
        let project = crate::services::memory_files::prompt::project_index(shard)?;
        let (mut messages, boundary, (index, entries), (protected, pending), cut) =
            shard.read(|r| {
                let (mut messages, boundary) =
                    r.model_history(&self.provider.provider.api_format)?;
                let mut live_indexes = None;
                if let Some(window) = &mut self.in_flight_window {
                    live_indexes = Some(crate::services::memory_files::prompt::visible_indexes(
                        r,
                        boundary.as_deref(),
                        &messages,
                        project.as_deref(),
                    )?);
                    let mut live = self.messages.clone();
                    for mut row in messages {
                        if row["role"] == "user"
                            && row["id"].as_str() != boundary.as_deref()
                            && row["id"]
                                .as_str()
                                .is_some_and(|id| window.shard_users.insert(id.to_owned()))
                        {
                            row["content"] = match self.provider.provider.api_format {
                                ApiFormat::OpenAI => serde_json::to_value(
                                    multimodal::openai_content(&row["content"])?,
                                )?,
                                ApiFormat::Anthropic => serde_json::to_value(
                                    multimodal::anthropic_content(&row["content"])?,
                                )?,
                            };
                            live.push(row);
                        }
                    }
                    messages = live;
                }
                let mut context = crate::services::turn_context::replay_at(
                    shard,
                    r,
                    boundary.as_deref(),
                    &messages,
                    project.as_deref(),
                )?;
                if let Some(indexes) = live_indexes {
                    context.0 = indexes;
                }
                let protection = r.protected_inputs(&messages)?;
                let cut = (capture_cut && self.in_flight_window.is_none())
                    .then(|| {
                        r.compaction_window(
                            &messages,
                            protection.0,
                            self.parent_message_id.as_deref(),
                            &self.provider.provider.api_format,
                        )
                    })
                    .transpose()?;
                Ok((messages, boundary, context, protection, cut))
            })?;
        let explicit_len = if capture_cut
            && crate::services::compaction::native::supports(&self.provider)
            && !messages.starts_with(&self.messages)
        {
            Some(self.build_openai_messages()?.len())
        } else {
            None
        };
        // Keep normal turns prefix-stable for Prompt Cache: only replay an
        // already-persisted microcompact cursor here; advancing microcompact is
        // reserved as a fallback when full/summary compaction fails.
        if self.standalone_frontend && self.in_flight_window.is_none() {
            crate::services::compaction::replay_saved_microcompact(
                shard,
                boundary.as_deref(),
                &mut messages,
            )?;
        }
        // Freeze the same result views as the live window. The cursor changes
        // content, not the physical row indexes used by the cut.
        if let Some(snapshot) = snapshot {
            let end = cut.as_ref().map_or(messages.len(), |cut| cut.prefix_len);
            snapshot.rows.extend_from_slice(&messages[..end]);
            snapshot.protected_input = protected.map(|index| index.min(end));
        }
        let microcompact_changed = false;
        self.protected_input = protected;
        self.pending_inputs = pending;
        if boundary.is_some() {
            self.session_reminders.git = None;
        }
        let indexes_changed = self.session_reminders.resident_indexes != index;
        self.session_reminders.resident_indexes = index;
        self.session_reminders.skills =
            crate::services::turn_context::invoked_skills_reminder(&entries, &messages);
        self.context_reminders =
            crate::prompt::first_message_reminders(self.session_reminders.clone());
        if let Some(window) = self.in_flight_window.as_mut().filter(|_| indexes_changed) {
            replace_live_reminders(
                &mut messages,
                &mut window.boundary_len,
                &mut window.reminder_row,
                &self.context_reminders,
            )?;
        }
        self.turn_context = entries;
        let previous = std::mem::replace(&mut self.messages, messages);
        let explicit = explicit_len.map(|rendered_len| ExplicitHistory {
            source: CompactionHistory {
                rows: previous,
                protected_input: None,
                request: None,
            },
            rendered_len,
        });
        self.applied_compaction = boundary.is_some();
        if boundary.is_some() {
            self.shell_cwd_needs_report
                .store(true, std::sync::atomic::Ordering::Release);
        }
        self.context_boundary_id = boundary;
        Ok((cut, microcompact_changed, explicit))
    }

    fn build_history_wire<M: serde::Serialize>(
        &self,
        window: &[M],
        prepared: PreparedRequest,
        response_schema: Option<&Value>,
    ) -> Result<super::super::followup::WireRequest> {
        let raw = window
            .iter()
            .map(serde_json::to_value)
            .collect::<serde_json::Result<Vec<_>>>()?;
        let mut wire = match self.provider.provider.api_format {
            ApiFormat::Anthropic => {
                let messages: Vec<AnthropicMessage> = raw
                    .into_iter()
                    .map(serde_json::from_value)
                    .collect::<serde_json::Result<_>>()?;
                let body = AnthropicClient::request_body(
                    &self.provider,
                    messages,
                    prepared.system_prompt.as_deref(),
                    prepared.tools,
                    self.max_tokens,
                    matches!(self.reasoning_mode, ReasoningMode::Deep),
                    response_schema,
                )?;
                super::super::followup::WireRequest {
                    api: "anthropic-messages".into(),
                    body,
                    builtin_vision: None,
                }
            }
            ApiFormat::OpenAI => {
                let messages: Vec<OpenAIMessage> = raw
                    .into_iter()
                    .map(serde_json::from_value)
                    .collect::<serde_json::Result<_>>()?;
                OpenAIClient::request_body(
                    &self.provider,
                    messages,
                    prepared.system_prompt.as_deref(),
                    prepared.tools,
                    self.max_tokens,
                    self.conv_id.as_deref(),
                    response_schema,
                )?
            }
        };
        if wire.api == "anthropic-messages" {
            if let Some(breakpoints) = prepared.anthropic_cache_breakpoints {
                breakpoints.restore(&mut wire.body);
            }
        }
        Ok(wire)
    }

    fn window_input_tokens<M: serde::Serialize>(&self, rows: &[M]) -> Option<u64> {
        self.window_usage(rows).ok()?.estimated_input_tokens
    }

    fn window_usage<M: serde::Serialize>(
        &self,
        rows: &[M],
    ) -> Result<super::super::request_context::ContextUsage> {
        let wire =
            self.build_history_wire(rows, self.prepare_request()?, self.response_schema.as_ref())?;
        let native = self
            .messages
            .iter()
            .filter_map(|row| row.get("provider_content"))
            .find(|native| native["compaction"] == true);
        Ok(
            super::super::request_context::ContextUsage::with_native_window(
                &wire.api,
                &wire.body,
                self.provider.model.context_window,
                self.max_tokens,
                native,
            ),
        )
    }

    pub(in crate::native_engine) fn retained_input_tokens(&self) -> Option<u64> {
        match self.provider.provider.api_format {
            ApiFormat::Anthropic => {
                self.window_input_tokens(&self.build_anthropic_messages().ok()?)
            }
            ApiFormat::OpenAI => self.window_input_tokens(&self.build_openai_messages().ok()?),
        }
    }

    fn opaque_responses_window(
        &self,
        history: &[Value],
        system: &str,
        session: &str,
    ) -> Result<Option<super::super::followup::WireRequest>> {
        history
            .first()
            .filter(|m| m["provider_content"]["compaction"] == true)
            .map(|boundary| -> Result<_> {
                let mut body = super::super::provider_runtime::messages::request(
                    "openai-responses",
                    &self.provider,
                    &Value::Null,
                    vec![serde_json::from_value(boundary.clone())?],
                    Some(system),
                    vec![],
                    0,
                )?;
                anyhow::ensure!(
                    body["input"] == boundary["provider_content"]["items"]
                        && body["input"]
                            .as_array()
                            .is_some_and(|items| items.iter().any(|i| i["type"] == "compaction"
                                && i["encrypted_content"]
                                    .as_str()
                                    .is_some_and(|v| !v.is_empty()))),
                    "Cannot replay the saved opaque Responses window; original history retained"
                );
                if let Some(key) = super::super::request_identity::prompt_cache_key(Some(session)) {
                    body["prompt_cache_key"] = key.into();
                }
                Ok(super::super::followup::WireRequest {
                    api: "openai-responses".into(),
                    body,
                    builtin_vision: Some(false),
                })
            })
            .transpose()
    }

    fn estimated_input_tokens(&self, estimated_messages: u64) -> u64 {
        if let Some(reported) = self.last_reported_input_tokens.filter(|&tokens| tokens > 0) {
            let delta = self
                .last_request_message_tokens
                .map(|prev| estimated_messages.saturating_sub(prev))
                .unwrap_or(0);
            return reported.saturating_add(delta);
        }
        estimated_messages.saturating_add(self.last_request_overhead_tokens)
    }

    fn ensure_request_fits(&self, rows: &[Value], cause: &str) -> Result<()> {
        let wire = self.build_history_wire(
            rows,
            self.prepare_request()?,
            self.response_schema.as_ref(),
        )?;
        let model = &self.provider.model;
        let usage = super::super::request_context::ContextUsage::from_body(
            &wire.api,
            &wire.body,
            model.context_window,
            self.max_tokens,
        );
        let estimated = self
            .estimated_input_tokens(TokenCounter::estimate(rows) as u64)
            .max(usage.text_subtotal());
        let limit = model
            .context_window
            .map(u64::from)
            .unwrap_or_else(|| TokenCounter::get_model_context_limit(&model.id) as u64);
        let capacity = limit.saturating_sub(u64::from(self.max_tokens));
        if estimated > capacity {
            anyhow::bail!("Automatic compaction failed. The next request needs about {estimated} input tokens and only {capacity} fit. Resume and run /compact or select a model with a larger context window. Cause: {cause}");
        }
        Ok(())
    }

    async fn check_uncompressed_request<M: serde::Serialize>(
        &mut self,
        cause: &str,
        window: &[M],
    ) -> Result<()> {
        if self.event_tx.is_closed() {
            anyhow::bail!("Compaction cancelled");
        }
        let rows = window
            .iter()
            .map(serde_json::to_value)
            .collect::<serde_json::Result<Vec<_>>>()?;
        self.ensure_request_fits(&rows, cause)?;
        if !self.auto_compaction_warned {
            let _ = self
                .event_tx
                .send(EngineEvent::CompactionNotice(format!(
                    "Automatic compaction failed: {cause}. Continuing with the existing context."
                )))
                .await;
            self.auto_compaction_warned = true;
        }
        Ok(())
    }

    /// Check the session's `/autocompact` threshold between tool iterations.
    /// Compact the active segment before prefix-only replay runs out of room.
    /// Only a failed generation may advance the microcompact cursor.
    pub(super) async fn maybe_mid_turn_auto_compact<
        M: serde::Serialize + serde::de::DeserializeOwned + Clone,
    >(
        &mut self,
        gate: &AutoCompactionGate,
        current_text: &str,
        window: &mut Vec<M>,
        durable_len: usize,
        encode: WireRowEncoder<M>,
    ) -> Result<MidTurnCompact> {
        // Pressure on a host window is handled by replay_window, which can
        // compact in memory without committing a boundary over unrelated rows.
        if self.in_flight_window.is_some() {
            return Ok(MidTurnCompact::Unmanaged);
        }
        let (Some(ExecutorHistory::Session(shard)), Some(_previous_assistant), Some(conv_id)) = (
            self.executor_history.clone(),
            self.parent_message_id.clone(),
            self.conv_id.clone(),
        ) else {
            return Ok(MidTurnCompact::Unmanaged);
        };
        if gate.blocking_failure().is_some() {
            self.flush_replay_segment(&shard, Some(current_text))?;
            return Ok(MidTurnCompact::Managed);
        }
        let prefs = shard
            .read(|r| r.setting(crate::db::session_store::settings::PREFERENCES))?
            .unwrap_or_default();
        let Some(context_window) = self
            .provider
            .model
            .context_window
            .filter(|value| *value > 0)
            .map(u64::from)
        else {
            return Ok(MidTurnCompact::Unmanaged);
        };
        let Some(threshold) = prefs.autocompact_tokens(context_window) else {
            return Ok(MidTurnCompact::Unmanaged);
        };
        // A high configured threshold can leave less than the output reserve.
        // Only the mid-turn path can roll over a single, still-active segment.
        let capacity = context_window.saturating_sub(u64::from(self.max_tokens));
        let threshold = threshold.min(capacity + 1);
        let values = |messages: &[M]| {
            messages
                .iter()
                .map(serde_json::to_value)
                .collect::<serde_json::Result<Vec<_>>>()
        };
        let rows = values(window)?;
        let estimated = self.estimated_input_tokens(TokenCounter::estimate(&rows) as u64);
        if estimated < threshold {
            return Ok(MidTurnCompact::Managed);
        }

        // Flush the active segment's tool calls and text before reloading so
        // both microcompact and full summarization see the latest progress.
        let mut snapshot = self.compaction_history(..0)?;
        self.flush_replay_segment(&shard, Some(current_text))?;
        let additions = window.split_off(durable_len.min(window.len()));
        let (_, microcompact_changed, _) =
            self.reload_with_cut(&shard, false, Some(&mut snapshot))?;
        *window = self
            .render_canonical_history(&self.messages, encode)?
            .wire_rows;
        window.extend(additions.clone());

        // A whole-turn summary would consume an instruction that has not
        // reached the main model. Let replay_window cut before that input.
        if !self.pending_inputs.is_empty() {
            return Ok(MidTurnCompact::Synced);
        }
        if microcompact_changed {
            let post_micro_rows = values(window)?;
            let post_micro = (TokenCounter::estimate(&post_micro_rows) as u64)
                .saturating_add(self.last_request_overhead_tokens);
            self.last_reported_input_tokens = None;
            self.last_request_message_tokens = None;
            if post_micro < threshold {
                let _ = self
                    .event_tx
                    .send(EngineEvent::CompactionNotice(
                        "Cleared older tool results to save context.".into(),
                    ))
                    .await;
                return Ok(MidTurnCompact::Synced);
            }
        }

        if !gate.may_start() || self.messages.is_empty() {
            return Ok(if microcompact_changed {
                MidTurnCompact::Synced
            } else {
                MidTurnCompact::Unmanaged
            });
        }

        let started = std::time::Instant::now();
        let notice = format!(
            "Auto-compacting conversation (estimated {estimated} tokens, threshold {threshold})…"
        );
        let _compaction_activity = crate::services::compaction::CompactionActivityGuard::start(
            shard.scoped_stores().data_dir(),
            &conv_id,
            &notice,
        );
        let _ = self
            .event_tx
            .send(EngineEvent::CompactionNotice(notice))
            .await;

        let (expected_last, expected_boundary, summarized_count) =
            shard.read(|r| r.mid_turn_compaction_fence())?;
        let mut warnings = Vec::new();
        let mut focus = MID_TURN_CONTINUATION_FOCUS.to_owned();
        if let Some(hooks) = &self.hooks {
            match hooks
                .run(
                    crate::services::tool_hooks::HookEvent::PreCompact,
                    &conv_id,
                    json!({"trigger": "auto", "custom_instructions": Value::Null}),
                )
                .await
            {
                Ok(pre) => {
                    warnings.extend(pre.warnings);
                    for text in pre.additional_context {
                        focus.push_str("\n\n");
                        focus.push_str(&text);
                    }
                }
                Err(error) => {
                    let _ = self
                        .event_tx
                        .send(EngineEvent::CompactionNotice(format!(
                            "Mid-turn auto-compact skipped ({error:#}); continuing with existing context."
                        )))
                        .await;
                    gate.defer_threshold();
                    return Ok(if microcompact_changed {
                        MidTurnCompact::Synced
                    } else {
                        MidTurnCompact::Unmanaged
                    });
                }
            }
        }

        let data_root = self
            .search_config_path
            .as_deref()
            .and_then(crate::data_layout::data_root_of);
        let generation = async {
            self.generate_auto_compaction(gate, &shard, snapshot, &focus)
                .await
        };

        let outcome = tokio::select! {
            biased;
            _ = self.event_tx.closed() => None,
            result = Box::pin(generation) => Some(result),
        };
        let Some(result) = outcome else {
            return Ok(MidTurnCompact::Cancelled);
        };
        let (generated, mut record) = match result {
            Ok(pair) => pair,
            Err(_) => {
                // Full/summary compaction failed: fall back to microcompact to
                // clear older large tool results so the turn can still proceed.
                if self.standalone_frontend && self.in_flight_window.is_none() {
                    if crate::services::compaction::microcompact(
                        &shard,
                        self.context_boundary_id.as_deref(),
                        &mut self.messages,
                        self.provider.model.context_window,
                    )? {
                        *window = self
                            .render_canonical_history(&self.messages, encode)?
                            .wire_rows;
                        window.extend(additions.clone());
                        self.last_reported_input_tokens = None;
                        self.last_request_message_tokens = None;
                        let _ = self
                            .event_tx
                            .send(EngineEvent::CompactionNotice(
                                "Auto-compact failed; cleared older tool results as fallback to save context.".into(),
                            ))
                            .await;
                    }
                }
                // replay_window checks capacity on this and each skipped iteration.
                return Ok(MidTurnCompact::Synced);
            }
        };

        if self.event_tx.is_closed() {
            return Ok(MidTurnCompact::Cancelled);
        }

        let boundary_id = match shard.commit_mid_turn_compaction(
            expected_last.as_deref(),
            expected_boundary.as_deref(),
            &generated,
        ) {
            Ok(id) => id,
            Err(error) => {
                tracing::warn!(
                    module = "HistoryReplay",
                    "Mid-turn auto-compact commit skipped: {error:#}"
                );
                let _ = self
                    .event_tx
                    .send(EngineEvent::CompactionNotice(format!(
                        "Mid-turn auto-compact skipped ({error:#}); continuing with existing context."
                    )))
                    .await;
                gate.defer_threshold();
                return Ok(if microcompact_changed {
                    MidTurnCompact::Synced
                } else {
                    MidTurnCompact::Unmanaged
                });
            }
        };
        gate.committed_mid_turn();
        generated.log_boundary(&boundary_id);
        if let Some(record) = &mut record {
            record.finish(&generated, &boundary_id);
        }

        let mut report = crate::services::compaction::CompactionResult::for_boundary(
            boundary_id.clone(),
            summarized_count,
            &generated,
        );
        if let Some(root) = data_root {
            report.export(root, &conv_id);
        }
        // A disconnected host can cancel the post hook before continuation is rebuilt.
        report.duration_ms = started.elapsed().as_millis() as u64;
        report.save_notice(&shard.repository());
        if let Some(hooks) = &self.hooks {
            match hooks
                .run(
                    crate::services::tool_hooks::HookEvent::PostCompact,
                    &conv_id,
                    json!({"trigger": "auto", "compact_summary": generated.text}),
                )
                .await
            {
                Ok(post) => warnings.extend(post.warnings),
                Err(error) => warnings.push(format!("PostCompact hook: {error:#}")),
            }
        }
        for warning in &warnings {
            let _ = self
                .event_tx
                .send(EngineEvent::CompactionNotice(format!("Hook: {warning}")))
                .await;
        }
        self.publish_context_reset(boundary_id, ContextResetReason::AutoCompact)
            .await?;
        self.tool_order = 0;
        self.replay_tools.clear();
        self.replay_request_links.clear();
        self.replay_snapshots.clear();
        self.stop_hook_active = false;
        self.last_reported_input_tokens = None;
        self.last_request_message_tokens = None;

        self.reload_history(&shard)?;
        self.record_continuation_cue();
        *window = self
            .render_canonical_history(&self.messages, encode)?
            .wire_rows;
        window.extend(additions);

        self.publish_compaction_completion(
            &shard,
            report,
            &generated,
            self.window_input_tokens(window),
            started,
        )
        .await;
        let post_compact_rows = values(window)?;
        let post_compact = (TokenCounter::estimate(&post_compact_rows) as u64)
            .saturating_add(self.last_request_overhead_tokens);
        if post_compact >= threshold * 90 / 100 {
            gate.defer_threshold();
        }
        Ok(MidTurnCompact::Compacted)
    }

    /// Tells the model to keep going after a mid-turn compaction. The cue is
    /// recorded against the boundary, so the requests of later turns repeat it
    /// in the same place instead of dropping it and missing the prompt cache.
    fn record_continuation_cue(&mut self) {
        use crate::services::turn_context::AFTER_BOUNDARY;
        let Some(first) = self.messages.first() else {
            return;
        };
        let Some(id) = first["id"].as_str() else {
            return;
        };
        let native = first
            .get("provider_content")
            .is_some_and(|v| v["compaction"] == true);
        let (key, cue) = if native {
            (
                format!("{AFTER_BOUNDARY}{id}"),
                NATIVE_MID_TURN_CONTINUATION_PROMPT.to_owned(),
            )
        } else if first["role"] == "user" {
            // `message:` blocks follow the boundary summary inside its message.
            (
                format!("message:{id}"),
                format!(
                    "<system-reminder>\n{NATIVE_MID_TURN_CONTINUATION_PROMPT}\n</system-reminder>"
                ),
            )
        } else {
            return;
        };
        self.record_anchored(key, vec![cue]);
    }

    pub(super) fn reload_session_history(&mut self) -> Result<()> {
        let Some(ExecutorHistory::Session(shard)) = self.executor_history.clone() else {
            anyhow::bail!("Admitted input requires durable session history");
        };
        self.reload_history(&shard)
    }

    pub(in crate::native_engine) fn compaction_history(
        &self,
        cut: impl std::slice::SliceIndex<[Value], Output = [Value]>,
    ) -> Result<CompactionHistory> {
        let latest = self
            .replay_snapshots
            .iter()
            .rev()
            .find(|s| s["status"] == "completed");
        Ok(CompactionHistory {
            rows: self.messages[cut].to_vec(),
            protected_input: None,
            request: latest
                .map(|s| self.snapshot_request(s))
                .transpose()?
                .flatten(),
        })
    }

    // Both fields belong to one successful main request. An empty tool list
    // or an explicitly absent system prompt is a valid captured header.
    fn snapshot_request(&self, snapshot: &Value) -> Result<Option<PreparedRequest>> {
        if snapshot["tools"].is_null() {
            return Ok(None);
        }
        let tools: Vec<_> = serde::Deserialize::deserialize(&snapshot["tools"])
            .context("Invalid tools in main request snapshot")?;
        Ok(Some(PreparedRequest {
            system_prompt: snapshot_system_prompt(snapshot, || self.request_system_prompt(&tools))?,
            tools,
            anthropic_cache_breakpoints: if snapshot["providerId"] == self.provider.provider.id
                && snapshot["model"] == self.provider.model.id
            {
                snapshot
                    .get("anthropicCacheBreakpoints")
                    .and_then(|value| serde::Deserialize::deserialize(value).ok())
            } else {
                None
            },
        }))
    }

    fn prepare_summary_request(
        &self,
        shard: &crate::db::session_store::SessionDb,
        live_request: Option<PreparedRequest>,
    ) -> Result<PreparedRequest> {
        if let Some(request) = live_request {
            return Ok(request);
        }
        if let Some(snapshot) = shard
            .repository()
            .matching_snapshot(|s| s["status"] == "completed")?
        {
            if let Some(request) = self.snapshot_request(&snapshot)? {
                return Ok(request);
            }
        }
        self.prepare_request()
    }

    fn text_summary_input<M: serde::Serialize>(
        &self,
        rows: Vec<Value>,
        encode: WireRowEncoder<M>,
        mut prepared: PreparedRequest,
    ) -> Result<(Vec<Value>, super::super::followup::WireRequest)> {
        // Omit only host additions, never parse or trim the user's own text or attachments.
        let mut additions = self.message_additions(&rows);
        if let Some(first) = rows.iter().position(|row| row["role"] == "user") {
            additions[first] = Default::default();
        }
        let rendered = self.render_with_additions(rows, &additions, encode)?;
        prepared.system_prompt = None;
        let wire = self.build_history_wire(&rendered.wire_rows, prepared, None)?;
        Ok((rendered.normalized, wire))
    }

    /// The native endpoint and its fallback serialize the same frozen rows.
    pub(in crate::native_engine) async fn generate_compaction_snapshot(
        &self,
        shard: &crate::db::session_store::SessionDb,
        mut history: CompactionHistory,
        native_transport: bool,
        system: &str,
        focus: &str,
        has_main_turn: bool,
        mut options: super::super::request_options::RequestOptions,
    ) -> Result<crate::services::compaction::GeneratedSummary> {
        use crate::services::compaction::{checkpoint::Checkpoint, native, STATE_INSTRUCTIONS};
        let system = format!("{system}\n\n{STATE_INSTRUCTIONS}");
        let mut prepared = self.prepare_summary_request(shard, history.request.take())?;
        // Only in-flight host windows are already rendered. Drop their tracked
        // reminder row before consolidation can change its position.
        if let Some(at) = self
            .in_flight_window
            .as_ref()
            .and_then(|live| live.reminder_row)
        {
            if at < history.rows.len() {
                history.rows.remove(at);
            }
        }
        let canonical = history.with_consolidated_rows(
            shard,
            self.parent_message_id.is_some(),
            |rows, _| Ok(rows),
        )?;
        let selected = shard.scoped_stores();
        options.compaction_metrics = Some(super::super::compaction_metrics::MetricsStore(
            shard.clone(),
        ));
        let (mut rows, mut wire, native_result) = if !native_transport {
            let (rows, wire) = match self.provider.provider.api_format {
                ApiFormat::Anthropic => {
                    self.text_summary_input(canonical, Self::render_anthropic_rows, prepared)?
                }
                ApiFormat::OpenAI => {
                    self.text_summary_input(canonical, Self::render_openai_rows, prepared)?
                }
            };
            (rows, wire, None)
        } else {
            let mut rows = canonical;
            if self.in_flight_window.is_none() {
                self.render_history(&mut rows)?;
            }
            multimodal::normalize_rows(&mut rows)?;
            let compact_instructions = format!("{focus}\n\n{STATE_INSTRUCTIONS}");
            // A previous request may have fitted older results only in memory.
            // Do not expand those logs past the budget when rebuilding a cut.
            if let Some(window) = self.provider.model.context_window {
                let capacity = (window as usize)
                    .saturating_sub(TokenCounter::estimate_text(&compact_instructions) as usize);
                if TokenCounter::estimate(&rows) > capacity {
                    self.fit_tool_results(&mut rows, capacity);
                }
            }
            let result = native::generate(
                &rows,
                shard.id(),
                &self.provider,
                &compact_instructions,
                Some(selected.data_dir()),
                options.clone(),
            )
            .await;
            // CompactionWire already captured the actual compact POST. Never
            // add the main request's omitted header to its reported usage.
            if let Ok(generated) = result {
                return Ok(generated);
            }
            prepared.system_prompt = None;
            let wire = self.build_history_wire(&rows, prepared, None)?;
            (rows, wire, Some(result))
        };
        let summary = async {
            wire.allow_text_summary();
            let opaque = self.opaque_responses_window(&rows, &system, shard.id())?;
            let previous_window = opaque
                .as_ref()
                .map(|_| rows.remove(0)["provider_content"].take());
            let mut checkpoint = Checkpoint::open(&selected, shard.id(), &self.provider, &system)?;
            checkpoint.options = options;
            super::super::generation::replay::summarize_replay(
                self.provider.clone(),
                &system,
                rows,
                focus,
                has_main_turn,
                wire,
                opaque,
                previous_window,
                &mut checkpoint,
            )
            .await
        };
        match native_result {
            Some(result) => native::with_summary_fallback(result, summary).await,
            None => summary.await,
        }
    }

    async fn generate_auto_compaction(
        &self,
        gate: &AutoCompactionGate,
        shard: &crate::db::session_store::SessionDb,
        input: CompactionHistory,
        focus: &str,
    ) -> Result<(
        crate::services::compaction::GeneratedSummary,
        Option<super::super::request_recording::CompactionRecord>,
    )> {
        anyhow::ensure!(gate.may_start(), "Automatic compaction is in cooldown");
        let generation = async {
            let mut options = match self.provider.provider.api_format {
                ApiFormat::Anthropic => self.anthropic_client.request_options.clone(),
                ApiFormat::OpenAI => self.openai_client.request_options.clone(),
            }
            .compaction("auto");
            let record = super::super::request_recording::CompactionRecord::start(
                &mut options,
                "auto",
                &serde_json::to_string(&input.rows)?,
            );
            let generated = self
                .generate_compaction_snapshot(
                    shard,
                    input,
                    crate::services::compaction::native::supports(&self.provider),
                    crate::services::compaction::PROMPT,
                    focus,
                    true,
                    options,
                )
                .await?;
            Ok((generated, record))
        };
        tokio::select! {
            biased;
            _ = self.event_tx.closed() => anyhow::bail!("Interrupted during automatic compaction"),
            result = generation => result.inspect_err(|error| gate.record_failure(format!("{error:#}"))),
        }
    }

    async fn publish_compaction_completion(
        &mut self,
        shard: &crate::db::session_store::SessionDb,
        mut report: crate::services::compaction::CompactionResult,
        generated: &crate::services::compaction::GeneratedSummary,
        after: Option<u64>,
        started: std::time::Instant,
    ) {
        if let (Some(after), Some((_, window))) = (after, self.context_usage) {
            self.context_usage = Some((after, window));
        }
        self.compaction_queued = false;
        report.measure(generated, after);
        report.duration_ms = started.elapsed().as_millis() as u64;
        report.save_notice(&shard.repository());
        let _ = self
            .event_tx
            .send(EngineEvent::CompactionCompleted(Box::new(report)))
            .await;
    }

    async fn restore_pressure_boundary<M: serde::Serialize + serde::de::DeserializeOwned>(
        &mut self,
        shard: &crate::db::session_store::SessionDb,
        window: &mut Vec<M>,
        durable_len: usize,
        encode: WireRowEncoder<M>,
        capacity: usize,
        report: crate::services::compaction::CompactionResult,
        generated: &crate::services::compaction::GeneratedSummary,
        started: std::time::Instant,
    ) -> Result<bool> {
        let rebuilt = (|| -> Result<()> {
            let tail = window.split_off(durable_len);
            self.reload_history(shard)?;
            *window = self
                .render_canonical_history(&self.messages, encode)?
                .wire_rows;
            window.extend(tail);
            self.fit_pressure_window(window, capacity).map(drop)
        })();
        let after = rebuilt
            .as_ref()
            .ok()
            .and_then(|_| {
                // A pressure cut can occur before the first POST of a new turn.
                // Its protected input is already in this window. Tool continuations
                // instead retain the entire in-flight exchange.
                let has_new_user = self.protected_input.is_some_and(|at| at + 1 == self.messages.len())
                    && window.last().and_then(|row| serde_json::to_value(row).ok())
                        .is_some_and(|row| row["role"] == "user");
                self.window_input_tokens(&window[..window.len() - usize::from(has_new_user)])
            });
        self.publish_compaction_completion(shard, report, generated, after, started)
            .await;
        rebuilt.map(|()| true)
    }

    fn fit_pressure_window<M: serde::Serialize + serde::de::DeserializeOwned>(
        &self,
        window: &mut Vec<M>,
        capacity: usize,
    ) -> Result<bool> {
        let mut rows = window
            .iter()
            .map(serde_json::to_value)
            .collect::<serde_json::Result<Vec<_>>>()?;
        let changed = TokenCounter::estimate(&rows) > capacity;
        if changed {
            self.fit_tool_results(&mut rows, capacity);
            anyhow::ensure!(TokenCounter::estimate(&rows) <= capacity,
                "Context overflow: the admitted inputs and required context exceed the model window");
            *window = rows
                .into_iter()
                .map(serde_json::from_value)
                .collect::<serde_json::Result<_>>()?;
        }
        Ok(changed)
    }

    // CLI admission already applied the configured threshold. Only enforce the
    // hard budget here, using the same transport basis on both sides of a delta.
    fn cli_output_budget<M: serde::Serialize>(
        &self,
        shard: &crate::db::session_store::SessionDb,
        window: &[M],
        context: u32,
    ) -> Result<u32> {
        let previous = crate::services::context_usage::last_request_for(
            shard,
            shard.id(),
            self.context_boundary_id.as_deref(),
            &self.model_selector,
            Some(&self.provider.provider.id),
        )?;
        // Opaque items can make a full estimate unavailable. Compare both
        // text subtotals instead of discarding the provider's measurement.
        let wire = self.window_usage(window)?.text_subtotal();
        let estimated = previous
            .filter(|last| last.status == "completed")
            .and_then(|last| {
                let reported = last.reported_input_tokens.filter(|&n| n > 0)?;
                let baseline = last.usage?.text_subtotal();
                Some(reported.saturating_add(wire.saturating_sub(baseline)))
            })
            .unwrap_or(wire);
        let remaining = u64::from(context).saturating_sub(estimated);
        anyhow::ensure!(remaining >= u64::from(self.max_tokens.min(4096)),
            "Estimated input ({estimated}) plus output budget ({}) exceeds the configured context window ({context}); compact the conversation or lower max output tokens", self.max_tokens);
        Ok(self.max_tokens.min(remaining as u32))
    }

    // A live window can refresh its durable prefix. A summary already owns
    // a snapshot, possibly cut before a queued input or at a partial boundary.
    // Return true whenever the live conversation must adopt the refreshed window.
    pub(super) async fn replay_window<M: serde::Serialize + serde::de::DeserializeOwned>(
        &mut self,
        gate: &AutoCompactionGate,
        window: &mut Vec<M>,
        durable_len: Option<usize>,
        mid_turn_managed: bool,
        encode: WireRowEncoder<M>,
    ) -> Result<bool> {
        if let Some(cause) = gate.blocking_failure() {
            self.check_uncompressed_request(&cause, window).await?;
            return Ok(false);
        }
        // Respect threshold deferrals here too. A previous generation failure
        // already took the stricter uncompressed-capacity path above.
        let mid_turn_managed = mid_turn_managed || !gate.may_start();
        let model = &self.provider.model;
        if gate.first_iteration() && self.standalone_frontend && self.parent_message_id.is_some() {
            if let (Some(context), Some(ExecutorHistory::Session(shard))) =
                (model.context_window, &self.executor_history)
            {
                self.max_tokens = self.cli_output_budget(shard, window, context)?;
                return Ok(false);
            }
        }
        let limit = model
            .context_window
            .map(|n| (n as f64 * 0.90) as usize)
            .unwrap_or_else(|| TokenCounter::get_safe_limit(&model.id, 0.90));
        let values = |messages: &[M]| {
            messages
                .iter()
                .map(serde_json::to_value)
                .collect::<serde_json::Result<Vec<_>>>()
        };
        let mut rows = values(window)?;
        let native = crate::services::compaction::native::supports(&self.provider);
        let threshold = crate::config::OrchestrationConfig::token_threshold();
        let capacity = model
            .context_window
            .map(|n| n as usize)
            .unwrap_or_else(|| TokenCounter::get_model_context_limit(&model.id))
            .saturating_sub(self.max_tokens as usize);
        let autocompact_off = match &self.executor_history {
            Some(ExecutorHistory::Session(shard)) => shard
                .read(|r| r.setting(crate::db::session_store::settings::PREFERENCES))?
                .is_some_and(|prefs| prefs.autocompact_off && prefs.autocompact_percent.is_none()),
            _ => false,
        };
        let mut estimated = TokenCounter::estimate(&rows);
        // Don't overturn the mid-turn decision using a second, uncalibrated
        // estimate of the same prefix. Pending inputs still need the cut below.
        if mid_turn_managed
            && self.pending_inputs.is_empty()
            && self.last_reported_input_tokens.is_some()
            && self.estimated_input_tokens(estimated as u64) <= capacity as u64
        {
            return Ok(false);
        }
        let mut trimmed = false;
        let host_cut = if let Some(live) = &self.in_flight_window {
            // Protect the newest complete exchange. If only the preceding
            // boundary could be summarized, keep sending it while it fits.
            let end = self.messages
                .iter()
                .rposition(|row| row["role"] == "assistant")
                .unwrap_or(live.boundary_len)
                .max(live.boundary_len);
            let protected = rows.get_mut(end..).context("Invalid in-flight compaction boundary")?;
            trimmed = self.fit_admitted_inputs(protected, capacity)?;
            if trimmed {
                for (wire, row) in window[end..].iter_mut().zip(protected) {
                    *wire = serde_json::from_value(row.clone())?;
                }
                estimated = TokenCounter::estimate(&rows);
            }
            if end == live.boundary_len && estimated <= capacity {
                self.ensure_request_fits(
                    &rows,
                    "Only the previously compacted host boundary precedes the protected exchange",
                )?;
                return Ok(trimmed);
            }
            Some(end)
        } else {
            None
        };
        if autocompact_off || mid_turn_managed {
            if estimated <= capacity {
                return Ok(trimmed);
            }
        } else if estimated <= (limit * 70 / 100).min(capacity)
            && (native || estimated <= threshold)
        {
            return Ok(trimmed);
        }
        let started = std::time::Instant::now();
        let mut snapshot = self.compaction_history(..0)?;
        let mut physical_cut = None;
        let mut microcompact_changed = trimmed;
        let mut persisted_len = window.len();
        let mut explicit_history = None;
        let mut refreshed_prefix = None;
        if let Some(end) = host_cut {
            explicit_history = Some(ExplicitHistory {
                source: self.compaction_history(..end)?,
                rendered_len: end,
            });
        } else if let (Some(durable_len), Some(ExecutorHistory::Session(shard))) =
            (durable_len, self.executor_history.clone())
        {
            let (cut, changed, explicit) =
                self.reload_with_cut(&shard, true, Some(&mut snapshot))?;
            physical_cut = cut;
            microcompact_changed = changed;
            let prefix = self
                .render_canonical_history(&self.messages, encode)?
                .wire_rows;
            persisted_len = prefix.len();
            let refreshed_rows = values(&prefix)?;
            // An explicit request can carry a window that the durable shard does
            // not contain (for example a replayed conversation). Compact that
            // in-flight window instead of rewriting the stored history.
            if let Some(history) = explicit {
                if rows[..durable_len] != refreshed_rows {
                    explicit_history = Some(history);
                }
            }
            if explicit_history.is_none() {
                let additions = rows.split_off(durable_len);
                rows = refreshed_rows;
                rows.extend(additions);
            }
            // Plan against the shard snapshot, but keep the exact incoming wire
            // messages until the local formatter has accepted the cut.
            refreshed_prefix = Some((durable_len, prefix));
        }
        let compressor = ContextCompressor::new(None).with_overrides(&self.projected_results);
        let estimated = TokenCounter::estimate(&rows);
        let level = compressor.determine_compression_level(&ContextWindow {
            model_id: self.provider.model.id.clone(),
            total_tokens: estimated as u64,
            reserved_for_completion: (self.max_tokens as u64) * 2,
            context_window: limit as u64,
        });
        let tiered = !native && estimated > threshold;
        let skip = ((autocompact_off || mid_turn_managed)
            || (level == CompressionLevel::None && !tiered))
            && estimated <= capacity;
        // A generated text summary is a durable boundary, just like a native
        // Responses window. Assign the cut to an actual transcript row before
        // committing so a retained tool call and its results remain together.
        if let (Some(original), Some((durable_len, _)), Some(ExecutorHistory::Session(shard))) = (
            physical_cut
                .as_ref()
                .filter(|_| !skip && !native && explicit_history.is_none()),
            &refreshed_prefix,
            self.executor_history.clone(),
        ) {
            let end = self.protected_input.unwrap_or_else(|| {
                self.messages
                    .iter()
                    .rposition(|m| m["role"] == "user" && m["origin"] != "compaction_git")
                    .unwrap_or(self.messages.len())
            });
            if let Some(mut at) = compressor.retained_input(&self.messages, end, &level) {
                if TokenCounter::estimate(&rows[at..]) > capacity {
                    at = end;
                }
                let cut = shard.read(|r| {
                    r.compaction_window(
                        &self.messages,
                        (at < self.messages.len()).then_some(at),
                        self.parent_message_id.as_deref(),
                        &self.provider.provider.api_format,
                    )
                })?;
                anyhow::ensure!(
                    cut.fingerprint == original.fingerprint,
                    "Session changed during compaction"
                );
                if cut.prefix_len > 0 {
                    snapshot.rows.truncate(cut.prefix_len);
                    let label = match level {
                        CompressionLevel::Critical => "[CRITICAL: Context Compressed]",
                        CompressionLevel::Heavy => "[Compressed Context]",
                        _ => "[Conversation Summary]",
                    };
                    let summary = snapshot.with_consolidated_rows(
                        &shard,
                        self.parent_message_id.is_some(),
                        |rows, session| {
                            crate::services::compaction::window_summary::summarize(
                                &rows, session, label,
                            )
                        },
                    )?;
                    let Some((text, state)) = summary else {
                        self.check_uncompressed_request(gate.defer_local_summary(), window)
                            .await?;
                        return Ok(false);
                    };
                    let boundary = shard.commit_local_window(&cut, &text, &state)?;
                    let generated = text.into();
                    let report = crate::services::compaction::CompactionResult::for_boundary(
                        boundary,
                        cut.summarized_messages,
                        &generated,
                    );
                    gate.committed();
                    return self
                        .restore_pressure_boundary(
                            &shard,
                            window,
                            *durable_len,
                            encode,
                            capacity,
                            report,
                            &generated,
                            started,
                        )
                        .await;
                }
            }
        }

        if let Some((durable_len, mut prefix)) = refreshed_prefix {
            prefix.extend(window.drain(durable_len..));
            *window = prefix;
        }
        if skip {
            return Ok(microcompact_changed);
        }
        if native || explicit_history.is_some() {
            if durable_len.is_none() {
                return Ok(false);
            }
            let Some(ExecutorHistory::Session(shard)) = self.executor_history.clone() else {
                anyhow::bail!("Native Responses compression requires durable session history");
            };
            if let Some(explicit) = explicit_history {
                let result = self
                    .generate_auto_compaction(
                        gate,
                        &shard,
                        explicit.source,
                        MID_TURN_CONTINUATION_FOCUS,
                    )
                    .await;
                let (mut generated, mut record) = match result {
                    Ok(pair) => pair,
                    Err(error) => {
                        let cause = format!("{error:#}");
                        self.check_uncompressed_request(&cause, &rows).await?;
                        *window = rows
                            .into_iter()
                            .map(serde_json::from_value)
                            .collect::<serde_json::Result<_>>()?;
                        return Ok(true);
                    }
                };
                if let Some(record) = &mut record {
                    record.finish(&generated, "in-flight-native-window");
                }
                if let Some(native) = &mut generated.native {
                    prepare_native_window(
                        native,
                        self.search_config_path
                            .as_deref()
                            .and_then(crate::data_layout::data_root_of),
                        shard.id(),
                    );
                }
                // This host-only boundary is frozen in the live window, not the shard.
                if let Some(startup) = self.session_reminders.git.take() {
                    self.context_reminders.retain(|block| block != &startup);
                }
                let mut live = vec![json!({
                    "role":"user", "content":generated.text, "provider_content":generated.native,
                })];
                if let Some(git) = crate::services::git_snapshot::capture_boundary(
                    std::path::Path::new(&self.workspace_cwd),
                ) {
                    live.push(crate::services::compaction::git_row(git));
                }
                let mut reminder_row = None;
                let mut boundary_len = live.len();
                replace_live_reminders(
                    &mut live,
                    &mut boundary_len,
                    &mut reminder_row,
                    &self.context_reminders,
                )?;
                live.extend(rows.into_iter().skip(explicit.rendered_len));
                *window = live
                    .iter()
                    .cloned()
                    .map(serde_json::from_value)
                    .collect::<serde_json::Result<_>>()?;
                let state = self.in_flight_window.get_or_insert_with(|| InFlightWindow {
                    shard_users: self
                        .messages
                        .iter()
                        .filter(|row| row["role"] == "user")
                        .filter_map(|row| row["id"].as_str().map(str::to_owned))
                        .collect(),
                    boundary_len,
                    reminder_row,
                });
                state.boundary_len = boundary_len;
                state.reminder_row = reminder_row;
                self.messages = live;
                gate.committed();
                return Ok(true);
            }
            let cut = physical_cut.context("Missing native compaction snapshot")?;
            if cut.prefix_len > 0 {
                // The Responses renderer can insert one standalone index after
                // an opaque boundary when no later receipt supersedes it.
                let extra_index = persisted_len.saturating_sub(self.messages.len());
                let end = cut.prefix_len + extra_index;
                anyhow::ensure!(end <= persisted_len, "Invalid native compaction cut");
                self.fit_admitted_inputs(&mut rows[end..], capacity)?;
                let result = self
                    .generate_auto_compaction(gate, &shard, snapshot, "")
                    .await;
                let (generated, mut record) = match result {
                    Ok(pair) => pair,
                    Err(error) => {
                        let cause = format!("{error:#}");
                        self.check_uncompressed_request(&cause, window).await?;
                        return Ok(microcompact_changed);
                    }
                };
                let boundary = shard.commit_compaction_window(&cut, &generated)?;
                gate.committed();
                generated.log_boundary(&boundary);
                if let Some(record) = &mut record {
                    record.finish(&generated, &boundary);
                }
                let report = crate::services::compaction::CompactionResult::for_boundary(
                    boundary,
                    cut.summarized_messages,
                    &generated,
                );
                return self
                    .restore_pressure_boundary(
                        &shard,
                        window,
                        persisted_len,
                        encode,
                        capacity,
                        report,
                        &generated,
                        started,
                    )
                    .await;
            }
            return Ok(self.fit_pressure_window(window, capacity)? || microcompact_changed);
        }

        // Compress only the history preceding the current typed exchange. Its
        // multimodal blocks, receipts and any following steers travel together.
        let protected = self.protected_input;
        let cut = protected.unwrap_or(rows.len()).min(rows.len());
        let prefix_index = match &self.executor_history {
            Some(ExecutorHistory::Session(shard)) => {
                let project = crate::services::memory_files::prompt::project_index(shard)?;
                shard.read(|r| {
                    crate::services::memory_files::prompt::visible_indexes(
                        r,
                        self.context_boundary_id.as_deref(),
                        &self.messages,
                        project.as_deref(),
                    )
                })?
            }
            _ => self.session_reminders.resident_indexes.clone(),
        };
        // Repack the classified host prefix, not the first user's own text.
        // Remove it at its original rendering site before summarizing; a user's
        // later quotation of the same material is not a host attachment.
        if let Some(first) = rows.iter_mut().find(|m| m["role"] == "user") {
            if !self.context_reminders.is_empty() && first["provider_content"].is_null() {
                match &mut first["content"] {
                    Value::String(text) => {
                        let prefix = self.context_reminders.join("\n\n") + "\n\n";
                        if text.starts_with(&prefix) {
                            text.drain(..prefix.len());
                        }
                    }
                    Value::Array(parts)
                        if parts.len() >= self.context_reminders.len()
                            && parts.iter().zip(&self.context_reminders).all(|(p, block)| {
                                p["type"] == "text" && p["text"].as_str() == Some(block)
                            }) =>
                    {
                        parts.drain(..self.context_reminders.len());
                    }
                    _ => {}
                }
            }
        }
        let mut parts = self.session_reminders.clone();
        parts.resident_indexes = prefix_index;
        let mut suffix = rows.split_off(cut);
        self.remove_compaction_indexes(&mut rows);
        self.remove_compaction_indexes(&mut suffix);
        if protected.is_some() && TokenCounter::estimate(&suffix) > capacity {
            self.fit_tool_results(&mut suffix, capacity);
            if durable_len.is_none() && TokenCounter::estimate(&suffix) > capacity {
                // The summary planner can split an input too large for a normal turn.
                return Ok(microcompact_changed);
            }
            anyhow::ensure!(
                TokenCounter::estimate(&suffix) <= capacity,
                "Context overflow: the current turn's admitted inputs exceed the model window"
            );
        }
        let mut compressed = if rows.is_empty() {
            rows
        } else if tiered && level == CompressionLevel::None {
            let result = crate::memory::TieredCompressor::new().compress(&rows);
            if rows == result && estimated <= capacity {
                return Ok(microcompact_changed);
            }
            result
        } else {
            let (result, metadata) = compressor
                .compress(rows.clone(), None, level, Some(&self.provider))
                .await;
            if metadata.was_compressed {
                result
            } else if estimated <= capacity {
                // An unchanged window keeps the normal request's cached prefix.
                return Ok(microcompact_changed);
            } else {
                rows
            }
        };
        if let Some(at) = compressed.iter().position(|row| row["_is_summary"] == true) {
            parts.git = None;
            if let Some(git) = crate::services::git_snapshot::capture_boundary(
                std::path::Path::new(&self.workspace_cwd),
            ) {
                compressed.insert(at + 1, crate::services::compaction::git_row(git));
            }
        }
        let prefix = crate::prompt::first_message_reminders(parts);
        let prefix_index =
            (!prefix.is_empty()).then(|| json!({"role":"user","content":prefix.join("\n\n")}));
        let index_at = prefix_index.map(|index| {
            let at = compressed
                .iter()
                .take_while(|row| row["role"] == "system")
                .count();
            compressed.insert(at, index);
            at
        });
        let suffix_start = compressed.len();
        compressed.extend(suffix);
        if protected.is_some() && TokenCounter::estimate(&compressed) > capacity {
            // Discard older exchanges before sacrificing current-turn tool results.
            compressed = compressed
                .into_iter()
                .enumerate()
                .filter_map(|(i, row)| {
                    (i >= suffix_start
                        || Some(i) == index_at
                        || row["role"] == "system"
                        || row["_is_summary"] == true
                        || row["origin"] == "compaction_git")
                        .then_some(row)
                })
                .collect();
            if TokenCounter::estimate(&compressed) > capacity {
                self.fit_tool_results(&mut compressed, capacity);
                if durable_len.is_none() && TokenCounter::estimate(&compressed) > capacity {
                    return Ok(microcompact_changed);
                }
                anyhow::ensure!(TokenCounter::estimate(&compressed) <= capacity,
                    "Context overflow: the admitted inputs and required context exceed the model window");
            }
        }
        *window = compressed
            .into_iter()
            .map(serde_json::from_value)
            .collect::<serde_json::Result<_>>()?;
        Ok(microcompact_changed)
    }
}

fn snapshot_system_prompt(
    snapshot: &Value,
    rebuild: impl FnOnce() -> Option<String>,
) -> Result<Option<String>> {
    match snapshot.get("systemPrompt") {
        Some(value) => serde::Deserialize::deserialize(value)
            .context("Invalid system prompt in main request snapshot"),
        None => Ok(rebuild()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_live_memory_keeps_the_summary_and_identical_user_quote() -> Result<()> {
        let old = "<system-reminder>\n<project_memory>\nold\n</project_memory>\n</system-reminder>";
        let summary = json!({"role":"user","content":"summary"});
        let quote = json!({"role":"user","content":old});
        let mut rows = vec![summary.clone(), quote.clone()];
        let (mut len, mut at) = (1, None);
        replace_live_reminders(&mut rows, &mut len, &mut at, &[old.into()])?;
        assert_eq!((len, at), (2, Some(0)));
        replace_live_reminders(&mut rows, &mut len, &mut at, &[])?;
        assert_eq!((len, at), (1, None));
        assert_eq!(rows, vec![summary, quote]);
        Ok(())
    }

    #[test]
    fn summary_header_restores_the_main_prompt_including_an_explicitly_absent_prompt() {
        for prompt in [json!("Saved headless instructions\n"), Value::Null] {
            let snapshot = json!({"tools": [], "systemPrompt": prompt});
            let restored =
                snapshot_system_prompt(&snapshot, || panic!("saved prompt must win")).unwrap();
            assert_eq!(restored.as_deref(), prompt.as_str());
        }
    }

    #[test]
    fn missing_system_prompt_rebuilds_only_the_missing_header() {
        for snapshot in [
            json!({"tools":[]}),
            json!({"tools":[],"systemPromptRef":"missing-blob"}),
        ] {
            let restored = snapshot_system_prompt(&snapshot, || Some("rebuilt".into())).unwrap();
            assert_eq!(restored.as_deref(), Some("rebuilt"));
        }
    }
}
