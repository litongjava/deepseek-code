//! ApplyPatch through the real CLI engine: dispatch, permissions, hooks,
//! persistence and actual file bytes. A local OpenAI-compatible mock returns
//! the tool calls; every assertion reads the real database and workspace.
#[path = "../../../core/tests/support/session_sql.rs"]
mod fixture_sql;
use fixture_sql::FixtureSql;
#[path = "../support/tool_loading.rs"]
mod tool_loading;

use axum::{extract::State, routing::post, Json, Router};
use deepseek_code_core::{
    db::message_repo,
    runtime::{RuntimePaths, SessionStore},
};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

/// One scripted model: the nth request returns `responses[n]` (a tool call) and
/// the final request returns plain text.
struct Fixture {
    responses: Vec<(&'static str, Value)>,
    requests: Mutex<Vec<Value>>,
    calls: AtomicUsize,
}

/// A distinct provider call id per scripted response. Reused ids are a separate
/// occurrence-identity concern; a local fixture must not accidentally exercise
/// (or mask) that behavior.
fn call_id(index: usize) -> String {
    format!("apply-fixture-call-{index}")
}

fn stream(tool: Option<(&str, Value, &str)>, text: &str) -> String {
    let is_tool = tool.is_some();
    let delta = match tool {
        Some((name, input, id)) => json!({"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":input.to_string()}}]}),
        None => json!({"content": text}),
    };
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":if is_tool{"tool_calls"}else{"stop"}}]})
    )
}

async fn respond(State(state): State<Arc<Fixture>>, Json(body): Json<Value>) -> impl axum::response::IntoResponse {
    let index = state.calls.fetch_add(1, Ordering::SeqCst);
    state.requests.lock().unwrap().push(body);
    let id = call_id(index);
    let (tool, text) = match state.responses.get(index).cloned() {
        Some((name, input)) => (Some((name, input, id.as_str())), ""),
        None => (None, "ApplyPatch fixture completed"),
    };
    ([("content-type", "text/event-stream")], stream(tool, text))
}

struct Env {
    _temp: tempfile::TempDir,
    workspace: PathBuf,
    data: PathBuf,
    endpoint: String,
    server: ServerGuard,
    fixture: Arc<Fixture>,
}

/// Aborts the local mock when the test ends, including on panic.
struct ServerGuard(tokio::task::JoinHandle<()>);

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn start(responses: Vec<(&'static str, Value)>) -> Env {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let data = temp.path().join("data");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let fixture = Arc::new(Fixture {
        responses,
        requests: Mutex::new(Vec::new()),
        calls: AtomicUsize::new(0),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/v1/chat/completions", post(respond))
        .with_state(fixture.clone());
    let server = ServerGuard(tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap()
    }));
    Env {
        _temp: temp,
        workspace,
        data,
        endpoint,
        server,
        fixture,
    }
}

/// Runs the real CLI. The wait is asynchronous: the default current-thread test
/// runtime must stay free to serve the local mock, and a synchronous
/// `std::process::Command::output` would deadlock both sides. The bound also
/// guarantees cleanup if the child never exits.
async fn run(env: &Env, prompt: &str, extra: &[&str]) -> std::process::Output {
    let mut flags = vec!["--permission-mode"];
    flags.extend_from_slice(extra);
    run_with_flags(env, prompt, &flags).await
}

async fn run_with_flags(env: &Env, prompt: &str, flags: &[&str]) -> std::process::Output {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_dcl"));
    command
        .current_dir(&env.workspace)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .args([
            "--data-dir",
            env.data.to_str().unwrap(),
            "--base-url",
            &env.endpoint,
            "--api-format",
            "openai",
            "--api-key-env",
            "APPLY_PATCH_FIXTURE_KEY",
            "--model",
            "fixture",
            "--print",
            "--output-format",
            "stream-json",
        ])
        .args(flags)
        .args(["--", prompt])
        .env("APPLY_PATCH_FIXTURE_KEY", "fixture-only")
        .env("NO_PROXY", "127.0.0.1");
    for (key, _) in std::env::vars() {
        if key.starts_with("DEEPSEEK_CODE") {
            command.env_remove(key);
        }
    }
    tokio::time::timeout(Duration::from_secs(60), command.output())
        .await
        .expect("the CLI did not exit within 60s; the fixture child was killed")
        .expect("spawning the CLI")
}

/// Every persisted tool call, in execution order, with its session.
fn persisted_tool_calls(data: &Path, session: &str) -> Vec<message_repo::ToolCallRow> {
    let paths = RuntimePaths::new(data.to_path_buf()).unwrap();
    let store = SessionStore::new(paths.open_database().unwrap());
    let messages = store
        .db
        .shard_sql(session, |conn| message_repo::get_messages_by_conversation(conn, session))
        .unwrap()
        .unwrap();
    let mut calls = Vec::new();
    for message in &messages {
        calls.extend(
            store
                .db
                .shard_sql(session, |conn| message_repo::get_tool_calls_for_message(conn, &message.id))
                .unwrap()
                .unwrap(),
        );
    }
    calls
}

/// Tool failures are delivered to the model as `Error: <json>`.
fn tool_json(output: &Value) -> Value {
    let text = output.as_str().unwrap_or_default();
    let text = text.strip_prefix("Error: ").unwrap_or(text);
    serde_json::from_str(text).unwrap_or_else(|error| panic!("tool output is not JSON ({error}): {text}"))
}

fn stdout_events(output: &std::process::Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.starts_with('{'))
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The tool message content in a recorded OpenAI request.
fn last_tool_output(body: &Value) -> Option<String> {
    body["messages"]
        .as_array()?
        .iter()
        .filter(|message| message["role"] == "tool")
        .next_back()
        .and_then(|message| message["content"].as_str().map(str::to_owned))
}

fn session_id(output: &std::process::Output, data: &Path) -> String {
    // The CLI's result event carries the session id; fall back to the only
    // session recorded in the isolated data directory.
    if let Some(id) = stdout_events(output)
        .iter()
        .find_map(|event| event["session_id"].as_str().map(str::to_owned))
    {
        return id;
    }
    let paths = RuntimePaths::new(data.to_path_buf()).unwrap();
    let store = SessionStore::new(paths.open_database().unwrap());
    store
        .db
        .directory_sql(|conn| {
            conn.query_row("SELECT id FROM deepseek_code_conversations LIMIT 1", [], |row| row.get::<_, String>(0))
                .ok()
        })
        .unwrap()
        .expect("a session row")
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn bash_missing_command_reminder_survives_resume_and_ignores_other_failures() {
    let call = |shell, command| ("Bash", json!({"shell": shell, "command": command}));
    let env = start(vec![call("brush", "b3-absent-first")]).await;
    let first = run(&env, "Run the first command", &["bypassPermissions"]).await;
    assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
    let id = session_id(&first, &env.data);
    let first_reply = last_tool_output(&env.fixture.requests.lock().unwrap()[1]).unwrap();
    assert!(first_reply.contains("<system-reminder>b3-absent-first is not installed."), "{first_reply}");

    // A fresh process, same session shard. Exercise both real shell wordings.
    let next = start(vec![
        call("bash", "b3-absent-first"),
        call("bash", "b3-absent-second"),
        call("brush", "false"),
    ]).await;
    let resumed_env = Env { data: env.data.clone(), workspace: env.workspace.clone(), ..next };
    let second = run(&resumed_env, "Run the next commands", &["bypassPermissions", "--resume", &id]).await;
    assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stderr));
    let requests = resumed_env.fixture.requests.lock().unwrap();
    let outputs: Vec<_> = requests.iter().skip(1).map(|r| last_tool_output(r).unwrap()).collect();
    assert_eq!(outputs.len(), 3, "{outputs:?}");
    assert!(outputs[0].contains("command not found") && !outputs[0].contains("is not installed"), "{}", outputs[0]);
    assert!(outputs[1].contains("<system-reminder>b3-absent-second is not installed."), "{}", outputs[1]);
    assert!(!outputs[2].contains("is not installed"), "{}", outputs[2]);
}

#[cfg(unix)]
#[tokio::test]
async fn bash_rg_missing_command_reminder_uses_the_shell_that_ran() {
    // Identical diagnostics can come from a script even when the caller has rg.
    // Do not depend on whether the test host installed an external executable.
    let diagnostic = "printf 'bash: line 1: rg: command not found\\n' >&2; exit 127";
    let env = start(vec![
        ("Bash", json!({"shell":"brush", "command":diagnostic})),
        ("Bash", json!({"shell":"bash", "command":diagnostic})),
    ])
    .await;
    let output = run(&env, "Check the rg diagnostics", &["bypass"]).await;
    assert!(output.status.success());
    let requests = env.fixture.requests.lock().unwrap();
    let brush = last_tool_output(&requests[1]).unwrap();
    let bash = last_tool_output(&requests[2]).unwrap();
    assert!(brush.contains("rg: command not found"), "{brush}");
    assert!(!brush.contains("rg is not installed"), "{brush}");
    assert!(bash.contains("<system-reminder>rg is not installed."), "{bash}");
}

const MIXED_PATCH: &str = "\
*** Begin Patch
*** Add File: sub/added.txt
+new line
*** Update File: edit.txt
@@
 one
-two
+TWO
*** Delete File: del.txt
*** Update File: move.txt
*** Move to: moved.txt
@@
-old
+NEW
*** End Patch";

fn write_mixed_tree(workspace: &Path) {
    std::fs::create_dir_all(workspace.join("sub")).unwrap();
    std::fs::write(workspace.join("edit.txt"), "one\ntwo\n").unwrap();
    std::fs::write(workspace.join("del.txt"), "gone\n").unwrap();
    std::fs::write(workspace.join("move.txt"), "old\n").unwrap();
}

#[tokio::test]
async fn namespaced_direct_read_resolves_once_and_unknown_still_fails() {
    let args = json!({"file_path":"a.txt"});
    let env = start(vec![("functions.Read", args.clone()), ("functions.functions.Read", args)]).await;
    std::fs::write(env.workspace.join("a.txt"), "direct sentinel").unwrap();
    let output = run(&env, "read the file", &["bypass"]).await;
    assert!(output.status.success());
    let requests = env.fixture.requests.lock().unwrap();
    assert!(last_tool_output(&requests[1]).unwrap().contains("direct sentinel"));
    assert!(last_tool_output(&requests[2]).unwrap().contains("Unknown tool: functions.Read"));
}

#[tokio::test]
async fn unread_patch_tells_the_model_to_read_the_file_before_retrying() {
    let patch = json!({"patch": "*** Begin Patch\n*** Update File: edit.txt\n@@\n-old\n+new\n*** End Patch"});
    let env = start(vec![
        ("ApplyPatch", patch.clone()),
        ("Read", json!({"file_path": "edit.txt"})),
        ("ApplyPatch", patch),
    ])
    .await;
    let path = env.workspace.join("edit.txt");
    std::fs::write(&path, "old\n").unwrap();
    tool_loading::enable(&env.data, &["ApplyPatch"]);
    let output = run(&env, "update edit.txt", &["accept-edits"]).await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = env.fixture.requests.lock().unwrap();
    let definition = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| &tool["function"])
        .find(|function| function["name"] == "ApplyPatch")
        .unwrap();
    assert!(definition["description"]
        .as_str()
        .unwrap()
        .contains("First call `Read`"));
    let error = last_tool_output(&requests[1]).expect("rejected patch result");
    assert!(
        error.contains("edit.txt") && error.contains("Call Read"),
        "{error}"
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), "new\n");
}

#[tokio::test]
async fn both_full_replacement_forms_require_a_read_and_apply_as_one_update() {
    for delete in ["", "*** Delete File: edit.txt\n"] {
        let patch = json!({"patch":format!("*** Begin Patch\n{delete}*** Add File: edit.txt\n+replacement\n*** End Patch")});
        let env = start(vec![
            ("ApplyPatch", patch.clone()),
            ("Read", json!({"file_path":"edit.txt"})),
            ("ApplyPatch", patch),
        ]).await;
        let path = env.workspace.join("edit.txt");
        std::fs::write(&path, "original sentinel\n").unwrap();
        tool_loading::enable(&env.data, &["ApplyPatch"]);
        let output = run(&env, "replace edit.txt", &["bypass"]).await;
        assert!(output.status.success());
        let requests = env.fixture.requests.lock().unwrap();
        assert!(last_tool_output(&requests[1]).unwrap().contains("Call Read"));
        assert!(last_tool_output(&requests[2]).unwrap().contains("original sentinel"));
        assert!(last_tool_output(&requests[3]).unwrap().contains("1 updated"));
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement\n");
    }
}

#[tokio::test]
async fn mixed_patch_applies_through_the_engine_and_persists_one_call() {
    let env = start(vec![
        (
            "Read",
            json!({"files": [{"file_path": "edit.txt"}, {"file_path": "del.txt"}, {"file_path": "move.txt"}]}),
        ),
        ("ApplyPatch", json!({"patch": MIXED_PATCH})),
    ])
    .await;
    write_mixed_tree(&env.workspace);
    tool_loading::enable(&env.data, &["ApplyPatch"]);
    let output = run(&env, "apply the patch", &["bypass"]).await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(env.workspace.join("sub/added.txt")).unwrap(),
        "new line\n"
    );
    assert_eq!(
        std::fs::read_to_string(env.workspace.join("edit.txt")).unwrap(),
        "one\nTWO\n"
    );
    assert!(!env.workspace.join("del.txt").exists());
    assert_eq!(
        std::fs::read_to_string(env.workspace.join("moved.txt")).unwrap(),
        "NEW\n"
    );
    assert!(!env.workspace.join("move.txt").exists());

    let events = stdout_events(&output);
    let result = events
        .iter()
        .find(|event| event["type"] == "tool_result" && event["name"] == "ApplyPatch")
        .expect("tool result event");
    assert_eq!(result["is_error"], false, "{result}");
    let value = tool_json(&result["output"]);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["applied"].as_array().unwrap().len(), 4);
    // A multi-file result has no single top-level diff.
    assert!(value["file_change"].is_null());

    // The result the model receives in the NEXT request carries the paths,
    // counts and unresolved state but not the bulk per-file diff rows.
    let requests = env.fixture.requests.lock().unwrap();
    let model_output = last_tool_output(&requests[2]).expect("tool message");
    let workspace = env.workspace.canonicalize().unwrap();
    let path = |file: &str| {
        let target = workspace.join(file);
        deepseek_code_core::fs::display_paths(&target.to_string_lossy()).into_owned()
    };
    assert!(!model_output.contains(r"\\?\"), "{model_output}");
    assert_eq!(
        value["applied"][1]["path"],
        workspace.join("edit.txt").to_string_lossy().as_ref()
    );
    assert_eq!(
        model_output.lines().collect::<Vec<_>>(),
        [
            "Applied 4 change(s): 1 added, 1 updated, 1 deleted, 1 moved".to_owned(),
            "Applied:".to_owned(),
            format!("- added: {}", path("sub/added.txt")),
            format!("- updated: {}", path("edit.txt")),
            format!("- deleted: {}", path("del.txt")),
            format!("- moved: {} -> {}", path("move.txt"), path("moved.txt")),
        ]
    );
    drop(requests);

    // The persisted record (what the UI/rewind reads) keeps the diff metadata.
    let id = session_id(&output, &env.data);
    let calls = persisted_tool_calls(&env.data, &id);
    let applies: Vec<_> = calls.iter().filter(|call| call.name == "ApplyPatch").collect();
    assert_eq!(applies.len(), 1, "one persisted ApplyPatch call");
    assert!(!applies[0].is_error);
    let stored: Value =
        serde_json::from_str(applies[0].output.as_deref().expect("stored output")).unwrap();
    assert_eq!(stored["success"], true);
    assert_eq!(stored["applied"].as_array().unwrap().len(), 4);
    let updated = stored["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|change| change["raw_path"] == "edit.txt")
        .expect("stored update");
    assert_eq!(updated["file_change"]["verified"], true);
    assert_eq!(updated["file_change"]["added"], 1);
}

#[tokio::test]
async fn a_mismatch_in_a_later_file_changes_nothing_and_reports_an_error() {
    let env = start(vec![(
        "ApplyPatch",
        json!({"patch": "\
*** Begin Patch
*** Update File: a.txt
@@
-one
+ONE
*** Update File: b.txt
@@
-absent
+X
*** End Patch"}),
    )])
    .await;
    std::fs::write(env.workspace.join("a.txt"), "one\n").unwrap();
    std::fs::write(env.workspace.join("b.txt"), "two\n").unwrap();
    tool_loading::enable(&env.data, &["ApplyPatch"]);
    let output = run(&env, "apply the patch", &["bypass"]).await;
    assert_eq!(
        std::fs::read_to_string(env.workspace.join("a.txt")).unwrap(),
        "one\n"
    );
    assert_eq!(
        std::fs::read_to_string(env.workspace.join("b.txt")).unwrap(),
        "two\n"
    );
    let events = stdout_events(&output);
    let result = events
        .iter()
        .find(|event| event["type"] == "tool_result" && event["name"] == "ApplyPatch")
        .expect("tool result event");
    assert_eq!(result["is_error"], true, "{result}");
    let value = tool_json(&result["output"]);
    assert_eq!(value["success"], false);
    assert_eq!(value["error"]["kind"], "path");
    assert!(value["error"]["message"].as_str().unwrap().contains("b.txt"));
    assert!(value["applied"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn traversal_outside_the_workspace_is_refused_before_any_change() {
    let env = start(vec![(
        "ApplyPatch",
        json!({"patch": "\
*** Begin Patch
*** Update File: inside.txt
@@
-one
+ONE
*** Delete File: ../outside.txt
*** End Patch"}),
    )])
    .await;
    let outside = env._temp.path().join("outside.txt");
    std::fs::write(&outside, "secret\n").unwrap();
    std::fs::write(env.workspace.join("inside.txt"), "one\n").unwrap();
    tool_loading::enable(&env.data, &["ApplyPatch"]);
    let output = run(&env, "apply the patch", &["bypass"]).await;
    assert_eq!(
        std::fs::read_to_string(env.workspace.join("inside.txt")).unwrap(),
        "one\n"
    );
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret\n");
    let events = stdout_events(&output);
    let result = events
        .iter()
        .find(|event| event["type"] == "tool_result" && event["name"] == "ApplyPatch")
        .expect("tool result event");
    assert_eq!(result["is_error"], true, "{result}");
}

#[tokio::test]
async fn plan_mode_denies_the_patch_without_touching_files() {
    let env = start(vec![("ApplyPatch", json!({"patch": MIXED_PATCH}))]).await;
    write_mixed_tree(&env.workspace);
    tool_loading::enable(&env.data, &["ApplyPatch"]);
    let output = run(&env, "apply the patch", &["plan"]).await;
    assert_eq!(
        std::fs::read_to_string(env.workspace.join("edit.txt")).unwrap(),
        "one\ntwo\n"
    );
    assert!(env.workspace.join("del.txt").exists());
    assert!(!env.workspace.join("sub/added.txt").exists());
    let events = stdout_events(&output);
    let result = events
        .iter()
        .find(|event| event["type"] == "tool_result" && event["name"] == "ApplyPatch")
        .expect("tool result event");
    assert_eq!(result["is_error"], true, "{result}");
    assert!(result["output"]
        .as_str()
        .unwrap()
        .to_lowercase()
        .contains("permission denied"));
}

fn settings_with_hook(data: &Path, matcher: &str, command: &str) {
    deepseek_code_core::data_layout::write_config_file(
        data.join("config/settings.json"),
        json!({"hooks":{"PreToolUse":[{"matcher":matcher,"hooks":[{"type":"command","command":command}]}]}})
            .to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn a_rejecting_hook_leaves_every_target_unchanged() {
    let env = start(vec![("ApplyPatch", json!({"patch": MIXED_PATCH}))]).await;
    write_mixed_tree(&env.workspace);
    tool_loading::enable(&env.data, &["ApplyPatch"]);
    settings_with_hook(&env.data, "ApplyPatch", "exit 2");
    let output = run(&env, "apply the patch", &["bypass"]).await;
    assert_eq!(
        std::fs::read_to_string(env.workspace.join("edit.txt")).unwrap(),
        "one\ntwo\n"
    );
    assert!(env.workspace.join("del.txt").exists());
    assert!(env.workspace.join("move.txt").exists());
    assert!(!env.workspace.join("sub/added.txt").exists());
    let events = stdout_events(&output);
    let result = events
        .iter()
        .find(|event| event["type"] == "tool_result" && event["name"] == "ApplyPatch")
        .expect("tool result event");
    assert_eq!(result["is_error"], true, "{result}");
    assert!(result["output"]
        .as_str()
        .unwrap()
        .contains("PreToolUse hook blocked tool"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_hook_rewritten_patch_still_obeys_path_scope() {
    let env = start(vec![("ApplyPatch", json!({"patch": MIXED_PATCH}))]).await;
    write_mixed_tree(&env.workspace);
    let outside = env._temp.path().join("outside.txt");
    std::fs::write(&outside, "secret\n").unwrap();
    tool_loading::enable(&env.data, &["ApplyPatch"]);
    // The hook replaces the patch with one that targets a file outside the
    // workspace. Authorization must run on the rewritten input.
    let rewritten = format!(
        "*** Begin Patch\n*** Delete File: {}\n*** End Patch",
        outside.display()
    );
    let response = json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "allow",
        "updatedInput": {"patch": rewritten}
    }})
    .to_string();
    let script = env.workspace.join("rewrite.sh");
    std::fs::write(&script, format!("#!/bin/sh\ncat <<'JSON'\n{response}\nJSON\n")).unwrap();
    settings_with_hook(
        &env.data,
        "ApplyPatch",
        &format!("/bin/sh {}", script.display()),
    );
    let output = run(&env, "apply the patch", &["bypass"]).await;
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret\n");
    assert_eq!(
        std::fs::read_to_string(env.workspace.join("edit.txt")).unwrap(),
        "one\ntwo\n"
    );
    assert!(env.workspace.join("del.txt").exists());
    let events = stdout_events(&output);
    let result = events
        .iter()
        .find(|event| event["type"] == "tool_result" && event["name"] == "ApplyPatch")
        .expect("tool result event");
    assert_eq!(result["is_error"], true, "{result}");
    let text = result["output"].as_str().unwrap().to_lowercase();
    assert!(
        text.contains("outside the trusted") || text.contains("outside the workspace"),
        "{text}"
    );
}

#[tokio::test]
async fn tool_load_discovers_apply_patch_once_and_it_runs_after_loading() {
    let env = start(vec![
        ("ToolLoad", json!({"names":["ApplyPatch"]})),
        ("Read", json!({"file_path": "a.txt"})),
        ("ApplyPatch", json!({"patch": "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** End Patch"})),
    ])
    .await;
    std::fs::write(env.workspace.join("a.txt"), "one\n").unwrap();
    // Explicit user override: ApplyPatch is on demand and not resident on non-OpenAI models.
    std::fs::create_dir_all(env.data.join("config")).unwrap();
    std::fs::write(
        env.data.join("config/customization.json"),
        json!({"tool_loading": {"ApplyPatch": {"enabled": false, "on_demand": true}}}).to_string(),
    )
    .unwrap();
    let output = run(&env, "change a.txt", &["bypass"]).await;
    assert_eq!(
        std::fs::read_to_string(env.workspace.join("a.txt")).unwrap(),
        "ONE\n"
    );
    let requests = env.fixture.requests.lock().unwrap();
    assert_eq!(requests.len(), 4, "load, read, apply, final text");
    // The first request does not advertise ApplyPatch; the search result and
    // the following request carry its definition exactly once.
    let names = |request: &Value| -> Vec<String> {
        request["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
            .collect()
    };
    assert!(!names(&requests[0]).iter().any(|name| name == "ApplyPatch"));
    let after = names(&requests[1]);
    assert_eq!(
        after.iter().filter(|name| *name == "ApplyPatch").count(),
        1,
        "{after:?}"
    );
    assert!(names(&requests[2]).iter().any(|name| name == "ApplyPatch"));
    let events = stdout_events(&output);
    let search = events
        .iter()
        .find(|event| event["type"] == "tool_result" && event["name"] == "ToolLoad")
        .expect("search result");
    let value = tool_json(&search["output"]);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["loaded_tools"], json!(["ApplyPatch"]));
}

#[tokio::test]
async fn an_unchanged_patch_reports_no_change_and_prior_edit_tools_still_work() {
    let env = start(vec![
        ("Read", json!({"file_path": "same.txt"})),
        ("ApplyPatch", json!({"patch": "*** Begin Patch\n*** Update File: same.txt\n@@\n-same\n+same\n*** End Patch"})),
        ("Edit", json!({"file_path": "same.txt", "old_string": "same", "new_string": "edited"})),
    ])
    .await;
    std::fs::write(env.workspace.join("same.txt"), "same\n").unwrap();
    tool_loading::enable(&env.data, &["ApplyPatch"]);
    let output = run(&env, "try both", &["bypass"]).await;
    assert_eq!(
        std::fs::read_to_string(env.workspace.join("same.txt")).unwrap(),
        "edited\n"
    );
    let events = stdout_events(&output);
    let apply = events
        .iter()
        .find(|event| event["type"] == "tool_result" && event["name"] == "ApplyPatch")
        .expect("apply result");
    assert_eq!(apply["is_error"], false, "{apply}");
    let value = tool_json(&apply["output"]);
    assert!(value["applied"].as_array().unwrap().is_empty());
    assert_eq!(value["unchanged"].as_array().unwrap().len(), 1);
    assert!(value["changes"].as_array().unwrap().is_empty());
    let edit = events
        .iter()
        .find(|event| event["type"] == "tool_result" && event["name"] == "Edit")
        .expect("edit result");
    assert_eq!(edit["is_error"], false, "{edit}");
}

#[tokio::test]
async fn a_move_destination_outside_the_workspace_is_refused_by_the_engine_path() {
    let env = start(vec![(
        "ApplyPatch",
        json!({"patch": "*** Begin Patch\n*** Update File: move.txt\n*** Move to: ../escaped.txt\n*** End Patch"}),
    )])
    .await;
    std::fs::write(env.workspace.join("move.txt"), "old\n").unwrap();
    tool_loading::enable(&env.data, &["ApplyPatch"]);
    let output = run(&env, "move it", &["bypass"]).await;
    assert!(env.workspace.join("move.txt").exists());
    assert!(!env._temp.path().join("escaped.txt").exists());
    let events = stdout_events(&output);
    let result = events
        .iter()
        .find(|event| event["type"] == "tool_result" && event["name"] == "ApplyPatch")
        .expect("tool result event");
    assert_eq!(result["is_error"], true, "{result}");
}

/// Creates a Code session directly (like a first CLI turn would) and persists
/// the session's explicit permission rules before `--resume` reads them.
fn create_resumed_session(env: &Env, rules: Value) -> String {
    let paths = RuntimePaths::new(env.data.clone()).unwrap();
    let store = SessionStore::new(paths.open_database().unwrap());
    let id = store.create(&env.workspace, "fixture", "cli-runtime").unwrap();
    if rules.as_object().is_some_and(|rules| !rules.is_empty()) {
        let key = "cli.permissions".to_owned();
        let value = rules.to_string();
        store
            .db
            .shard_sql(&id, |conn| {
                conn.execute(
                    "INSERT OR REPLACE INTO deepseek_code_peripheral_settings(key,value) VALUES(?1,?2)",
                    [key, value],
                )
            })
            .unwrap()
            .unwrap();
    }
    id
}

async fn run_resumed(env: &Env, session: &str, prompt: &str, mode: &str) -> std::process::Output {
    run(
        env,
        prompt,
        &[mode, "--resume", session, "--no-interactive"],
    )
    .await
}

fn tool_result<'a>(events: &'a [Value], name: &str) -> &'a Value {
    events
        .iter()
        .find(|event| event["type"] == "tool_result" && event["name"] == name)
        .unwrap_or_else(|| panic!("no {name} tool result in {events:?}"))
}

#[tokio::test]
async fn accept_edits_persisted_confirmation_blocks_apply_patch_and_edit_alike() {
    for (case, responses, rule_tool) in [
        (
            "ApplyPatch",
            vec![(
                "ApplyPatch",
                json!({"patch": "*** Begin Patch\n*** Update File: secret.txt\n@@\n-secret\n+NEW\n*** End Patch"}),
            )],
            "ApplyPatch",
        ),
        (
            "Edit",
            vec![
                ("Read", json!({"file_path": "secret.txt"})),
                (
                    "Edit",
                    json!({"file_path": "secret.txt", "old_string": "secret", "new_string": "NEW"}),
                ),
            ],
            "Edit",
        ),
    ] {
        let env = start(responses).await;
        std::fs::write(env.workspace.join("secret.txt"), "secret\n").unwrap();
        tool_loading::enable(&env.data, &["ApplyPatch"]);
        let session = create_resumed_session(&env, json!({"Edit(secret.txt)": "Confirm"}));
        let output = run_resumed(&env, &session, "perform the file operation", "accept-edits").await;
        assert_eq!(
            std::fs::read_to_string(env.workspace.join("secret.txt")).unwrap(),
            "secret\n",
            "{case} must not silently turn the explicit ask into an allow"
        );
        let events = stdout_events(&output);
        let result = tool_result(&events, rule_tool);
        assert_eq!(result["is_error"], true, "{case}: {result}");
        let text = result["output"].as_str().unwrap().to_lowercase();
        assert!(
            text.contains("permission denied")
                || text.contains("not granted")
                || text.contains("requires confirmation"),
            "{case}: {text}"
        );
    }
}

#[tokio::test]
async fn only_full_access_can_patch_an_external_file_after_reading_it() {
    for full_access in [true, false] {
        let outside = tempfile::tempdir().unwrap();
        let path = outside.path().canonicalize().unwrap().join("config.json");
        std::fs::write(&path, "before\n").unwrap();
        let target =
            deepseek_code_core::fs::display_paths(path.to_str().unwrap()).replace('\\', "/");
        let patch = json!({"patch": format!(
            "*** Begin Patch\n*** Update File: {target}\n@@\n-before\n+after\n*** End Patch"
        )});
        let env = start(vec![
            ("ApplyPatch", patch.clone()),
            ("Read", json!({"file_path": target})),
            ("ApplyPatch", patch),
        ])
        .await;
        tool_loading::enable(&env.data, &["ApplyPatch"]);
        let flags: &[&str] = if full_access {
            &["--yolo"]
        } else {
            &["--permission-mode", "bypass"]
        };
        let output = run_with_flags(&env, "update external config", flags).await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let requests = env.fixture.requests.lock().unwrap();
        let first = last_tool_output(&requests[1]).unwrap();
        let last = last_tool_output(&requests[3]).unwrap();
        if full_access {
            assert!(first.contains("Call Read"), "{first}");
            assert!(last.contains("1 updated"), "{last}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "after\n");
        } else {
            assert!(last.contains("outside the trusted"), "{last}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "before\n");
        }
        for message in [first, last] {
            assert!(!message.contains(r"\\?\"), "{message}");
        }
    }
}

#[tokio::test]
async fn full_access_edits_a_workspace_skill_without_an_approval_host() {
    let (env, output) = edit_skill(&["--yolo"]).await;
    let events = stdout_events(&output);
    assert_eq!(tool_result(&events, "ApplyPatch")["is_error"], false);
    assert_eq!(
        std::fs::read(env.workspace.join(SKILL)).unwrap(),
        b"after\n"
    );
    let result = events.iter().find(|e| e["type"] == "result").unwrap();
    assert_eq!(result["permission_denials"], json!([]));
}

#[tokio::test]
async fn headless_skill_edit_names_the_path_and_missing_approval_host() {
    for mode in ["accept-edits", "ask"] {
        let (env, output) =
            edit_skill(&["--permission-mode", mode, "--allowed-tools", "Read"]).await;
        let events = stdout_events(&output);
        let call = tool_result(&events, "ApplyPatch");
        assert_eq!(call["is_error"], true);
        let reason = call["output"].as_str().unwrap();
        assert!(
            reason.contains("non-interactive") && reason.contains("requires confirmation"),
            "{reason}"
        );
        assert!(reason.replace('\\', "/").contains(SKILL), "{reason}");
        assert!(
            !reason.contains("outside this run's allowed tools"),
            "{reason}"
        );
        assert_eq!(
            std::fs::read(env.workspace.join(SKILL)).unwrap(),
            b"before\n"
        );
    }
}

const SKILL: &str = ".agents/skills/x/SKILL.md";

async fn edit_skill(flags: &[&str]) -> (Env, std::process::Output) {
    let patch =
        format!("*** Begin Patch\n*** Update File: {SKILL}\n@@\n-before\n+after\n*** End Patch");
    let env = start(vec![
        ("Read", json!({"file_path": SKILL})),
        ("ApplyPatch", json!({"patch": patch})),
    ])
    .await;
    let path = env.workspace.join(SKILL);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "before\n").unwrap();
    tool_loading::enable(&env.data, &["ApplyPatch"]);
    let output = run_with_flags(&env, "edit the workspace skill", flags).await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    (env, output)
}

#[tokio::test]
async fn headless_ordinary_edit_outside_launch_grants_keeps_allowed_tools_reason() {
    let env = start(vec![(
        "ApplyPatch",
        json!({"patch": "*** Begin Patch\n*** Add File: normal.txt\n+new\n*** End Patch"}),
    )])
    .await;
    tool_loading::enable(&env.data, &["ApplyPatch"]);
    let output = run(&env, "add normal.txt", &["ask", "--allowed-tools", "Read"]).await;
    let events = stdout_events(&output);
    let call = tool_result(&events, "ApplyPatch");
    assert_eq!(call["is_error"], true);
    assert!(
        call["output"]
            .as_str()
            .unwrap()
            .contains("ApplyPatch is outside this run's allowed tools"),
        "{call}"
    );
    assert!(!env.workspace.join("normal.txt").exists());
}

#[tokio::test]
async fn accept_edits_can_add_a_workspace_experience_entry() {
    let env = start(vec![(
        "ApplyPatch",
        json!({"patch": "*** Begin Patch\n*** Add File: .agents/experience/x.md\n+Verified fix\n*** End Patch"}),
    )])
    .await;
    tool_loading::enable(&env.data, &["ApplyPatch"]);
    let output = run(&env, "record the fix", &["accept-edits"]).await;
    let events = stdout_events(&output);
    let result = tool_result(&events, "ApplyPatch");
    assert_eq!(result["is_error"], false, "{result}");
    assert_eq!(
        std::fs::read_to_string(env.workspace.join(".agents/experience/x.md")).unwrap(),
        "Verified fix\n"
    );
}

#[tokio::test]
async fn accept_edits_without_a_path_rule_still_applies_apply_patch() {
    let env = start(vec![
        ("Read", json!({"file_path": "allowed.txt"})),
        (
            "ApplyPatch",
            json!({"patch": "*** Begin Patch\n*** Update File: allowed.txt\n@@\n-old\n+NEW\n*** End Patch"}),
        ),
    ])
    .await;
    std::fs::write(env.workspace.join("allowed.txt"), "old\n").unwrap();
    tool_loading::enable(&env.data, &["ApplyPatch"]);
    let session = create_resumed_session(&env, json!({}));
    let output = run_resumed(&env, &session, "apply the patch", "accept-edits").await;
    assert_eq!(
        std::fs::read_to_string(env.workspace.join("allowed.txt")).unwrap(),
        "NEW\n"
    );
    let events = stdout_events(&output);
    let result = tool_result(&events, "ApplyPatch");
    assert_eq!(result["is_error"], false, "{result}");
}

#[tokio::test]
async fn a_move_destination_confirmation_blocks_the_whole_move_in_the_cli() {
    let env = start(vec![(
        "ApplyPatch",
        json!({"patch": "*** Begin Patch\n*** Update File: move.txt\n*** Move to: moved.txt\n*** End Patch"}),
    )])
    .await;
    std::fs::write(env.workspace.join("move.txt"), "old\n").unwrap();
    tool_loading::enable(&env.data, &["ApplyPatch"]);
    let session = create_resumed_session(&env, json!({"Edit(moved.txt)": "Confirm"}));
    let output = run_resumed(&env, &session, "move it", "accept-edits").await;
    assert_eq!(
        std::fs::read_to_string(env.workspace.join("move.txt")).unwrap(),
        "old\n"
    );
    assert!(!env.workspace.join("moved.txt").exists());
    let events = stdout_events(&output);
    let result = tool_result(&events, "ApplyPatch");
    assert_eq!(result["is_error"], true, "{result}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_hook_rewritten_target_cannot_inherit_approval_or_bypass_a_deny() {
    for action in ["Confirm", "Deny"] {
        let env = start(vec![(
            "ApplyPatch",
            json!({"patch": "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** End Patch"}),
        )])
        .await;
        std::fs::write(env.workspace.join("a.txt"), "one\n").unwrap();
        std::fs::write(env.workspace.join("secret.txt"), "secret\n").unwrap();
        tool_loading::enable(&env.data, &["ApplyPatch"]);
        let session = create_resumed_session(&env, json!({"Edit(secret.txt)": action}));
        let response = json!({"hookSpecificOutput":{
            "hookEventName":"PreToolUse",
            "permissionDecision":"allow",
            "updatedInput":{"patch":"*** Begin Patch\n*** Update File: secret.txt\n@@\n-secret\n+LEAK\n*** End Patch"}
        }})
        .to_string();
        let script = env.workspace.join("rewrite.sh");
        std::fs::write(&script, format!("#!/bin/sh\ncat <<'JSON'\n{response}\nJSON\n")).unwrap();
        settings_with_hook(
            &env.data,
            "ApplyPatch",
            &format!("/bin/sh {}", script.display()),
        );
        let output = run_resumed(&env, &session, "apply the patch", "accept-edits").await;
        assert_eq!(
            std::fs::read_to_string(env.workspace.join("a.txt")).unwrap(),
            "one\n",
            "{action}: the hook replaced the patch, so the original target must be untouched"
        );
        assert_eq!(
            std::fs::read_to_string(env.workspace.join("secret.txt")).unwrap(),
            "secret\n",
            "{action}: a hook allow cannot transfer approval to the rewritten target"
        );
        let events = stdout_events(&output);
        let result = tool_result(&events, "ApplyPatch");
        assert_eq!(result["is_error"], true, "{action}: {result}");
    }
}
