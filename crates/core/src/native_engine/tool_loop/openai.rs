//! The model loop over the OpenAI Chat Completions and Responses protocols.
use super::*;

impl ToolLoopExecutor {
    pub(super) async fn execute_openai_loop(
        &mut self,
        gate: &AutoCompactionGate,
    ) -> Result<(String, Option<String>)> {
        let messages = self.build_openai_messages()?;
        self.continue_openai(
            gate,
            Continuation {
                messages,
                iteration: 0,
                text: String::new(),
                after_tools: false,
            },
        )
        .await
    }

    pub(super) async fn continue_openai(
        &mut self,
        gate: &AutoCompactionGate,
        cursor: Continuation<OpenAIMessage>,
    ) -> Result<(String, Option<String>)> {
        let mut conversation_messages = cursor.messages;
        if cursor.iteration == 0 {
            self.apply_reasoning_prompt();
        }

        let mut full_text = cursor.text;
        let mut stop_reason = None;

        let mut output_recoveries = 0;

        // Read once per turn. The opt-in replay covers the Chat Completions
        // transport only, and both the built-in and direct routes resolve
        // through it; other protocols keep their existing behaviour.
        let post_content_recovery =
            crate::config::OrchestrationConfig::post_content_timeout_recovery()
                && super::super::provider_runtime::chat_completions_eligible(&self.provider);
        // The budget getter caches built-in defaults after a parse error, so a
        // fallible load runs first while the feature is enabled.
        let recovery_limit = if post_content_recovery {
            crate::config::OrchestrationConfig::init_global()?;
            Some(crate::performance::AttemptBudget::configured().max())
        } else {
            None
        };
        let mut recovery_used = false;

        let mut after_tool_results = cursor.after_tools;
        for iteration in cursor.iteration.. {
            gate.begin_iteration(iteration);
            self.refresh_provider()?;
            if self.provider.provider.api_format != ApiFormat::OpenAI {
                let messages = provider_transcript::anthropic(conversation_messages)?;
                if self.in_flight_window.is_some() {
                    self.messages = messages
                        .iter()
                        .map(serde_json::to_value)
                        .collect::<serde_json::Result<_>>()?;
                }
                return Box::pin(self.continue_anthropic(
                    gate,
                    Continuation {
                        messages,
                        iteration,
                        text: full_text,
                        after_tools: after_tool_results,
                    },
                ))
                .await;
            }
            let base_url = self.provider.provider.base_url.clone();
            let model_id = self.provider.model.id.clone();
            let api_key_len = self.provider.provider.api_key.len();
            self.ensure_permission_continuation()?;
            self.resume_pending_owned_children().await;
            let cwd_notice = self.recover_removed_workspace(iteration);
            self.retain_in_flight_additions(&conversation_messages)?;
            if iteration == 0 {
                let anchor = self.turn_start_anchor();
                self.anchor_reminders(anchor, conversation_messages.len());
            }
            let queued = self
                .deliver_queued_inputs(std::mem::take(&mut after_tool_results))
                .await?;
            let peers = self.drain_peer_messages()?;
            if queued.iter().any(|input| input.message_id.is_some()) || !peers.is_empty() {
                self.publish_input_segment_rollover(&mut full_text).await?;
            }
            let memory_changed = self.refresh_memory(&mut conversation_messages)?;
            if memory_changed || (iteration > 0 && self.boundary_changed()?) {
                self.reload_session_history()?;
                conversation_messages = self.build_openai_messages()?;
                // The rebuilt window ends at the saved history's last row.
                let anchor = (iteration == 0).then(|| self.turn_start_anchor()).flatten();
                self.anchor_reminders(anchor, conversation_messages.len());
            } else if !queued.is_empty() || !peers.is_empty() {
                // Append queued/background notifications and peer messages in place
                // so native Responses items and prompt cache prefixes stay intact.
                for input in &queued {
                    let content = multimodal::openai_content(&input.content)?;
                    conversation_messages.push(OpenAIMessage {
                        role: "user".into(),
                        content,
                        tool_calls: None,
                        tool_call_id: None,
                        reasoning_content: None,
                        provider_content: None,
                    });
                }
                for peer in &peers {
                    conversation_messages.push(OpenAIMessage {
                        role: "user".into(),
                        content: OpenAIContent::Text(peer.clone()),
                        tool_calls: None,
                        tool_call_id: None,
                        reasoning_content: None,
                        provider_content: None,
                    });
                }
            }
            let durable_len = conversation_messages.len();
            if let Some(notice) = cwd_notice {
                self.push_openai_reminder(&mut conversation_messages, notice);
            }
            for context in self.drain_async_hook_messages() {
                // Async hook output is delivered once: it stays out of the
                // recorded reminders, so a resumed history does not repeat it.
                conversation_messages.push(OpenAIMessage {
                    role: "user".into(),
                    content: OpenAIContent::Text(format!(
                        "<system-reminder>\nAsync hook context:\n{context}\n</system-reminder>"
                    )),
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                    provider_content: None,
                });
            }
            for alert in self.drain_resource_alerts().await {
                self.push_openai_reminder(&mut conversation_messages, alert.notification());
            }
            for content in self.drain_approval_notes().into_iter().map(Value::String) {
                let content = multimodal::openai_content(&content)?;
                conversation_messages.push(OpenAIMessage {
                    role: "user".into(),
                    content,
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                    provider_content: None,
                });
            }
            for reminder in std::mem::take(&mut self.pending_tool_load_reminders) {
                self.push_openai_reminder(&mut conversation_messages, reminder);
            }
            if let Some(reminder) = self.sync_mcp_tools_if_changed().await? {
                self.push_openai_reminder(&mut conversation_messages, reminder);
            }
            if iteration == 0 {
                let last_called_todo =
                    openai_last_assistant_called_todo_write(&conversation_messages);
                if let Some(reminder) = self
                    .build_turn_start_todo_reminder(last_called_todo)
                    .await
                {
                    self.push_openai_reminder(&mut conversation_messages, reminder);
                }
            }

            self.auto_history = conversation_messages
                .iter()
                .filter_map(|message| serde_json::to_value(message).ok())
                .collect();
            if self.response_schema.is_some() {
                full_text.clear();
            }
            tracing::info!(
                module = "OpenAILoop",
                "Iteration {}/{:?} starting, base_url={}, model={}",
                iteration + 1,
                self.max_tool_iterations,
                base_url,
                model_id
            );
            tracing::info!(module = "OpenAILoop", "API key length={}", api_key_len);

            let mut request_messages = conversation_messages.clone();
            let mut active_durable_len = durable_len;
            let mut mid_turn_managed = false;
            if iteration > 0 {
                match Box::pin(self.maybe_mid_turn_auto_compact(
                    gate,
                    &full_text,
                    &mut request_messages,
                    active_durable_len,
                    Self::render_openai_rows,
                ))
                .await?
                {
                    history_replay::MidTurnCompact::Cancelled => {
                        return Ok((full_text, Some("interrupted".to_string())));
                    }
                    history_replay::MidTurnCompact::Compacted => {
                        conversation_messages = request_messages.clone();
                        active_durable_len = request_messages.len();
                        full_text.clear();
                        mid_turn_managed = true;
                    }
                    history_replay::MidTurnCompact::Synced => {
                        conversation_messages = request_messages.clone();
                        active_durable_len = request_messages.len();
                        mid_turn_managed = true;
                    }
                    history_replay::MidTurnCompact::Managed => {
                        mid_turn_managed = true;
                    }
                    history_replay::MidTurnCompact::Unmanaged => {}
                }
            }
            if Box::pin(self.replay_window(
                gate,
                &mut request_messages,
                Some(active_durable_len),
                mid_turn_managed,
                Self::render_openai_rows,
            ))
            .await?
            {
                conversation_messages = request_messages.clone();
            }

            // Only this request copy changes; saved messages keep their images.
            crate::native_engine::image_context::prepare_openai(
                &mut request_messages,
                &self.provider.model,
            );
            let ocr_events = self.event_tx.clone();
            crate::ocr::policy::apply_openai_messages_with_progress(
                &mut request_messages,
                &self.provider.model,
                Some(&mut |progress| {
                    let _ = ocr_events.try_send(EngineEvent::OcrProgress(progress));
                }),
            )
            .await;

            let round_text_start = full_text.len();
            // One snapshot per request: the definitions, the request snapshot
            // and the tool directory all come from the same settings and
            // catalog read, so a hot change cannot make them disagree.
            let prepared = self.prepare_request()?;
            let PreparedRequest {
                tools,
                system_prompt,
                ..
            } = prepared;
            self.exposed_tools = Some(tools.iter().map(|tool| tool.name.clone()).collect());
            // One attempt of this model step. A stalled attempt that is replaced
            // must leave nothing behind, so the parser state belongs to the
            // attempt and is only committed here once it succeeds.
            let mut has_tool_calls;
            let mut assistant_content: Option<OpenAIContent>;
            let mut assistant_reasoning: Option<String>;
            let mut assistant_provider_content: Option<Value>;
            let mut assistant_tool_calls: Vec<crate::native_engine::openai_client::OpenAIToolCall> =
                Vec::new();
            let mut openai_tool_args: HashMap<usize, (String, String, String)> = HashMap::new();
            // Ordered text/thinking of this attempt, held while staging is on.
            let mut staged: Vec<(bool, String)> = Vec::new();
            // Set when this attempt is the single authorized replacement.
            let mut replaces_request_id: Option<String> = None;
            let step_request_id: Option<String>;
            'attempt: loop {
                // A pending replacement never opens for a consumer that has
                // already gone away.
                if replaces_request_id.is_some() && self.event_tx.is_closed() {
                    staged.clear();
                    openai_tool_args.clear();
                    return Ok((full_text, Some("interrupted".to_string())));
                }
                has_tool_calls = false;
                assistant_content = None;
                assistant_reasoning = None;
                assistant_provider_content = None;
                assistant_tool_calls.clear();
                openai_tool_args.clear();
                staged.clear();
                // The pre-C loop kept one stop reason for the whole turn; only
                // the staging path needs a fresh one per attempt.
                if post_content_recovery {
                    stop_reason = None;
                }
                self.streaming_tool_args.clear();
                let mut snapshot = json!({
                    "id": uuid::Uuid::new_v4().to_string(),
                    "number": iteration + 1,
                    "startedAt": chrono::Utc::now().timestamp_millis(),
                    "model": self.provider.model.id,
                    "providerId": self.provider.provider.id,
                    "providerName": self.provider.provider.name,
                    "apiFormat": self.provider.provider.api_format,
                    "maxOutputTokens": self.max_tokens,
                    "contextWindow": self.provider.model.context_window.map(|n| n as usize).unwrap_or_else(|| TokenCounter::get_model_context_limit(&self.provider.model.id)),
                    "reservedForCompletion": (self.max_tokens as u64) * 2,
                    "effort": self.provider.model.effort,
                    "systemPrompt": system_prompt.as_deref(),
                    "systemMessages": request_messages.iter().filter(|m| m.role == "system").collect::<Vec<_>>(),
                    "tools": tools,
                    "contextBoundary": self.context_boundary(),
                    "source": "native_engine",
                });
                // Only a replacement names the attempt it replaces, so an
                // initial request keeps the pre-C snapshot shape exactly.
                if let Some(replaced) = &replaces_request_id {
                    snapshot["replacesRequestId"] = json!(replaced);
                }
                let mut request_trace = RequestTrace::new(snapshot);
                let _ = self
                    .event_tx
                    .send(EngineEvent::RequestSnapshot(request_trace.started()))
                    .await;
                // Real HTTP attempts observed by the send layer, so a clean
                // end-of-stream still reports a count instead of "unknown".
                let http_attempts: crate::performance::AttemptCounter;
                let mut context_capture = request_trace.capture_context(self.event_tx.clone());
                context_capture.native_window = request_messages
                    .iter()
                    .filter_map(|m| m.provider_content.as_ref())
                    .find(|v| v["compaction"] == true && v["usage"]["output_tokens"].is_u64())
                    .cloned()
                    .map(Arc::new);
                context_capture.suggestion = self.suggestion.clone();

                // The replacement is one authorized POST through a client without
                // redirects or internal retries; the first leg keeps the ordinary
                // budgeted entry point.
                let stream = match replaces_request_id.is_some() {
                    false => {
                        self.openai_client
                            .send_message_stream_counted(
                                &self.provider,
                                request_messages.clone(),
                                system_prompt.as_deref(),
                                tools.clone(),
                                self.max_tokens,
                                Some(&context_capture),
                            )
                            .await
                    }
                    // An already closed receiver must not poll the opener at all.
                    true => {
                        tokio::select! {
                            biased;
                            _ = self.event_tx.closed() => {
                                staged.clear();
                                openai_tool_args.clear();
                                return Ok((full_text, Some("interrupted".to_string())));
                            }
                            opened = self.openai_client.send_message_stream_counted_budget(
                                &self.provider,
                                request_messages.clone(),
                                system_prompt.as_deref(),
                                tools.clone(),
                                self.max_tokens,
                                Some(&context_capture),
                                crate::performance::AttemptBudget::single_attempt(),
                            ) => opened,
                        }
                    }
                };

                let mut stream = match stream {
                    Ok((s, attempts)) => {
                        tracing::info!(module = "OpenAILoop", "Stream created successfully");
                        http_attempts = attempts;
                        s
                    }
                    Err(e) => {
                        // Keep the typed cause for classification; only sanitized
                        // text reaches events, snapshots and session records.
                        let diagnostic = crate::performance::request_diagnostic(&e);
                        tracing::error!(
                            module = "OpenAILoop",
                            "Stream creation FAILED: {}",
                            diagnostic
                        );
                        let mut snapshot = request_trace.finish("error", Some(&diagnostic));
                        if let Some(failure) = crate::performance::find_failure(&e) {
                            snapshot["failure"] = failure.as_json();
                        }
                        let _ = self
                            .event_tx
                            .send(EngineEvent::RequestSnapshot(snapshot))
                            .await;
                        let _ = self.event_tx.send(EngineEvent::Error(diagnostic)).await;
                        return Err(e.context("API request failed"));
                    }
                };

                // One start per logical response, announced once the provider has
                // accepted the request. Compatible providers repeat
                // "role":"assistant" in every chunk; those are deltas of the same
                // response. A request that fails before any response is not a
                // round, and send-layer retries do not create a second start. A
                // recovered step keeps the start its abandoned attempt announced.
                if replaces_request_id.is_none() {
                    let _ = self
                        .event_tx
                        .send(EngineEvent::MessageStart {
                            model: self.provider.model.id.clone(),
                        })
                        .await;
                }
                let mut sse_buffer = String::new();
                let replacing = replaces_request_id.is_some();

                loop {
                    // The replacement is abandoned the moment its consumer goes
                    // away; the ordinary read path keeps its existing shape.
                    let chunk_result = if replacing {
                        tokio::select! {
                            biased;
                            _ = self.event_tx.closed() => {
                                staged.clear();
                                openai_tool_args.clear();
                                return Ok((full_text, Some("interrupted".to_string())));
                            }
                            chunk = stream.next() => match chunk {
                                Some(chunk) => chunk,
                                None if !sse_buffer.is_empty() => Ok("\n\n".to_string()),
                                None => break,
                            },
                        }
                    } else {
                        match stream.next().await {
                            Some(chunk) => chunk,
                            None if !sse_buffer.is_empty() => Ok("\n\n".to_string()),
                            None => break,
                        }
                    };
                    if self.event_tx.is_closed() {
                        drop(stream);
                        break;
                    }
                    let chunk = match chunk_result {
                        Ok(c) => c,
                        Err(e) => {
                            // No replay after exposed content by default; keep partial
                            // output and report the stage, attempts and sanitized cause.
                            let failure = crate::performance::RequestFailure::stream(
                                &e,
                                http_attempts.attempts(),
                                http_attempts.status(),
                                request_trace.first_content_observed(),
                            );
                            let diagnostic = failure.diagnostic();
                            // A replay needs a real mid-body interruption: transient,
                            // no terminal signal, an unspent application budget and a
                            // live consumer.
                            // - A body timeout is safe when staged post-content recovery
                            //   is enabled OR when no answer text has been emitted yet
                            //   (only thinking / uncommitted tool calls).
                            // - A recoverable body disconnect (e.g. proxy switch / TCP
                            //   reset) is also safe while no answer text has been
                            //   emitted yet.
                            let effective_recovery_limit = recovery_limit
                                .unwrap_or_else(|| crate::performance::AttemptBudget::configured().max());
                            let safe_uncommitted_stall = assistant_content.is_none()
                                && (request_trace.openai_recovery_content_observed()
                                    || request_trace.first_content_observed());
                            let recoverable = !recovery_used
                                && !self.event_tx.is_closed()
                                && failure.class() == crate::performance::ErrorClass::Transient
                                && ((failure.is_stream_body_timeout()
                                    && ((post_content_recovery
                                        && request_trace.openai_recovery_content_observed())
                                        || safe_uncommitted_stall))
                                    || (failure.is_stream_body_disconnect()
                                        && safe_uncommitted_stall))
                                && failure.terminal_marker_observed() != Some(true)
                                && !request_trace.post_content_recovery_blocked()
                                && http_attempts.attempts().unwrap_or(1) < effective_recovery_limit;
                            tracing::error!(
                                module = "OpenAILoop",
                                "Stream chunk error: {}",
                                diagnostic
                            );
                            if recoverable {
                                let request_id = request_trace.started()["id"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .to_owned();
                                let attempts = http_attempts.attempts().unwrap_or(1);
                                // The abandoned attempt keeps its own diagnostic
                                // blocks but owns no terminal result.
                                let mut abandoned =
                                    request_trace.finish("error", Some(&diagnostic));
                                abandoned["failure"] = failure.as_json();
                                abandoned["abandonedForRecovery"] = json!(true);
                                let _ = self
                                    .event_tx
                                    .send(EngineEvent::RequestSnapshot(abandoned))
                                    .await;
                                drop(stream);
                                let delay = crate::performance::retry_events::delay(attempts, None);
                                crate::performance::retry_events::emit_post_content_retry(
                                    self.event_tx.clone(),
                                    &request_id,
                                    attempts,
                                    failure.as_json(),
                                    delay,
                                )
                                .await;
                                // The same cancellable backoff, with closure
                                // prioritised: a consumer that goes away here
                                // issues no replacement POST.
                                tokio::select! {
                                    biased;
                                    _ = self.event_tx.closed() => {
                                        staged.clear();
                                        openai_tool_args.clear();
                                        return Ok((full_text, Some("interrupted".to_string())));
                                    }
                                    _ = tokio::time::sleep(delay) => {}
                                }
                                // `closed()` can become ready together with the
                                // timer, so the outcome is rechecked before the
                                // replacement is opened.
                                if self.event_tx.is_closed() {
                                    staged.clear();
                                    openai_tool_args.clear();
                                    return Ok((full_text, Some("interrupted".to_string())));
                                }
                                recovery_used = true;
                                replaces_request_id = Some(request_id);
                                continue 'attempt;
                            }
                            // Final failure: commit only this attempt's staged output.
                            if !self.event_tx.is_closed() {
                                full_text
                                    .push_str(&flush_staged(&self.event_tx, &mut staged).await);
                            } else {
                                staged.clear();
                            }
                            let mut snapshot = request_trace.finish("error", Some(&diagnostic));
                            snapshot["failure"] = failure.as_json();
                            let _ = self
                                .event_tx
                                .send(EngineEvent::RequestSnapshot(snapshot))
                                .await;
                            let _ = self.event_tx.send(EngineEvent::Error(diagnostic)).await;
                            let _ = self
                                .event_tx
                                .send(EngineEvent::MessageStop {
                                    full_text: full_text.clone(),
                                    stop_reason: Some("stream_error".to_string()),
                                })
                                .await;
                            drop(stream);
                            return Ok((full_text, Some("stream_error".to_string())));
                        }
                    };

                    sse_buffer.push_str(&chunk);
                    let consumed = consume_sse_payloads(&sse_buffer);
                    sse_buffer = consumed.remainder;

                    for payload in &consumed.payloads {
                        if payload == "[DONE]" {
                            request_trace.mark_completed();
                            continue;
                        }

                        let event: Value = match serde_json::from_str(payload) {
                            Ok(v) => v,
                            Err(_) => continue,
                        };

                        request_trace.observe_openai(&event);
                        if let Some(content) = event.get("provider_content") {
                            // Opaque provider state belongs to the account and model that issued
                            // it; record both so a later turn can decide whether to replay it.
                            let mut native = content.clone();
                            if let Some(object) = native.as_object_mut() {
                                object.insert("provider".into(), json!(self.provider.provider.id));
                                object.insert("model".into(), json!(self.provider.model.id));
                            }
                            request_trace.set_responses_output(&native);
                            assistant_provider_content = Some(native);
                        }
                        // Usage-only final chunks have no choices and must still be recorded.
                        if let Some(usage) = event.get("usage").filter(|usage| usage.is_object()) {
                            let _ = self
                                .event_tx
                                .send(EngineEvent::RequestSnapshot(request_trace.started()))
                                .await;
                            let _ = self
                                .event_tx
                                .send(EngineEvent::Usage(request_trace.usage_event(usage)))
                                .await;
                        }
                        let choices = match event.get("choices").and_then(|c| c.as_array()) {
                            Some(c) => c,
                            None => continue,
                        };

                        for choice in choices {
                            let delta = match choice.get("delta") {
                                Some(d) => d,
                                None => continue,
                            };

                            // Emit reasoning before content when a provider packs the final
                            // thinking token and first answer token into the same SSE delta.
                            if let Some(reasoning) = delta
                                .get("reasoning_content")
                                .and_then(|r| r.as_str())
                                .or_else(|| delta.get("reasoning").and_then(|r| r.as_str()))
                            {
                                if !reasoning.is_empty() {
                                    match &mut assistant_reasoning {
                                        None => assistant_reasoning = Some(reasoning.to_string()),
                                        Some(r) => r.push_str(reasoning),
                                    }
                                    emit_or_stage(
                                        &self.event_tx,
                                        &mut staged,
                                        true,
                                        reasoning,
                                        post_content_recovery,
                                    )
                                    .await;
                                }
                            }

                            if let Some(content) = delta.get("content").and_then(|c| c.as_str()) {
                                if !content.is_empty() {
                                    // Staged output is committed only when the step
                                    // succeeds, so an abandoned attempt leaves no text.
                                    if !post_content_recovery {
                                        full_text.push_str(content);
                                    }
                                    emit_or_stage(
                                        &self.event_tx,
                                        &mut staged,
                                        false,
                                        content,
                                        post_content_recovery,
                                    )
                                    .await;
                                    match &assistant_content {
                                        None => {
                                            assistant_content =
                                                Some(OpenAIContent::Text(content.to_string()));
                                        }
                                        Some(OpenAIContent::Text(existing)) => {
                                            assistant_content = Some(OpenAIContent::Text(format!(
                                                "{}{}",
                                                existing, content
                                            )));
                                        }
                                        Some(OpenAIContent::Multi(_)) => {}
                                    }
                                }
                            }

                            if let Some(tool_calls_arr) =
                                delta.get("tool_calls").and_then(|tc| tc.as_array())
                            {
                                has_tool_calls = true;
                                for tc_delta in tool_calls_arr {
                                    let index =
                                        tc_delta.get("index").and_then(|i| i.as_u64()).unwrap_or(0)
                                            as usize;

                                    let entry =
                                        openai_tool_args.entry(index).or_insert_with(|| {
                                            (String::new(), String::new(), String::new())
                                        });

                                    if let Some(id) = tc_delta.get("id").and_then(|i| i.as_str()) {
                                        entry.0 = id.to_string();
                                    }
                                    if let Some(func) = tc_delta.get("function") {
                                        if let Some(name) =
                                            func.get("name").and_then(|n| n.as_str())
                                        {
                                            merge_tool_call_name(&mut entry.1, name);
                                        }
                                        if let Some(args) =
                                            func.get("arguments").and_then(|a| a.as_str())
                                        {
                                            entry.2.push_str(args);
                                        }
                                    }
                                }
                            }

                            if let Some(finish) =
                                choice.get("finish_reason").and_then(|f| f.as_str())
                            {
                                if finish != "tool_calls" {
                                    stop_reason = Some(finish.to_string());
                                    let _ = self
                                        .event_tx
                                        .send(EngineEvent::MessageDelta {
                                            stop_reason: Some(finish.to_string()),
                                        })
                                        .await;
                                }
                            }
                        }
                    }
                }

                let interrupted = self.event_tx.is_closed();
                // Commit this attempt's staged text once, before any tool can run or
                // the step finishes. An explicit cancellation discards it instead.
                if interrupted {
                    staged.clear();
                } else {
                    full_text.push_str(&flush_staged(&self.event_tx, &mut staged).await);
                }
                // The observation is per response: reasoning, tool deltas and an
                // adapter's content-start marker all count, while turn-wide text
                // and already assembled tool calls do not.
                let content_observed = request_trace.first_content_observed();
                let mut snapshot = request_trace.finish_observed(
                    if interrupted {
                        "interrupted"
                    } else {
                        "completed"
                    },
                    None,
                    http_attempts.attempts(),
                    http_attempts.status(),
                );
                // A stream that stopped without a completion marker is a stream
                // failure. The send layer knows the real HTTP attempt count.
                let stream_failure =
                    (!interrupted && snapshot["status"] == "stream_error").then(|| {
                        crate::performance::RequestFailure::stream_incomplete(
                            http_attempts.attempts(),
                            http_attempts.status(),
                            content_observed,
                        )
                    });
                if let Some(failure) = &stream_failure {
                    snapshot["failure"] = failure.as_json();
                    snapshot["error"] = json!(failure.diagnostic());
                }
                if let Some(capture) = &context_capture.suggestion {
                    capture.finish(
                        &snapshot,
                        &self.provider,
                        &self.openai_client.request_options,
                    );
                }
                let response_status = snapshot["status"]
                    .as_str()
                    .unwrap_or("interrupted")
                    .to_string();
                let response_error = snapshot["error"]
                    .as_str()
                    .unwrap_or("Model response ended before completion")
                    .to_string();
                if response_status == "completed" {
                    self.record_request_usage(&snapshot, &conversation_messages);
                    self.retain_replay_snapshot(&snapshot);
                }
                step_request_id = snapshot["id"].as_str().map(str::to_owned);
                let _ = self
                    .event_tx
                    .send(EngineEvent::RequestSnapshot(snapshot))
                    .await;
                // A response cut off by the output limit is "incomplete" in the
                // trace; continue it below instead of ending the turn.
                let continue_cut_off = response_status == "incomplete"
                    && stop_reason.as_deref() == Some("length")
                    && output_recoveries < MAX_OUTPUT_RECOVERIES
                    && self
                        .max_tool_iterations
                        .is_none_or(|limit| iteration + 1 < limit);
                if response_status != "completed" && !continue_cut_off {
                    let _ = self.event_tx.send(EngineEvent::Error(response_error)).await;
                    return Ok((full_text, Some(response_status)));
                }
                self.acknowledge_model_inputs()?;
                break 'attempt;
            }
            if stop_reason.as_deref() == Some("length")
                && output_recoveries < MAX_OUTPUT_RECOVERIES
                && self
                    .max_tool_iterations
                    .is_none_or(|limit| iteration + 1 < limit)
            {
                output_recoveries += 1;
                // Cut-off tool arguments are dropped unrun; keep the visible text.
                if assistant_content.as_ref().is_some_and(
                    |content| !matches!(content, OpenAIContent::Text(text) if text.is_empty()),
                ) {
                    conversation_messages.push(OpenAIMessage {
                        role: "assistant".into(),
                        content: assistant_content.unwrap_or(OpenAIContent::Text(String::new())),
                        tool_calls: None,
                        tool_call_id: None,
                        reasoning_content: assistant_reasoning,
                        provider_content: assistant_provider_content,
                    });
                }
                conversation_messages.push(OpenAIMessage {
                    role: "user".into(),
                    content: OpenAIContent::Text(output_limit_resume(self.max_tokens)),
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                    provider_content: None,
                });
                let _ = self
                    .event_tx
                    .send(output_limit_notice(self.max_tokens, output_recoveries))
                    .await;
                stop_reason = None;
                continue;
            }
            if has_tool_calls {
                let mut indices: Vec<usize> = openai_tool_args.keys().copied().collect();
                indices.sort();

                let mut pending_tool_calls: Vec<PendingToolCall> = Vec::new();
                let mut response_tool_ids = std::collections::HashSet::new();
                let mut provider_id_pairs: Vec<(String, String)> = Vec::new();

                for idx in &indices {
                    let (raw_id, name, args_str) = &openai_tool_args[idx];
                    let name = unqualified_tool_name(name);
                    let provider_id = canonical_provider_id(
                        raw_id,
                        &mut response_tool_ids,
                        pending_tool_calls.len(),
                    );
                    provider_id_pairs.push((raw_id.clone(), provider_id.clone()));
                    let invocation = self.next_invocation_id();
                    let input: Value = serde_json::from_str(args_str).unwrap_or_else(|_| {
                        recover_malformed_tool_input(name, args_str).unwrap_or(Value::Null)
                    });

                    let _ = self
                        .event_tx
                        .send(EngineEvent::ToolUseStart {
                            tool_use_id: invocation.clone(),
                            tool_name: name.to_owned(),
                            tool_input: input.clone(),
                            text_before: full_text.clone(),
                            display_title: self.task_display_title(name, &input).await,
                        })
                        .await;
                    if let Some(request_id) = step_request_id.clone() {
                        let _ = self
                            .event_tx
                            .send(EngineEvent::ToolCallRequestLink {
                                tool_use_id: invocation.clone(),
                                request_id,
                                provider_call_id: provider_id.clone(),
                            })
                            .await;
                    }

                    let concurrent = self.is_concurrency_safe(name, &input);

                    assistant_tool_calls.push(
                        crate::native_engine::openai_client::OpenAIToolCall {
                            id: provider_id.clone(),
                            call_type: "function".to_string(),
                            function: crate::native_engine::openai_client::FunctionCall {
                                name: name.to_owned(),
                                arguments: args_str.clone(),
                            },
                        },
                    );

                    pending_tool_calls.push(PendingToolCall {
                        provider_id,
                        id: invocation,
                        name: name.to_owned(),
                        input,
                        concurrent,
                    });
                }
                // Responses replays these native items instead of tool_calls;
                // keep their call ids identical to the outgoing tool results.
                if let Some(native) = assistant_provider_content.as_mut() {
                    canonicalize_native_call_ids(native, &provider_id_pairs);
                }

                let mut tool_results: Vec<OpenAIMessage> = Vec::new();
                let mut tool_images = Vec::new();
                let mut switched_cwd: Option<String> = None;
                let mut foreground_sleep_detected = false;
                let mut inline_python_calls = 0usize;
                let mut wrapped_powershell_calls = 0usize;
                let mut standalone_grep_calls = 0usize;
                let mut db_cli_tool: Option<&'static str> = None;
                let mut single_file_read_calls = 0usize;
                let mut single_hunk_edit_targets: Vec<String> = Vec::new();
                let mut called_todo_write = false;
                if pending_tool_calls
                    .iter()
                    .any(|t| t.name.as_str() == "ExitPlanMode")
                {
                    for call in &mut pending_tool_calls {
                        call.concurrent = false;
                    }
                }

                let shell_turn = ShellTurn::of(&pending_tool_calls, || self.read_alternatives());
                let mut missing_playwright_urls: Vec<String> = Vec::new();
                self.bash_coaching.observe_grep_turn(&pending_tool_calls);
                if let Ok(mut slot) = self.shell_redundant_cd.lock() {
                    *slot = None;
                }
                let turn_cwd_guard = self.begin_turn_shell_cwd_batch(&pending_tool_calls);
                for batch in tool_batches(&pending_tool_calls) {
                    let results = self.execute_tool_batch(batch).await;
                    for (tc, (actual_input, output_str, is_error)) in batch.iter().zip(results) {
                        for call in &mut assistant_tool_calls {
                            if call.id == tc.provider_id {
                                call.function.arguments = actual_input.to_string();
                            }
                        }
                        self.retain_replay_tool(
                            tc,
                            &actual_input,
                            &output_str,
                            is_error,
                            step_request_id.as_deref(),
                        );
                        let mcp = self.mcp_outputs.remove(&tc.id);
                        let mcp =
                            self.finish_mcp_output(&tc.id, &tc.name, &actual_input, &output_str, is_error, mcp)?;
                        if !is_error {
                            if let Some(manager) = &self.permission_manager {
                                manager.record_tool_success(self.conv_id.as_deref().unwrap_or(""));
                            }
                        }
                        if let Some(content) = &mcp {
                            if content.model_content.is_some() {
                                self.projected_results
                                    .record(&tc.provider_id, &json!(content.openai_text()));
                            }
                            tool_images.extend(content.openai_images(&tc.id));
                        }
                        let compacted = match mcp {
                            Some(value) => value.openai_text(),
                            None => {
                                self.completed_model_text(tc, &actual_input, &output_str, is_error)?
                            }
                        };
                        if !is_error && is_todo_write_call(&tc.name, &actual_input) {
                            called_todo_write = true;
                        }
                        if is_single_file_read_call(&tc.name, &actual_input) {
                            single_file_read_calls += 1;
                        }
                        if let Some(target) = single_hunk_edit_target(&tc.name, &actual_input) {
                            single_hunk_edit_targets.push(target);
                        }
                        if is_foreground_bash_call(&tc.name, &actual_input) {
                            if !is_error {
                                if let Some(cwd) = extract_switched_cwd(&output_str) {
                                    switched_cwd = Some(cwd);
                                }
                            }
                            if let Some(command) = actual_input["command"].as_str() {
                                if has_foreground_sleep_command(command) {
                                    foreground_sleep_detected = true;
                                }
                                if is_standalone_inline_python_command(command) {
                                    inline_python_calls += 1;
                                }
                                if has_wrapped_powershell_command(&actual_input, command) {
                                    wrapped_powershell_calls += 1;
                                }
                                if has_nested_powershell_command(&actual_input, command) {
                                    self.bash_coaching.observe_nested_powershell();
                                }
                                if has_redundant_powershell_utf8_prefix(command) {
                                    self.bash_coaching.observe_redundant_powershell_utf8();
                                }
                                if is_standalone_grep_command(command) {
                                    standalone_grep_calls += 1;
                                }
                                if db_cli_tool.is_none() {
                                    db_cli_tool = detect_standalone_db_cli_tool(command);
                                }
                            }
                        }
                        if tc.name == "WebFetch"
                            && is_error
                            && output_str
                                .contains(crate::tools::web_playwright::MISSING_PLAYWRIGHT_MARKER)
                        {
                            let url = actual_input["url"]
                                .as_str()
                                .map(str::trim)
                                .filter(|u| !u.is_empty())
                                .unwrap_or_default();
                            if !url.is_empty() && !missing_playwright_urls.iter().any(|u| u == url)
                            {
                                missing_playwright_urls.push(url.to_owned());
                            }
                        }
                        let _ = self
                            .event_tx
                            .send(EngineEvent::ToolUseDone {
                                tool_use_id: tc.id.clone(),
                                tool_name: tc.name.clone(),
                                tool_input: actual_input,
                                output: output_str.clone(),
                                is_error,
                            })
                            .await;
                        tool_results.push(OpenAIMessage {
                            role: "tool".to_string(),
                            content: OpenAIContent::Text(compacted),
                            tool_calls: None,
                            tool_call_id: Some(tc.provider_id.clone()),
                            reasoning_content: None,
                            provider_content: None,
                        });
                    }
                }
                if let Some(guard) = turn_cwd_guard {
                    guard.commit();
                }
                self.ensure_permission_continuation()?;

                conversation_messages.push(OpenAIMessage {
                    role: "assistant".to_string(),
                    content: assistant_content.unwrap_or(OpenAIContent::Text(String::new())),
                    tool_calls: Some(assistant_tool_calls),
                    tool_call_id: None,
                    reasoning_content: assistant_reasoning,
                    provider_content: assistant_provider_content,
                });

                let batch_anchor = tool_results
                    .last()
                    .and_then(|message| message.tool_call_id.as_deref())
                    .map(|id| format!("{}{id}", crate::services::turn_context::AFTER_CALL));
                for tool_result_msg in tool_results {
                    conversation_messages.push(tool_result_msg);
                }
                self.anchor_reminders(batch_anchor, conversation_messages.len());
                if !tool_images.is_empty() {
                    conversation_messages.push(OpenAIMessage {
                        role: "user".into(),
                        content: serde_json::from_value(json!(tool_images))?,
                        tool_calls: None,
                        tool_call_id: None,
                        reasoning_content: None,
                        provider_content: None,
                    });
                }
                let python_available =
                    inline_python_calls > 0 && self.python_tool_available_or_loadable();
                let grep_available =
                    standalone_grep_calls > 0 && self.grep_tool_available_or_loadable();
                let db_cli_tool =
                    db_cli_tool.filter(|tool| self.tool_available_or_loadable(tool));
                let redundant_cd_cwd = self
                    .shell_redundant_cd
                    .lock()
                    .ok()
                    .and_then(|mut slot| slot.take());
                self.bash_coaching.observe_shell_turn(shell_turn);
                if let Some(reminder) = self.bash_coaching.build_turn_reminder(
                    redundant_cd_cwd.as_deref(),
                    foreground_sleep_detected,
                    inline_python_calls,
                    python_available,
                    wrapped_powershell_calls,
                    standalone_grep_calls,
                    grep_available,
                    single_file_read_calls,
                    &single_hunk_edit_targets,
                    db_cli_tool,
                ) {
                    self.push_openai_reminder(&mut conversation_messages, reminder);
                }
                if let Some(reminder) = self
                    .build_stale_todo_turn_reminder(called_todo_write)
                    .await
                {
                    self.push_openai_reminder(&mut conversation_messages, reminder);
                }
                if !missing_playwright_urls.is_empty() {
                    self.push_openai_reminder(
                        &mut conversation_messages,
                        crate::tools::web_playwright::missing_playwright_reminder(
                            &missing_playwright_urls,
                        ),
                    );
                }
                if let Some(cwd) = switched_cwd.as_deref() {
                    if is_deepseek_v4_1_model(&self.provider.model.id) {
                        self.push_openai_reminder(
                            &mut conversation_messages,
                            build_cwd_switch_reminder(cwd),
                        );
                    }
                }
                after_tool_results = true;
                if self.pending_plan_reset.is_some() {
                    self.retain_in_flight_additions(&conversation_messages)?;
                }
                if let Some(boundary_id) = self.restore_plan_boundary()? {
                    after_tool_results = false;
                    conversation_messages = self.build_openai_messages()?;
                    full_text.clear();
                    self.publish_context_reset(boundary_id, ContextResetReason::PlanApproval)
                        .await?;
                }
            } else {
                let can_continue = self
                    .max_tool_iterations
                    .is_none_or(|limit| iteration + 1 < limit);
                let queued = self.finish_deferred_steers(can_continue).await?;
                let peers = can_continue && !self.drain_peer_messages()?.is_empty();
                if queued || peers {
                    self.publish_input_segment_rollover(&mut full_text).await?;
                    self.reload_session_history()?;
                    conversation_messages = self.build_openai_messages()?;
                    continue;
                }
                if let Some(follow_up) = self.stop_hook(&full_text[round_text_start..]).await? {
                    anyhow::ensure!(
                        self.max_tool_iterations
                            .is_none_or(|limit| iteration + 1 < limit),
                        "Stop hook requested continuation after the tool iteration limit"
                    );
                    conversation_messages.push(OpenAIMessage {
                        role: "assistant".into(),
                        content: assistant_content.unwrap_or(OpenAIContent::Text(String::new())),
                        tool_calls: None,
                        tool_call_id: None,
                        reasoning_content: assistant_reasoning,
                        provider_content: assistant_provider_content,
                    });
                    conversation_messages.push(OpenAIMessage {
                        role: "user".into(),
                        content: OpenAIContent::Text(follow_up),
                        tool_calls: None,
                        tool_call_id: None,
                        reasoning_content: None,
                        provider_content: None,
                    });
                    continue;
                }
                break;
            }

            if self
                .max_tool_iterations
                .is_some_and(|limit| iteration + 1 >= limit)
            {
                self.finish_deferred_steers(false).await?;
                stop_reason = Some("max_iterations".to_string());
                let _ = self
                    .event_tx
                    .send(EngineEvent::Error(
                        "Max tool iterations reached".to_string(),
                    ))
                    .await;
                let _ = self
                    .event_tx
                    .send(EngineEvent::MessageStop {
                        full_text: full_text.clone(),
                        stop_reason: Some("max_iterations".to_string()),
                    })
                    .await;
                break;
            }
        }

        Ok((full_text, stop_reason))
    }
}
