//! The model loop over the Anthropic Messages protocol.
use super::*;

impl ToolLoopExecutor {
    pub(super) async fn execute_anthropic_loop(
        &mut self,
        gate: &AutoCompactionGate,
    ) -> Result<(String, Option<String>)> {
        let messages = self.build_anthropic_messages()?;
        self.continue_anthropic(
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

    pub(super) async fn continue_anthropic(
        &mut self,
        gate: &AutoCompactionGate,
        cursor: Continuation<AnthropicMessage>,
    ) -> Result<(String, Option<String>)> {
        let mut conversation_messages = cursor.messages;
        if cursor.iteration == 0 {
            self.apply_reasoning_prompt();
        }

        let mut full_text = cursor.text;
        let mut stop_reason = None;

        let enable_thinking = matches!(self.reasoning_mode, ReasoningMode::Deep);
        let mut output_recoveries = 0;

        let mut after_tool_results = cursor.after_tools;
        for iteration in cursor.iteration.. {
            gate.begin_iteration(iteration);
            self.refresh_provider()?;
            if self.provider.provider.api_format != ApiFormat::Anthropic {
                let messages = provider_transcript::openai(conversation_messages)?;
                if self.in_flight_window.is_some() {
                    self.messages = messages
                        .iter()
                        .map(serde_json::to_value)
                        .collect::<serde_json::Result<_>>()?;
                }
                return Box::pin(self.continue_openai(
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
                conversation_messages = self.build_anthropic_messages()?;
                // The rebuilt window ends at the saved history's last row.
                let anchor = (iteration == 0).then(|| self.turn_start_anchor()).flatten();
                self.anchor_reminders(anchor, conversation_messages.len());
            } else if !queued.is_empty() || !peers.is_empty() {
                // Append queued/background notifications and peer messages in place
                // so the in-flight prefix stays byte-identical for prompt caching.
                for input in &queued {
                    let content = multimodal::anthropic_content(&input.content)?;
                    conversation_messages.push(AnthropicMessage {
                        role: "user".into(),
                        content,
                    });
                }
                for peer in &peers {
                    conversation_messages.push(AnthropicMessage {
                        role: "user".into(),
                        content: AnthropicContent::Text(peer.clone()),
                    });
                }
            }
            let durable_len = conversation_messages.len();
            if let Some(notice) = cwd_notice {
                self.push_anthropic_reminder(&mut conversation_messages, notice);
            }
            for context in self.drain_async_hook_messages() {
                // Async hook output is delivered once: it stays out of the
                // recorded reminders, so a resumed history does not repeat it.
                conversation_messages.push(AnthropicMessage {
                    role: "user".into(),
                    content: AnthropicContent::Text(format!(
                        "<system-reminder>\nAsync hook context:\n{context}\n</system-reminder>"
                    )),
                });
            }
            for alert in self.drain_resource_alerts().await {
                self.push_anthropic_reminder(&mut conversation_messages, alert.notification());
            }
            for content in self.drain_approval_notes().into_iter().map(Value::String) {
                let content = multimodal::anthropic_content(&content)?;
                conversation_messages.push(AnthropicMessage {
                    role: "user".into(),
                    content,
                });
            }
            for reminder in std::mem::take(&mut self.pending_tool_load_reminders) {
                self.push_anthropic_reminder(&mut conversation_messages, reminder);
            }
            if let Some(reminder) = self.sync_mcp_tools_if_changed().await? {
                self.push_anthropic_reminder(&mut conversation_messages, reminder);
            }
            if iteration == 0 {
                let last_called_todo =
                    anthropic_last_assistant_called_todo_write(&conversation_messages);
                if let Some(reminder) = self
                    .build_turn_start_todo_reminder(last_called_todo)
                    .await
                {
                    self.push_anthropic_reminder(&mut conversation_messages, reminder);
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
                module = "AnthropicLoop",
                "Iteration {}/{:?} starting, base_url={}, model={}",
                iteration + 1,
                self.max_tool_iterations,
                base_url,
                model_id
            );
            tracing::info!(module = "AnthropicLoop", "API key length={}", api_key_len);

            let mut request_messages = conversation_messages.clone();
            let mut active_durable_len = durable_len;
            let mut mid_turn_managed = false;
            if iteration > 0 {
                match Box::pin(self.maybe_mid_turn_auto_compact(
                    gate,
                    &full_text,
                    &mut request_messages,
                    active_durable_len,
                    Self::render_anthropic_rows,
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
                Self::render_anthropic_rows,
            ))
            .await?
            {
                conversation_messages = request_messages.clone();
            }

            // Only this request copy changes; saved messages keep their images.
            crate::native_engine::image_context::prepare_anthropic(
                &mut request_messages,
                &self.provider.model,
            );
            let ocr_events = self.event_tx.clone();
            crate::ocr::policy::apply_anthropic_messages_with_progress(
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
            let PreparedRequest {
                tools,
                system_prompt,
                ..
            } = self.prepare_request()?;
            self.exposed_tools = Some(tools.iter().map(|tool| tool.name.clone()).collect());
            self.streaming_tool_args.clear();
            let mut request_trace = RequestTrace::new(json!({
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
                "source": "native_engine"
            }));
            let _ = self
                .event_tx
                .send(EngineEvent::RequestSnapshot(request_trace.started()))
                .await;
            // Real HTTP attempts observed by the send layer, so a clean
            // end-of-stream still reports a count instead of "unknown".
            let http_attempts: crate::performance::AttemptCounter;
            let mut context_capture = request_trace.capture_context(self.event_tx.clone());
            context_capture.suggestion = self.suggestion.clone();

            let stream = self
                .anthropic_client
                .send_message_stream_with_thinking_counted(
                    &self.provider,
                    request_messages.clone(),
                    system_prompt.as_deref(),
                    tools.clone(),
                    self.max_tokens,
                    enable_thinking,
                    Some(&context_capture),
                )
                .await;

            let mut stream = match stream {
                Ok((s, attempts)) => {
                    tracing::info!(module = "AnthropicLoop", "Stream created successfully");
                    http_attempts = attempts;
                    s
                }
                Err(e) => {
                    // Keep the typed cause for classification; only sanitized
                    // text reaches events, snapshots and session records.
                    let diagnostic = crate::performance::request_diagnostic(&e);
                    tracing::error!(
                        module = "AnthropicLoop",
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
            // accepted the request. Chunk-level roles repeat on many
            // OpenAI-compatible streams, and a request that fails before any
            // response must not count as a round; send-layer retries stay
            // inside this same response.
            let _ = self
                .event_tx
                .send(EngineEvent::MessageStart {
                    model: self.provider.model.id.clone(),
                })
                .await;
            let mut sse_buffer = String::new();
            let mut has_tool_use = false;
            let mut assistant_blocks: Vec<ContentBlock> = Vec::new();
            let mut current_text = String::new();
            let mut current_thinking = String::new();
            let mut current_tool_use_id: Option<String> = None;
            let mut current_tool_name: Option<String> = None;
            let mut current_tool_invocation: Option<String> = None;
            let mut pending_tool_calls: Vec<PendingToolCall> = Vec::new();
            // Provider ids are canonicalized per response so a repeated or
            // missing raw id cannot cross-wire the outgoing call/result pair.
            let mut response_tool_ids = std::collections::HashSet::new();

            loop {
                let chunk_result = match stream.next().await {
                    Some(chunk) => chunk,
                    // Some providers omit the delimiter on their final SSE event.
                    None if !sse_buffer.is_empty() => Ok("\n\n".to_string()),
                    None => break,
                };
                if self.event_tx.is_closed() {
                    drop(stream);
                    break;
                }
                let chunk = match chunk_result {
                    Ok(c) => c,
                    Err(e) => {
                        // No replay after exposed content; keep partial output and
                        // report the stage, attempts and sanitized cause.
                        let failure = crate::performance::RequestFailure::stream(
                            &e,
                            http_attempts.attempts(),
                            http_attempts.status(),
                            !full_text.is_empty() || !assistant_blocks.is_empty(),
                        );
                        let diagnostic = failure.diagnostic();
                        tracing::error!(
                            module = "AnthropicLoop",
                            "Stream chunk error: {}",
                            diagnostic
                        );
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
                    let event: Value = match serde_json::from_str(payload) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };

                    request_trace.observe_anthropic(&event);
                    if event["usage"].is_object() || event["message"]["usage"].is_object() {
                        let _ = self
                            .event_tx
                            .send(EngineEvent::RequestSnapshot(request_trace.started()))
                            .await;
                    }
                    let event_type = event.get("type").and_then(|t| t.as_str()).unwrap_or("");

                    match event_type {
                        "message_start" => {
                            if let Some(message) = event.get("message") {
                                if let Some(usage) = message.get("usage") {
                                    let _ =
                                        self.event_tx.send(EngineEvent::Usage(request_trace.usage_event(usage))).await;
                                }
                            }
                        }
                        "content_block_start" => {
                            let block = event.get("content_block");
                            let block_type = block
                                .and_then(|b| b.get("type"))
                                .and_then(|t| t.as_str())
                                .unwrap_or("");

                            match block_type {
                                "text" => {
                                    current_text.clear();
                                }
                                "thinking" => {
                                    current_thinking.clear();
                                }
                                "tool_use" => {
                                    has_tool_use = true;
                                    let raw_id = block
                                        .and_then(|b| b.get("id"))
                                        .and_then(|i| i.as_str())
                                        .unwrap_or("");
                                    let id = canonical_provider_id(
                                        raw_id,
                                        &mut response_tool_ids,
                                        pending_tool_calls.len(),
                                    );
                                    let name = block
                                        .and_then(|b| b.get("name"))
                                        .and_then(|n| n.as_str())
                                        .unwrap_or("");
                                    let name = unqualified_tool_name(name).to_owned();
                                    let invocation = self.next_invocation_id();
                                    current_tool_use_id = Some(id.clone());
                                    current_tool_name = Some(name.clone());
                                    current_tool_invocation = Some(invocation.clone());
                                    if let Some(input) = block
                                        .and_then(|block| block.get("input"))
                                        .filter(|input| input.is_object())
                                    {
                                        self.handle_streaming_tool_arg_delta(
                                            &invocation,
                                            &name,
                                            &input.to_string(),
                                        );
                                    }

                                    // Announce only after the complete arguments arrive. Consumers
                                    // use this event to capture pre-edit file contents/checkpoints.
                                }
                                _ => {}
                            }
                        }
                        "content_block_delta" => {
                            let delta = event.get("delta");
                            let delta_type = delta
                                .and_then(|d| d.get("type"))
                                .and_then(|t| t.as_str())
                                .unwrap_or("");

                            match delta_type {
                                "text_delta" => {
                                    let text = delta
                                        .and_then(|d| d.get("text"))
                                        .and_then(|t| t.as_str())
                                        .unwrap_or("");
                                    if !text.is_empty() {
                                        current_text.push_str(text);
                                        full_text.push_str(text);
                                        let _ = self
                                            .event_tx
                                            .send(EngineEvent::Text(text.to_string()))
                                            .await;
                                    }
                                }
                                "thinking_delta" => {
                                    let thinking = delta
                                        .and_then(|d| d.get("thinking"))
                                        .and_then(|t| t.as_str())
                                        .unwrap_or("");
                                    if !thinking.is_empty() {
                                        current_thinking.push_str(thinking);
                                        let _ = self
                                            .event_tx
                                            .send(EngineEvent::Thinking(thinking.to_string()))
                                            .await;
                                    }
                                }
                                "input_json_delta" => {
                                    let partial = delta
                                        .and_then(|d| d.get("partial_json"))
                                        .and_then(|p| p.as_str())
                                        .unwrap_or("");
                                    if let (Some(ref invocation), Some(ref name)) =
                                        (&current_tool_invocation, &current_tool_name)
                                    {
                                        self.handle_streaming_tool_arg_delta(
                                            invocation, name, partial,
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                        "content_block_stop" => {
                            let _index =
                                event.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;

                            if !current_text.is_empty() {
                                assistant_blocks.push(ContentBlock::Text {
                                    text: current_text.clone(),
                                });
                                current_text.clear();
                            } else if !current_thinking.is_empty() {
                                assistant_blocks.push(ContentBlock::Thinking {
                                    thinking: current_thinking.clone(),
                                    signature: None,
                                });
                                current_thinking.clear();
                            } else if current_tool_use_id.is_some() {
                                let provider_id = current_tool_use_id.clone().unwrap_or_default();
                                let invocation = current_tool_invocation
                                    .take()
                                    .unwrap_or_else(|| self.next_invocation_id());
                                let name = current_tool_name.clone().unwrap_or_default();
                                let input = self.finalize_streaming_tool_args(&invocation);

                                let _ = self
                                    .event_tx
                                    .send(EngineEvent::ToolUseStart {
                                        tool_use_id: invocation.clone(),
                                        tool_name: name.clone(),
                                        tool_input: input.clone(),
                                        text_before: full_text.clone(),
                                        display_title: self.task_display_title(&name, &input).await,
                                    })
                                    .await;
                                if let Some(request_id) =
                                    request_trace.started()["id"].as_str().map(str::to_owned)
                                {
                                    let _ = self
                                        .event_tx
                                        .send(EngineEvent::ToolCallRequestLink {
                                            tool_use_id: invocation.clone(),
                                            request_id,
                                            provider_call_id: provider_id.clone(),
                                        })
                                        .await;
                                }

                                let concurrent = self.is_concurrency_safe(&name, &input);

                                assistant_blocks.push(ContentBlock::ToolUse {
                                    id: provider_id.clone(),
                                    name: name.clone(),
                                    input: input.clone(),
                                });

                                pending_tool_calls.push(PendingToolCall {
                                    provider_id,
                                    id: invocation,
                                    name,
                                    input,
                                    concurrent,
                                });

                                current_tool_use_id = None;
                                current_tool_name = None;
                                current_tool_invocation = None;
                            }
                        }
                        "message_delta" => {
                            let delta = event.get("delta");
                            let sr = delta
                                .and_then(|d| d.get("stop_reason"))
                                .and_then(|s| s.as_str())
                                .map(String::from);
                            if sr.is_some() {
                                stop_reason = sr.clone();
                                let _ = self
                                    .event_tx
                                    .send(EngineEvent::MessageDelta { stop_reason: sr })
                                    .await;
                            }
                            if let Some(usage) = event.get("usage") {
                                let _ = self
                                    .event_tx
                                    .send(EngineEvent::Usage(request_trace.usage_event(usage)))
                                    .await;
                            }
                        }
                        "message_stop" => {}
                        "ping" => {}
                        _ => {}
                    }
                }
            }

            let interrupted = self.event_tx.is_closed();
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
                        !full_text.is_empty() || !assistant_blocks.is_empty(),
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
                    &self.anthropic_client.request_options,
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
            let step_request_id = snapshot["id"].as_str().map(str::to_owned);
            let _ = self
                .event_tx
                .send(EngineEvent::RequestSnapshot(snapshot))
                .await;
            // A response cut off by the output limit is "incomplete" in the
            // trace; continue it below instead of ending the turn.
            let continue_cut_off = response_status == "incomplete"
                && stop_reason.as_deref() == Some("max_tokens")
                && output_recoveries < MAX_OUTPUT_RECOVERIES
                && self
                    .max_tool_iterations
                    .is_none_or(|limit| iteration + 1 < limit);
            if response_status != "completed" && !continue_cut_off {
                let _ = self.event_tx.send(EngineEvent::Error(response_error)).await;
                return Ok((full_text, Some(response_status)));
            }
            self.acknowledge_model_inputs()?;
            if stop_reason.as_deref() == Some("max_tokens")
                && output_recoveries < MAX_OUTPUT_RECOVERIES
                && self
                    .max_tool_iterations
                    .is_none_or(|limit| iteration + 1 < limit)
            {
                output_recoveries += 1;
                // Never run a call whose arguments were cut off.
                for call in &pending_tool_calls {
                    let _ = self.event_tx.send(EngineEvent::ToolUseDone {
                        tool_use_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        tool_input: call.input.clone(),
                        output: "Not run: the response reached the output token limit before this call was complete.".into(),
                        is_error: true,
                    }).await;
                }
                assistant_blocks.retain(|block| matches!(block, ContentBlock::Text { .. }));
                if !assistant_blocks.is_empty() {
                    conversation_messages.push(AnthropicMessage {
                        role: "assistant".into(),
                        content: AnthropicContent::Blocks(assistant_blocks),
                    });
                }
                conversation_messages.push(AnthropicMessage {
                    role: "user".into(),
                    content: AnthropicContent::Text(output_limit_resume(self.max_tokens)),
                });
                let _ = self
                    .event_tx
                    .send(output_limit_notice(self.max_tokens, output_recoveries))
                    .await;
                stop_reason = None;
                continue;
            }
            if has_tool_use && !pending_tool_calls.is_empty() {
                let mut tool_results: Vec<ContentBlock> = Vec::new();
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
                        for block in &mut assistant_blocks {
                            if let ContentBlock::ToolUse { id, input, .. } = block {
                                if id == &tc.provider_id {
                                    // Keep the rejected call paired with its error in valid API history.
                                    *input = if actual_input.is_object() {
                                        actual_input.clone()
                                    } else {
                                        json!({})
                                    };
                                }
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
                        let content = match mcp {
                            Some(value) => value.content,
                            None => json!(self.completed_model_text(
                                tc,
                                &actual_input,
                                &output_str,
                                is_error
                            )?),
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
                        tool_results.push(ContentBlock::ToolResult {
                            tool_use_id: tc.provider_id.clone(),
                            content,
                            is_error: Some(is_error),
                        });
                    }
                }
                if let Some(guard) = turn_cwd_guard {
                    guard.commit();
                }
                self.ensure_permission_continuation()?;

                conversation_messages.push(AnthropicMessage {
                    role: "assistant".to_string(),
                    content: AnthropicContent::Blocks(assistant_blocks),
                });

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
                let mut reminders = Vec::new();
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
                    reminders.push(reminder);
                }
                if let Some(reminder) = self
                    .build_stale_todo_turn_reminder(called_todo_write)
                    .await
                {
                    reminders.push(reminder);
                }
                if !missing_playwright_urls.is_empty() {
                    reminders.push(crate::tools::web_playwright::missing_playwright_reminder(
                        &missing_playwright_urls,
                    ));
                }
                if let Some(cwd) = switched_cwd.as_deref() {
                    if is_deepseek_v4_1_model(&self.provider.model.id) {
                        reminders.push(build_cwd_switch_reminder(cwd));
                    }
                }

                // All results for one assistant turn belong in a single user
                // message; the host reminders follow them inside it.
                let batch_anchor = tool_results
                    .iter()
                    .rev()
                    .find_map(|block| match block {
                        ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                        _ => None,
                    })
                    .map(|id| format!("{}{id}", crate::services::turn_context::AFTER_CALL));
                conversation_messages.push(AnthropicMessage {
                    role: "user".to_string(),
                    content: AnthropicContent::Blocks(tool_results),
                });
                self.anchor_reminders(batch_anchor, conversation_messages.len());
                for reminder in reminders {
                    self.push_anthropic_reminder(&mut conversation_messages, reminder);
                }
                after_tool_results = true;
                if self.pending_plan_reset.is_some() {
                    self.retain_in_flight_additions(&conversation_messages)?;
                }
                if let Some(boundary_id) = self.restore_plan_boundary()? {
                    after_tool_results = false;
                    conversation_messages = self.build_anthropic_messages()?;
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
                    conversation_messages = self.build_anthropic_messages()?;
                    continue;
                }
                if let Some(follow_up) = self.stop_hook(&full_text[round_text_start..]).await? {
                    anyhow::ensure!(
                        self.max_tool_iterations
                            .is_none_or(|limit| iteration + 1 < limit),
                        "Stop hook requested continuation after the tool iteration limit"
                    );
                    conversation_messages.push(AnthropicMessage {
                        role: "assistant".into(),
                        content: AnthropicContent::Blocks(assistant_blocks),
                    });
                    conversation_messages.push(AnthropicMessage {
                        role: "user".into(),
                        content: AnthropicContent::Text(follow_up),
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
