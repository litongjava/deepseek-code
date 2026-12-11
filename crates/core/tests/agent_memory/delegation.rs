use deepseek_code_core::{
    native_engine::{
        engine_core::ChatRequest,
        provider_manager::{Provider, ProviderManager},
    },
    runtime::{self, RuntimePaths, SessionStore},
    services::{agents, EnvironmentCredentials, ServiceContext},
};
use serde_json::{json, Value};
use std::sync::Arc;

fn stream(content: Value, finish: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":content,"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]})
    )
}
fn call(id: &str, name: &str, input: Value, index: usize) -> Value {
    json!({"index":index,"id":id,"type":"function","function":{"name":name,"arguments":input.to_string()}})
}

#[tokio::test]
async fn child_uses_real_tools_persists_and_cannot_expand_parent_allowlist() {
    run_case(false, false).await;
}

#[tokio::test]
async fn cancelling_parent_stops_child_shell_and_marks_child_cancelled() {
    run_case(true, false).await;
}

#[tokio::test]
async fn team_run_executes_and_persists_real_child_results() {
    run_case(false, true).await;
}
#[tokio::test]
async fn cancelling_team_run_fails_claim_and_stops_child() {
    run_case(true, true).await;
}

async fn run_case(cancel: bool, team: bool) {
    deepseek_code_core::config::OrchestrationConfig::init_global().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("evidence.txt"), "verified child read").unwrap();
    let workspace = dir.path().to_string_lossy().into_owned();
    let team_id = if team {
        deepseek_code_core::tools::coordination::execute(
            "team",
            json!({"operation":"create","name":"test team","tasks":[{"prompt":"inspect child"}]}),
            &workspace,
        )
        .unwrap()["team_id"]
            .as_str()
            .unwrap()
            .to_owned()
    } else {
        String::new()
    };
    let mock_team = team_id.clone();
    let mock_workspace = workspace.clone();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let captured = seen.clone();
    let app = axum::Router::new().route("/v1/chat/completions", axum::routing::post(move |axum::Json(body):axum::Json<Value>| {
        let workspace = mock_workspace.clone(); let team_id = mock_team.clone(); let captured = captured.clone(); async move {
            captured.lock().unwrap().push(body.clone());
            let messages = body["messages"].as_array().unwrap();
            // Child prompts can contain inherited project/context reminders.
            let child = messages.iter().any(|m| m["role"] == "system" && m["content"].as_str().is_some_and(|text| text.contains("Child session ID:")));
            let has_tools = messages.iter().any(|m| m["role"] == "tool");
            let response = if !child && !has_tools {
                if team { stream(json!({"tool_calls":[call("team-1","team",json!({"operation":"run","team_id":team_id}),0)]}), "tool_calls") }
                else { stream(json!({"tool_calls":[call("delegate-1","Agent",json!({"prompt":"inspect child","agent_type":"general","run_in_background":false}),0)]}), "tool_calls") }
            } else if child && !has_tools && cancel {
                let (shell, command) = if cfg!(windows) { ("powershell", "Set-Content child-started.txt ready; Start-Sleep -Milliseconds 1500; Set-Content child-finished.txt unexpected") } else { ("sh", "echo ready > child-started.txt; sleep 1.5; echo unexpected > child-finished.txt") };
                stream(json!({"tool_calls":[call("shell-1","Bash",json!({"shell":shell,"command":command,"timeout":10_000}),0)]}), "tool_calls")
            } else if child && !has_tools {
                stream(json!({"tool_calls":[call("read-1","Read",json!({"file_path":format!("{workspace}/evidence.txt")}),0),call("write-1","Write",json!({"file_path":format!("{workspace}/forbidden.txt"),"content":"bad"}),1)]}), "tool_calls")
            } else { stream(json!({"content":"completed with evidence"}), "stop") };
            ([("content-type","text/event-stream")], response)
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let paths = RuntimePaths::new(dir.path().into()).unwrap();
    let context = ServiceContext::open(paths.clone(), Arc::new(EnvironmentCredentials)).unwrap();
    let provider: Provider = serde_json::from_value(json!({"id":"local","name":"Local","base_url":format!("http://{addr}"),"api_key":"fixture","api_format":"openai","enabled":true,"models":[{"id":"fixture","name":"Fixture","enabled":true,"max_tokens":1000,"supports_vision":false,"supports_web_search":false}]})).unwrap();
    let manager = Arc::new(tokio::sync::Mutex::new(ProviderManager::in_memory(
        vec![provider],
        dir.path().join("config/providers.json"),
    )));
    let permissions = runtime::default_permissions();
    permissions.set_mode(deepseek_code_core::permissions::PermissionMode::BypassPermissions);
    let engine = runtime::create_engine(
        &paths,
        context.db.clone(),
        manager,
        permissions,
        Arc::new(deepseek_code_core::cache::FileCache::new()),
    );
    let sessions = SessionStore::new(context.db.clone());
    let id = sessions.create(dir.path(), "fixture", "local").unwrap();
    agents::bind(
        &context.db,
        &id,
        &agents::Definition {
            id: "restricted".into(),
            description: "test".into(),
            system_prompt: "Inspect evidence".into(),
            tools: Some(if cancel {
                vec![
                    if team { "team".into() } else { "Agent".into() },
                    "Bash".into(),
                ]
            } else {
                vec![
                    if team { "team".into() } else { "Agent".into() },
                    "Read".into(),
                ]
            }),
            read_only_shell: false,
            legacy: None,
        },
    )
    .unwrap();
    let mut events = engine
        .send_message(ChatRequest {
            max_turns: None,
            response_schema: None,
            conversation_id: id.clone(),
            assistant_message_id: None,
            context_boundary: None,
            messages: vec![json!({"role":"user","content":"Delegate inspection"})],
            model: "fixture".into(),
            provider_id: Some("local".into()),
            effort: None,
            system_prompt: None,
            standalone_frontend: false,
            max_tokens: Some(1000),
            workspace_path: Some(workspace),
            temperature: None,
            top_p: None,
            reasoning_mode: None,
            session_origin: None,
        })
        .await
        .unwrap();
    if cancel {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !dir.path().join("child-started.txt").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        engine.cancel_turn(&id).await;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        assert!(!dir.path().join("child-finished.txt").exists());
        assert!(context.db.conversations().unwrap().iter()
            .filter_map(|row| context.child_progress(&row.id).unwrap())
            .any(|progress|progress["status"]=="cancelled"));

        if team {
            let record = deepseek_code_core::tools::coordination::execute(
                "team",
                json!({"operation":"get","team_id":team_id}),
                dir.path().to_str().unwrap(),
            )
            .unwrap();
            assert_eq!(record["tasks"][0]["status"], "failed");
            assert!(record["tasks"][0]["error"]
                .as_str()
                .unwrap()
                .contains("cancelled"));
        }
        server.abort();
        return;
    }
    let mut delegated = None;
    let mut progress = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while let Some(event) = events.recv().await {
            if let deepseek_code_core::native_engine::tool_loop::EngineEvent::AgentProgress {
                session_id,
                agent_type,
                status,
                tool_name, ..
            } = &event
            {
                progress.push((
                    session_id.clone(),
                    agent_type.clone(),
                    status.clone(),
                    tool_name.clone(),
                ));
            }
            if let deepseek_code_core::native_engine::tool_loop::EngineEvent::ToolUseDone {
                tool_name,
                output,
                is_error,
                ..
            } = event
            {
                if tool_name == "Agent" || tool_name == "team" {
                    assert!(!is_error, "{output}");
                    delegated = Some(serde_json::from_str::<Value>(&output).unwrap());
                }
            }
        }
    })
    .await
    .unwrap();
    let delegated = delegated.unwrap();
    let delegated = if team {
        &delegated["completed_tasks"][0]["result"]
    } else {
        &delegated
    };
    let child_id = delegated["session_id"].as_str().unwrap().to_owned();
    assert_ne!(id, child_id);
    assert!(progress
        .iter()
        .all(|(session, agent, _, _)| session == &child_id && agent == "general"));
    assert_eq!(progress.first().unwrap().2, "started");
    assert_eq!(progress.last().unwrap().2, "completed");
    assert!(progress
        .iter()
        .any(|(_, _, status, tool)| status == "running" && tool.as_deref() == Some("Read")));
    assert!(progress
        .iter()
        .any(|(_, _, status, tool)| status == "tool_completed" && tool.as_deref() == Some("Read")));
    assert!(progress
        .iter()
        .any(|(_, _, status, tool)| status == "tool_failed" && tool.as_deref() == Some("Write")));

    assert!(!dir.path().join("forbidden.txt").exists());
    let definition = agents::for_session(&context.db, &child_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        definition.tools.unwrap(),
        [if team { "team" } else { "Agent" }, "Read"]
    );
    let rows = context.db.open_session(&child_id).unwrap().read(|r|r.messages()).unwrap();
    let mut results = Vec::new();
    for row in rows {
        results.extend(
            context.db.open_session(&child_id).unwrap().read(|r|r.tools(&row.id)).unwrap(),
        );
    }
    assert!(results.iter().any(|r| r.name == "Read"
        && !r.is_error
        && r.output.as_deref().unwrap().contains("verified child read")));
    assert!(results.iter().any(|r| r.name == "Write" && r.is_error));
    assert_eq!(
        context
            .child_progress(&child_id)
            .unwrap()
            .unwrap()["status"],
        "completed"
    );
    if team {
        let record = deepseek_code_core::tools::coordination::execute(
            "team",
            json!({"operation":"get","team_id":team_id}),
            dir.path().to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(record["tasks"][0]["status"], "completed");
        assert!(record["tasks"][0]["result"]
            .as_str()
            .unwrap()
            .contains("completed with evidence"));
    }
    assert_eq!(seen.lock().unwrap().len(), 4);
    server.abort();
}

/// The main session can fetch directly or delegate. Delegation without
/// run_in_background returns in the same turn with only WebFetch in the child.
#[tokio::test]
async fn web_fetch_agent_gets_only_web_fetch_and_answers_in_the_same_turn() {
    deepseek_code_core::config::OrchestrationConfig::init_global().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(bool, Vec<String>)>::new()));
    let captured = seen.clone();
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
            let captured = captured.clone();
            async move {
                let messages = body["messages"].as_array().unwrap();
                let child = headers.contains_key("x-parent-session-id");
                let names = body["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|tool| tool["function"]["name"].as_str().map(String::from))
                    .collect();
                captured.lock().unwrap().push((child, names));
                let response = if child {
                    stream(json!({"content":"page answer"}), "stop")
                } else if messages.iter().any(|m| m["role"] == "tool") {
                    stream(json!({"content":"done"}), "stop")
                } else {
                    stream(json!({"tool_calls":[call("fetch-1","Agent",json!({"description":"Read a page","prompt":"Read https://example.com/ and give its title","subagent_type":"web-fetch"}),0)]}), "tool_calls")
                };
                ([("content-type", "text/event-stream")], response)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let paths = RuntimePaths::new(dir.path().into()).unwrap();
    let context = ServiceContext::open(paths.clone(), Arc::new(EnvironmentCredentials)).unwrap();
    let provider: Provider = serde_json::from_value(json!({"id":"local","name":"Local","base_url":format!("http://{addr}"),"api_key":"fixture","api_format":"openai","enabled":true,"models":[{"id":"fixture","name":"Fixture","enabled":true,"max_tokens":1000,"supports_vision":false,"supports_web_search":false}]})).unwrap();
    let manager = Arc::new(tokio::sync::Mutex::new(ProviderManager::in_memory(
        vec![provider],
        dir.path().join("config/providers.json"),
    )));
    let permissions = runtime::default_permissions();
    permissions.set_mode(deepseek_code_core::permissions::PermissionMode::BypassPermissions);
    let engine = runtime::create_engine(
        &paths,
        context.db.clone(),
        manager,
        permissions,
        Arc::new(deepseek_code_core::cache::FileCache::new()),
    );
    let id = SessionStore::new(context.db.clone())
        .create(dir.path(), "fixture", "local")
        .unwrap();
    let mut events = engine
        .send_message(ChatRequest {
            max_turns: None,
            response_schema: None,
            conversation_id: id,
            assistant_message_id: None,
            context_boundary: None,
            messages: vec![json!({"role":"user","content":"What is the title of example.com?"})],
            model: "fixture".into(),
            provider_id: Some("local".into()),
            effort: None,
            system_prompt: None,
            standalone_frontend: false,
            max_tokens: Some(1000),
            workspace_path: Some(dir.path().to_string_lossy().into_owned()),
            temperature: None,
            top_p: None,
            reasoning_mode: None,
            session_origin: None,
        })
        .await
        .unwrap();
    let mut answer = None;
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while let Some(event) = events.recv().await {
            if let deepseek_code_core::native_engine::tool_loop::EngineEvent::ToolUseDone {
                tool_name,
                output,
                is_error,
                ..
            } = event
            {
                assert_eq!(tool_name, "Agent");
                assert!(!is_error, "{output}");
                answer = Some(output);
            }
        }
    })
    .await
    .unwrap();
    server.abort();
    let answer = answer.expect("an Agent result");
    assert!(answer.contains("page answer"), "{answer}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.iter().map(|(child, _)| *child).collect::<Vec<_>>(), [false, true, false]);
    let (_, main) = seen.iter().find(|(child, _)| !child).unwrap();
    assert!(main.contains(&"Agent".to_owned()), "{main:?}");
    assert!(main.contains(&"WebFetch".to_owned()), "{main:?}");
    let (_, child) = seen.iter().find(|(child, _)| *child).unwrap();
    assert_eq!(child, &["WebFetch"]);
}
