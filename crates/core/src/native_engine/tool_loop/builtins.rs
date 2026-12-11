//! Running a built-in tool after its call was approved.
use super::*;

/// Preserve image content and let the endpoint validate its input capabilities.
pub(super) fn take_read_image(
    tool_name: &str,
    value: &mut Value,
) -> Option<std::result::Result<(String, McpOutput), String>> {
    if tool_name == "Bash" {
        return take_brush_mcp_images(value);
    }
    if matches!(tool_name, "computer_use" | "computer_control" | "cua_js") {
        return take_computer_use_screenshot(tool_name, value);
    }
    if !matches!(tool_name, "Read" | "ImageGenerate") {
        return None;
    }
    let image = value.as_object_mut()?.remove("image")?;
    let text = value["content"].as_str().unwrap_or_default().to_owned();
    let transport = json!({"content":[{"type":"image","mimeType":image["media_type"],"data":image["data"]},{"type":"text","text":text}]});
    Some(
        McpOutput::from_transport(&transport)
            .map(|content| (text, content))
            .map_err(|error| format!("Error: {error:#}")),
    )
}

fn take_brush_mcp_images(
    value: &mut Value,
) -> Option<std::result::Result<(String, McpOutput), String>> {
    let raw_images = value.as_object_mut()?.remove("__brush_images")?;
    let images = raw_images.as_array()?;
    if images.is_empty() {
        return None;
    }
    let text = serde_json::to_string_pretty(value).unwrap_or_default();
    let mut blocks = Vec::with_capacity(images.len() + 1);
    for img in images {
        let (Some(mime_type), Some(data)) = (
            img.get("mime_type").and_then(Value::as_str),
            img.get("data_base64").and_then(Value::as_str),
        ) else {
            continue;
        };
        blocks.push(json!({
            "type": "image",
            "mimeType": mime_type,
            "data": data
        }));
    }
    if blocks.is_empty() {
        return None;
    }
    blocks.push(json!({"type": "text", "text": text}));
    let transport = json!({"content": blocks});
    Some(
        McpOutput::from_transport(&transport)
            .map(|content| (text, content))
            .map_err(|error| format!("Error: {error:#}")),
    )
}

fn take_computer_use_screenshot(
    tool_name: &str,
    value: &Value,
) -> Option<std::result::Result<(String, McpOutput), String>> {
    if value["is_error"].as_bool() == Some(true) || value["success"].as_bool() != Some(true) {
        return None;
    }
    let path = value["screenshot_path"]
        .as_str()
        .filter(|path| !path.is_empty())?;
    let bytes = std::fs::read(path).ok()?;
    let media_type = crate::runtime::image_media_type_from_bytes(&bytes)
        .or_else(|| value["mime_type"].as_str())?;
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let text = if tool_name == "cua_js" {
        crate::tools::cua_repl::format_cua_result_text(value, false)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "[screenshot attached]".to_owned())
    } else {
        crate::tools::cua_repl::format_computer_control_result_text(value, false)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "[screenshot attached]".to_owned())
    };
    let transport = json!({
        "content": [
            {"type": "image", "mimeType": media_type, "data": encoded},
            {"type": "text", "text": text}
        ]
    });
    Some(
        McpOutput::from_transport(&transport)
            .map(|content| (text, content))
            .map_err(|error| format!("Error: {error:#}")),
    )
}

pub(super) async fn execute_builtin_tool(
    name: &str,
    input: Value,
    cwd: &str,
    provider: &ResolvedProvider,
    event_tx: &mpsc::Sender<EngineEvent>,
    search_config_path: Option<&std::path::Path>,
    skill_shell_active: bool,
    options: super::super::request_options::RequestOptions,
    session: Option<crate::db::session_store::SessionDb>,
) -> Result<Value> {
    let provider = &provider.current()?;
    let web_fetch_proxy = (name == "WebFetch")
        .then(|| configured_web_fetch_proxy(search_config_path))
        .flatten();
    let web_fetch_settings = (name == "WebFetch")
        .then(|| configured_web_fetch_settings(search_config_path))
        .unwrap_or_default();
    if crate::tools::external_agents::is_external_agent(name) {
        let tx = event_tx.clone();
        let agent_type = name.to_owned();
        let progress: crate::tools::external_agents::ProgressCallback = std::sync::Arc::new(
            move |session_id: &str, status: &str, tool_name: Option<&str>| {
                let _ = tx.try_send(EngineEvent::AgentProgress {
                    address: None,
                    session_id: session_id.to_owned(),
                    agent_type: agent_type.clone(),
                    status: status.to_owned(),
                    tool_name: tool_name.map(str::to_owned),
                });
            },
        );
        return crate::tools::external_agents::execute_bound_with_progress(
            name,
            input,
            cwd,
            provider.binding_snapshot().as_deref(),
            Some(progress),
        )
        .await;
    }
    if name == "Bash" && skill_shell_active {
        let input = crate::skills::invocation::shell_input(
            input["command"]
                .as_str()
                .ok_or_else(|| anyhow!("Skill shell command missing"))?,
            input["shell"].as_str(),
        )?;
        let permit = crate::skills::invocation::authorize(input, PermissionResult::Granted, false)?;
        return Ok(
            json!({"stdout":crate::skills::invocation::execute(permit,std::path::Path::new(cwd)).await?,"success":true,"exit_code":0}),
        );
    }
    if let Some(tool) = search_config_path
        .and_then(crate::data_layout::data_root_of)
        .and_then(|root| crate::services::customization::load(root).ok())
        .and_then(|customization| customization.custom_tool(name).cloned())
    {
        return crate::services::customization::run_custom_tool(&tool, &input, cwd).await;
    }
    if name == "PluginRun" {
        let root = search_config_path
            .and_then(crate::data_layout::data_root_of)
            .ok_or_else(|| anyhow!("Plugin storage is unavailable"))?;
        let context = crate::services::ServiceContext::open(
            crate::runtime::RuntimePaths::new(root.to_path_buf())?,
            std::sync::Arc::new(crate::services::EnvironmentCredentials),
        )?;
        let id = input["plugin"]
            .as_str()
            .ok_or_else(|| anyhow!("plugin is required"))?;
        let command = input["command"]
            .as_str()
            .ok_or_else(|| anyhow!("command is required"))?;
        return crate::services::plugins::run(
            &context,
            id,
            command,
            input["input"].clone(),
            std::path::Path::new(cwd),
        )
        .await;
    }
    let web_fetch_data_root = (name == "WebFetch")
        .then(|| search_config_path.and_then(crate::data_layout::data_root_of))
        .flatten();
    if name == "WebFetch"
        && input["prompt"]
            .as_str()
            .is_some_and(|prompt| !prompt.trim().is_empty())
    {
        return Box::pin(web_fetch_with_prompt(
            input,
            provider,
            web_fetch_proxy.as_deref(),
            &web_fetch_settings,
            web_fetch_data_root,
            Some(event_tx.clone()),
            None,
            options.clone(),
            false,
        ))
        .await;
    }
    if name == "ImageGenerate" {
        return crate::tools::image_generation::generate(input, cwd, provider).await;
    }
    if name != "WebSearch" {
        let file = if matches!(name, "Read" | "Edit" | "Write" | "MultiEdit") {
            input["file_path"].as_str().map(str::to_owned)
        } else {
            None
        };
        // File reads and searches are synchronous; a blocking thread lets a batch of them overlap.
        // Read resolves and renders on that blocking thread, and only an
        // authorized PDF continues asynchronously for per-page OCR progress.
        let mut result = if name == "Read" {
            crate::tools::read::execute_bound_async(
                input,
                cwd,
                session.as_ref(),
                event_tx.clone(),
            )
            .await?
        } else if name == "ApplyPatch" {
            crate::tools::apply_patch_tool::execute_bound(input, cwd, session.as_ref())?
        } else if matches!(name, "Glob" | "Grep" | "ListDir") {
            let (name, cwd) = (name.to_owned(), cwd.to_owned());
            let root = search_config_path
                .and_then(crate::data_layout::data_root_of)
                .map(ToOwned::to_owned);
            tokio::task::spawn_blocking(crate::tools::path_scope::carry(move || {
                if name == "ListDir" {
                    crate::tools::execute_tool(&name, input, &cwd)
                } else {
                    crate::tools::search::execute(&name, input, &cwd, root.as_deref())
                }
            }))
            .await??
        } else if name == "WebFetch" {
            crate::tools::execute_web_fetch_async_with_settings(
                input,
                web_fetch_proxy.as_deref(),
                &web_fetch_settings,
                web_fetch_data_root,
                Some(event_tx.clone()),
            )
            .await?
        } else if name == "OcrImage" {
            // The tool reports its stages through the turn's event channel;
            // the task-local leaves the `Tool` trait and every other tool
            // untouched.
            crate::tools::ocr::with_event_sender(
                event_tx.clone(),
                crate::tools::execute_tool_async(name, input, cwd),
            )
            .await?
        } else {
            crate::tools::execute_tool_async(name, input, cwd).await?
        };
        if result["is_error"] == true
            || result["isError"] == true
            || result["success"] == false
            || result["exit_code"].as_i64().is_some_and(|code| code != 0)
        {
            return Err(anyhow!(serde_json::to_string_pretty(&result)?));
        }
        if let Some(file) = file {
            if let Some(feedback) = crate::tools::lsp_passive_feedback(cwd, &file).await {
                if let Some(object) = result.as_object_mut() {
                    object.insert("lsp_diagnostics".into(), feedback);
                } else {
                    result = json!({"result":result,"lsp_diagnostics":feedback});
                }
            }
        }
        return Ok(result);
    }
    if input.get("queries").is_some() {
        return web_search_batch::run(input, |single| {
            search_one(single, provider, event_tx, search_config_path, options.clone())
        })
        .await;
    }
    search_one(input, provider, event_tx, search_config_path, options).await
}

async fn search_one(
    input: Value,
    provider: &ResolvedProvider,
    event_tx: &mpsc::Sender<EngineEvent>,
    search_config_path: Option<&std::path::Path>,
    options: super::super::request_options::RequestOptions,
) -> Result<Value> {
    let domains = input.clone();
    let filter = |result: Result<Value>| {
        result.map(|mut value| {
            crate::tools::filter_search_domains(&mut value, &domains);
            value
        })
    };
    if crate::tools::provider_search::uses_public_search(provider) {
        return filter(crate::tools::execute_public_web_search(input).await);
    }

    let independent;
    let provider = if uses_independent_deepseek_search(provider) {
        independent = independent_search_provider(search_config_path, provider).await?;
        &independent
    } else {
        provider
    };

    let mut trace = RequestTrace::new(json!({
        "id": uuid::Uuid::new_v4().to_string(), "number": 0,
        "startedAt": chrono::Utc::now().timestamp_millis(),
        "model": provider.model.id, "providerId": provider.provider.id,
        "providerName": provider.provider.name, "apiFormat": provider.provider.api_format,
        "source": "web_search", "systemPrompt": null, "systemMessages": [], "tools": [],
        "searchQuery": input["query"]
    }));
    let _ = event_tx
        .send(EngineEvent::RequestSnapshot(trace.started()))
        .await;
    let mut options = options.clone().with_purpose("web_search");
    options.model_request_id = trace.started()["id"].as_str().map(str::to_owned);
    let result = crate::tools::provider_search::search_with_options(input, provider, options).await;
    let snapshot = match &result {
        Ok(value) => {
            trace.observe_openai(&json!({"usage": value["usage"], "model": value["model"], "id": value["response_id"]}));
            trace.mark_completed();
            let mut snapshot = trace.finish("completed", None);
            snapshot["apiFormat"] = value["api_format"].clone();
            if let Some(tokens) = snapshot["totalTokens"].as_f64() {
                crate::metrics::TOKENS_CONSUMED.inc_by(tokens);
            }
            snapshot
        }
        Err(error) => {
            if let Some(response) =
                error.downcast_ref::<crate::tools::provider_search::SearchResponseError>()
            {
                trace.observe_openai(&json!({"usage": response.usage, "model": response.model, "id": response.response_id}));
            }
            let mut snapshot = trace.finish("error", Some(&error.to_string()));
            if let Some(response) =
                error.downcast_ref::<crate::tools::provider_search::SearchResponseError>()
            {
                snapshot["apiFormat"] = json!(response.api_format);
            }
            if let Some(tokens) = snapshot["totalTokens"].as_f64() {
                crate::metrics::TOKENS_CONSUMED.inc_by(tokens);
            }
            snapshot
        }
    };
    let _ = event_tx.send(EngineEvent::RequestSnapshot(snapshot)).await;
    filter(result)
}

impl ToolLoopExecutor {
    pub(super) fn memory_read_only(&self) -> bool {
        self.permission_manager
            .as_ref()
            .is_some_and(|pm| pm.get_mode() == crate::permissions::PermissionMode::PlanMode)
    }

    pub(super) fn memory_target(&self, tool: &str, input: &Value) -> Result<Option<String>> {
        match &self.file_memory {
            Some(memory) => memory.target(tool, input, &self.workspace_cwd),
            None => Ok(None),
        }
    }

    pub(super) fn memory_permission_input(&self, input: &Value, target: &str) -> Value {
        let mut input = input.clone();
        if let Some(memory) = &self.file_memory {
            input["file_path"] = json!(memory.directory.join(target));
        }
        input
    }

    pub(super) async fn run_builtin(
        &self,
        tool_name: &str,
        tool_input: &Value,
        id: &str,
        cwd: &str,
        approved: bool,
    ) -> Result<Value> {
        // Keep the builtin's large future out of the nested per-call capture scopes.
        let run = Box::pin(self.run_builtin_inner_with_id(
            tool_name,
            tool_input,
            Some(id),
            cwd,
            approved,
        ));
        let spill_cap = is_foreground_bash_call(tool_name, tool_input)
            .then_some(crate::tools::bash_spill::DISK_CAP);
        let run = self.retain_command_metadata(tool_name, id, spill_cap, run);
        if matches!(tool_name, "Bash" | "PowerShell" | "Python") {
            crate::tools::background_shell::FOREGROUND_CALL
                .scope(id.to_owned(), run)
                .await
        } else {
            run.await
        }
    }

    pub(super) async fn retain_command_metadata(
        &self,
        tool_name: &str,
        id: &str,
        spill_cap: Option<usize>,
        run: impl std::future::Future<Output = Result<Value>>,
    ) -> Result<Value> {
        let root = self
            .search_config_path
            .as_deref()
            .and_then(crate::data_layout::data_root_of);
        let enabled = model_output::is_shell_result(tool_name) && self.summary_enabled(root);
        let Some(root) = root.filter(|_| enabled || spill_cap.is_some()) else {
            return run.await;
        };
        let run = crate::tools::bash_process::with_capture(run);
        let (result, metadata) = if let Some(cap) = spill_cap {
            use crate::tools::bash_process::CommandMetadata;
            let pending = crate::tools::bash_spill::Pending::new(root, cap);
            let (result, metadata) = pending.scope(run).await;
            let mut metadata = metadata.filter(|_| enabled);
            // Nonzero exits travel through the builtin error path as the same JSON payload.
            let cut = match &result {
                Ok(value) => model_output::bash_needs_spill(value),
                Err(error) => serde_json::from_str(&error.to_string())
                    .ok()
                    .as_ref()
                    .is_some_and(model_output::bash_needs_spill),
            };
            if cut {
                let streams = pending.save();
                if streams.iter().any(Option::is_some) {
                    let capture = match metadata {
                        Some(CommandMetadata::Shell(capture)) => Some(capture),
                        _ => None,
                    };
                    metadata = Some(CommandMetadata::SavedBash { capture, streams });
                }
            }
            (result, metadata)
        } else {
            run.await
        };
        if let Some(metadata) = metadata {
            if let Err(error) = model_output::save_metadata(root, id, &metadata) {
                tracing::debug!(%error, "Could not retain shell capture metadata");
            }
        }
        result
    }

    /// Runs a built-in tool. While a sandboxed command with a domain
    /// allowlist runs, hosts outside the list are put to the user, as in the
    /// reference CLI; "don't ask again" saves a SandboxNetwork(domain:) rule.
    pub(super) async fn run_builtin_inner(
        &self,
        tool_name: &str,
        tool_input: &Value,
        cwd: &str,
        approved: bool,
    ) -> Result<Value> {
        self.run_builtin_inner_with_id(tool_name, tool_input, None, cwd, approved)
            .await
    }

    pub(super) async fn fetch_http_attempt(
        &self,
        input: &Value,
        approved: Option<(&str, bool)>,
    ) -> Result<Value> {
        self.fetch_page_attempt(input, approved, false).await
    }

    pub(super) async fn fetch_page_attempt(
        &self,
        input: &Value,
        approved: Option<(&str, bool)>,
        answer_short_pages: bool,
    ) -> Result<Value> {
        let proxy = configured_web_fetch_proxy(self.search_config_path.as_deref());
        let settings = configured_web_fetch_settings(self.search_config_path.as_deref());
        let data_root = self
            .search_config_path
            .as_deref()
            .and_then(crate::data_layout::data_root_of);
        if !self.raw_web_fetch
            && input["prompt"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
        {
            return Box::pin(web_fetch_with_prompt(
                input.clone(),
                &self.provider.current()?,
                proxy.as_deref(),
                &settings,
                data_root,
                Some(self.event_tx.clone()),
                approved,
                self.openai_client.request_options.clone(),
                answer_short_pages,
            ))
            .await;
        }
        fetch_web_page(
            input.clone(),
            proxy.as_deref(),
            &settings,
            data_root,
            Some(self.event_tx.clone()),
            approved,
        )
        .await
    }

    async fn run_builtin_inner_with_id(
        &self,
        tool_name: &str,
        tool_input: &Value,
        tool_use_id: Option<&str>,
        cwd: &str,
        approved: bool,
    ) -> Result<Value> {
        if tool_name == "Browser" {
            let root = self.search_config_path.as_deref()
                .and_then(crate::data_layout::data_root_of)
                .ok_or_else(|| anyhow!("Browser requires a runtime data directory"))?;
            let session = self.conv_id.as_deref()
                .ok_or_else(|| anyhow!("Browser requires a session"))?;
            let backend = match &self.browser {
                Some(backend) => backend.clone(),
                None => crate::tools::browser::Backend::discover()?,
            };
            return Box::pin(backend.execute(root, session, tool_input)).await.map(Value::String);
        }
        if tool_name == "DeepSeekCode" {
            if let Some(parent) = self.conv_id.as_deref() {
                let root = self
                    .search_config_path
                    .as_deref()
                    .and_then(crate::data_layout::data_root_of)
                    .ok_or_else(|| anyhow!("Runtime directory is unavailable"))?;
                let context = crate::services::session_messages::context(root)?;
                crate::native_engine::child_session::check_delegated_memory(&context, parent)?;
            }
        }
        if tool_name == "WebFetch" && tool_input.get("urls").is_some() {
            return self
                .run_web_fetch_batch(tool_input, tool_use_id.unwrap_or_default(), cwd)
                .await;
        }
        if tool_name == "WebFetch" && is_http_fetch_input(tool_input) {
            return crate::tools::path_scope::with_permissions(
                self.permission_manager.clone(),
                crate::tools::path_scope::approved_auto_call(
                    tool_name,
                    tool_input,
                    cwd,
                    approved,
                    Box::pin(self.run_http_fetch(tool_input, tool_use_id.unwrap_or_default())),
                ),
            )
            .await;
        }
        let mut input = shell_state_input(
            tool_name,
            &self.tool_run_input(tool_name, tool_input),
            &self.workspace_cwd,
            self.search_config_path.as_deref(),
            self.conv_id.as_deref(),
            self.permission_manager
                .as_ref()
                .map(|manager| manager.get_mode())
                .unwrap_or_default(),
        );
        let foreground_bash = is_foreground_bash_call(tool_name, &input);
        let batch_cwd_start = foreground_bash
            .then(|| {
                self.shell_cwd_batch
                    .lock()
                    .ok()
                    .and_then(|guard| guard.as_ref().map(|batch| batch.start_cwd.clone()))
            })
            .flatten();
        if let Some(start_cwd) = batch_cwd_start {
            input["__cwd_start"] = json!(start_cwd);
            input["__cwd_defer_persist"] = json!(true);
        }
        if foreground_bash
            && self
                .shell_cwd_needs_report
                .load(std::sync::atomic::Ordering::Acquire)
        {
            input["__report_cwd"] = json!(true);
        }
        let asker = input
            .get("__sandbox")
            .filter(|_| tool_input["dangerouslyDisableSandbox"] != true)
            .and_then(crate::tools::sandbox::register_asker);
        let edit_session = crate::permissions::PermissionManager::is_file_edit_tool(tool_name)
            .then(|| self.conv_id.clone())
            .flatten();
        let brush_mcp_ctx = if matches!(tool_name, "Bash" | "Monitor") {
            match &self.mcp_registry {
                Some(registry) => match registry.get_all_tools().await {
                    Ok(tools) => crate::tools::brush_mcp::BrushMcpContext::from_tools(
                        registry.clone(),
                        tools,
                        self.conv_id.clone(),
                        std::path::PathBuf::from(cwd),
                    ),
                    Err(err) => {
                        tracing::debug!(%err, "Could not load MCP tools for brush shell");
                        None
                    }
                },
                None => None,
            }
        } else {
            None
        };
        let brush_mcp_handle = brush_mcp_ctx.clone();
        // `dc-todo-read`/`dc-todo-write` follow the TodoWrite tool policy, so a
        // session without TodoWrite cannot reach the list through the shell.
        let brush_todo_ctx = if matches!(tool_name, "Bash" | "Monitor")
            && self.todo_write_available_or_loadable()
        {
            self.search_config_path
                .as_deref()
                .and_then(crate::data_layout::data_root_of)
                .zip(self.conv_id.as_deref())
                .map(|(root, session)| crate::tools::brush_todo::BrushTodoContext {
                    root: root.to_path_buf(),
                    session: session.to_owned(),
                })
        } else {
            None
        };
        // Box the tool body before wrapping it: each task-local scope would
        // otherwise embed the large inner future in its own debug frame.
        let run = Box::pin(execute_builtin_tool(
            tool_name,
            input.clone(),
            cwd,
            &self.provider,
            &self.event_tx,
            self.search_config_path.as_deref(),
            self.skill_shell_active,
            self.openai_client.request_options.clone(),
            self.file_state.session.clone(),
        ));
        let run =
            crate::tools::path_scope::approved_auto_call(tool_name, &input, cwd, approved, run);
        let run = crate::tools::path_scope::with_permissions(self.permission_manager.clone(), run);
        let run = crate::tools::path_scope::with_edit_session(edit_session, run);
        let run = crate::tools::brush_todo::scope(brush_todo_ctx, run);
        let run = crate::tools::brush_mcp::scope(brush_mcp_ctx, run);
        tokio::pin!(run);
        let mut result = if let Some((_guard, mut questions)) = asker {
            loop {
                tokio::select! {
                    result = &mut run => break result,
                    Some((url, reply)) = questions.recv() => {
                        let allowed = Box::pin(self.approve_sandbox_host(&url)).await;
                        let _ = reply.send(allowed);
                    }
                }
            }
        } else {
            run.await
        };
        if let Ok(value) = result.as_mut() {
            if tool_name == "Bash" {
                if let Some(ctx) = &brush_mcp_handle {
                    let images = ctx.take_images();
                    if !images.is_empty() {
                        if let Some(object) = value.as_object_mut() {
                            object.insert("__brush_images".into(), json!(images));
                        }
                    }
                }
            }
            if let Some(Value::String(cwd)) = value
                .as_object_mut()
                .and_then(|object| object.remove(crate::tools::REDUNDANT_CD_FIELD))
            {
                if let Ok(mut slot) = self.shell_redundant_cd.lock() {
                    *slot = Some(cwd);
                }
            }
            if let Some(commit) = value
                .as_object_mut()
                .and_then(|object| object.remove("__cwd_commit"))
            {
                if let Some(tool_use_id) = tool_use_id {
                    if let Ok(mut guard) = self.shell_cwd_batch.lock() {
                        if let Some(batch) = guard.as_mut() {
                            batch.record_from_value(tool_use_id, &commit);
                        }
                    }
                }
            }
        }
        if foreground_bash && result.is_ok() {
            self.shell_cwd_needs_report
                .store(false, std::sync::atomic::Ordering::Release);
        }
        result
    }

    pub(super) async fn task_display_title(&self, name: &str, input: &Value) -> Option<String> {
        if !matches!(name, "TaskOutput" | "TaskGet" | "TaskStop") {
            return None;
        }
        let root =
            crate::data_layout::data_root_of(self.search_config_path.as_ref()?)?.to_path_buf();
        let session = self.conv_id.clone()?;
        let input = input.clone();
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            tokio::task::spawn_blocking(move || {
                crate::tools::tasks::display_title(&root, &session, &input)
            }),
        )
        .await
        .ok()?
        .ok()?
    }

    /// The input a tool runs with: research children fetch pages as text.
    fn tool_run_input(&self, tool_name: &str, tool_input: &Value) -> Value {
        let mut input = tool_input.clone();
        if self.raw_web_fetch && tool_name == "WebFetch" {
            if let Some(fields) = input.as_object_mut() {
                fields.remove("prompt");
            }
        }
        input
    }

    /// Whether a sandboxed Bash command may need to ask about a host; such
    /// calls run in order through this executor, which can ask.
    pub(super) fn sandbox_may_ask(&self) -> bool {
        let Some(root) = self
            .search_config_path
            .as_deref()
            .and_then(crate::data_layout::data_root_of)
        else {
            return false;
        };
        let workspace = std::path::Path::new(&self.workspace_cwd);
        crate::tools::sandbox::effective_policy(
            &crate::tools::sandbox::settings(root, workspace),
            workspace,
            root,
            &[],
            self.permission_manager
                .as_ref()
                .map(|manager| manager.get_mode())
                .unwrap_or_default(),
        )
        .is_some_and(|policy| {
            policy["network_rules"]["restricted"] == true && policy["network"] != false
        })
    }

    /// `url` is the proxy's [`crate::tools::sandbox::HostQuestion`]: its
    /// scheme tells auto mode whether the connection is https.
    pub(super) async fn approve_sandbox_host(&self, url: &str) -> bool {
        let host = reqwest::Url::parse(url)
            .ok()
            .and_then(|url| {
                url.host_str()
                    .map(|host| host.trim_matches(['[', ']']).to_owned())
            })
            .unwrap_or_else(|| url.to_owned());
        let input = json!({"host": host, "url": url});
        let id = uuid::Uuid::new_v4().to_string();
        match self.check_permission("SandboxNetwork", &input, &id).await {
            PermissionResult::Granted => true,
            PermissionResult::Denied(_) => false,
            PermissionResult::RequiresConfirmation(_) => self
                .request_tool_approval("SandboxNetwork", &input, &id)
                .await
                .is_ok(),
        }
    }
}
