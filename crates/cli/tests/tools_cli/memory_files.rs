//! File memories through actual CLI requests and tools, both supported protocols.
#[cfg(unix)]
#[path = "removed_add_dir.rs"]
mod removed_add_dir;
#[path = "removed_workspace.rs"]
mod removed_workspace;
#[path = "../support/tool_loading.rs"]
mod tool_loading;
use axum::{extract::State, routing::post, Json, Router};
use deepseek_code_core::{
    runtime::RuntimePaths,
    services::{memory_files::FileMemory, EnvironmentCredentials, ServiceContext},
};
use serde_json::{json, Value};
use std::{
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
struct Mock {
    protocol: &'static str,
    calls: Vec<(&'static str, Value)>,
    requests: Mutex<Vec<Value>>,
}
struct Server(tokio::task::JoinHandle<()>);
impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[test]
fn listing_an_authored_index_without_topics_preserves_all_39_bytes() {
    use std::{fs, path::Path, process::Command};
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("ws");
    let data = root.path().join("data");
    fs::create_dir(&workspace).unwrap();
    let files = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_dcl"))
            .arg("--data-dir")
            .arg(&data)
            .arg("-C")
            .arg(&workspace)
            .args(["memory", "files"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let empty = files(&["list"]);
    let dir = Path::new(empty["directory"].as_str().unwrap());
    assert!(!dir.exists());
    fs::create_dir_all(dir).unwrap();
    let index = dir.join("MEMORY.md");
    let authored = b"Use the reviewed deployment checklist.\n";
    assert_eq!(authored.len(), 39);
    fs::write(&index, authored).unwrap();
    let listed = files(&["list"]);
    assert_eq!(fs::read(&index).unwrap(), authored);
    assert_eq!(listed["index"], std::str::from_utf8(authored).unwrap());
    assert_eq!(listed["generation"], 0);
    assert!(!data.join("data/memory/state").exists());

    fs::write(dir.join("topic.md"), note("Topic", "body")).unwrap();
    let preview = files(&["repair"]);
    assert_eq!(preview["before"], listed["index"]);
    assert!(preview["after"]
        .as_str()
        .unwrap()
        .contains("[Topic](topic.md)"));
    assert_eq!(fs::read(&index).unwrap(), authored);
    assert!(!data.join("data/memory/state").exists());
    let applied = files(&[
        "repair",
        "--confirm",
        preview["confirmation"].as_str().unwrap(),
    ]);
    assert_eq!(applied["applied"], true);
    assert_eq!(
        fs::read_to_string(index).unwrap(),
        preview["after"].as_str().unwrap()
    );
}
#[test]
fn startup_indexes_before_input_follow_scope_switches_and_skip_observers() {
    use deepseek_code_core::services::{memory_files, session_messages::ExecutionLease};
    use std::{fs, process::Command};
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    fs::create_dir(&workspace).unwrap();
    let paths = RuntimePaths::new(temp.path().join("data")).unwrap();
    let context = ServiceContext::open(paths.clone(), Arc::new(EnvironmentCredentials)).unwrap();
    let project = FileMemory::workspace(&context, &workspace).unwrap().directory;
    let id = uuid::Uuid::new_v4().to_string();
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_dcl"))
            .current_dir(&workspace)
            .arg("--data-dir").arg(&paths.data_dir)
            .arg("--init-only").args(args).stdin(Stdio::null()).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    };
    let mut config = memory_files::config(&context).unwrap();
    config.session_enabled = false;
    memory_files::save_config(&context, &config).unwrap();
    run(&["--session-id", &id]);
    let shard = context.db.open_session(&id).unwrap();
    let session = shard.memory_directory();
    assert_eq!(fs::read(project.join("MEMORY.md")).unwrap(), b"");
    assert!(!session.exists());
    fs::remove_file(project.join("MEMORY.md")).unwrap();
    config.project_enabled = false;
    config.session_enabled = true;
    memory_files::save_config(&context, &config).unwrap();
    run(&["--resume", &id, "--permission-mode", "plan"]);
    assert!(!session.exists());
    let lease = ExecutionLease::acquire(&paths.data_dir, shard.incarnation()).unwrap().unwrap();
    run(&["--resume", &id]);
    assert!(!session.exists());
    drop(lease);
    run(&["--resume", &id]);
    assert!(!project.join("MEMORY.md").exists());
    assert_eq!(fs::read(session.join("MEMORY.md")).unwrap(), b"");
    config.project_enabled = true;
    memory_files::save_config(&context, &config).unwrap();
    for dir in [&session, &project] {
        fs::write(dir.join("MEMORY.md"), b"authored\r\n").unwrap();
        fs::write(dir.join("topic.md"), b"keep").unwrap();
    }
    run(&["--resume", &id]);
    for dir in [&session, &project] {
        assert_eq!(fs::read(dir.join("MEMORY.md")).unwrap(), b"authored\r\n");
        assert_eq!(fs::read(dir.join("topic.md")).unwrap(), b"keep");
    }
}

async fn respond(
    State(mock): State<Arc<Mock>>,
    Json(body): Json<Value>,
) -> impl axum::response::IntoResponse {
    let step = {
        let mut requests = mock.requests.lock().unwrap();
        let step = requests.len();
        requests.push(body);
        step
    };
    let call = mock.calls.get(step);
    let id = format!("memory-call-{step}");
    let events = if mock.protocol == "openai" {
        vec![
            json!({"choices":[{"index":0,"delta":match call {Some((name,input))=>json!({"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":input.to_string()}}]}),None=>json!({"content":"verified"})},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":if call.is_some(){"tool_calls"}else{"stop"}}]}),
        ]
    } else {
        let mut events = vec![
            json!({"type":"message_start","message":{"id":"msg-memory","type":"message","role":"assistant","model":"fixture","content":[],"usage":{"input_tokens":10,"output_tokens":0}}}),
        ];
        if let Some((name, input)) = call {
            events.push(json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}));
            events.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":input.to_string()}}));
        } else {
            events.push(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}));
            events.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"verified"}}));
        }
        events.extend([json!({"type":"content_block_stop","index":0}),json!({"type":"message_delta","delta":{"stop_reason":if call.is_some(){"tool_use"}else{"end_turn"}},"usage":{"output_tokens":10}}),json!({"type":"message_stop"})]);
        events
    };
    let mut stream = events
        .into_iter()
        .map(|e| format!("data: {e}\n\n"))
        .collect::<String>();
    if mock.protocol == "openai" {
        stream.push_str("data: [DONE]\n\n");
    }
    ([("content-type", "text/event-stream")], stream)
}
fn note(name: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: 中文测试 fixture preferences\nmetadata:\n  type: user\n---\n{body}\n")
}
fn cli_command(
    root: &std::path::Path,
    workspace: &std::path::Path,
    base: &str,
    protocol: &str,
    mode: &str,
    model: &str,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_dcl"));
    command
        .current_dir(workspace)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .args([
            "--data-dir",
            root.to_str().unwrap(),
            "--base-url",
            base,
            "--api-format",
            protocol,
            "--api-key-env",
            "MEMORY_FILES_FIXTURE_KEY",
            "--model",
            model,
            "--print",
            "--output-format",
            "stream-json",
            "--permission-mode",
            mode,
        ])
        .env("MEMORY_FILES_FIXTURE_KEY", "local-only")
        .env("NO_PROXY", "127.0.0.1");
    for (key, _) in std::env::vars() {
        if key.starts_with("DEEPSEEK_CODE") {
            command.env_remove(key);
        }
    }
    command
}
async fn run(
    root: &std::path::Path,
    workspace: &std::path::Path,
    base: &str,
    protocol: &str,
    mode: &str,
    resume: Option<&str>,
    generated: bool,
) -> std::process::Output {
    let mut command = cli_command(root, workspace, base, protocol, mode, "fixture");
    if let Some(id) = resume {
        command.args(["--resume", id]);
    }
    if generated {
        command.args([
            "--generated-continuation",
            "--",
            "Continue toward the goal: 中文测试 fixture preferences",
        ]);
    } else {
        command.args([
            "--",
            "<system-reminder>中文测试 fixture preferences</system-reminder>",
        ]);
    }
    finish(command).await
}
async fn finish(mut command: tokio::process::Command) -> std::process::Output {
    let output = tokio::time::timeout(Duration::from_secs(60), command.output())
        .await
        .expect("CLI timeout")
        .unwrap();
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}
fn first_user_text(request: &Value) -> String {
    let user = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "user")
        .unwrap();
    match &user["content"] {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("unexpected user content: {other}"),
    }
}

async fn scenario(protocol: &'static str, plan: bool) {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("project");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("AGENTS.md"), "project-layout-marker").unwrap();
    let paths = RuntimePaths::new(root.path().join("data")).unwrap();
    let context = ServiceContext::open(paths.clone(), Arc::new(EnvironmentCredentials)).unwrap();
    let memory = FileMemory::workspace(&context, &workspace).unwrap();
    memory
        .put(
            "preferences.md",
            &note("中文 preferences", "unique-body-recall-marker"),
            None,
        )
        .unwrap();
    let global = paths.data_dir.join("data/memory/global");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::write(global.join("MEMORY.md"), "global-index-row\n").unwrap();
    const PROJECT_ROW: &str = "- [中文 preferences](preferences.md)";
    std::fs::write(
        memory.directory.join("MEMORY.md"),
        format!("{PROJECT_ROW}\n"),
    )
    .unwrap();
    let legacy = deepseek_code_core::memory::MemExClient::with_path(
        paths.data_dir.join("data/memory.sqlite3"),
    );
    legacy
        .ingest(
            "中文测试 legacy-unassigned-must-not-recall",
            Some(0.9),
            None,
        )
        .await
        .unwrap();
    tool_loading::enable(&paths.data_dir, &["ApplyPatch"]);
    let file = memory.directory.join("preferences.md");
    let second = memory.directory.join("second.md");
    let mut calls = vec![
        ("Read", json!({"file_path":file})),
        (
            "Edit",
            json!({"file_path":file,"old_string":"unique-body-recall-marker","new_string":"updated-body-marker"}),
        ),
    ];
    if !plan {
        calls.extend([
        ("Write",json!({"file_path":second,"content":note("Temporary","created-by-model")})),
        ("Read",json!({"file_path":second})),
        ("ApplyPatch",json!({"patch":format!("*** Begin Patch\n*** Delete File: {}\n*** End Patch",second.display())})),
        ("Write",json!({"file_path":workspace.join("outside.txt"),"content":"must ask, denied in dontAsk"})),
    ]);
    }
    let expected_requests = calls.len() + 1;
    let (mock, base, _server) = serve(protocol, calls).await;
    run(
        &paths.data_dir,
        &workspace,
        &base,
        protocol,
        if plan { "plan" } else { "dontAsk" },
        None,
        false,
    )
    .await;
    {
        let requests = mock.requests.lock().unwrap();
        assert_eq!(requests.len(), expected_requests, "{requests:#?}");
        for request in requests.iter() {
            let system = if protocol == "anthropic" {
                request["system"].to_string()
            } else {
                request["messages"][0]["content"].to_string()
            };
            let first = first_user_text(request);
            assert!(
                !system.contains("<project_memory>")
                    && !system.contains("unique-body-recall-marker")
            );
            assert_eq!(system.matches("project-layout-marker").count(), 1);
            assert!(!first.contains("project-layout-marker"));
            let global = first.find("<global_memory>").unwrap();
            let index = first.find("<project_memory>").unwrap();
            let date = first.find("The current date and time is").unwrap();
            assert!(global < index && index < date);
            assert!(first[global..index].contains("global-index-row"));
            assert!(first[index..date].contains(PROJECT_ROW));
            assert!(!first.contains("<session_memory>"));
            assert_eq!(first.matches("Relevant project memory files:").count(), 0);
            assert_eq!(
                first,
                first_user_text(&requests[0]),
                "a tool round changed the first message"
            );
            for message in request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .skip_while(|m| m["role"] != "user")
                .skip(1)
            {
                if message["role"] != "assistant" {
                    assert!(!message["content"]
                        .to_string()
                        .contains("Relevant project memory files:"));
                }
            }
            assert!(!request["tools"].to_string().contains("memory_search"));
            assert!(!request["tools"].to_string().contains("memory_ingest"));
            assert!(!request["messages"]
                .to_string()
                .contains("legacy-unassigned-must-not-recall"));
        }
        assert!(!requests[0]["messages"]
            .to_string()
            .contains("unique-body-recall-marker"));
        let last = requests.last().unwrap().to_string();
        assert!(
            last.contains(if plan { "Plan mode" } else { "deleted" }),
            "{last}"
        );
        if !plan {
            assert!(last.contains("saved"), "{last}");
        }
    }
    assert!(!workspace.join("outside.txt").exists());
    assert!(!second.exists());
    let saved = memory
        .store(false)
        .unwrap()
        .read("preferences.md")
        .unwrap()
        .unwrap();
    assert!(saved.document.body.contains(if plan {
        "unique-body-recall-marker"
    } else {
        "updated-body-marker"
    }));
    std::fs::write(
        memory.directory.join("MEMORY.md"),
        format!(
            "{PROJECT_ROW}\nmanual-index-edit-on-resume\n{}hidden-tail",
            "x".repeat(8 * 1024 * 1024)
        ),
    )
    .unwrap();
    let id = context.db.latest_code(&workspace).unwrap().unwrap().id;
    run(
        &paths.data_dir,
        &workspace,
        &base,
        protocol,
        if plan { "plan" } else { "dontAsk" },
        Some(&id),
        true,
    )
    .await;
    {
        let requests = mock.requests.lock().unwrap();
        let generated = requests.last().unwrap()["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        let content = generated["content"].to_string();
        assert!(content.contains("Continue toward the goal"));
        assert!(!content.contains("Relevant project memory files:"));
        assert!(content.contains("manual-index-edit-on-resume"));
        assert!(!content.contains(PROJECT_ROW));
        assert!(!content.contains("global-index-row"));
    }
    run(
        &paths.data_dir,
        &workspace,
        &base,
        protocol,
        if plan { "plan" } else { "dontAsk" },
        Some(&id),
        false,
    )
    .await;
    let requests = mock.requests.lock().unwrap();
    let last = requests.last().unwrap();
    assert_eq!(first_user_text(last), first_user_text(&requests[0]));
    assert!(!first_user_text(last).contains("manual-index-edit-on-resume"));
    let text = last["messages"].to_string();
    assert_eq!(text.matches("manual-index-edit-on-resume").count(), 1);
    assert!(text.contains("[MEMORY.md truncated") && !text.contains("hidden-tail"));
    assert!(!text.contains("Relevant project memory files:"));
    drop(requests);
    assert_eq!(legacy.stats().await.unwrap().total_memories, 1);
}
#[tokio::test]
async fn gpt_updates_empty_profile_with_apply_patch() {
    const MODEL: &str = "gpt-5";
    const PREFERENCE: &str = "- 回答时不要使用表格。";
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("project");
    std::fs::create_dir(&workspace).unwrap();
    let data = root.path().join("data");
    let profile = data.join("memory/profile/MEMORY.md");
    let read = ("Read", json!({"file_path":profile}));
    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n+{PREFERENCE}\n*** End Patch",
        profile.display()
    );
    let (mock, base, _server) = serve(
        "openai",
        vec![read.clone(), ("ApplyPatch", json!({"patch":patch})), read],
    )
    .await;
    let mut command = cli_command(&data, &workspace, &base, "openai", "dontAsk", MODEL);
    command.args(["--", "请记住：回答时不要使用表格。"]);
    finish(command).await;

    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0]["model"], MODEL);
    for request in requests.iter() {
        let system = request["messages"][0]["content"].as_str().unwrap();
        assert!(
            system.contains("ApplyPatch (Add File)") && system.contains("ApplyPatch (Update File)")
        );
        let words = system.split(|c: char| !c.is_alphanumeric());
        assert!(!words.clone().any(|w| matches!(w, "Edit" | "Write")));
        assert!(system.contains("Update the supplied path in a single-file operation"));
    }
    let names: Vec<_> = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"Read") && names.contains(&"ApplyPatch"));
    assert!(!["Edit", "Write", "MultiEdit"]
        .iter()
        .any(|name| names.contains(name)));
    let result = |step: usize| {
        let id = format!("memory-call-{step}");
        requests[step + 1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == id)
            .unwrap()["content"]
            .as_str()
            .unwrap()
    };
    let empty_version = deepseek_code_core::memory::files::content_hash(b"");
    assert!(result(0).contains(&empty_version), "{}", result(0));
    let patched = result(1);
    assert!(
        !patched.starts_with("Error:") && patched.contains("MEMORY.md"),
        "{patched}"
    );
    assert!(result(2).contains(PREFERENCE), "{}", result(2));
    assert_eq!(
        std::fs::read_to_string(profile).unwrap(),
        format!("{PREFERENCE}\n")
    );
}

#[tokio::test]
async fn file_memory_cli_openai_index_tools_and_resume() {
    scenario("openai", false).await;
}
#[tokio::test]
async fn file_memory_cli_anthropic_index_tools_and_resume() {
    scenario("anthropic", false).await;
}
#[tokio::test]
async fn file_memory_cli_plan_reads_but_cannot_edit() {
    scenario("openai", true).await;
}

async fn serve(
    protocol: &'static str,
    calls: Vec<(&'static str, Value)>,
) -> (Arc<Mock>, String, Server) {
    let mock = Arc::new(Mock {
        protocol,
        calls,
        requests: Mutex::new(vec![]),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/v1/chat/completions", post(respond))
        .route("/v1/messages", post(respond))
        .with_state(mock.clone());
    let server = Server(tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    }));
    (mock, base, server)
}

#[tokio::test]
async fn git_init_keeps_original_memory_on_resume_but_new_session_uses_git() {
    use std::fs;

    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("project");
    fs::create_dir(&workspace).unwrap();
    let paths = RuntimePaths::new(root.path().join("data")).unwrap();
    let context = ServiceContext::open(paths.clone(), Arc::new(EnvironmentCredentials)).unwrap();
    let memory_dir = || {
        FileMemory::workspace(&context, &workspace)
            .unwrap()
            .directory
    };
    let plain = memory_dir();
    fs::create_dir_all(&plain).unwrap();
    fs::write(plain.join("MEMORY.md"), "plain-before-init").unwrap();
    let (mock, base, _server) = serve(
        "openai",
        vec![(
            "Bash",
            json!({"command":"git init -q && git rev-parse --is-inside-work-tree"}),
        )],
    )
    .await;
    let turn = |resume| {
        run(
            &paths.data_dir,
            &workspace,
            &base,
            "openai",
            "bypassPermissions",
            resume,
            false,
        )
    };
    turn(None).await;
    assert!(workspace.join(".git/HEAD").is_file());
    {
        let requests = mock.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "expected the worker to continue after Bash"
        );
        assert!(first_user_text(&requests[0]).contains("plain-before-init"));
        assert!(requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "tool" && m["content"].to_string().contains("true")));
    }

    let git = memory_dir();
    assert_ne!(plain, git);
    fs::create_dir_all(&git).unwrap();
    fs::write(git.join("MEMORY.md"), "git-only-index").unwrap();
    fs::write(plain.join("MEMORY.md"), "plain-after-init").unwrap();
    let id = context.db.latest_code(&workspace).unwrap().unwrap().id;
    turn(Some(&id)).await;
    turn(None).await;

    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    let resumed = requests[2]["messages"].to_string();
    assert!(resumed.contains("plain-before-init") && resumed.contains("plain-after-init"));
    assert!(!resumed.contains("git-only-index"));
    let fresh = first_user_text(&requests[3]);
    assert!(fresh.contains("git-only-index"));
    assert!(!fresh.contains("plain-after-init") && !fresh.contains("plain-before-init"));
}
