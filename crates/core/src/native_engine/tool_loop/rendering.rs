//! Turning the saved history into request messages for each protocol.
use super::*;

impl ToolLoopExecutor {
    pub(in crate::native_engine) fn attach_turn_entry(
        &mut self,
        blocks: Vec<String>,
        skill: Option<crate::services::turn_context::InvokedSkill>,
    ) -> Result<()> {
        let Some(entry) = crate::services::turn_context::for_last(&self.messages, blocks) else {
            return Ok(());
        };
        let entry = crate::services::turn_context::Entry { skill, ..entry };
        let saved = match (
            self.search_config_path
                .as_deref()
                .and_then(crate::data_layout::data_root_of),
            self.conv_id.as_deref(),
        ) {
            (Some(root), Some(session)) => {
                crate::services::turn_context::save(root, session, &entry)
            }
            _ => Ok(()),
        };
        self.turn_context.push(entry);
        saved
    }

    /// Records reminders that a request carried after the row named by `key`,
    /// so every later rebuild of the window puts them back in that place.
    pub(super) fn record_anchored(&mut self, key: String, blocks: Vec<String>) {
        if blocks.is_empty() {
            return;
        }
        let entry = crate::services::turn_context::anchored(key, blocks);
        if let (Some(root), Some(session)) = (
            self.search_config_path
                .as_deref()
                .and_then(crate::data_layout::data_root_of),
            self.conv_id.as_deref(),
        ) {
            // A lost record only costs prompt-cache reuse on a later rebuild.
            if let Err(error) = crate::services::turn_context::save(root, session, &entry) {
                tracing::warn!("Could not record a turn reminder: {error:#}");
            }
        }
        self.turn_context.push(entry);
    }

    /// Marks the window's current last row as the place later reminders follow.
    pub(super) fn anchor_reminders(&mut self, key: Option<String>, window_len: usize) {
        self.reminder_anchor = key.map(|key| (key, window_len));
    }

    /// The anchor key while the window still ends at the anchored row.
    fn live_anchor(&self, window_len: usize) -> Option<String> {
        self.reminder_anchor
            .as_ref()
            .filter(|(_, len)| *len == window_len)
            .map(|(key, _)| key.clone())
    }

    /// Sends a host reminder as its own user message and records it for replay.
    pub(super) fn push_openai_reminder(&mut self, window: &mut Vec<OpenAIMessage>, text: String) {
        let anchor = self.live_anchor(window.len());
        window.push(openai_user_text(text.clone()));
        if let Some(key) = anchor {
            self.reminder_anchor = Some((key.clone(), window.len()));
            self.record_anchored(key, vec![text]);
        }
    }

    /// Adds a host reminder to the trailing user message and records it for replay.
    pub(super) fn push_anthropic_reminder(
        &mut self,
        window: &mut Vec<AnthropicMessage>,
        text: String,
    ) {
        let anchor = self.live_anchor(window.len());
        append_anthropic_user_reminder(window, text.clone());
        if let Some(key) = anchor {
            self.reminder_anchor = Some((key.clone(), window.len()));
            self.record_anchored(key, vec![text]);
        }
    }

    /// The anchor for reminders sent at turn start: the last saved user message
    /// when the window was rendered from saved history and ends with it.
    pub(super) fn turn_start_anchor(&self) -> Option<String> {
        if self.in_flight_window.is_some() {
            return None;
        }
        let last = self.messages.last()?;
        (last["role"] == "user")
            .then(|| last["id"].as_str())
            .flatten()
            .map(|id| format!("{}{id}", crate::services::turn_context::AFTER_MESSAGE))
    }

    /// Puts recorded reminders back after the rows they followed. `push` is the
    /// same operation the live loop used, so the rebuilt window matches the
    /// one already sent.
    fn replay_anchored<M>(
        &self,
        messages: &[Value],
        built: Vec<M>,
        push: impl Fn(&mut Vec<M>, String),
    ) -> Vec<M> {
        use crate::services::turn_context::{anchored_blocks, AFTER_CALL, AFTER_MESSAGE};
        if !self
            .turn_context
            .iter()
            .any(|entry| entry.key.starts_with(AFTER_CALL) || entry.key.starts_with(AFTER_MESSAGE))
        {
            return built;
        }
        let mut out = Vec::with_capacity(built.len());
        let mut rows = built.into_iter();
        for msg in messages {
            // The encoders skip exactly these rows.
            let encoded = msg.get("role").and_then(Value::as_str).is_some()
                && msg
                    .get("content")
                    .is_some_and(|content| content.is_string() || content.is_array());
            if !encoded {
                continue;
            }
            let Some(row) = rows.next() else { break };
            out.push(row);
            let mut keys = Vec::new();
            if let Some(id) = msg["tool_call_id"].as_str() {
                keys.push(format!("{AFTER_CALL}{id}"));
            }
            for block in msg["content"].as_array().into_iter().flatten() {
                if block["type"] == "tool_result" {
                    if let Some(id) = block["tool_use_id"].as_str() {
                        keys.push(format!("{AFTER_CALL}{id}"));
                    }
                }
            }
            if msg["role"] == "user" {
                if let Some(id) = msg["id"].as_str() {
                    keys.push(format!("{AFTER_MESSAGE}{id}"));
                }
            }
            for key in &keys {
                for block in anchored_blocks(&self.turn_context, key) {
                    push(&mut out, block.clone());
                }
            }
        }
        out.extend(rows);
        out
    }

    /// Text blocks to place before and after each message's own content: the
    /// context reminders open the first user message, and recorded turn
    /// context follows the message it was recorded for.
    fn context_usage_reminder(&self) -> Option<String> {
        if self.compaction_queued {
            return None;
        }
        let (used, window) = self.context_usage?;
        if window == 0 || !self.compaction_requests_available() {
            return None;
        }
        let customization = self.customization().ok()?;
        if !customization.exposes("CompactContext", &self.loaded_tools)
            || !self.tool_is_allowed("CompactContext")
        {
            return None;
        }
        let history = self.session_search_storage()?;
        let threshold = crate::db::session_store::SessionAccess::select_session(&history, history.id())
            .ok()?
            .preference(crate::db::session_store::settings::PREFERENCES)
            .ok()?
            .unwrap_or_default()
            .compact_reminder_percent(window);
        if used.saturating_mul(100) < window.saturating_mul(u64::from(threshold)) {
            return None;
        }
        let percent = used.saturating_mul(100) / window;
        Some(format!("<system-reminder>\nEstimated context-window usage is now {percent}% ({used}/{window} tokens), reaching the {threshold}% compaction threshold.\n\nCall `CompactContext` once now. Set `keep` to a concise description of what compaction must preserve: the user's current goal and constraints, completed and pending work, key decisions, relevant file paths, verification results and unresolved failures, and the next steps.\n\nThis only queues compaction before the next user message; it does not compact the conversation immediately. After the call, continue the current task normally. If compaction is already queued or the tool refuses the request, do not retry in a loop.\n</system-reminder>"))
    }

    pub(super) fn message_additions(&self, messages: &[Value]) -> Vec<MessageAdditions> {
        let usage_reminder = self.context_usage_reminder();
        let target = (!self.context_reminders.is_empty())
            .then(|| {
                messages
                    .iter()
                    .position(|msg| msg.get("role").and_then(Value::as_str) == Some("user"))
            })
            .flatten();
        let usage_target = usage_reminder
            .is_some()
            .then(|| {
                messages
                    .iter()
                    .rposition(|msg| msg.get("role").and_then(Value::as_str) == Some("user"))
            })
            .flatten();
        let additions: Vec<_> =
            crate::services::turn_context::resolve(&self.turn_context, messages)
                .into_iter()
                .enumerate()
                .map(|(index, mut after)| {
                    (
                        {
                            let mut before = if Some(index) == target {
                                self.context_reminders.clone()
                            } else {
                                Vec::new()
                            };
                            if let Some(id) = messages[index]["id"].as_str() {
                                let key = format!("before-message:{id}");
                                for entry in self.turn_context.iter().filter(|e| e.key == key) {
                                    before.extend(entry.blocks.iter().cloned());
                                }
                            }
                            before
                        },
                        {
                            if Some(index) == usage_target {
                                if let Some(reminder) = &usage_reminder {
                                    after.push(reminder.clone());
                                }
                            }
                            after
                        },
                    )
                })
                .collect();
        additions
    }

    pub(super) fn render_canonical_history<M>(
        &self,
        canonical: &[Value],
        encode: WireRowEncoder<M>,
    ) -> Result<RenderedHistory<M>> {
        // Saved turn context is keyed by the original content and its occurrence.
        let additions = self.message_additions(canonical);
        self.render_with_additions(canonical.to_vec(), &additions, encode)
    }

    pub(super) fn render_with_additions<M>(
        &self,
        mut normalized: Vec<Value>,
        additions: &[MessageAdditions],
        encode: WireRowEncoder<M>,
    ) -> Result<RenderedHistory<M>> {
        self.render_history(&mut normalized)?;
        multimodal::normalize_rows(&mut normalized)?;
        let wire_rows = encode(self, &normalized, additions)?;
        Ok(RenderedHistory {
            normalized,
            wire_rows,
        })
    }

    pub(super) fn build_anthropic_messages(&self) -> Result<Vec<AnthropicMessage>> {
        if self.in_flight_window.is_some() {
            return Ok(self
                .messages
                .iter()
                .cloned()
                .map(serde_json::from_value)
                .collect::<serde_json::Result<_>>()?);
        }
        Ok(self
            .render_canonical_history(&self.messages, Self::render_anthropic_rows)?
            .wire_rows)
    }

    pub(super) fn render_anthropic_rows(
        &self,
        messages: &[Value],
        additions: &[MessageAdditions],
    ) -> Result<Vec<AnthropicMessage>> {
        let built = messages
            .iter()
            .enumerate()
            .filter_map(|(index, msg)| {
                let role = msg.get("role")?.as_str()?;
                let content = msg.get("content")?;

                let anthropic_content = if content.is_string() {
                    AnthropicContent::Text(content.as_str()?.to_string())
                } else if content.is_array() {
                    let blocks: Vec<ContentBlock> = content
                        .as_array()?
                        .iter()
                        .filter_map(|block| {
                            let block_type = block.get("type")?.as_str()?;
                            match block_type {
                                "text" => {
                                    let text = block.get("text")?.as_str()?.to_string();
                                    Some(ContentBlock::Text { text })
                                }
                                "image_url" => {
                                    let url = block.get("image_url")?.get("url")?.as_str()?;
                                    let (media_type, data) =
                                        url.strip_prefix("data:")?.split_once(";base64,")?;
                                    Some(ContentBlock::Image {
                                        source:
                                            crate::native_engine::anthropic_client::ImageSource {
                                                source_type: "base64".into(),
                                                media_type: media_type.into(),
                                                data: data.into(),
                                            },
                                    })
                                }
                                "image" => {
                                    let source = block.get("source")?;
                                    Some(ContentBlock::Image {
                                        source:
                                            crate::native_engine::anthropic_client::ImageSource {
                                                source_type: source
                                                    .get("type")?
                                                    .as_str()?
                                                    .to_string(),
                                                media_type: source
                                                    .get("media_type")?
                                                    .as_str()?
                                                    .to_string(),
                                                data: source.get("data")?.as_str()?.to_string(),
                                            },
                                    })
                                }
                                "tool_result" => Some(ContentBlock::ToolResult {
                                    tool_use_id: block.get("tool_use_id")?.as_str()?.to_string(),
                                    content: block.get("content")?.clone(),
                                    is_error: block.get("is_error").and_then(|v| v.as_bool()),
                                }),
                                "tool_use" => Some(ContentBlock::ToolUse {
                                    id: block.get("id")?.as_str()?.to_string(),
                                    name: block.get("name")?.as_str()?.to_string(),
                                    input: block.get("input")?.clone(),
                                }),
                                _ => None,
                            }
                        })
                        .collect();
                    AnthropicContent::Blocks(blocks)
                } else {
                    return None;
                };
                let (before, after) = &additions[index];
                let anthropic_content = if before.is_empty() && after.is_empty() {
                    anthropic_content
                } else {
                    // One text block per addition, around the message's own content.
                    let mut blocks: Vec<ContentBlock> = before
                        .iter()
                        .map(|text| ContentBlock::Text { text: text.clone() })
                        .collect();
                    match anthropic_content {
                        AnthropicContent::Text(text) => blocks.push(ContentBlock::Text { text }),
                        AnthropicContent::Blocks(rest) => blocks.extend(rest),
                    }
                    blocks.extend(
                        after
                            .iter()
                            .map(|text| ContentBlock::Text { text: text.clone() }),
                    );
                    AnthropicContent::Blocks(blocks)
                };

                Some(AnthropicMessage {
                    role: role.to_string(),
                    content: anthropic_content,
                })
            })
            .collect();
        Ok(self.replay_anchored(messages, built, |window, text| {
            append_anthropic_user_reminder(window, text)
        }))
    }

    pub(super) fn build_openai_messages(&self) -> Result<Vec<OpenAIMessage>> {
        if self.in_flight_window.is_some() {
            return Ok(self
                .messages
                .iter()
                .cloned()
                .map(serde_json::from_value)
                .collect::<serde_json::Result<_>>()?);
        }
        Ok(self
            .render_canonical_history(&self.messages, Self::render_openai_rows)?
            .wire_rows)
    }

    pub(super) fn render_openai_rows(
        &self,
        messages: &[Value],
        additions: &[MessageAdditions],
    ) -> Result<Vec<OpenAIMessage>> {
        // Responses accepts content arrays for user messages, so the stable
        // instruction blocks stay separate for caching. Chat Completions keeps
        // one string because several compatible servers reject arrays there.
        let separate_parts = super::super::provider_runtime::responses_api(&self.provider);

        let built: Vec<_> = messages
            .iter()
            .enumerate()
            .filter_map(|(index, msg)| {
                let role = msg.get("role")?.as_str()?;
                let content = msg.get("content")?;

                let openai_content = if content.is_string() {
                    OpenAIContent::Text(content.as_str()?.to_string())
                } else if content.is_array() {
                    let parts: Vec<crate::native_engine::openai_client::OpenAIContentPart> =
                        content
                            .as_array()?
                            .iter()
                            .filter_map(|part| {
                                let part_type = part.get("type")?.as_str()?;
                                match part_type {
                        "text" => {
                            Some(crate::native_engine::openai_client::OpenAIContentPart::Text {
                                text: part.get("text")?.as_str()?.to_string(),
                            })
                        }
                        "image_url" => {
                            let url_obj = part.get("image_url")?;
                            Some(crate::native_engine::openai_client::OpenAIContentPart::Image {
                                image_url: crate::native_engine::openai_client::ImageUrl {
                                    url: url_obj.get("url")?.as_str()?.to_string(),
                                },
                            })
                        }
                        _ => None,
                    }
                            })
                            .collect();
                    OpenAIContent::Multi(parts)
                } else {
                    return None;
                };
                let (before, after) = &additions[index];
                let openai_content = if before.is_empty() && after.is_empty() {
                    openai_content
                } else {
                    match openai_content {
                        // Responses keeps each instruction block, the user's text
                        // and each turn-context block as its own part.
                        OpenAIContent::Text(text) if separate_parts => {
                            let part = |text: &String| {
                                crate::native_engine::openai_client::OpenAIContentPart::Text {
                                    text: text.clone(),
                                }
                            };
                            OpenAIContent::Multi(
                                before
                                    .iter()
                                    .map(part)
                                    .chain([part(&text)])
                                    .chain(after.iter().map(part))
                                    .collect(),
                            )
                        }
                        // Plain-string content stays a string: some compatible
                        // servers accept only strings for user messages.
                        OpenAIContent::Text(text) => OpenAIContent::Text(
                            before
                                .iter()
                                .cloned()
                                .chain([text])
                                .chain(after.iter().cloned())
                                .collect::<Vec<_>>()
                                .join("\n\n"),
                        ),
                        OpenAIContent::Multi(rest) => {
                            let part = |text: &String| {
                                crate::native_engine::openai_client::OpenAIContentPart::Text {
                                    text: text.clone(),
                                }
                            };
                            OpenAIContent::Multi(
                                before
                                    .iter()
                                    .map(part)
                                    .chain(rest)
                                    .chain(after.iter().map(part))
                                    .collect(),
                            )
                        }
                    }
                };

                let tool_calls = msg
                    .get("tool_calls")
                    .and_then(|tc| serde_json::from_value(tc.clone()).ok());

                let tool_call_id = msg
                    .get("tool_call_id")
                    .and_then(|id| id.as_str())
                    .map(String::from);

                let reasoning_content = msg
                    .get("reasoning_content")
                    .and_then(|r| r.as_str())
                    .map(String::from);

                Some(OpenAIMessage {
                    role: role.to_string(),
                    content: openai_content,
                    tool_calls,
                    tool_call_id,
                    reasoning_content,
                    provider_content: msg.get("provider_content").cloned(),
                })
            })
            .collect();
        let mut built = self.replay_anchored(messages, built, |window, text| {
            window.push(openai_user_text(text))
        });
        // Responses replays the compact window verbatim and ignores the display
        // text of its boundary row. A compact-time session reminder goes before
        // the opaque window, without changing any provider-issued item.
        if let Some(native) = built
            .first()
            .and_then(|m| m.provider_content.as_ref())
            .filter(|v| v["compaction"] == true)
        {
            let has_git = messages
                .get(1)
                .is_some_and(|m| m["origin"] == "compaction_git");
            // The first row after the window, its Git row and its reminders.
            let mut next = 1 + usize::from(has_git);
            if let Some((at, reminders)) =
                project_memory_context::boundary_reminders(&additions[0].0, native)
            {
                // Keep the sealed Git row directly after the complete opaque window.
                let at = at + usize::from(at == 1 && has_git);
                built.insert(at, reminders);
                if at <= next {
                    next += 1;
                }
            }
            // A mid-turn compaction told the model to continue right after
            // this block; every later request repeats it there.
            if let Some(id) = messages[0]["id"].as_str() {
                let key = format!("{}{id}", crate::services::turn_context::AFTER_BOUNDARY);
                let cues: Vec<_> =
                    crate::services::turn_context::anchored_blocks(&self.turn_context, &key)
                        .cloned()
                        .collect();
                for (offset, cue) in cues.into_iter().enumerate() {
                    built.insert(next + offset, openai_user_text(cue));
                }
            }
        }
        Ok(built)
    }
}

/// A plain user message carrying host text, as the live loop sends it.
pub(super) fn openai_user_text(text: String) -> OpenAIMessage {
    OpenAIMessage {
        role: "user".into(),
        content: OpenAIContent::Text(text),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
        provider_content: None,
    }
}
