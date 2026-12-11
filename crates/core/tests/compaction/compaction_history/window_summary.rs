use super::*;

#[path = "../../support/session_sql.rs"]
mod session_sql;
use deepseek_code_core::db::message_repo;
use deepseek_code_core::native_engine::token_counter::TokenCounter;
use deepseek_code_core::native_engine::tool_loop::EngineEvent;
use session_sql::FixtureSql;

const NOTICE: &str = "<task-notification>\n<task-id>deploy</task-id>\n<status>pending</status>\n<summary>Wait for the signed package</summary>\n</task-notification>";

fn append_evidence(f: &Fixture) -> anyhow::Result<()> {
    f.append("user", "Investigate prior breakage");
    let msg = f.store.append(&f.id, "assistant", "")?;
    for (id, name, args, output, failed) in [
        ("local-failure", "Bash", json!({"command":"build --release"}),
            "exit code 17\nerror: missing local crate", true),
        ("json-failure", "Bash", json!({"command":"build next"}),
            "{\"exit_code\":19,\"stderr\":\"line one\\nmissing dependency\"}\nHook finished", false),
        ("failed-read", "Read", json!({"file_path":"broken/文件.txt"}),
            r#"Error: {"content":"permission denied\ntry a different file"}"#, true),
        ("todo", "TodoRead", json!({}), r#"{"todos":[{"content":"Rerun linker Ω","status":"in_progress"},{"content":"Obsolete entry","status":"completed"}]}"#, false),
        ("launched", "Bash", json!({"command":"builder"}), r#"{"task_id":"build-1","status":"running"}"#, false),
        ("still-running", "Bash", json!({"command":"builder"}), r#"{"task_id":"build-2","status":"running"}"#, false),
        ("success", "Read", json!({"file_path":"notes.md"}), "exit code 17\nerror: this is file content", false),
        ("check", "Bash", json!({"command":"cargo check"}), r#"{"exit_code":0}"#, false),
    ].into_iter() {
        f.store.db.shard_sql(&f.id, |c| message_repo::insert_tool_call(
            c, id, &msg, name, Some(&args.to_string()), Some(output), failed, 0))??;
    }
    f.store.append_prompt(&f.id, NOTICE, "task_notification")?;
    Ok(())
}

fn boundary(f: &Fixture) -> anyhow::Result<String> {
    f.store.db.shard_sql(&f.id, |c| -> anyhow::Result<_> {
        Ok(message_repo::get_messages_by_conversation(c, &f.id)?
            .into_iter()
            .rev()
            .find(|row| row.is_compact_boundary)
            .expect("committed boundary")
            .content)
    })?
}

fn fill_window(f: &Fixture) -> anyhow::Result<usize> {
    for i in 0..8 {
        let padding = if i == 0 {
            "word ".repeat(28_000)
        } else {
            String::new()
        };
        f.append("user", &format!("Question {i} {padding}"));
        f.append("assistant", "Observed.");
    }
    f.store.append_prompt(&f.id, "Continue", "typed")?;
    let history = f.store.model_history(&f.id, &f.provider.api_format)?;
    Ok(TokenCounter::estimate(&history))
}

async fn apply_pressure(f: &mut Fixture) -> anyhow::Result<()> {
    f.provider.models[0].context_window = Some((fill_window(f)? + 6000) as u32);
    let shard = f.store.db.open_session(&f.id)?;
    let (messages, boundary) = shard.read(|r| r.model_history(&f.provider.api_format))?;
    let request = serde_json::from_value(json!({"conversation_id":f.id, "messages":messages,
        "context_boundary":boundary, "system_prompt":"Custom session instructions",
        "model":"model", "provider_id":"fixture", "workspace_path":f.root.path()}))?;
    let mut events = f.engine().send_message_with_history(request, false).await?;
    let mut completions = Vec::new();
    while let Some(event) = events.recv().await {
        match event {
            EngineEvent::Error(text) => panic!("{text}"),
            EngineEvent::CompactionCompleted(report) => {
                completions.push(report.notice().join("\n"))
            }
            _ => {}
        }
    }
    let report = shard
        .read(|r| {
            r.compaction_notice(
                &r.messages()?
                    .into_iter()
                    .rev()
                    .find(|row| row.is_compact_boundary)
                    .unwrap()
                    .id,
            )
        })?
        .unwrap();
    assert_eq!(completions, [report.notice().join("\n")]);
    Ok(())
}

#[tokio::test]
async fn durable_pressure_summary_retains_failure_and_unfinished_evidence() -> anyhow::Result<()> {
    for api in ["openai", "anthropic"] {
        let mut f = Fixture::new(128_000).await;
        f.provider.api_format = serde_json::from_value(json!(api))?;
        append_evidence(&f)?;
        apply_pressure(&mut f).await?;
        let text = boundary(&f)?;
        let (_, sections) = text.split_once("### Completed\n").unwrap();
        let (completed, sections) = sections.split_once("### Verified\n").unwrap();
        let (verified, sections) = sections.split_once("### Remaining\n").unwrap();
        let (remaining, failed) = sections.split_once("### Not done\n").unwrap();
        assert!(completed.contains("Read notes.md"));
        assert_eq!(verified.trim(), "- Bash cargo check");
        assert!(remaining.contains("Rerun linker Ω") && remaining.contains(NOTICE));
        assert!(
            remaining.contains("Bash builder (task build-1)")
                && remaining.contains("Bash builder (task build-2)")
        );
        assert!(!text.contains("Obsolete entry"));
        for evidence in [
            "Bash build --release",
            "exit code 17\nerror: missing local crate",
            "Bash build next (exit code 19)",
            "line one\nmissing dependency",
            "Hook finished",
            "Read broken/文件.txt",
            "permission denied\ntry a different file",
        ] {
            assert!(failed.contains(evidence), "{api}: {evidence}\n{text}");
        }
        assert!(!failed.contains("notes.md"));
        assert_eq!(
            f.requests.lock().unwrap().len(),
            1,
            "only the ordinary request"
        );
        assert!(f.requests.lock().unwrap()[0]
            .to_string()
            .contains("error: missing local crate"));
        // Reopen through the normal entry point with another full prefix.
        // A newer todo snapshot retires only the todo, while the earlier
        // failure and independent notification survive the second commit.
        f.append("user", "Finish the linker work");
        let msg = f.store.append(&f.id, "assistant", "")?;
        f.store.db.shard_sql(&f.id, |c| {
            message_repo::insert_tool_call(
                c,
                "finish-todo",
                &msg,
                "TodoWrite",
                Some(r#"{"todos":[]}"#),
                Some(r#"{"todos":[]}"#),
                false,
                0,
            )
        })??;
        f.store.append_prompt(&f.id, "<task-notification>\n<task-id>build-1</task-id>\n<status>completed</status>\n</task-notification>", "task_notification")?;
        apply_pressure(&mut f).await?;
        let next = boundary(&f)?;
        assert_ne!(next, text);
        assert_eq!(next.matches("### Not done").count(), 1);
        assert!(next.contains("error: missing local crate") && next.contains(NOTICE));
        assert!(!next.contains("Rerun linker Ω"));
        let remaining = next
            .split_once("### Remaining\n")
            .unwrap()
            .1
            .split_once("### Not done\n")
            .unwrap()
            .0;
        assert!(
            !remaining.contains("build-1") && remaining.contains("Bash builder (task build-2)")
        );
        f.finish().await;
    }
    Ok(())
}

#[tokio::test]
async fn provider_summary_keeps_the_provider_answer() -> anyhow::Result<()> {
    let f = Fixture::new(128_000).await;
    append_evidence(&f)?;
    f.append("assistant", "Waiting for the package.");
    f.compact().await?;
    assert_eq!(
        boundary(&f)?.lines().skip(1).collect::<Vec<_>>(),
        ["Pending work is recorded."]
    );
    let body = f.requests.lock().unwrap()[0].to_string();
    for field in [
        "build --release",
        "missing local crate",
        "Rerun linker Ω",
        "Completed / Verified / Remaining / Not done",
    ] {
        assert!(body.contains(field), "{field}");
    }
    f.finish().await;
    Ok(())
}

#[tokio::test]
async fn oversized_required_item_keeps_the_original_window() -> anyhow::Result<()> {
    let mut f = Fixture::new(128_000).await;
    f.append("user", "Track an outstanding item");
    let msg = f.store.append(&f.id, "assistant", "")?;
    let item = format!("{} still pending", "長".repeat(6000));
    let output = json!({"todos":[{"status":"pending","content":item}]}).to_string();
    f.store.db.shard_sql(&f.id, |c| {
        message_repo::insert_tool_call(
            c,
            "large-todo",
            &msg,
            "TodoRead",
            Some("{}"),
            Some(&output),
            false,
            0,
        )
    })??;
    // Measure the full ordinary request (including this host's tool catalog)
    // before testing either side of the input limit with compaction enabled.
    use deepseek_code_core::db::session_store::settings::{Preferences, PREFERENCES};
    use deepseek_code_core::native_engine::request_context::ContextUsage;
    fill_window(&f)?;
    let shard = f.store.db.open_session(&f.id)?;
    shard.write(|w| {
        w.set_setting(
            PREFERENCES,
            &Preferences {
                autocompact_off: true,
                ..Default::default()
            },
        )
    })?;
    f.send_normal(None).await;
    shard.write(|w| w.set_setting(PREFERENCES, &Preferences::default()))?;
    let tool_content = |request: &Value| {
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool")
            .unwrap()["content"]
            .clone()
    };
    let ordinary = f.requests.lock().unwrap()[0].clone();
    let before = tool_content(&ordinary);
    assert!(before.as_str().unwrap().contains("still pending"));
    let input = ContextUsage::from_body("openai-completions", &ordinary, None, 0)
        .estimated_input_tokens
        .expect("fully measurable text request");
    let limit = u32::try_from(input)? + f.provider.models[0].max_tokens.unwrap();
    for (window, fits) in [(limit - 512, false), (limit + 512, true)] {
        f.provider.models[0].context_window = Some(window);
        let request: ChatRequest = serde_json::from_value(json!({
            "conversation_id":f.id, "messages":f.store.model_history(&f.id,&f.provider.api_format)?,
            "model":"model", "provider_id":"fixture", "workspace_path":f.root.path(),
            "system_prompt":"Custom session instructions",
        }))?;
        let mut events = f.engine().send_message_with_history(request, false).await?;
        let mut diagnostics = Vec::new();
        while let Some(event) = events.recv().await {
            use deepseek_code_core::native_engine::tool_loop::EngineEvent;
            match event {
                EngineEvent::Error(text) => {
                    assert!(!fits, "{text}");
                    diagnostics.push(text);
                }
                EngineEvent::CompactionNotice(text) => diagnostics.push(text),
                _ => {}
            }
        }
        assert!(
            diagnostics
                .iter()
                .any(|s| s.contains("Required summary evidence exceeds")),
            "{diagnostics:?}"
        );
        assert_eq!(f.requests.lock().unwrap().len(), 1 + usize::from(fits));
        let count = f.store.db.shard_sql(&f.id, |c| {
            c.query_row(
                "SELECT count(*) FROM deepseek_code_messages WHERE is_compact_boundary",
                [],
                |r| r.get::<_, i64>(0),
            )
        })??;
        assert_eq!(count, 0);
    }
    {
        let requests = f.requests.lock().unwrap();
        let after = requests.last().unwrap();
        assert_eq!(tool_content(after), before);
        assert!(after.to_string().contains("Question 0"));
    }
    let stored: String = f.store.db.shard_sql(&f.id, |c| {
        c.query_row(
            "SELECT output FROM deepseek_code_tool_calls WHERE id='large-todo'",
            [],
            |r| r.get(0),
        )
    })??;
    assert_eq!(stored, output);
    f.finish().await;
    Ok(())
}

#[tokio::test]
async fn leased_history_keeps_unsaved_results_across_local_compaction_cooldown(
) -> anyhow::Result<()> {
    use deepseek_code_core::db::session_store::settings::{Preferences, PREFERENCES};
    use deepseek_code_core::native_engine::request_context::ContextUsage;
    use deepseek_code_core::native_engine::tool_loop::EngineEvent;
    use deepseek_code_core::services::customization::{self, Customization, ToolLoading};

    let mut f = Fixture::new(128_000).await;
    let mut config = Customization::default();
    for name in ["TaskCreate", "TaskList"] {
        config.tool_loading.insert(
            name.into(),
            ToolLoading {
                enabled: true,
                on_demand: true,
            },
        );
    }
    customization::save(&f.paths.data_dir, &config, &[])?;
    f.provider.api_format = serde_json::from_value(json!("anthropic"))?;
    f.append("user", "Investigate the builds");
    let msg = f.store.append(&f.id, "assistant", "")?;
    // The summary reads the model's copy of each failure, which is shorter than
    // the stored output, so enough failures are needed to exceed its budget.
    for n in 0..60 {
        let detail = format!("error: build {n} {}", "x".repeat(1500));
        f.store.db.shard_sql(&f.id, |db| {
            message_repo::insert_tool_call(
                db,
                &format!("build-{n}"),
                &msg,
                "Bash",
                Some(r#"{"command":"build"}"#),
                Some(&detail),
                true,
                n,
            )
        })??;
    }
    fill_window(&f)?;
    // The Feishu entry point supplies admitted history and its lease, with no
    // assistant_message_id. Measure that request including this host's tools.
    let shard = f.store.db.open_session(&f.id)?;
    let lease = Arc::new(shard.acquire_execution()?);
    let (messages, boundary) = shard.read(|r| r.model_history(&f.provider.api_format))?;
    let request: ChatRequest = serde_json::from_value(
        json!({"conversation_id":f.id, "messages":messages,
        "context_boundary":boundary, "assistant_message_id":null, "model":"model","provider_id":"fixture",
        "workspace_path":f.root.path()}),
    )?;
    shard.write(|w| {
        w.set_setting(
            PREFERENCES,
            &Preferences {
                autocompact_off: true,
                ..Default::default()
            },
        )
    })?;
    let mut probe = f
        .engine()
        .send_message_with_lease(request.clone(), false, lease.clone())
        .await?;
    while let Some(event) = probe.recv().await {
        assert!(!matches!(event, EngineEvent::Error(_)), "{event:?}");
    }
    shard.write(|w| w.set_setting(PREFERENCES, &Preferences::default()))?;
    let usage = {
        let measured = f.requests.lock().unwrap();
        assert_eq!(measured.len(), 1);
        ContextUsage::from_body("anthropic-messages", &measured[0], None, 0)
    };
    let input = usage
        .estimated_input_tokens
        .expect("measurable ordinary request");
    let reserve = usage.sent_output_reserve.expect("Anthropic max_tokens");
    // Leave input room for the four small live results as well as the output reserve.
    f.provider.models[0].context_window = Some(u32::try_from(input + 2_048 + reserve)?);

    // Make four calls so request five crosses the retry boundary with a live
    // suffix. None of these steps has an assistant segment to flush.
    let live_requests = Arc::new(Mutex::new(Vec::new()));
    let requests = live_requests.clone();
    let app = Router::new().fallback(post(move |Json(body): Json<Value>| {
        let mut requests = requests.lock().unwrap();
        let step = requests.len();
        requests.push(body);
        let frames = if step < 4 {
            let (name, input) = if step == 0 {
                ("TaskCreate", json!({"subject":"Release package","description":"Verify package"}))
            } else {
                ("TaskList", json!({}))
            };
            vec![
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":format!("live-{step}"),"name":name,"input":{}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":input.to_string()}}),
            ]
        } else {
            vec![json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Finished"}})]
        };
        let events = std::iter::once(json!({"type":"message_start","message":{"id":"m","usage":{"input_tokens":100}}}))
            .chain(frames)
            .chain([json!({"type":"content_block_stop","index":0}),json!({"type":"message_delta","delta":{"stop_reason":if step<4 {"tool_use"} else {"end_turn"}},"usage":{"output_tokens":8}}),json!({"type":"message_stop"})]);
        let body: String = events.map(|e| format!("data: {e}\n\n")).collect();
        async move { ([("content-type", "text/event-stream")], body) }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    f.provider.base_url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut events = f
        .engine()
        .send_message_with_lease(request, true, lease)
        .await?;
    let mut deferred = false;
    while let Some(event) = events.recv().await {
        match event {
            EngineEvent::Error(message) => panic!("{message}"),
            EngineEvent::CompactionNotice(message) => {
                deferred |= message.contains("Required summary evidence exceeds")
            }
            _ => {}
        }
    }
    assert!(deferred);
    let tasks = deepseek_code_core::tools::tasks::execute_for_session(
        "TaskList",
        json!({}),
        &f.paths.data_dir,
        &f.id,
    )?;
    let tasks = tasks["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["subject"], "Release package");
    let id = tasks[0]["id"].as_str().unwrap();
    {
        let requests = live_requests.lock().unwrap();
        assert_eq!(requests.len(), 5);
        for (step, request) in requests.iter().enumerate().skip(1) {
            let results: Vec<_> = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|m| m["content"].as_array().into_iter().flatten())
                .filter(|b| {
                    b["type"] == "tool_result"
                        && b["tool_use_id"].as_str().unwrap().starts_with("live-")
                })
                .collect();
            assert_eq!(results.len(), step);
            for (n, result) in results.iter().enumerate() {
                assert_eq!(result["tool_use_id"], format!("live-{n}"));
                assert!(result["content"].to_string().contains(id));
            }
        }
    }
    server.abort();
    f.finish().await;
    Ok(())
}

#[tokio::test]
async fn local_summary_carries_pending_handles_and_confirmed_terminal_evidence(
) -> anyhow::Result<()> {
    use deepseek_code_core::tools::tasks::{execute_for_session, execute_for_session_async};

    let mut f = Fixture::new(128_000).await;
    f.append("user", "Check the outstanding jobs");
    let message = f.store.append(&f.id, "assistant", "")?;
    let mut order = 0;
    let mut record = |id, name, output: Value, failed| -> anyhow::Result<()> {
        f.store.db.shard_sql(&f.id, |db| {
            message_repo::insert_tool_call(
                db,
                id,
                &message,
                name,
                Some("{}"),
                Some(&output.to_string()),
                failed,
                order,
            )
        })??;
        order += 1;
        Ok(())
    };
    for (name, key, id) in [
        ("Agent", "agent_id", "agent-handle-23"),
        ("Workflow", "task_id", "workflow-handle-24"),
        ("ToolScript", "task_id", "script-handle-25"),
    ] {
        record(id, name, json!({"status":"running",key:id}), false)?;
    }

    let task = |name, args| execute_for_session(name, args, &f.paths.data_dir, &f.id);
    let ordinary = task("TaskCreate", json!({"subject":"Retire release task"}))?;
    record("created", "TaskCreate", ordinary.clone(), false)?;
    let stopped = task("TaskStop", json!({"task_id":ordinary["id"]}))?;
    assert_eq!(stopped["record_cancelled"], true);
    record("stopped", "TaskStop", stopped, false)?;

    let script = task(
        "TaskCreate",
        json!({"subject":"Interrupted script","metadata":{"toolscript_job":true}}),
    )?;
    let id = script["id"].as_str().unwrap();
    record(
        "abandoned",
        "ToolScript",
        json!({"status":"running","task_id":id}),
        false,
    )?;
    let dir = f.paths.data_dir.join("tasks/toolscript-jobs").join(id);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("state.json"), json!({"id":id,"kind":"toolscript","session":f.id,"parent_tool_use_id":"abandoned","status":"running","started_ms":0,"calls_started":1,"calls_succeeded":0}).to_string())?;
    let recovered =
        execute_for_session_async("TaskGet", json!({"task_id":id}), &f.paths.data_dir, &f.id)
            .await?;
    assert_eq!(recovered["termination"], "owner_lost");
    let error = recovered["error"].as_str().unwrap().to_owned();
    record("recovered", "TaskGet", recovered, false)?;
    record(
        "github",
        "GitHub",
        json!({"exit_code":4,"is_error":true,"stderr":"authentication required"}),
        true,
    )?;

    apply_pressure(&mut f).await?;
    let text = boundary(&f)?;
    let (completed, sections) = text.split_once("### Remaining\n").unwrap();
    let (remaining, failed) = sections.split_once("### Not done\n").unwrap();
    let wire = f.requests.lock().unwrap()[0].to_string();
    for (name, id) in [
        ("Agent", "agent-handle-23"),
        ("Workflow", "workflow-handle-24"),
        ("ToolScript", "script-handle-25"),
    ] {
        assert!(!completed.lines().any(|line| line == format!("- {name}")));
        assert!(remaining.contains(id) && wire.contains(id));
    }
    assert!(!remaining.contains(ordinary["id"].as_str().unwrap()) && !remaining.contains(id));
    assert!(failed.contains(&error) && wire.contains(&error));
    assert!(failed.contains("GitHub (exit code 4)") && failed.contains("authentication required"));
    f.finish().await;
    Ok(())
}

#[tokio::test]
async fn provider_summary_preserves_the_complete_archived_running_agent_result(
) -> anyhow::Result<()> {
    let f = Fixture::new(128_000).await;
    f.store.append_prompt(&f.id, "Delegate review", "typed")?;
    let m = f.store.append(&f.id, "assistant", "")?;
    let stored = json!({"agent_id":"agent-handle-23","status":"running","description":"Check release ".repeat(100)}).to_string();
    for (id, name, body) in [
        ("running-agent", "Agent", stored.clone()),
        ("ordinary-control", "Example", "text ".repeat(290)),
    ] {
        f.store.db.shard_sql(&f.id, |c| {
            message_repo::insert_tool_call(c, id, &m, name, Some("{}"), Some(&body), false, 0)
        })??;
    }
    for i in 0..14 {
        f.store
            .append_prompt(&f.id, &format!("Next {i}"), "typed")?;
        f.append("assistant", "Answered.");
    }
    f.store.append_prompt(&f.id, "Continue", "typed")?;
    f.compact().await?;
    {
        let requests = f.requests.lock().unwrap();
        let rows = requests[0]["messages"].as_array().unwrap();
        let output = |id| {
            rows.iter()
                .find(|row| row["role"] == "tool" && row["tool_call_id"] == id)
                .unwrap()["content"]
                .as_str()
                .unwrap()
        };
        assert_eq!(output("running-agent"), stored);
        assert!(output("ordinary-control").contains("use ContextSearch"));
    }
    f.finish().await;
    Ok(())
}
