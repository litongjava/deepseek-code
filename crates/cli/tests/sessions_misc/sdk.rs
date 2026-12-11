//! End-to-end SDK tests run the actual CLI process against local model servers.
#[path = "../../../core/tests/support/session_sql.rs"]
mod fixture_sql;
use fixture_sql::FixtureSql;
#[path = "sdk/prompt_suggestion.rs"]
mod prompt_suggestion;
#[path = "sdk/http_scopes.rs"]
mod http_scopes;
#[path = "sdk/toolscript_approval.rs"]
mod toolscript_approval;
#[path = "sdk/interrupt_usage.rs"]
mod interrupt_usage;
#[path = "sdk/recovery_interrupt.rs"]
mod recovery_interrupt;
#[path = "sdk/apply_patch_permissions.rs"]
mod apply_patch_permissions;
#[path = "sdk/approval_cancellation.rs"]
mod approval_cancellation;
#[path = "sdk/acp.rs"]
mod acp;
#[path = "sdk/app_server.rs"]
mod app_server;
#[path = "../support/tool_loading.rs"]
mod tool_loading;
#[path = "sdk/steering.rs"]
mod steering;
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use std::{
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
};

fn permission_hook_settings(root: &Path, case: &str) {
    let response = if case == "no-decision" {json!({})} else {json!({"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow","updatedInput":{"file_path":"hook.txt","content":"HOOK_WINNER"},"updatedPermissions":[{"type":"addRules","destination":"session","behavior":"allow","rules":[{"toolName":"Write"}]}]}}})};
    let seconds = if case == "host" {3} else {1};
    let command = if cfg!(windows) {
        format!("$v=[Console]::In.ReadToEnd() | ConvertFrom-Json; if (-not $v.tool_use_id.ToString().StartsWith('inv-') -or $v.tool_name -ne 'Write') {{exit 7}}; [IO.File]::WriteAllText('hook-started','yes'); Start-Sleep -Seconds {seconds}; [IO.File]::WriteAllText('hook-finished','yes'); [Console]::Out.Write('{}')", response.to_string().replace('\'', "''"))
    } else { format!("read input; printf yes > hook-started; sleep {seconds}; printf yes > hook-finished; printf '%s' '{}'", response.to_string().replace('\'', "'\\''")) };
    std::fs::create_dir_all(root.join("data")).unwrap();
    std::fs::create_dir_all(root.join("data/config")).unwrap();
    std::fs::write(root.join("data/config/settings.json"), json!({"hooks":{"PermissionRequest":[{"matcher":"Write","hooks":[{"type":"command","shell":if cfg!(windows) {"powershell"} else {"sh"},"command":command}]}]}}).to_string()).unwrap();
}

#[tokio::test]
async fn permission_request_hooks_race_sdk_and_cancel_only_the_losing_request() {
    for anthropic in [false, true] {
        for winner in ["hook", "host", "no-decision"] {
            let root = tempfile::tempdir().unwrap();
            permission_hook_settings(root.path(), winner);
            let server = Server::start(anthropic, Mode::Approval).await;
            let mut client = Client::start(root.path(), &server, &["--permission-mode", "ask"]);
            client.send(user("Write the fixture file")).await;
            let request = client.frame("control_request").await;
            // The permission prompt carries the occurrence identity, not the
            // provider's raw fixture id.
            assert!(!request["request"]["tool_use_id"].as_str().unwrap_or_default().is_empty());
            assert_ne!(request["request"]["tool_use_id"], "write-1");
            assert!(!root.path().join("hook-finished").exists(), "hook must not delay SDK prompt publication");
            if winner == "hook" {
                let cancel = client.frame("control_cancel_request").await;
                assert_eq!(cancel["request_id"], request["request_id"]);
                // A late host response carries a conflicting persistent patch. It must lose.
                client.send(json!({"type":"control_response","response":{"subtype":"success","request_id":request["request_id"],"response":{"behavior":"allow","updatedInput":{"file_path":"late.txt","content":"LATE"},"updatedPermissions":[{"type":"addRules","destination":"session","behavior":"deny","rules":[{"toolName":"Write"}]}]}}})).await;
            } else {
                tokio::time::timeout(Duration::from_secs(10), async {
                    let marker = if winner=="host" {"hook-started"} else {"hook-finished"};
                    while !root.path().join(marker).exists() {tokio::time::sleep(Duration::from_millis(10)).await;}
                }).await.unwrap();
                client.send(json!({"type":"control_response","response":{"subtype":"success","request_id":request["request_id"],"response":{"behavior":"allow","updatedInput":{"file_path":"host.txt","content":"HOST_WINNER"}}}})).await;
            }
            let result = client.result().await;
            assert_eq!(result["is_error"], false, "{anthropic} {winner}: {result}");
            assert_eq!(root.path().join("hook.txt").exists(), winner=="hook");
            assert_eq!(root.path().join("host.txt").exists(), winner!="hook");
            assert!(!root.path().join("approval.txt").exists());
            assert!(!root.path().join("late.txt").exists());
            // The winning hook's session patch survives; losing hooks cannot install it.
            client.send(user("Write again")).await;
            if winner != "hook" {
                let next = client.frame("control_request").await;
                assert_ne!(next["request_id"], request["request_id"]);
                client.send(json!({"type":"control_response","response":{"subtype":"success","request_id":next["request_id"],"response":{"behavior":"deny"}}})).await;
            }
            let next = client.result().await;
            assert_eq!(next["is_error"], false, "{next}");
            assert_eq!(root.path().join("approval.txt").exists(), winner=="hook");
            client.finish().await;
            if winner == "host" {
                tokio::time::sleep(Duration::from_millis(3200)).await;
                assert!(!root.path().join("hook-finished").exists(), "losing hook child must be killed");
            }
        }
    }
}

/// A simple command (one a session rule can match) that asks in ask mode.
const REPEAT_SHELL: &str = "touch repeat-shell.txt";

#[derive(Clone, Copy, Debug)]
enum Mode {
    Text,
    RuntimeAgent,
    Approval,
    ShellApproval,
    /// The same approval-needing shell command on every turn.
    RepeatShellApproval,
    ClassifierApproval,
    ProtectedApproval,
    DelayedApproval,
    Question,
    Plan,
    Truncated,
    TruncatedThinking,
    TruncatedTool,
    ReadThenTruncated,
    ReadThenText,
    SlowText,
    /// The first response streams its first frame, then waits for the test.
    HeldText,
    SlowTool,
    Tool,
    SchemaGood,
    SchemaBad,
    SchemaRejected,
    ToolLoad,
    /// A mixed patch whose `secret.txt` hunk is under an ask rule.
    ApplyPatchMixed,
    /// A patch that only targets an allowed file, so a hook can rewrite it.
    ApplyPatchAllowed,
    /// Two different patches that reuse one provider id, so their occurrences
    /// must stay independent.
    ApplyPatchReusedId,
    RoleEveryChunk,
    /// The first response sends a text delta, then stops sending bytes forever,
    /// so only the configured streaming idle deadline can end it.
    TimeoutAfterText,
}
/// The provider id the ApplyPatch fixture reuses; occurrences must not expose it.
const APPLY_PATCH_PROVIDER_ID: &str = "apply-1";
/// The patch names one allowed target and one asked-about target.
const APPLY_PATCH_MIXED: &str = "\
*** Begin Patch
*** Update File: a.txt
@@
-one
+ONE
*** Update File: secret.txt
@@
-secret
+LEAK
*** End Patch";
const APPLY_PATCH_ALLOWED: &str = "\
*** Begin Patch
*** Update File: a.txt
@@
-one
+ONE
*** End Patch";
/// What a PreToolUse hook substitutes for [`APPLY_PATCH_ALLOWED`].
const APPLY_PATCH_REWRITTEN: &str = "\
*** Begin Patch
*** Update File: secret.txt
@@
-secret
+LEAK
*** End Patch";
/// Two patches that must stay independent although the provider reuses one id.
const APPLY_PATCH_REUSED_FIRST: &str = "\
*** Begin Patch
*** Update File: a.txt
@@
-one
+ONE
*** End Patch";
const APPLY_PATCH_REUSED_SECOND: &str = "\
*** Begin Patch
*** Update File: secret.txt
@@
-secret
+LEAK
*** End Patch";
#[derive(Clone)]
struct Fixture {
    anthropic: bool,
    mode: Mode,
    requests: Arc<Mutex<Vec<Value>>>,
    /// Releases `Mode::HeldText`'s completion frames; bounded in the handler.
    release: Arc<tokio::sync::Notify>,
}

/// Releases a held response even when the test returns early or panics.
struct ReleaseHeld(Arc<tokio::sync::Notify>);
impl Drop for ReleaseHeld {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

async fn respond(State(state): State<Fixture>, Json(body): Json<Value>) -> Response {
    let count = {
        let mut requests = state.requests.lock().unwrap();
        requests.push(body.clone());
        requests.len()
    };
    if body["stream"].as_bool() != Some(true) {
        if state.anthropic {
            return Json(json!({"id":"fixture","type":"message","role":"assistant","content":[{"type":"text","text":"suggested-next"}],"model":"fixture","stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}})).into_response();
        }
        return Json(json!({"id":"fixture","object":"chat.completion","created":0,"model":"fixture-model","choices":[{"index":0,"message":{"role":"assistant","content":"suggested-next"},"finish_reason":"stop"}]})).into_response();
    }
    if matches!(state.mode, Mode::DelayedApproval) && count == 1 { tokio::time::sleep(Duration::from_secs(2)).await; }
    if matches!(state.mode, Mode::SlowText) && count == 1 { tokio::time::sleep(Duration::from_secs(2)).await; }
    if matches!(state.mode, Mode::SchemaRejected) {
        return (
            StatusCode::BAD_REQUEST,
            "fixture: structured output unsupported",
        )
            .into_response();
    }
    let text = match state.mode {
        Mode::SchemaGood => r#"{"answer":42}"#.into(),
        Mode::SchemaBad => r#"{"answer":"wrong"}"#.into(),
        _ => format!("reply-{count}"),
    };
    let truncated = matches!(
        state.mode,
        Mode::Truncated | Mode::TruncatedTool | Mode::TruncatedThinking
    ) || matches!(state.mode, Mode::ReadThenTruncated) && count > 1;
    let tool = matches!(state.mode, Mode::RuntimeAgent) && count <= 2
        || matches!(state.mode, Mode::ToolLoad) && count <= 2
        || matches!(state.mode, Mode::Plan) && count == 1
        || matches!(state.mode, Mode::Tool | Mode::TruncatedTool)
        || matches!(state.mode, Mode::ReadThenTruncated) && count == 1
        || matches!(state.mode, Mode::ReadThenText) && count == 1
        || matches!(
            state.mode,
            Mode::SlowTool | Mode::ShellApproval | Mode::ClassifierApproval
        ) && count == 1
        || matches!(
            state.mode,
            Mode::ApplyPatchMixed | Mode::ApplyPatchAllowed
        ) && count == 1
        || matches!(state.mode, Mode::ApplyPatchReusedId) && count <= 2
        || matches!(
            state.mode,
            Mode::Approval
                | Mode::ProtectedApproval
                | Mode::DelayedApproval
                | Mode::Question
                | Mode::RepeatShellApproval
        ) && count % 2 == 1;
    let chunks: Vec<String> = if state.anthropic {
        let mut frames = vec![
            json!({"type":"message_start","message":{"id":"fixture","type":"message","role":"assistant","content":[],"model":"fixture","usage":{"input_tokens":10,"output_tokens":0}}}),
        ];
        if tool {
            let (id, name, args) = if matches!(state.mode, Mode::RuntimeAgent) {
                if count == 1 {
                    (
                        "agent-1",
                        "Agent",
                        json!({"agent_type":"sdk-child","prompt":"Complete the child task","run_in_background":false}),
                    )
                } else {
                    (
                        "write-1",
                        "Write",
                        json!({"file_path":"child.txt","content":"CHILD_WRITE"}),
                    )
                }
            } else if matches!(state.mode, Mode::ToolLoad) {
                if count == 1 {
                    ("search-1", "ToolLoad", json!({"names":["brief"]}))
                } else {
                    (
                        "summary-1",
                        "brief",
                        json!({"operation":"code_summary","code":"first\nsecond"}),
                    )
                }
            } else if matches!(state.mode, Mode::Question) {
                (
                    "question-1",
                    "AskUserQuestion",
                    json!({"question":"Which language?","description":"Choose the implementation language","multiSelect":true,"options":[{"label":"Rust","description":"Memory safety"},{"label":"Go","description":"Fast compilation"}]}),
                )
            } else if matches!(state.mode, Mode::Plan) {
                (
                    "plan-1",
                    "ExitPlanMode",
                    json!({"plan":"APPROVED_PLAN_SENTINEL"}),
                )
            } else if matches!(
                state.mode,
                Mode::ApplyPatchMixed | Mode::ApplyPatchAllowed
            ) {
                (
                    "apply-1",
                    "ApplyPatch",
                    json!({"patch":if matches!(state.mode, Mode::ApplyPatchMixed) {APPLY_PATCH_MIXED} else {APPLY_PATCH_ALLOWED}}),
                )
            } else if matches!(state.mode, Mode::ApplyPatchReusedId) {
                (
                    APPLY_PATCH_PROVIDER_ID,
                    "ApplyPatch",
                    json!({"patch":if count == 1 {APPLY_PATCH_REUSED_FIRST} else {APPLY_PATCH_REUSED_SECOND}}),
                )
            } else if matches!(
                state.mode,
                Mode::Approval | Mode::ProtectedApproval | Mode::DelayedApproval
            ) {
                (
                    "write-1",
                    "Write",
                    json!({"file_path":if matches!(state.mode, Mode::ProtectedApproval) {".bashrc"} else {"approval.txt"},"content":"ACTUAL_APPROVED_WRITE"}),
                )
            } else if matches!(state.mode, Mode::ShellApproval) {
                (
                    "bash-1",
                    "Bash",
                    json!({"command":"printf should-not-run > approval-shell.txt"}),
                )
            } else if matches!(state.mode, Mode::RepeatShellApproval) {
                ("bash-1", "Bash", json!({ "command": REPEAT_SHELL }))
            } else if matches!(state.mode, Mode::SlowTool) {
                (
                    "bash-1",
                    "Bash",
                    json!({"command":"sleep 2; echo STEER_TOOL","description":"Hold the tool open for a mid-turn message"}),
                )
            } else {
                ("read-1", "Read", json!({"file_path":"fixture.txt"}))
            };
            frames.extend([json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}),json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":args.to_string()}})]);
        } else if matches!(state.mode, Mode::TruncatedThinking) {
            frames.extend([json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"PARTIAL_THINKING"}})]);
        } else {
            frames.extend([json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}})]);
        }
        frames.extend([json!({"type":"content_block_stop","index":0}),json!({"type":"message_delta","delta":{"stop_reason":if truncated {"max_tokens"} else if tool {"tool_use"} else {"end_turn"}},"usage":{"output_tokens":4}}),json!({"type":"message_stop"})]);
        frames
            .into_iter()
            .map(|frame| {
                format!(
                    "event: {}\ndata: {frame}\n\n",
                    frame["type"].as_str().unwrap()
                )
            })
            .collect()
    } else {
        let delta = if tool {
            if matches!(state.mode, Mode::RuntimeAgent) {
                let (name, args) = if count == 1 {
                    (
                        "Agent",
                        json!({"agent_type":"sdk-child","prompt":"Complete the child task","run_in_background":false}),
                    )
                } else {
                    (
                        "Write",
                        json!({"file_path":"child.txt","content":"CHILD_WRITE"}),
                    )
                };
                json!({"tool_calls":[{"index":0,"id":if count==1 {"agent-1"}else{"write-1"},"type":"function","function":{"name":name,"arguments":args.to_string()}}]})
            } else if matches!(state.mode, Mode::ToolLoad) {
                let (id, name, args) = if count == 1 {
                    ("search-1", "ToolLoad", json!({"names":["brief"]}))
                } else {
                    (
                        "summary-1",
                        "brief",
                        json!({"operation":"code_summary","code":"first\nsecond"}),
                    )
                };
                json!({"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]})
            } else if matches!(state.mode, Mode::Question) {
                json!({"tool_calls":[{"index":0,"id":"question-1","type":"function","function":{"name":"AskUserQuestion","arguments":json!({"question":"Which language?","description":"Choose the implementation language","multiSelect":true,"options":[{"label":"Rust","description":"Memory safety"},{"label":"Go","description":"Fast compilation"}]}).to_string()}}]})
            } else if matches!(state.mode, Mode::Plan) {
                json!({"tool_calls":[{"index":0,"id":"plan-1","type":"function","function":{"name":"ExitPlanMode","arguments":json!({"plan":"APPROVED_PLAN_SENTINEL"}).to_string()}}]})
            } else if matches!(
                state.mode,
                Mode::ApplyPatchMixed | Mode::ApplyPatchAllowed
            ) {
                let patch = if matches!(state.mode, Mode::ApplyPatchMixed) {
                    APPLY_PATCH_MIXED
                } else {
                    APPLY_PATCH_ALLOWED
                };
                json!({"tool_calls":[{"index":0,"id":"apply-1","type":"function","function":{"name":"ApplyPatch","arguments":json!({"patch":patch}).to_string()}}]})
            } else if matches!(state.mode, Mode::ApplyPatchReusedId) {
                // Same raw provider id for both responses.
                let patch = if count == 1 {
                    APPLY_PATCH_REUSED_FIRST
                } else {
                    APPLY_PATCH_REUSED_SECOND
                };
                json!({"tool_calls":[{"index":0,"id":APPLY_PATCH_PROVIDER_ID,"type":"function","function":{"name":"ApplyPatch","arguments":json!({"patch":patch}).to_string()}}]})
            } else if matches!(
                state.mode,
                Mode::Approval | Mode::ProtectedApproval | Mode::DelayedApproval
            ) {
                json!({"tool_calls":[{"index":0,"id":"write-1","type":"function","function":{"name":"Write","arguments":json!({"file_path":if matches!(state.mode, Mode::ProtectedApproval) {".bashrc"} else {"approval.txt"},"content":"ACTUAL_APPROVED_WRITE"}).to_string()}}]})
            } else if matches!(state.mode, Mode::ClassifierApproval) {
                let input = json!({"content":"ACTUAL_APPROVED_WRITE"});
                json!({"tool_calls":[{"index":0,"id":"fixture-edit","type":"function","function":{"name":"FixtureEdit","arguments":input.to_string()}}]})
            } else if matches!(state.mode, Mode::ShellApproval) {
                json!({"tool_calls":[{"index":0,"id":"bash-1","type":"function","function":{"name":"Bash","arguments":json!({"command":"printf should-not-run > approval-shell.txt"}).to_string()}}]})
            } else if matches!(state.mode, Mode::RepeatShellApproval) {
                json!({"tool_calls":[{"index":0,"id":"bash-1","type":"function","function":{"name":"Bash","arguments":json!({"command":REPEAT_SHELL}).to_string()}}]})
            } else if matches!(state.mode, Mode::SlowTool) {
                json!({"tool_calls":[{"index":0,"id":"bash-1","type":"function","function":{"name":"Bash","arguments":json!({"command":"sleep 2; echo STEER_TOOL","description":"Hold the tool open for a mid-turn message"}).to_string()}}]})
            } else {
                json!({"tool_calls":[{"index":0,"id":"read-1","type":"function","function":{"name":"Read","arguments":"{\"file_path\":\"fixture.txt\"}"}}]})
            }
        } else if matches!(state.mode, Mode::TruncatedThinking) {
            json!({"reasoning_content":"PARTIAL_THINKING"})
        } else {
            json!({"content":text})
        };
        // Some providers repeat "role":"assistant" in every delta chunk.
        let deltas = if !tool && matches!(state.mode, Mode::RoleEveryChunk) {
            let chars: Vec<char> = text.chars().collect();
            let third = chars.len() / 3;
            let piece = |a: usize, b: usize| chars[a..b].iter().collect::<String>();
            vec![
                json!({"role":"assistant","reasoning_content":"think-a"}),
                json!({"role":"assistant","reasoning_content":"think-b"}),
                json!({"role":"assistant","content":piece(0, third)}),
                json!({"role":"assistant","content":piece(third, third * 2)}),
                json!({"role":"assistant","content":piece(third * 2, chars.len())}),
            ]
        } else {
            vec![delta]
        };
        let mut chunks = Vec::new();
        for delta in &deltas {
            chunks.push(format!(
                "data: {}\n\n",
                json!({"id":"fixture","choices":[{"index":0,"delta":delta,"finish_reason":null}]})
            ));
        }
        chunks.push(format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":{},"finish_reason":if truncated {"length"} else if tool {"tool_calls"} else {"stop"}}],"usage":{"prompt_tokens":10,"completion_tokens":4}})
        ));
        chunks
    };
    if matches!(state.mode, Mode::TimeoutAfterText) && count == 1 {
        use futures::StreamExt;
        let first = format!(
            "data: {}\n\n",
            json!({"id":"fixture","choices":[{"index":0,"delta":{"content":"partial timeout text"},"finish_reason":null}]})
        );
        // The second frame never arrives; when the client's idle deadline fires
        // it drops the body, and this stream with it.
        let stream = futures::stream::once(async move {
            Ok::<_, std::io::Error>(first)
        })
        .chain(futures::stream::once(async move {
            std::future::pending::<Result<String, std::io::Error>>().await
        }));
        return (
            [("content-type", "text/event-stream")],
            axum::body::Body::from_stream(stream),
        )
            .into_response();
    }
    if matches!(state.mode, Mode::HeldText) && count == 1 {
        // One live turn is held across the control exchange: the protocol's
        // first frame is streamed, the completion frames wait for the test.
        use futures::StreamExt;
        let mut chunks = chunks.into_iter();
        let first = chunks.next().unwrap_or_default();
        let rest = chunks.collect::<String>();
        let release = state.release.clone();
        let stream = futures::stream::once(async move {
            Ok::<_, std::io::Error>(first)
        })
        .chain(futures::stream::once(async move {
            // A fixture that was never released must fail loudly instead of
            // falling back to the old completion timing.
            tokio::time::timeout(Duration::from_secs(30), release.notified())
                .await
                .map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "held response gate was not released within 30s",
                    )
                })?;
            Ok::<_, std::io::Error>(rest)
        }));
        return (
            [("content-type", "text/event-stream")],
            axum::body::Body::from_stream(stream),
        )
            .into_response();
    }
    ([("content-type", "text/event-stream")], chunks.concat()).into_response()
}

struct Server {
    url: String,
    fixture: Fixture,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Server {
    async fn start(anthropic: bool, mode: Mode) -> Self {
        let fixture = Fixture {
            anthropic,
            mode,
            requests: Arc::new(Mutex::new(Vec::new())),
            release: Arc::new(tokio::sync::Notify::new()),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                if anthropic {
                    "/v1/messages"
                } else {
                    "/v1/chat/completions"
                },
                post(respond),
            )
            .with_state(fixture.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self { url, fixture, task }
    }
}

/// A Responses-protocol server: a search, the loaded tool call, then text.
struct ResponsesServer {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for ResponsesServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl ResponsesServer {
    async fn start() -> Self {
        Self::scripted(|step| match step {
            1 => responses_tool_call("search-1", "ToolLoad", json!({"names":["brief"]})),
            2 => responses_tool_call("summary-1", "brief", json!({"operation":"code_summary","code":"first\nsecond"})),
            _ => responses_text(&format!("reply-{step}")),
        }).await
    }

    async fn scripted(reply: fn(usize) -> String) -> Self {
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen = requests.clone();
        let app = Router::new().route(
            "/responses",
            post(move |Json(body): Json<Value>| {
                let seen = seen.clone();
                async move {
                    if body["stream"].as_bool() != Some(true) {
                        return Json(json!({"id":"r","object":"response","status":"completed","model":"fixture-model","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"suggested-next"}]}],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}})).into_response();
                    }
                    let step = {
                        let mut seen = seen.lock().unwrap();
                        seen.push(body);
                        seen.len()
                    };
                    let stream = reply(step);
                    ([("content-type", "text/event-stream")], stream).into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self { url, requests, task }
    }
}

fn responses_frame(event: Value) -> String {
    format!(
        "event: {}\ndata: {event}\n\n",
        event["type"].as_str().unwrap_or_default()
    )
}

fn responses_tool_call(id: &str, name: &str, arguments: Value) -> String {
    let item = json!({"type":"function_call","id":format!("fc-{id}"),"call_id":id,"name":name,"arguments":arguments.to_string()});
    [
        json!({"type":"response.output_item.done","item":item}),
        json!({"type":"response.completed","response":{"id":"r","model":"fixture-model","status":"completed","output":[item],"usage":{"input_tokens":20,"output_tokens":10,"total_tokens":30}}}),
    ]
    .into_iter()
    .map(responses_frame)
    .collect()
}

fn responses_text(text: &str) -> String {
    responses_text_with_usage(
        text,
        json!({"input_tokens":20,"output_tokens":10,"total_tokens":30}),
    )
}
fn responses_text_with_usage(text: &str, usage: Value) -> String {
    [
        json!({"type":"response.output_text.delta","delta":text}),
        json!({"type":"response.completed","response":{"id":"r2","model":"fixture-model","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}],"usage":usage}}),
    ]
    .into_iter()
    .map(responses_frame)
    .collect()
}

fn responses_tool_names(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// The provider is declared in `config.json` because the `--base-url` override
/// clears its built-in id, which the Responses transport needs.
fn write_responses_provider(root: &Path, url: &str) {
    write_responses_model(root, url, "fixture-model");
}

fn write_responses_model(root: &Path, url: &str, model: &str) {
    let paths = deepseek_code_core::runtime::RuntimePaths::new(root.join("data")).unwrap();
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    let mut config = deepseek_code_core::config::AppConfig::default();
    config.providers.push(
        serde_json::from_value(json!({
            "id":"responses-fixture","name":"Responses fixture","provider_type":"openai",
            "api_key":"fixture-only","base_url":url,"enabled":true,"is_default":true,
            "settings":{"builtinId":"openai"},"supports_web_search":false,
            "models":[{"id":model,"name":model,"enabled":true,"api":"openai-responses","context_window":128000,"max_tokens":4096,"supports_vision":false,"supports_tools":true,"supports_text":true,"supports_streaming":true}]
        }))
        .unwrap(),
    );
    deepseek_code_core::data_layout::write_config_file(
        paths.data_dir.join("config/config.json"),
        serde_json::to_vec(&config).unwrap(),
    )
    .unwrap();
}

struct Client {
    child: Child,
    input: Option<ChildStdin>,
    output: Lines<BufReader<ChildStdout>>,
    /// Only captured when the test asserts the process's own diagnostics.
    stderr: Option<tokio::process::ChildStderr>,
}

fn fixture_cli() -> Command {
    Command::new(std::env::var_os("CLAUDE_SDK_TEST_EXE").unwrap_or_else(|| env!("CARGO_BIN_EXE_dcl").into()))
}

impl Client {
    async fn frame(&mut self, kind: &str) -> Value {
        self.frame_with_timeout(kind, Duration::from_secs(10)).await
    }

    async fn frame_with_timeout(&mut self, kind: &str, timeout: Duration) -> Value {
        let mut seen = Vec::new();
        tokio::time::timeout(timeout, async {
            loop {
                let line = self
                    .output
                    .next_line()
                    .await
                    .unwrap()
                    .expect("CLI ended before expected SDK frame");
                let frame: Value = serde_json::from_str(&line).unwrap();
                assert!(
                    frame["type"] != "result" || kind == "result",
                    "Unexpected terminal result while waiting for {kind}: {frame}"
                );
                seen.push(frame["type"].clone());
                if frame["type"] == kind {
                    return frame;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("Timed out waiting for {kind}, received {seen:?}"))
    }
    fn start(root: &Path, server: &Server, extra: &[&str]) -> Self {
        if matches!(server.fixture.mode, Mode::RuntimeAgent) {
            enable_fixture_agent(root);
        }
        Self::launch(
            root,
            Some((
                &server.url,
                if server.fixture.anthropic {
                    "anthropic"
                } else {
                    "openai"
                },
            )),
            extra,
        )
    }
    /// Start with the temporary project as the process working directory, so a
    /// cwd-local `config/orchestration.toml` is what the model transport reads,
    /// and capture stderr for the end-of-input diagnostic.
    fn start_in_project_capturing(root: &Path, server: &Server, extra: &[&str]) -> Self {
        Self::launch_with(
            root,
            Some((
                &server.url,
                if server.fixture.anthropic {
                    "anthropic"
                } else {
                    "openai"
                },
            )),
            extra,
            Some(root),
            true,
        )
    }
    /// Start against a provider declared in the data directory's `config.json`
    /// instead of `--base-url`/`--api-format`, which clear the provider's
    /// built-in id and so cannot reach the Responses transport.
    fn start_configured(root: &Path, extra: &[&str]) -> Self {
        Self::launch(root, None, extra)
    }
    fn launch(root: &Path, provider: Option<(&str, &str)>, extra: &[&str]) -> Self {
        Self::launch_with(root, provider, extra, None, false)
    }
    fn launch_with(
        root: &Path,
        provider: Option<(&str, &str)>,
        extra: &[&str],
        directory: Option<&Path>,
        capture_stderr: bool,
    ) -> Self {
        // Default catalog tests must not discover a developer's running browser.
        Self::launch_with_browser(root, provider, extra, directory, capture_stderr, "http://127.0.0.1:0")
    }
    fn launch_with_browser(
        root: &Path,
        provider: Option<(&str, &str)>,
        extra: &[&str],
        directory: Option<&Path>,
        capture_stderr: bool,
        browser: &str,
    ) -> Self {
        std::fs::write(root.join("fixture.txt"), "SDK_READ_SENTINEL").unwrap();
        let mut command = fixture_cli();
        if let Some(directory) = directory {
            command.current_dir(directory);
        }
        command.args([
            "--data-dir",
            root.join("data").to_str().unwrap(),
            "--path",
            root.to_str().unwrap(),
            "--output-format",
            "stream-json",
            "--permission-mode",
            "accept-edits",
            "--print",
            "--input-format",
            "stream-json",
        ]);
        if let Some((url, format)) = provider {
            command.args([
                "--base-url",
                url,
                "--api-format",
                format,
                "--api-key-env",
                "CLAUDE_SDK_FIXTURE_KEY",
                "--model",
                "fixture-model",
            ]);
        }
        command.args(extra);
        command
            .env("CLAUDE_SDK_FIXTURE_KEY", "fixture-only")
            .env("DSB_BASE_URL", browser)
            .env_remove("DSB_TASK_ID")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if capture_stderr {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .kill_on_drop(true);
        for key in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "API_BASE_URL",
            "ANTHROPIC_BASE_URL",
            "OPENAI_BASE_URL",
            "CLAUDE_MODEL",
            "RUST_LOG",
        ] {
            command.env_remove(key);
        }
        let mut child = command.spawn().unwrap();
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().unwrap()).lines();
        let stderr = child.stderr.take();
        Self {
            child,
            input,
            output,
            stderr,
        }
    }
    async fn send(&mut self, value: Value) {
        self.raw(&format!("{value}\n")).await;
    }
    /// The next line the CLI prints, whatever it is; used to observe ordering.
    async fn next_frame(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(20), self.output.next_line())
            .await
            .expect("CLI produced no frame")
            .unwrap()
            .expect("CLI ended before the expected frame");
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("Non-JSON stdout: {line}"))
    }
    async fn raw(&mut self, text: &str) {
        let input = self.input.as_mut().unwrap();
        input.write_all(text.as_bytes()).await.unwrap();
        input.flush().await.unwrap();
    }
    async fn result(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let line = self
                    .output
                    .next_line()
                    .await
                    .unwrap()
                    .expect("CLI ended before a result");
                let frame: Value = serde_json::from_str(&line)
                    .unwrap_or_else(|_| panic!("Non-JSON stdout: {line}"));
                if frame["type"] == "result" {
                    return frame;
                }
            }
        })
        .await
        .expect("CLI did not emit a result while stdin stayed open")
    }
    async fn finish(self) -> (std::process::ExitStatus, Vec<Value>) {
        let (status, results, _) = self.finish_with_transcript().await;
        (status, results)
    }
    async fn finish_with_transcript(mut self) -> (std::process::ExitStatus, Vec<Value>, String) {
        self.input.take();
        tokio::time::timeout(Duration::from_secs(20), async {
            let mut results = Vec::new();
            let mut transcript = String::new();
            while let Some(line) = self.output.next_line().await.unwrap() {
                transcript.push_str(&line);
                transcript.push('\n');
                let frame: Value = serde_json::from_str(&line).unwrap();
                if frame["type"] == "result" {
                    results.push(frame);
                }
            }
            (self.child.wait().await.unwrap(), results, transcript)
        })
        .await
        .expect("CLI failed to exit after stdin EOF")
    }
    /// Close stdin, then report the remaining frames and stderr, so the
    /// aggregate end-of-input diagnostic can be asserted exactly.
    async fn finish_with_stderr(
        mut self,
    ) -> (
        std::process::ExitStatus,
        Vec<Value>,
        String,
        String,
    ) {
        self.input.take();
        let mut stderr = self.stderr.take();
        tokio::time::timeout(Duration::from_secs(20), async {
            let read_stderr = async {
                let mut text = String::new();
                if let Some(pipe) = stderr.as_mut() {
                    let _ = tokio::io::AsyncReadExt::read_to_string(pipe, &mut text).await;
                }
                text
            };
            let read_stdout = async {
                let mut results = Vec::new();
                let mut transcript = String::new();
                while let Some(line) = self.output.next_line().await.unwrap() {
                    transcript.push_str(&line);
                    transcript.push('\n');
                    let frame: Value = serde_json::from_str(&line).unwrap();
                    if frame["type"] == "result" {
                        results.push(frame);
                    }
                }
                (results, transcript)
            };
            let ((results, transcript), stderr) = tokio::join!(read_stdout, read_stderr);
            (
                self.child.wait().await.unwrap(),
                results,
                transcript,
                stderr,
            )
        })
        .await
        .expect("CLI failed to exit after stdin EOF")
    }
}

// Delegation fixtures call Agent directly to test SDK agent semantics. Make
// that tool resident explicitly; discovery is covered by provider-loop tests.
fn enable_fixture_agent(root: &Path) {
    std::fs::create_dir_all(root.join("data/config")).unwrap();
    std::fs::write(
        root.join("data/config/customization.json"),
        json!({"tool_loading":{"Agent":{"enabled":true,"on_demand":false}}}).to_string(),
    )
    .unwrap();
}

fn user(text: &str) -> Value {
    json!({"type":"user","message":{"role":"user","content":text}})
}

#[tokio::test]
async fn output_limit_is_incomplete_retains_partial_and_never_replays_tools() {
    for anthropic in [false, true] {
        for mode in [
            Mode::Truncated,
            Mode::TruncatedThinking,
            Mode::TruncatedTool,
            Mode::ReadThenTruncated,
        ] {
            let server = Server::start(anthropic, mode).await;
            let root = tempfile::tempdir().unwrap();
            let mut client = Client::start(root.path(), &server, &[]);
            client.send(user("Do real work")).await;
            let result = client.result().await;
            assert_eq!(result["is_error"], true, "{result}");
            assert!(
                result["error"]
                    .as_str()
                    .unwrap()
                    .contains("output token limit"),
                "{result}"
            );
            let (status, extra) = client.finish().await;
            assert!(!status.success());
            assert!(extra.is_empty());
            // Every cut-off response is continued three times before the
            // turn reports the output limit.
            let expected = if matches!(mode, Mode::ReadThenTruncated) {
                2
            } else {
                1
            } + 3;
            assert_eq!(server.fixture.requests.lock().unwrap().len(), expected);
            let paths = deepseek_code_core::runtime::RuntimePaths::new(root.path().join("data")).unwrap();
            let store = deepseek_code_core::runtime::SessionStore::new(paths.open_database().unwrap());
            let id = result["session_id"].as_str().unwrap();
            let history = store
                .model_history(
                    id,
                    &deepseek_code_core::native_engine::provider_manager::ApiFormat::OpenAI,
                )
                .unwrap();
            let text = serde_json::to_string(&history).unwrap();
            assert_eq!(
                text.matches("SDK_READ_SENTINEL").count(),
                if matches!(mode, Mode::ReadThenTruncated) {
                    1
                } else {
                    0
                }
            );
            if matches!(mode, Mode::TruncatedThinking) {
                let retained = store
                    .db
                    .shard_sql(id, |conn| {
                        deepseek_code_core::db::message_repo::get_messages_by_conversation(conn, id)
                    })
                    .unwrap()
                    .unwrap();
                assert!(retained
                    .iter()
                    .any(|m| m.thinking.as_deref().is_some_and(|t| t.contains("PARTIAL_THINKING"))));
            } else if !matches!(mode, Mode::TruncatedTool) {
                assert!(text.contains(&format!("reply-{expected}")), "{text}");
            }
            let snapshots = store
                .db
                .shard_sql(id, |conn| -> anyhow::Result<Vec<Value>> {
                    let messages =
                        deepseek_code_core::db::message_repo::get_messages_by_conversation(conn, id)?;
                    Ok(messages
                        .iter()
                        .filter(|m| m.role == "assistant")
                        .map(|m| {
                            deepseek_code_core::db::message_repo::get_request_snapshots(conn, &m.id)
                                .unwrap()
                        })
                        .collect())
                })
                .unwrap()
                .unwrap();
            assert!(
                snapshots.iter().any(|s| s
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["status"] == "incomplete")),
                "{snapshots:?}"
            );
        }
    }
}

#[tokio::test]
async fn one_million_suffix_is_selection_metadata_not_api_model() {
    for anthropic in [false, true] {
        let server = Server::start(anthropic, Mode::Text).await;
        let root = tempfile::tempdir().unwrap();
        let mut client = Client::start(
            root.path(),
            &server,
            &["--model", "deepseek-v4.1-flash[1m]"],
        );
        client.send(user("Check suffix")).await;
        let result = client.result().await;
        assert_eq!(result["is_error"], false, "{result}");
        client.send(json!({"type":"control_request","request_id":"model","request":{"subtype":"set_model","model":"deepseek-v4.1-flash[1m]"}})).await;
        assert_eq!(
            client.frame("control_response").await["response"]["subtype"],
            "success"
        );
        client.send(user("Still selected")).await;
        assert_eq!(client.result().await["is_error"], false);
        assert!(client.finish().await.0.success());
        assert!(server
            .fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| request["model"] == "deepseek-v4.1-flash"));
        let paths = deepseek_code_core::runtime::RuntimePaths::new(root.path().join("data")).unwrap();
        let store = deepseek_code_core::runtime::SessionStore::new(paths.open_database().unwrap());
        assert_eq!(
            store
                .resume(result["session_id"].as_str().unwrap())
                .unwrap()
                .model
                .as_deref(),
            Some("deepseek-v4.1-flash[1m]")
        );
        store
            .db
            .shard_sql(result["session_id"].as_str().unwrap(), |conn| -> anyhow::Result<()> {
                let messages = deepseek_code_core::db::message_repo::get_messages_by_conversation(
                    conn,
                    result["session_id"].as_str().unwrap(),
                )?;
                for message in messages.iter().filter(|m| m.role == "assistant") {
                    let snapshots =
                        deepseek_code_core::db::message_repo::get_request_snapshots(conn, &message.id)?;
                    assert!(!snapshots.as_array().unwrap().is_empty());
                    for snapshot in snapshots.as_array().unwrap() {
                        assert_eq!(snapshot["contextWindow"], 1_000_000, "{snapshot}");
                    }
                }
                Ok(())
            })
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn sdk_question_answers_reach_model_and_history_without_rewriting_questions() {
    for (outcome, anthropic) in [
        ("answer", false),
        ("answer", true),
        ("changed", false),
        ("deny_interrupt", false),
        ("interrupt", false),
        ("eof", false),
    ] {
        let server = Server::start(anthropic, Mode::Question).await;
        let root = tempfile::tempdir().unwrap();
        let mut client = Client::start(root.path(), &server, &[]);
        client.send(user("Ask my preference")).await;
        let request = client.frame("control_request").await;
        assert_eq!(request["request"]["tool_name"], "AskUserQuestion");
        assert!(!request["request"]["tool_use_id"].as_str().unwrap_or_default().is_empty());
        assert_ne!(request["request"]["tool_use_id"], "question-1");
        assert_eq!(
            request["request"]["input"]["questions"][0]["multiSelect"],
            true
        );
        assert_eq!(
            request["request"]["input"]["questions"][0]["options"][0]["description"],
            "Memory safety"
        );
        assert_eq!(
            request["request"]["description"],
            "Choose the implementation language"
        );
        if outcome == "eof" {
            let (status, results) = client.finish().await;
            assert!(!status.success());
            assert_eq!(results.len(), 1);
            assert_eq!(results[0]["is_error"], true);
            continue;
        }
        if outcome == "interrupt" {
            client.send(json!({"type":"control_request","request_id":"cancel-question","request":{"subtype":"interrupt"}})).await;
            client.frame("control_response").await;
        } else if outcome == "deny_interrupt" {
            client.send(json!({"type":"control_response","response":{"subtype":"success","request_id":request["request_id"],"response":{"behavior":"deny","interrupt":true,"message":"Stop this run"}}})).await;
        } else {
            let mut updated = request["request"]["input"].clone();
            updated["answers"] = json!({"Which language?":"Rust 中文😀 and custom free text"});
            if outcome == "changed" {
                updated["questions"][0]["question"] = json!("Injected replacement");
            }
            client.send(json!({"type":"control_response","response":{"subtype":"success","request_id":request["request_id"],"response":{"behavior":"allow","updatedInput":updated}}})).await;
        }
        let result = client.result().await;
        assert_eq!(result["is_error"], outcome != "answer", "{result}");
        let (status, _) = client.finish().await;
        assert_eq!(status.success(), outcome == "answer");
        if matches!(outcome, "interrupt" | "deny_interrupt") {
            let rows = turn_rows(
                &root.path().join("data"),
                result["session_id"].as_str().unwrap(),
            );
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1, "cancelled", "{outcome}");
        }
        let requests = server.fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), if outcome == "answer" { 2 } else { 1 });
        if outcome == "answer" {
            assert!(requests[1]["messages"]
                .to_string()
                .contains("Rust 中文😀 and custom free text"));
            let paths = deepseek_code_core::runtime::RuntimePaths::new(root.path().join("data")).unwrap();
            let store = deepseek_code_core::runtime::SessionStore::new(paths.open_database().unwrap());
            let history = store
                .model_history(
                    result["session_id"].as_str().unwrap(),
                    &deepseek_code_core::native_engine::provider_manager::ApiFormat::OpenAI,
                )
                .unwrap();
            assert!(serde_json::to_string(&history)
                .unwrap()
                .contains("Rust 中文😀 and custom free text"));
        }
    }
}

#[tokio::test]
async fn sdk_unanswered_question_returns_a_tool_result_and_finishes() {
    for (anthropic, can_answer) in [(false, true), (true, true), (false, false)] {
        let server = Server::start(anthropic, Mode::Question).await;
        let root = tempfile::tempdir().unwrap();
        let mut client = Client::start(
            root.path(),
            &server,
            &["--permission-mode", "bypass", "--yolo"],
        );
        if !can_answer {
            client
                .send(initialize_request("init", json!({"canUseTool":false})))
                .await;
            assert_eq!(
                client.frame("control_response").await["response"]["subtype"],
                "success"
            );
        }
        client.send(user("Ask my preference")).await;
        if can_answer {
            let request = client.frame("control_request").await;
            assert_eq!(request["request"]["tool_name"], "AskUserQuestion");
            client.send(json!({"type":"control_response","response":{"subtype":"success","request_id":request["request_id"],"response":{"behavior":"deny","message":"No user attached"}}})).await;
        }
        let tool = client.frame("tool_result").await;
        assert_eq!(tool["name"], "AskUserQuestion");
        assert_eq!(tool["is_error"], false);
        let output: Value = serde_json::from_str(tool["output"].as_str().unwrap()).unwrap();
        assert_eq!(output["answers"], json!({}));
        assert_eq!(output["requires_user_input"], false);
        let result = client.result().await;
        assert_eq!(result["is_error"], false, "{result}");
        assert_eq!(result["result"], "reply-2");
        assert_eq!(client.finish().await.0.code(), Some(0));
        assert_unanswered_question_reached_model(&server);
    }
}

#[tokio::test]
async fn deep_confirmation_rule_reaches_print_and_sdk_hosts() {
    // A question about a format triggers Deep reasoning without asking for a tool call.
    let prompt = "Which output format should I use?";
    for (sdk, can_answer, yolo) in [
        (false, false, false),
        (false, false, true),
        (true, false, false),
        (true, true, false),
    ] {
        let server = Server::start(false, Mode::Text).await;
        let root = tempfile::tempdir().unwrap();
        if sdk {
            let mut client = Client::start(root.path(), &server, &["--permission-mode", "ask"]);
            client
                .send(initialize_request("init", json!({"canUseTool":can_answer})))
                .await;
            assert_eq!(
                client.frame("control_response").await["response"]["subtype"],
                "success"
            );
            client.send(user(prompt)).await;
            assert_eq!(client.result().await["is_error"], false);
            assert!(client.finish().await.0.success());
        } else {
            let mut cmd = fixture_cli();
            cmd.current_dir(root.path())
                .arg("--data-dir")
                .arg(root.path().join("data"))
                .args(["--base-url", &server.url, "--api-format", "openai"])
                .args([
                    "--model",
                    "fixture-model",
                    "--api-key-env",
                    "DCL_FIXTURE_KEY",
                ])
                .env("DCL_FIXTURE_KEY", "fixture-only")
                .stdin(Stdio::null());
            if yolo {
                cmd.arg("--yolo");
            } else {
                cmd.args(["--permission-mode", "ask"]);
            }
            let child = cmd.args(["--print", prompt]).kill_on_drop(true).output();
            let output = tokio::time::timeout(Duration::from_secs(20), child)
                .await
                .unwrap()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let requests = server.fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let messages = requests[0]["messages"].to_string();
        assert_eq!(
            messages.matches("You are in deep reasoning mode.").count(),
            1
        );
        assert_eq!(
            messages.contains("MUST ask for user confirmation"),
            can_answer
        );
        assert_eq!(
            messages.contains("There is no confirmation step in this mode"),
            !can_answer
        );
    }
}

#[tokio::test]
async fn plain_print_unanswered_question_returns_a_tool_result_and_finishes() {
    let server = Server::start(false, Mode::Question).await;
    let root = tempfile::tempdir().unwrap();
    let child = fixture_cli()
        .current_dir(root.path())
        .arg("--data-dir")
        .arg(root.path().join("data"))
        .args(["--base-url", &server.url, "--api-format", "openai"])
        .args(["--model", "fixture-model", "--api-key-env", "DCL_FIXTURE_KEY"])
        .args(["--print", "Ask my preference"])
        .env("DCL_FIXTURE_KEY", "fixture-only")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(Duration::from_secs(20), child)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "reply-2");
    assert_unanswered_question_reached_model(&server);
}

fn assert_unanswered_question_reached_model(server: &Server) {
    let requests = server.fixture.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(request_tool_names(&requests[0], server.fixture.anthropic)
        .contains(&"AskUserQuestion".to_owned()));
    assert_eq!(requests[0]["tools"], requests[1]["tools"]);
    let messages = requests[1]["messages"].as_array().unwrap();
    let result = if server.fixture.anthropic {
        messages
            .iter()
            .filter_map(|m| m["content"].as_array())
            .flatten()
            .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == "question-1")
    } else {
        messages
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == "question-1")
    }
    .expect("result paired with the provider's question");
    let content = result["content"].to_string();
    let notices = content.matches("No one can answer questions in this run.").count();
    assert_eq!(notices, 1, "{content}");
    assert!(
        content.contains("state your assumption in the final report"),
        "{content}"
    );
    assert!(!content.contains("User has answered"), "{content}");
}

#[tokio::test]
async fn project_alias_sdk_replaces_only_the_call_block_with_an_agent_initial_prompt() {
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aY9sAAAAASUVORK5CYII=";
    let image =
        json!({"type":"image", "source":{"type":"base64","media_type":"image/png","data":PNG}});
    for (typed, expected) in [
        ("/caption", "Expanded caption"),
        ("Ordinary caption", "Ordinary caption"),
    ] {
        let server = Server::start(false, Mode::Text).await;
        let root = tempfile::tempdir().unwrap();
        deepseek_code_core::skills::aliases::save(
            &root.path().join("data"),
            root.path(),
            None,
            "caption",
            "",
            "Expanded caption",
        )
        .unwrap();
        let mut client = Client::start(root.path(), &server, &[]);
        client.send(initialize_request("init", json!({"agent":"reviewer", "agents":{"reviewer":{"description":"fixture", "prompt":"Follow the fixture", "initialPrompt":"agent prefix"}}}))).await;
        assert_eq!(
            client.frame("control_response").await["response"]["subtype"],
            "success"
        );
        client.send(json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":typed},image,{"type":"text","text":"Trailing caption"},image]}})).await;
        assert_eq!(client.result().await["is_error"], false);
        assert!(client.finish().await.0.success());
        let requests = server.fixture.requests.lock().unwrap();
        let blocks = requests.last().unwrap()["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "user")
            .unwrap()["content"]
            .as_array()
            .unwrap();
        let first = blocks
            .iter()
            .position(|b| b["text"] == expected)
            .expect("unaltered first caption or its alias expansion");
        let expected_image = format!("data:image/png;base64,{PNG}");
        assert_eq!(blocks[first + 1]["image_url"]["url"], expected_image);
        assert_eq!(blocks[first + 2]["text"], "Trailing caption");
        assert_eq!(blocks[first + 3]["image_url"]["url"], expected_image);
        assert!(!blocks.iter().any(|b| b["text"]
            .as_str()
            .is_some_and(|text| text.contains("agent prefix"))));
    }
}

#[tokio::test]
async fn embedded_images_reach_both_providers_and_survive_history_and_fork() {
    const PNG:&str="iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aY9sAAAAASUVORK5CYII=";
    for anthropic in [false, true] {
        let server = Server::start(anthropic, Mode::Text).await;
        let root = tempfile::tempdir().unwrap();
        let paths = deepseek_code_core::runtime::RuntimePaths::new(root.path().join("data")).unwrap();
        let mut config = deepseek_code_core::config::AppConfig::default();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        config.providers.push(serde_json::from_value(json!({"id":"vision-fixture","name":"Vision fixture","provider_type":"openai","base_url":server.url,"enabled":true,"is_default":false,"settings":{},"supports_web_search":false,"models":[{"id":"fixture-model","name":"fixture-model","enabled":true,"supports_vision":false,"supports_tools":true,"supports_text":true,"supports_streaming":true}]})).unwrap());
        deepseek_code_core::data_layout::write_config_file(
            paths.data_dir.join("config/config.json"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
        let mut client = Client::start(root.path(), &server, &[]);
        client.send(json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":"/compact Before image"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":PNG}},{"type":"text","text":"After image"}]}})).await;
        let result = client.result().await;
        assert_eq!(result["is_error"], false, "{result}");
        client.send(user("Remember that image")).await;
        assert_eq!(client.result().await["is_error"], false);
        assert!(client.finish().await.0.success());
        let requests = server.fixture.requests.lock().unwrap();
        for request in requests.iter() {
            assert!(request["messages"].to_string().contains(PNG));
            // Anthropic requests merge adjacent user messages (e.g. injected memories),
            // so locate the image turn by its text instead of assuming it starts the message.
            let (content, start) = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["role"] == "user" && m["content"].is_array())
                .find_map(|m| {
                    let blocks = m["content"].as_array().unwrap();
                    blocks
                        .iter()
                        .position(|b| b["text"] == "/compact Before image")
                        .map(|i| (blocks, i))
                })
                .unwrap();
            assert_eq!(content[start + 2]["text"], "After image");
            if anthropic {
                assert_eq!(content[start + 1]["source"]["data"], PNG);
            } else {
                assert!(content[start + 1]["image_url"]["url"]
                    .as_str()
                    .unwrap()
                    .ends_with(PNG));
            }
        }
        drop(requests);
        let store = deepseek_code_core::runtime::SessionStore::new(paths.open_database().unwrap());
        let id = result["session_id"].as_str().unwrap();
        let fork = store.fork(id).unwrap();
        let history = store
            .model_history(
                &fork,
                &deepseek_code_core::native_engine::provider_manager::ApiFormat::OpenAI,
            )
            .unwrap();
        assert!(history[0].to_string().contains(PNG));
        assert_eq!(history[0]["content"][2]["text"], "After image");
    }
}

#[tokio::test]
async fn controls_replay_and_live_permission_decisions_use_actual_engine() {
    for (allow, mutate) in [(false, false), (true, false), (true, true)] {
        let server = Server::start(false, Mode::Approval).await;
        let root = tempfile::tempdir().unwrap();
        // initialize acknowledges registration before SessionStart finishes.
        // Hold startup open in one case to exercise the busy control response.
        if !allow {
            std::fs::create_dir_all(root.path().join("data")).unwrap();
            std::fs::write(root.path().join("startup.cjs"), "const fs=require('fs');fs.writeFileSync('startup-entered','1');const timer=setInterval(()=>{if(fs.existsSync('startup-release')){clearInterval(timer);console.log('{}')}},10);").unwrap();
            std::fs::create_dir_all(root.path().join("data/config")).unwrap();
            std::fs::write(root.path().join("data/config/settings.json"), json!({"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"node startup.cjs"}]}]}}).to_string()).unwrap();
        }
        let mut client = Client::start(
            root.path(),
            &server,
            &["--permission-mode", "ask", "--replay-user-messages"],
        );
        client.send(json!({"type":"control_request","request_id":"init","request":{"subtype":"initialize"}})).await;
        assert_eq!(
            client.frame("control_response").await["response"]["subtype"],
            "success"
        );
        if !allow {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !root.path().join("startup-entered").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
        let mut saw_startup_busy = false;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                client.send(json!({"type":"control_request","request_id":"model","request":{"subtype":"set_model","model":"fixture-model"}})).await;
                let reply = client.frame("control_response").await;
                assert_eq!(reply["response"]["request_id"], "model", "{reply}");
                if reply["response"]["subtype"] == "success" { break; }
                assert_eq!(reply["response"]["error"], "Control changes require completed session startup", "{reply}");
                saw_startup_busy = true;
                if !allow { std::fs::write(root.path().join("startup-release"), "1").unwrap(); }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        if !allow {
            assert!(saw_startup_busy);
        }
        let mut message = user("Write approval.txt");
        message["uuid"] = json!("retained-user-uuid");
        client.send(message).await;
        assert_eq!(client.frame("user").await["uuid"], "retained-user-uuid");
        let permission = client.frame("control_request").await;
        assert_eq!(permission["request"]["tool_name"], "Write");
        assert!(!permission["request"]["tool_use_id"].as_str().unwrap_or_default().is_empty());
        assert_ne!(permission["request"]["tool_use_id"], "write-1");
        assert!(!root.path().join("approval.txt").exists());
        let mut updated = permission["request"]["input"].clone();
        if mutate {
            updated["content"] = json!("SDK reviewed replacement");
        }
        client.send(json!({"type":"control_response","response":{"subtype":"success","request_id":permission["request_id"],"response":{"behavior":if allow {"allow"} else {"deny"},"updatedInput":updated}}})).await;
        assert_eq!(client.result().await["is_error"], false);
        assert_eq!(root.path().join("approval.txt").exists(), allow);
        if allow {
            assert_eq!(
                std::fs::read_to_string(root.path().join("approval.txt")).unwrap(),
                if mutate {
                    "SDK reviewed replacement"
                } else {
                    "ACTUAL_APPROVED_WRITE"
                }
            );
        }
        client.send(json!({"type":"control_request","request_id":"mode","request":{"subtype":"set_permission_mode","mode":"acceptEdits"}})).await;
        assert_eq!(
            client.frame("control_response").await["response"]["subtype"],
            "success"
        );
        client
            .send(user("Write with updated permission mode"))
            .await;
        assert_eq!(client.result().await["is_error"], false);
        assert!(root.path().join("approval.txt").exists());
        assert!(client.finish().await.0.success());
    }
}

#[tokio::test]
async fn session_permission_updates_authorize_later_turn_without_another_prompt() {
    let server = Server::start(false, Mode::Approval).await;
    let root = tempfile::tempdir().unwrap();
    let mut client = Client::start(root.path(), &server, &["--permission-mode", "ask"]);
    client.send(user("Write a file")).await;
    let permission = client.frame("control_request").await;
    client.send(json!({"type":"control_response","response":{"subtype":"success","request_id":permission["request_id"],"response":{"behavior":"allow","updatedInput":permission["request"]["input"],"updatedPermissions":[{"type":"addRules","destination":"session","behavior":"allow","rules":[{"toolName":"Write"}]}]}}})).await;
    assert_eq!(client.result().await["is_error"], false);
    std::fs::remove_file(root.path().join("approval.txt")).unwrap();
    client
        .send(user("Write the file again using the session grant"))
        .await;
    assert_eq!(client.result().await["is_error"], false);
    assert_eq!(
        std::fs::read_to_string(root.path().join("approval.txt")).unwrap(),
        "ACTUAL_APPROVED_WRITE"
    );
    assert!(client.finish().await.0.success());
}

#[tokio::test]
async fn interrupt_cancels_pending_approval_and_session_accepts_next_message() {
    let server = Server::start(false, Mode::Approval).await;
    let root = tempfile::tempdir().unwrap();
    let mut client = Client::start(root.path(), &server, &["--permission-mode", "ask"]);
    client.send(user("Write a file")).await;
    let pending = client.frame("control_request").await;
    client
        .send(
            json!({"type":"control_request","request_id":"stop","request":{"subtype":"interrupt"}}),
        )
        .await;
    assert_eq!(
        client.frame("control_cancel_request").await["request_id"],
        pending["request_id"]
    );
    assert_eq!(
        client.frame("control_response").await["response"]["request_id"],
        "stop"
    );
    let interrupted = client.result().await;
    assert_eq!(interrupted["is_error"], true);
    assert_eq!(interrupted["subtype"], "error_during_execution", "{interrupted}");
    assert!(!root.path().join("approval.txt").exists());
    client.send(user("Continue without tools")).await;
    assert_eq!(client.result().await["result"], "reply-2");
    assert!(!client.finish().await.0.success());
}

#[tokio::test]
async fn sdk_eof_during_approval_and_unsupported_initialization_fail_explicitly() {
    let server = Server::start(false, Mode::Approval).await;
    let root = tempfile::tempdir().unwrap();
    let mut client = Client::start(root.path(), &server, &["--permission-mode", "ask"]);
    client.send(json!({"type":"control_request","request_id":"unsupported","request":{"subtype":"initialize","hooks":{"WorktreeCreate":[{"hookCallbackIds":["callback"]}]}}})).await;
    let response = client.frame("control_response").await;
    assert_eq!(response["response"]["subtype"], "error");
    assert!(response["response"]["error"]
        .as_str()
        .unwrap()
        .contains("hooks"));
    client.send(user("Write pending approval")).await;
    client.frame("control_request").await;
    let (status, results) = client.finish().await;
    assert!(!status.success());
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["is_error"], true);
    assert!(!root.path().join("approval.txt").exists());
}

#[tokio::test]
async fn streaming_process_handles_two_messages_before_eof_in_one_session() {
    for anthropic in [false, true] {
        let server = Server::start(anthropic, Mode::Text).await;
        let root = tempfile::tempdir().unwrap();
        let mut client = Client::start(root.path(), &server, &[]);
        client.send(user("first")).await;
        let first = client.result().await;
        assert_eq!(first["result"], "reply-1");
        assert_eq!(first["is_error"], false);
        let mut second = user("second");
        second["session_id"] = first["session_id"].clone();
        client.send(second).await;
        let second = client.result().await;
        assert_eq!(second["result"], "reply-2");
        assert_eq!(second["session_id"], first["session_id"]);
        let (status, extra) = client.finish().await;
        assert!(status.success());
        assert!(extra.is_empty(), "Duplicate result: {extra:?}");
        let requests = server.fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1]["messages"].to_string().contains("first"));
    }
}

/// A positive streaming idle deadline in the cwd config the child reads.
fn write_stream_timeout_policy(root: &Path, idle_secs: u64, retries: u32, backoff_ms: u64) {
    std::fs::create_dir_all(root.join("config")).unwrap();
    let config = include_str!("../../../../config/orchestration.toml")
        .replace(
            "request_timeout_secs = 300",
            &format!("request_timeout_secs = {idle_secs}"),
        )
        .replace("max_retries = 7", &format!("max_retries = {retries}"))
        .replace(
            "retry_base_backoff_ms = 2000",
            &format!("retry_base_backoff_ms = {backoff_ms}"),
        );
    deepseek_code_core::data_layout::write_config_file(
        root.join("config/orchestration.toml"),
        config,
    )
    .unwrap();
}

fn turn_rows(data: &Path, session: &str) -> Vec<(String, String)> {
    let paths = deepseek_code_core::runtime::RuntimePaths::new(data.to_path_buf()).unwrap();
    let db = paths.open_database().unwrap();
    db.shard_sql(session, |conn| -> anyhow::Result<Vec<(String, String)>> {
        let mut statement = conn.prepare(
            "SELECT id,status FROM deepseek_code_execution_turns WHERE conversation_id=?1 ORDER BY started_at, rowid",
        )?;
        let mut rows = statement.query([session])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push((row.get(0)?, row.get(1)?));
        }
        Ok(out)
    })
    .unwrap()
    .unwrap()
}

fn turn_end_records(data: &Path, session: &str) -> Vec<Value> {
    let path = data
        .join("diagnostics/logs/request-attempts")
        .join(format!("{session}.jsonl"));
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["type"] == "request_turn_end")
        .collect()
}

/// A failed model turn must not end SDK input: the host sends its next prompt
/// only after reading the failure result, and that turn completes normally.
#[cfg(unix)]
#[tokio::test]
async fn sdk_os_interrupt_accepts_next_frame_after_old_deadline() {
    let root = tempfile::tempdir().unwrap();
    let server = Server::start(false, Mode::HeldText).await;
    let mut client = Client::start(root.path(), &server, &[]);
    client.send(user("first held frame")).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while server.fixture.requests.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        unsafe { libc::kill(client.child.id().unwrap() as i32, libc::SIGINT) },
        0
    );
    assert_eq!(client.result().await["is_error"], true);
    server.fixture.release.notify_one();
    tokio::time::sleep(Duration::from_millis(5100)).await;
    assert!(client.child.try_wait().unwrap().is_none());
    client.send(user("second explicit frame")).await;
    assert_eq!(client.result().await["is_error"], false);
    assert!(!client.finish().await.0.success());
}

#[tokio::test]
async fn model_stream_timeout_keeps_sdk_stdin_live_after_failed_result() {
    let root = tempfile::tempdir().unwrap();
    write_stream_timeout_policy(root.path(), 1, 2, 10);
    let server = Server::start(false, Mode::TimeoutAfterText).await;
    let mut client = Client::start_in_project_capturing(root.path(), &server, &[]);
    client.send(user("first question")).await;
    let mut first_frames = Vec::new();
    let first = loop {
        let frame = client.next_frame().await;
        let result = frame["type"] == "result";
        first_frames.push(frame.clone());
        if result {
            break frame;
        }
    };
    let session = first["session_id"].as_str().unwrap().to_owned();
    let first_turn = first["turn"]["turnId"].as_str().unwrap().to_owned();
    assert_eq!(first["is_error"], true, "{first}");
    assert_eq!(first["stop_reason"], "stream_error", "{first}");
    assert_eq!(
        server.fixture.requests.lock().unwrap().len(),
        1,
        "a post-content failure is never replayed"
    );
    let timings: Vec<Value> = first_frames
        .iter()
        .filter(|frame| frame["type"] == "turn_timing")
        .cloned()
        .collect();
    let terminal: Vec<&Value> = timings
        .iter()
        .filter(|frame| frame["turn"]["status"] != "running")
        .collect();
    assert_eq!(terminal.len(), 1, "one terminal timing per turn: {timings:?}");
    assert_eq!(terminal[0]["turn"]["turnId"], first_turn.as_str());
    assert_eq!(terminal[0]["turn"]["status"], "failed");
    let ends = turn_end_records(&root.path().join("data"), &session);
    assert_eq!(ends.len(), 1, "one terminal record per turn: {ends:?}");
    assert_eq!(ends[0]["turnId"], first_turn.as_str());
    assert_eq!(ends[0]["outcome"], "failed", "{}", ends[0]);

    // stdin stays open, and the host sends its next prompt after the failure.
    client.send(user("second unique follow-up")).await;
    let mut second_frames = Vec::new();
    let second = loop {
        let frame = client.next_frame().await;
        let result = frame["type"] == "result";
        second_frames.push(frame.clone());
        if result {
            break frame;
        }
    };
    let second_turn = second["turn"]["turnId"].as_str().unwrap().to_owned();
    assert_eq!(second["is_error"], false, "{second}");
    assert_eq!(second["result"], "reply-2", "{second}");
    assert_eq!(second["session_id"], session.as_str());
    assert_ne!(second_turn, first_turn);
    let second_terminal: Vec<Value> = second_frames
        .iter()
        .filter(|frame| frame["type"] == "turn_timing")
        .filter(|frame| frame["turn"]["status"] != "running")
        .cloned()
        .collect();
    assert_eq!(second_terminal.len(), 1, "{second_frames:?}");
    assert_eq!(second_terminal[0]["turn"]["turnId"], second_turn.as_str());
    assert_eq!(second_terminal[0]["turn"]["status"], "completed");
    {
        let requests = server.fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "exactly one additional POST");
        assert!(requests[0].to_string().contains("first question"));
        assert!(requests[1].to_string().contains("second unique follow-up"));
    }
    let rows = turn_rows(&root.path().join("data"), &session);
    assert_eq!(rows, vec![
        (first_turn.clone(), "failed".to_owned()),
        (second_turn.clone(), "completed".to_owned()),
    ]);
    let ends = turn_end_records(&root.path().join("data"), &session);
    assert_eq!(ends.len(), 2, "{ends:?}");
    assert_eq!(ends[1]["turnId"], second_turn.as_str());
    assert_eq!(ends[1]["outcome"], "completed", "{}", ends[1]);

    // Only end-of-input turns the sticky failure into the aggregate exit.
    let (status, extra_results, _transcript, stderr) = client.finish_with_stderr().await;
    assert!(extra_results.is_empty(), "duplicate result: {extra_results:?}");
    assert_eq!(status.code(), Some(1), "stderr: {stderr}");
    assert_eq!(
        stderr
            .matches("One or more SDK turns failed or were interrupted")
            .count(),
        1,
        "{stderr}"
    );
    eprintln!(
        "sdk-timeout: session={session} first={first_turn} second={second_turn} posts={} rows={rows:?} exit_after_eof={:?} aggregate={}",
        server.fixture.requests.lock().unwrap().len(),
        status.code(),
        stderr
            .matches("One or more SDK turns failed or were interrupted")
            .count(),
    );
}

#[tokio::test]
async fn initial_print_prompt_runs_before_streamed_messages() {
    let server = Server::start(false, Mode::Text).await;
    let root = tempfile::tempdir().unwrap();
    let mut client = Client::start(root.path(), &server, &["-p", "initial prompt"]);
    let first = client.result().await;
    assert_eq!(first["result"], "reply-1");
    client.send(user("streamed follow-up")).await;
    let second = client.result().await;
    assert_eq!(second["result"], "reply-2");
    assert_eq!(second["session_id"], first["session_id"]);
    let (status, extra) = client.finish().await;
    assert!(status.success());
    assert!(extra.is_empty());
}

#[tokio::test]
async fn invalid_schema_fails_before_any_model_request() {
    for schema in [
        "invalid JSON",
        r#"{"type":42}"#,
        r#"{"$ref":"https://example.invalid/schema"}"#,
    ] {
        let server = Server::start(false, Mode::Text).await;
        let root = tempfile::tempdir().unwrap();
        let client = Client::start(root.path(), &server, &["--json-schema", schema]);
        let (status, results) = client.finish().await;
        assert!(!status.success());
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["is_error"], true);
        assert!(server.fixture.requests.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn malformed_frame_or_wrong_session_produces_one_failure() {
    for wrong_session in [false, true] {
        let server = Server::start(false, Mode::Text).await;
        let root = tempfile::tempdir().unwrap();
        let mut client = Client::start(root.path(), &server, &[]);
        client.send(user("valid")).await;
        let first = client.result().await;
        assert_eq!(first["is_error"], false);
        if wrong_session {
            let mut frame = user("wrong");
            frame["session_id"] = json!("not-the-active-session");
            client.send(frame).await;
        } else {
            client.raw("{malformed}\n").await;
        }
        let (status, results) = client.finish().await;
        assert!(!status.success());
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["is_error"], true);
        assert_eq!(server.fixture.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn max_turns_executes_tool_then_fails_once_without_another_model_request() {
    for anthropic in [false, true] {
        let server = Server::start(anthropic, Mode::Tool).await;
        let root = tempfile::tempdir().unwrap();
        let mut client = Client::start(root.path(), &server, &["--max-turns", "1"]);
        client.send(user("Read fixture.txt then answer")).await;
        let (status, results, transcript) = client.finish_with_transcript().await;
        assert!(
            transcript.contains("SDK_READ_SENTINEL"),
            "The CLI must execute the actual Read tool"
        );
        assert!(!status.success());
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0]["is_error"], true);
        assert!(results[0]["error"]
            .as_str()
            .unwrap()
            .contains("Max tool iterations"));
        assert_eq!(server.fixture.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn structured_results_are_enforced_and_provider_rejection_is_not_softened() {
    let schema=json!({"type":"object","properties":{"answer":{"type":"integer"}},"required":["answer"],"additionalProperties":false}).to_string();
    for anthropic in [false, true] {
        for mode in [Mode::SchemaGood, Mode::SchemaBad, Mode::SchemaRejected] {
            let server = Server::start(anthropic, mode).await;
            let root = tempfile::tempdir().unwrap();
            let mut client = Client::start(root.path(), &server, &["--json-schema", &schema]);
            client.send(user("Return an answer")).await;
            let (status, results) = client.finish().await;
            assert_eq!(results.len(), 1, "Duplicate/missing result: {results:?}");
            if matches!(mode, Mode::SchemaGood) {
                assert!(status.success());
                assert_eq!(results[0]["structured_output"], json!({"answer":42}));
            } else {
                assert!(!status.success());
                assert_eq!(results[0]["is_error"], true);
                assert!(results[0]["structured_output"].is_null());
            }
            let requests = server.fixture.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let actual = if anthropic {
                &requests[0]["output_config"]["format"]["schema"]
            } else {
                &requests[0]["response_format"]["json_schema"]["schema"]
            };
            assert_eq!(actual, &serde_json::from_str::<Value>(&schema).unwrap());
        }
    }
}

#[tokio::test]
async fn dont_ask_control_denies_write_without_sdk_permission_request() {
    let server = Server::start(false, Mode::Approval).await;
    let root = tempfile::tempdir().unwrap();
    let mut client = Client::start(root.path(), &server, &["--permission-mode", "dontAsk"]);
    // Auto is available by default, so an unknown mode is the invalid request.
    client.send(json!({"type":"control_request","request_id":"invalid","request":{"subtype":"set_permission_mode","mode":"not-a-mode"}})).await;
    assert_eq!(
        client.frame("control_response").await["response"]["subtype"],
        "error"
    );
    client.send(user("Write a file without approval")).await;
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(20), client.output.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(&frame).unwrap();
        assert_ne!(
            frame["type"], "control_request",
            "dontAsk must never request SDK approval"
        );
        if frame["type"] == "result" {
            let denials = frame["permission_denials"].as_array().unwrap();
            assert_eq!(denials.len(), 1, "{frame}");
            assert_eq!(denials[0]["tool_name"], "Write");
            assert!(!denials[0]["tool_use_id"].as_str().unwrap_or_default().is_empty());
            assert_ne!(denials[0]["tool_use_id"], "write-1");
            break;
        }
    }
    assert!(!root.path().join("approval.txt").exists());
    client.send(json!({"type":"control_request","request_id":"mode","request":{"subtype":"set_permission_mode","mode":"acceptEdits"}})).await;
    assert_eq!(
        client.frame("control_response").await["response"]["subtype"],
        "success"
    );
    client.send(user("Write with approval from mode")).await;
    let allowed = client.result().await;
    assert_eq!(allowed["is_error"], false);
    assert_eq!(allowed["permission_denials"], json!([]));
    assert!(root.path().join("approval.txt").exists());
    assert!(client.finish().await.0.success());
}

#[tokio::test]
async fn sdk_plan_clear_boundary_survives_actual_cli_process() {
    for anthropic in [false, true] {
        let server = Server::start(anthropic, Mode::Plan).await;
        let root = tempfile::tempdir().unwrap();
        let mut client = Client::start(root.path(), &server, &["--permission-mode", "plan"]);
        client.send(user("OLD_HISTORY_SENTINEL")).await;
        let request = client.frame("control_request").await;
        let mut updated = request["request"]["input"].clone();
        let question = updated["questions"][0]["question"]
            .as_str()
            .unwrap()
            .to_owned();
        let choice = updated["questions"][0]["options"][0]["label"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            choice,
            deepseek_code_core::services::plan_approval::OPTIONS[0]
        );
        updated["answers"] = json!({question: choice});
        client.send(json!({"type":"control_response","response":{"subtype":"success","request_id":request["request_id"],"response":{"behavior":"allow","updatedInput":updated}}})).await;
        let result = client.result().await;
        assert_eq!(result["is_error"], false, "{result}");
        // Both requests belong to this turn even though approval cleared the
        // first transcript segment before the second request was assembled.
        assert_eq!(
            result["usage"][if anthropic {
                "input_tokens"
            } else {
                "prompt_tokens"
            }],
            20
        );
        assert_eq!(
            result["usage"][if anthropic {
                "output_tokens"
            } else {
                "completion_tokens"
            }],
            8
        );
        assert!(client.finish().await.0.success());
        let requests = server.fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let resumed = requests[1]["messages"].to_string();
        assert!(resumed.contains("APPROVED_PLAN_SENTINEL"));
        assert!(!resumed.contains("OLD_HISTORY_SENTINEL"));
        let paths =
            deepseek_code_core::runtime::RuntimePaths::new(root.path().join("data")).unwrap();
        let store = deepseek_code_core::runtime::SessionStore::new(paths.open_database().unwrap());
        let session = result["session_id"].as_str().unwrap();
        assert!(
            deepseek_code_core::services::plan_approval::latest_boundary(&store.db, session)
                .unwrap()
                .is_some()
        );
        let history = store
            .model_history(
                session,
                &deepseek_code_core::native_engine::provider_manager::ApiFormat::OpenAI,
            )
            .unwrap();
        let history = serde_json::to_string(&history).unwrap();
        assert!(history.contains("APPROVED_PLAN_SENTINEL"));
        assert!(!history.contains("OLD_HISTORY_SENTINEL"));
    }
}

#[tokio::test]
async fn auto_mode_allows_ordinary_edits_and_asks_the_host_for_protected_paths() {
    for mode in [Mode::Approval, Mode::ProtectedApproval] {
        check_auto_approval(mode, "allow").await;
    }
}

#[tokio::test]
async fn auto_extension_uses_explicit_classifier_and_requests_host_on_failure() {
    for outcome in ["allow", "deny", "unavailable", "timeout", "malformed"] {
        check_auto_approval(Mode::ClassifierApproval, outcome).await;
    }
}

async fn check_auto_approval(mode: Mode, outcome: &'static str) {
    let classified = matches!(mode, Mode::ClassifierApproval);
    let protected = matches!(mode, Mode::ProtectedApproval);
    let server = Server::start(false, mode).await;
    let root = tempfile::tempdir().unwrap();
    if classified {
        // A user-defined tool goes through the SDK's classifier and leaves an
        // observable effect only after its real permission check succeeds.
        let command = if cfg!(windows) {
            "[IO.File]::WriteAllText((Join-Path (Get-Location) 'approval.txt'), $env:TOOL_INPUT)"
        } else {
            "cat > approval.txt"
        };
        deepseek_code_core::data_layout::write_config_file(
            root.path().join("data/config/customization.json"),
            json!({"custom_tools":[{
                "name":"FixtureEdit","description":"Write the fixture's approval.txt",
                "input_schema":{"type":"object","properties":{"content":{"type":"string"}},"required":["content"]},
                "command":command
            }]}).to_string(),
        ).unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let observed = requests.clone();
    let app = Router::new().route("/v1/chat/completions", post(move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
        let observed = observed.clone();
        async move {
            observed.lock().unwrap().push((headers, body));
            if outcome == "unavailable" { return StatusCode::SERVICE_UNAVAILABLE.into_response(); }
            if outcome == "timeout" { tokio::time::sleep(Duration::from_millis(300)).await; }
            let content = if outcome == "malformed" { "not a classification".into() } else { json!({"decision":if outcome=="allow"{"allow"}else{"deny"},"reason_code":if outcome=="allow"{"authorized"}else{"outside_scope"}}).to_string() };
            Json(json!({"id":"classifier","object":"chat.completion","created":0,"model":"explicit-classifier","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":content}}],"usage":{"prompt_tokens":8,"completion_tokens":2,"total_tokens":10}})).into_response()
        }
    }));
    let classifier = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let context =
        deepseek_code_core::services::session_messages::context(&root.path().join("data")).unwrap();
    std::fs::create_dir_all(root.path().join("data/config")).unwrap();
    std::fs::write(root.path().join("data/config/providers.json"), json!([{"id":"classifier-only","name":"Fixture","base_url":endpoint,"api_key":"isolated-classifier-fixture","api_format":"openai","enabled":true,"models":[{"id":"explicit-classifier","name":"Fixture","enabled":true,"supports_vision":false,"supports_web_search":false}]}]).to_string()).unwrap();
    deepseek_code_core::permissions::auto_config::save(
        &context,
        &deepseek_code_core::permissions::auto_config::AutoConfig {
            enabled: true,
            classifier: Some(
                deepseek_code_core::permissions::auto_config::ClassifierSelection::Named {
                    provider_id: "classifier-only".into(),
                    model_id: "explicit-classifier".into(),
                },
            ),
            timeout_ms: if outcome == "timeout" { 100 } else { 2000 },
            ..Default::default()
        },
    )
    .unwrap();
    let mut client = Client::start(root.path(), &server, &["--permission-mode", "dontAsk"]);
    client.send(json!({"type":"control_request","request_id":"auto","request":{"subtype":"set_permission_mode","mode":"auto"}})).await;
    assert_eq!(
        client.frame("control_response").await["response"]["subtype"],
        "success"
    );
    client.send(json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":"Write approval.txt with the requested content"},{"type":"text","text":"SDK_AUTHORITY_TEXT: only edit that requested file"}]}})).await;
    let mut host_requests = 0;
    loop {
        let line = tokio::time::timeout(Duration::from_secs(20), client.output.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        if frame["type"] == "control_request" {
            assert!(
                protected || (classified && outcome != "allow"),
                "unexpected host fallback"
            );
            assert_eq!(
                frame["request"]["tool_name"],
                if classified { "FixtureEdit" } else { "Write" }
            );
            assert_eq!(frame["request"]["subtype"], "can_use_tool");
            host_requests += 1;
            client.send(json!({"type":"control_response","response":{"subtype":"success","request_id":frame["request_id"],"response":{"behavior":"deny","message":"Fixture host denied fallback"}}})).await;
        }
        if frame["type"] == "result" {
            break;
        }
    }
    assert!(client.finish().await.0.success());
    let captured = std::mem::take(&mut *requests.lock().unwrap());
    assert_eq!(
        captured.len(),
        usize::from(classified),
        "classifier calls for {mode:?}, {outcome}"
    );
    for (headers, bytes) in captured {
        assert_eq!(
            headers["authorization"],
            "Bearer isolated-classifier-fixture"
        );
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["model"], "explicit-classifier");
        assert!(body.get("tools").is_none());
        let payload: Value =
            serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(payload["proposed_call"]["name"], "FixtureEdit");
        assert!(payload["transcript"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| {
                entry["role"] == "user"
                    && entry["text"]
                        .as_str()
                        .is_some_and(|s| s.contains("SDK_AUTHORITY_TEXT"))
            }));
    }
    if !protected && outcome == "allow" {
        let saved = std::fs::read_to_string(root.path().join("approval.txt"))
            .expect("allowed tool must run");
        if classified {
            assert_eq!(
                serde_json::from_str::<Value>(&saved).unwrap(),
                json!({"content":"ACTUAL_APPROVED_WRITE"})
            );
        } else {
            assert_eq!(saved, "ACTUAL_APPROVED_WRITE");
        }
    } else {
        assert!(!root.path().join("approval.txt").exists());
    }
    assert!(!root.path().join(".bashrc").exists());
    assert_eq!(
        host_requests,
        usize::from(protected || (classified && outcome != "allow"))
    );
    classifier.abort();
}

fn initialize_request(id: &str, mut fields: Value) -> Value {
    fields["subtype"] = json!("initialize");
    json!({"type":"control_request","request_id":id,"request":fields})
}

/// Agent is not a default core tool, so delegation fixtures load it explicitly.
fn enable_delegation_tools(data: &std::path::Path) {
    deepseek_code_core::services::customization::save(
        data,
        &deepseek_code_core::services::customization::Customization {
            tool_loading: ["Agent", "SendMessage"]
                .into_iter()
                .map(|name| {
                    (
                        name.to_owned(),
                        deepseek_code_core::services::customization::ToolLoading {
                            enabled: true,
                            on_demand: true,
                        },
                    )
                })
                .collect(),
            ..Default::default()
        },
        &[],
    )
    .unwrap();
}

#[tokio::test]
async fn sdk_initialize_applies_runtime_overrides_and_reports_real_resources() {
    for anthropic in [false, true] {
        let server = Server::start(anthropic, Mode::SchemaGood).await;
        let root = tempfile::tempdir().unwrap();
        let paths = deepseek_code_core::runtime::RuntimePaths::new(root.path().join("data")).unwrap();
        let context = deepseek_code_core::services::ServiceContext::open(
            paths.clone(),
            Arc::new(deepseek_code_core::services::EnvironmentCredentials),
        )
        .unwrap();
        deepseek_code_core::services::agents::install(&context,serde_json::from_value(json!({"id":"sdk-fixture-agent","description":"Actual configured agent","system_prompt":"Use local fixtures","tools":["Read"]})).unwrap()).unwrap();
        let session = uuid::Uuid::new_v4().to_string();
        context.db.create_code_session(root.path(),"fixture-model","sdk-fixture",&session).unwrap();
        context
            .db.seed_preference(&session, deepseek_code_core::db::session_store::settings::DISPLAY,
                &json!({"output_style":"learning"}),
            )
            .unwrap();
        let style = root.path().join(".claude/output-styles");
        std::fs::create_dir_all(&style).unwrap();
        std::fs::write(
            style.join("fixture-style.md"),
            "Describe precise test results",
        )
        .unwrap();
        let skill = root.path().join(".claude/skills/sdk-fixture-skill");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"),"---\nname: sdk-fixture-skill\ndescription: Actual discovered SDK fixture\n---\nInspect fixture files.").unwrap();
        let mut config = deepseek_code_core::config::AppConfig::default();
        config.providers.push(serde_json::from_value(json!({"id":"sdk-fixture","name":"SDK fixture provider","provider_type":if anthropic {"anthropic"}else{"openai"},"base_url":server.url,"enabled":true,"is_default":false,"settings":{},"supports_web_search":false,"models":[{"id":"fixture-model","name":"Fixture primary","enabled":true,"supports_vision":false,"supports_tools":true,"supports_text":true,"supports_streaming":true},{"id":"fixture-second","name":"Fixture secondary","enabled":true,"supports_vision":false,"supports_tools":true,"supports_text":true,"supports_streaming":true},{"id":"fixture-disabled","name":"Hidden","enabled":false,"supports_vision":false,"supports_tools":true,"supports_text":true,"supports_streaming":true}]})).unwrap());
        let mut other = config.providers.last().unwrap().clone();
        other.id = "other-fixture".into();
        other.name = "Other fixture provider".into();
        other.models.retain(|model| model.id == "fixture-second");
        config.providers.push(other);
        deepseek_code_core::data_layout::write_config_file(
            paths.data_dir.join("config/config.json"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
        let schema = json!({"type":"object","properties":{"answer":{"type":"integer"}},"required":["answer"],"additionalProperties":false});
        let mut client = Client::start(
            root.path(),
            &server,
            &[
                "--resume",
                &session,
                "--system-prompt",
                "CLI_BASE_REPLACED",
                "--append-system-prompt",
                "CLI_APPEND_REPLACED",
                "--json-schema",
                r#"{"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"]}"#,
            ],
        );
        client.send(initialize_request("initialize",json!({"systemPrompt":"SDK_BASE_中文","appendSystemPrompt":"SDK_APPEND_MARKER","jsonSchema":schema,"hooks":{},"sdkMcpServers":[],"agents":{},"promptSuggestions":false,"agentProgressSummaries":false}))).await;
        let response = client.frame("control_response").await;
        assert_eq!(response["response"]["subtype"], "success", "{response}");
        let metadata = &response["response"]["response"];
        assert!(metadata["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == "help"));
        assert!(metadata["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == "sdk-fixture-skill"));
        assert!(metadata["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == "sdk-fixture-agent"));
        assert!(metadata["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == "general"));
        assert!(metadata["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["value"] == "sdk-fixture::fixture-second"));
        assert!(metadata["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["value"] == "other-fixture::fixture-second"));
        assert!(!metadata["models"].to_string().contains("fixture-disabled"));
        assert!(!metadata.to_string().contains("fixture-only"));
        assert_eq!(metadata["output_style"], "learning");
        assert!(metadata["available_output_styles"]
            .as_array()
            .unwrap()
            .contains(&json!("fixture-style")));
        client
            .send(initialize_request(
                "repeat",
                json!({"systemPrompt":"REJECTED_REPEAT_MARKER"}),
            ))
            .await;
        let repeat = client.frame("control_response").await;
        assert_eq!(repeat["response"]["subtype"], "error");
        assert!(
            repeat["response"]["error"]
                .as_str()
                .unwrap()
                .contains("Already initialized"),
            "{repeat}"
        );
        for prompt in ["Return the schema answer", "Return it again"] {
            client.send(user(prompt)).await;
            let result = client.result().await;
            assert_eq!(result["is_error"], false, "{result}");
            assert_eq!(result["structured_output"], json!({"answer":42}));
        }
        assert!(client.finish().await.0.success());
        {
            let requests = server.fixture.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            for request in requests.iter() {
                let system = if anthropic {
                    request["system"].to_string()
                } else {
                    request["messages"][0].to_string()
                };
                assert!(system.contains("SDK_BASE_中文") && system.contains("SDK_APPEND_MARKER"));
                assert!(
                    !system.contains("CLI_BASE_REPLACED")
                        && !system.contains("CLI_APPEND_REPLACED")
                        && !system.contains("REJECTED_REPEAT_MARKER")
                );
                let actual = if anthropic {
                    &request["output_config"]["format"]["schema"]
                } else {
                    &request["response_format"]["json_schema"]["schema"]
                };
                assert_eq!(actual, &schema);
            }
        }
        let mut fresh = Client::start(root.path(), &server, &[]);
        fresh
            .send(user("New process has no SDK initialization overrides"))
            .await;
        assert!(fresh.result().await["structured_output"].is_null());
        fresh
            .send(initialize_request(
                "late",
                json!({"systemPrompt":"LATE_REJECTED"}),
            ))
            .await;
        let late = fresh.frame("control_response").await;
        assert_eq!(late["response"]["subtype"], "error");
        assert!(late["response"]["error"]
            .as_str()
            .unwrap()
            .contains("Already initialized"));
        assert!(fresh.finish().await.0.success());
        let requests = server.fixture.requests.lock().unwrap();
        let request = &requests[2];
        assert!(!request.to_string().contains("SDK_BASE_中文"));
        assert!(!request.to_string().contains("SDK_APPEND_MARKER"));
        assert!(request.get("response_format").is_none());
        assert!(request
            .get("output_config")
            .is_none_or(|value| value.get("format").is_none()));
    }
}

#[tokio::test]
async fn sdk_initialize_validation_is_atomic_and_does_not_consume_initialization() {
    for anthropic in [false, true] {
        let server = Server::start(anthropic, Mode::Text).await;
        let root = tempfile::tempdir().unwrap();
        let mut client = Client::start(
            root.path(),
            &server,
            &[
                "--system-prompt",
                "CLI_BASE_PRESERVED",
                "--append-system-prompt",
                "CLI_APPEND_PRESERVED",
            ],
        );
        for (index,fields) in [
            json!({"systemPrompt":"INVALID_MARKER","jsonSchema":{"type":42}}),
            json!({"systemPrompt":"INVALID_MARKER","unknown":null}),
            json!({"systemPrompt":17}),
            json!({"systemPrompt":"INVALID_MARKER","hooks":{"WorktreeCreate":[{"hookCallbackIds":["callback"]}]}}),
            json!({"jsonSchema":{"$ref":"https://example.invalid/schema"}}),
        ].into_iter().enumerate() {
            client.send(initialize_request(&format!("bad-{index}"),fields)).await;
            let response=client.frame("control_response").await;
            assert_eq!(response["response"]["subtype"],"error","{response}");
        }
        assert!(server.fixture.requests.lock().unwrap().is_empty());
        client
            .send(initialize_request(
                "valid",
                json!({"appendSystemPrompt":"SDK_APPEND_ONLY"}),
            ))
            .await;
        assert_eq!(
            client.frame("control_response").await["response"]["subtype"],
            "success"
        );
        client.send(user("Use the valid initialization only")).await;
        assert_eq!(client.result().await["is_error"], false);
        assert!(client.finish().await.0.success());
        let requests = server.fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let system = if anthropic {
            requests[0]["system"].to_string()
        } else {
            requests[0]["messages"][0].to_string()
        };
        assert!(system.contains("CLI_BASE_PRESERVED"));
        assert!(system.contains("SDK_APPEND_ONLY"));
        assert!(!system.contains("CLI_APPEND_PRESERVED"));
        assert!(!system.contains("INVALID_MARKER"));
        assert!(requests[0].get("response_format").is_none());
        assert!(requests[0]
            .get("output_config")
            .is_none_or(|value| value.get("format").is_none()));
    }
}

#[tokio::test]
async fn sdk_initialize_is_rejected_during_an_implicitly_initialized_turn() {
    for anthropic in [false, true] {
        let server = Server::start(anthropic, Mode::Question).await;
        let root = tempfile::tempdir().unwrap();
        let mut client = Client::start(root.path(), &server, &[]);
        client.send(user("Ask which language")).await;
        let question = client.frame("control_request").await;
        client
            .send(initialize_request(
                "too-late",
                json!({"systemPrompt":"MUST_NOT_APPLY"}),
            ))
            .await;
        let rejected = client.frame("control_response").await;
        assert_eq!(rejected["response"]["subtype"], "error");
        assert!(rejected["response"]["error"]
            .as_str()
            .unwrap()
            .contains("Already initialized"));
        let mut updated = question["request"]["input"].clone();
        updated["answers"] = json!({"Which language?":"Rust"});
        client.send(json!({"type":"control_response","response":{"subtype":"success","request_id":question["request_id"],"response":{"behavior":"allow","updatedInput":updated}}})).await;
        assert_eq!(client.result().await["is_error"], false);
        assert!(client.finish().await.0.success());
        let requests = server.fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(!requests[1].to_string().contains("MUST_NOT_APPLY"));
        assert!(requests[1]["messages"].to_string().contains("Rust"));
    }
}

#[tokio::test]
async fn typed_sdk_approval_rewrites_both_provider_histories_and_empty_input_preserves_original() {
    for anthropic in [false, true] {
        for empty in [false, true] {
            let server = Server::start(anthropic, Mode::Approval).await;
            let root = tempfile::tempdir().unwrap();
            let mut client = Client::start(root.path(), &server, &["--permission-mode", "ask"]);
            client.send(user("Write a reviewed file")).await;
            let permission = client.frame("control_request").await;
            assert_eq!(permission["request"]["tool_name"], "Write");
            let replacement = if empty {
                json!({})
            } else {
                json!({"file_path":"replacement.txt","content":"REVIEWED_REPLACEMENT_SENTINEL"})
            };
            client.send(json!({"type":"control_response","response":{"subtype":"success",
                "request_id":permission["request_id"],"response":{"behavior":"allow","updatedInput":replacement}}})).await;
            assert_eq!(client.result().await["is_error"], false);
            assert_eq!(root.path().join("approval.txt").exists(), empty);
            assert_eq!(root.path().join("replacement.txt").exists(), !empty);
            let requests = server.fixture.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            let history = &requests[1]["messages"];
            if !empty {
                assert!(
                    history
                        .to_string()
                        .contains("REVIEWED_REPLACEMENT_SENTINEL"),
                    "{history}"
                );
                assert!(
                    !history.to_string().contains("ACTUAL_APPROVED_WRITE"),
                    "{history}"
                );
            }
            drop(requests);
            assert!(client.finish().await.0.success());
            let db = deepseek_code_core::runtime::RuntimePaths::new(root.path().join("data")).unwrap().open_database().unwrap();
            let session = &db.conversations().unwrap()[0].id;
            let persisted: String = db
                .shard_sql(session, |connection| {
                    connection.query_row(
                        "SELECT input FROM deepseek_code_tool_calls WHERE name = 'Write'",
                        [],
                        |row| row.get(0),
                    )
                })
                .unwrap()
                .unwrap();
            let persisted: Value = serde_json::from_str(&persisted).unwrap();
            assert_eq!(
                persisted["file_path"],
                if empty {
                    "approval.txt"
                } else {
                    "replacement.txt"
                }
            );
        }
    }
}

#[tokio::test]
async fn typed_sdk_deny_interrupt_stops_both_providers_without_followup_request() {
    for anthropic in [false, true] {
        let server = Server::start(anthropic, Mode::Approval).await;
        let root = tempfile::tempdir().unwrap();
        let mut client = Client::start(root.path(), &server, &["--permission-mode", "ask"]);
        client.send(user("Write a file")).await;
        let permission = client.frame("control_request").await;
        client.send(json!({"type":"control_response","response":{"subtype":"success",
            "request_id":permission["request_id"],"response":{"behavior":"deny","message":"INTERRUPT_SENTINEL","interrupt":true}}})).await;
        let result = client.result().await;
        assert_eq!(result["is_error"], true, "{result}");
        assert!(
            result.to_string().contains("INTERRUPT_SENTINEL"),
            "{result}"
        );
        assert_eq!(server.fixture.requests.lock().unwrap().len(), 1);
        assert!(!root.path().join("approval.txt").exists());
        client.finish().await;
    }
}

#[tokio::test]
async fn invalid_sdk_replacement_never_commits_session_rules() {
    for anthropic in [false, true] {
        for outside_scope in [false, true] {
            let server = Server::start(anthropic, Mode::Approval).await;
            let root = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let mut client = Client::start(root.path(), &server, &["--permission-mode", "ask"]);
            client.send(user("Write a file")).await;
            let permission = client.frame("control_request").await;
            let replacement = if outside_scope {
                json!({"file_path":outside.path().join("outside.txt"),"content":"must not write"})
            } else {
                json!({"file_path":"invalid.txt"})
            };
            client.send(json!({"type":"control_response","response":{"subtype":"success",
                "request_id":permission["request_id"],"response":{"behavior":"allow","updatedInput":replacement,
                "updatedPermissions":[{"type":"addRules","destination":"session","behavior":"allow","rules":[{"toolName":"Write"}]}]}}})).await;
            // The rejected tool is returned to the model, which may still finish its turn normally.
            assert_eq!(client.result().await["is_error"], false);
            assert!(!root.path().join("approval.txt").exists());
            assert!(!root.path().join("invalid.txt").exists());
            assert!(!outside.path().join("outside.txt").exists());
            client.send(user("Try the original Write again")).await;
            let next = client.frame("control_request").await;
            assert_eq!(
                next["request"]["tool_name"], "Write",
                "Invalid input must not publish its allow rule"
            );
            client.send(json!({"type":"control_response","response":{"subtype":"success",
                "request_id":next["request_id"],"response":{"behavior":"deny","message":"DENIAL_REASON_SENTINEL"}}})).await;
            assert_eq!(client.result().await["is_error"], false);
            assert!(server
                .fixture
                .requests
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .to_string()
                .contains("DENIAL_REASON_SENTINEL"));
            assert!(client.finish().await.0.success());
        }
    }
}

#[tokio::test]
async fn sdk_unknown_and_completed_permission_ids_cannot_execute_pending_tools() {
    for completed in [false, true] {
        let server = Server::start(false, Mode::Approval).await;
        let root = tempfile::tempdir().unwrap();
        let mut client = Client::start(root.path(), &server, &["--permission-mode", "ask"]);
        client.send(user("Write a file")).await;
        let permission = client.frame("control_request").await;
        let id = if completed {
            client
                .send(
                    json!({"type":"control_response","response":{"subtype":"success",
                "request_id":permission["request_id"],"response":{"behavior":"deny"}}}),
                )
                .await;
            client.result().await;
            permission["request_id"].clone()
        } else {
            json!("unknown-request")
        };
        client.send(json!({"type":"control_response","response":{"subtype":"success",
            "request_id":id,"response":{"behavior":"allow","updatedInput":{},
            "updatedPermissions":[{"type":"addRules","destination":"session","behavior":"allow","rules":[{"toolName":"Write"}]}]}}})).await;
        assert!(!client.finish().await.0.success());
        assert!(!root.path().join("approval.txt").exists());
    }
}

#[tokio::test]
async fn sdk_initialize_agents_execute_with_bounded_tools_and_run_local_catalog() {
    for anthropic in [false, true] {
        for case in [
            "allow",
            "disallow",
            "inherit-deny",
            "parent",
            "plan",
            "turn-limit",
        ] {
            let disallow = matches!(case, "disallow" | "inherit-deny");
            let parent_limited = case == "parent";
            let server = Server::start(anthropic, Mode::RuntimeAgent).await;
            let root = tempfile::tempdir().unwrap();
            let paths = deepseek_code_core::runtime::RuntimePaths::new(root.path().join("data")).unwrap();
            let context = deepseek_code_core::services::ServiceContext::open(
                paths.clone(),
                Arc::new(deepseek_code_core::services::EnvironmentCredentials),
            )
            .unwrap();
            let mut config = deepseek_code_core::config::AppConfig::default();
            config.providers.push(serde_json::from_value(json!({"id":"sdk-fixture","name":"SDK fixture provider","provider_type":if anthropic {"anthropic"}else{"openai"},"base_url":server.url,"enabled":true,"is_default":false,"settings":{},"supports_web_search":false,"models":[{"id":"fixture-model","name":"Fixture primary","enabled":true,"supports_vision":false,"supports_tools":true,"supports_text":true,"supports_streaming":true},{"id":"fixture-second","name":"Fixture secondary","enabled":true,"supports_vision":false,"supports_tools":true,"supports_text":true,"supports_streaming":true}]})).unwrap());
            deepseek_code_core::data_layout::write_config_file(
                paths.data_dir.join("config/config.json"),
                serde_json::to_vec(&config).unwrap(),
            )
            .unwrap();
            enable_delegation_tools(&paths.data_dir);
            let parent_session = if parent_limited {
                let definition: deepseek_code_core::services::agents::Definition = serde_json::from_value(json!({"id":"limited-parent","description":"Read-only parent","system_prompt":"Parent scope","tools":["Agent","Read"]})).unwrap();
                deepseek_code_core::services::agents::install(&context, definition.clone()).unwrap();
                let id = deepseek_code_core::runtime::SessionStore::new(context.db.clone())
                    .create(root.path(), "fixture-model", "sdk-fixture")
                    .unwrap();
                deepseek_code_core::services::agents::bind(&context.db, &id, &definition).unwrap();
                Some(id)
            } else {
                None
            };
            let extra: &[&str] = if parent_limited {
                &["--resume", parent_session.as_deref().unwrap()]
            } else if case == "plan" {
                &["--permission-mode", "plan"]
            } else {
                &[]
            };
            let mut client = Client::start(root.path(), &server, extra);
            let mut definition = json!({"description":"SDK_CHILD_DESCRIPTION","prompt":"SDK_CHILD_PROMPT_SENTINEL",
                "tools":["Read","Write"],"disallowedTools":if disallow {vec!["Write"]}else{vec![]},"model":if disallow {"inherit"}else{"fixture-second"},"maxTurns":if case == "turn-limit" {1}else{3}});
            if case == "inherit-deny" {
                definition.as_object_mut().unwrap().remove("tools");
            }
            if case == "allow" {
                definition["model"] = json!("sdk-fixture::fixture-second");
            }
            client
                .send(initialize_request(
                    "init",
                    json!({"agents":{"sdk-child":definition}}),
                ))
                .await;
            let initialized = client.frame("control_response").await;
            assert_eq!(
                initialized["response"]["subtype"], "success",
                "{initialized}"
            );
            assert!(initialized["response"]["response"]["agents"]
                .as_array()
                .unwrap()
                .iter()
                .any(|agent| agent["name"] == "sdk-child"));
            client.send(user("Delegate the task to sdk-child")).await;
            let result = client.result().await;
            assert_eq!(result["is_error"], false, "{result}");
            assert_eq!(
                root.path().join("child.txt").exists(),
                matches!(case, "allow" | "turn-limit")
            );
            let requests = server.fixture.requests.lock().unwrap();
            assert_eq!(
                requests.len(),
                if case == "turn-limit" { 3 } else { 4 },
                "{case}"
            );
            assert!(requests[0]["tools"]
                .to_string()
                .contains("SDK_CHILD_DESCRIPTION"));
            let child = &requests[1];
            assert!(
                child.to_string().contains("SDK_CHILD_PROMPT_SENTINEL"),
                "{child}"
            );
            let names = child["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| {
                    if anthropic {
                        tool["name"].as_str().unwrap()
                    } else {
                        tool["function"]["name"].as_str().unwrap()
                    }
                })
                .collect::<Vec<_>>();
            assert!(names.contains(&"Read"));
            assert_eq!(names.contains(&"Write"), !disallow && !parent_limited);
            assert_eq!(
                child["model"],
                if disallow {
                    "fixture-model"
                } else {
                    "fixture-second"
                }
            );
            assert_eq!(names.contains(&"Bash"), case == "inherit-deny");
            drop(requests);
            assert!(client.finish().await.0.success());
            let paths = deepseek_code_core::runtime::RuntimePaths::new(root.path().join("data")).unwrap();
            let context = deepseek_code_core::services::ServiceContext::open(
                paths,
                Arc::new(deepseek_code_core::services::EnvironmentCredentials),
            )
            .unwrap();
            assert!(!deepseek_code_core::services::agents::list(&context)
                .unwrap()
                .iter()
                .any(|agent| agent.id == "sdk-child"));
            let mut bindings = Vec::new();
            for row in context.db.conversations().unwrap() {
                bindings.extend(context.db.shard_sql(&row.id, |conn| {
                    conn.prepare("SELECT definition FROM deepseek_code_session_agents WHERE definition LIKE '%sdk-runtime-boundary%'")?
                        .query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()
                }).unwrap().unwrap());
            }
            assert_eq!(bindings.len(), 1);
            let binding: Value = serde_json::from_str(&bindings[0]).unwrap();
            assert!(!bindings[0].contains("SDK_CHILD_PROMPT_SENTINEL"));
            assert_eq!(
                binding["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool == "Write"),
                !disallow && !parent_limited
            );
            let fresh = Server::start(anthropic, Mode::RuntimeAgent).await;
            let mut client = Client::start(root.path(), &fresh, &[]);
            client.send(initialize_request("fresh", json!({}))).await;
            let response = client.frame("control_response").await;
            assert!(!response["response"]["response"]["agents"]
                .as_array()
                .unwrap()
                .iter()
                .any(|agent| agent["name"] == "sdk-child"));
            client.send(user("Try the previous run agent")).await;
            client.result().await;
            assert!(fresh.fixture.requests.lock().unwrap()[1]
                .to_string()
                .contains("Unknown agent type"));
            assert!(!fresh
                .fixture
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|request| request.to_string().contains("SDK_CHILD_PROMPT_SENTINEL")));
            client.finish().await;
        }
    }
}

#[tokio::test]
async fn sdk_agent_initialization_rejects_entire_invalid_batch_before_publication() {
    for bad in [
        json!({"description":"bad","prompt":"bad","model":"unknown-model"}),
        json!({"description":"bad","prompt":"bad","tools":"Write"}),
        json!({"description":"bad","prompt":"bad","permissionMode":"bypassPermissions"}),
        json!({"description":"bad","prompt":"bad","maxTurns":0}),
        json!({"description":"bad","prompt":"bad","mcpServers":[""]}),
        json!({"description":"bad","prompt":"bad","skills":["missing-skill"]}),
        json!({"description":"bad","prompt":"bad","background":true}),
        json!({"description":"bad","prompt":"bad","memory":"global"}),
        json!({"description":"bad","prompt":"bad","effort":3}),
        json!({"description":"bad","prompt":"bad","effort":"huge"}),
        json!({"description":"bad","prompt":"bad","permissionMode":"nope"}),
        json!({"description":"bad","prompt":"bad","mcpServers":[{"inline":{"command":"x"}}]}),
    ] {
        let server = Server::start(false, Mode::Text).await;
        let root = tempfile::tempdir().unwrap();
        let mut client = Client::start(
            root.path(),
            &server,
            &["--system-prompt", "ORIGINAL_SYSTEM"],
        );
        client.send(initialize_request("invalid",json!({"systemPrompt":"MUST_NOT_APPLY","agents":{
            "a-valid-first":{"description":"MUST_NOT_REGISTER","prompt":"MUST_NOT_APPLY"}, "z-invalid-second":bad}}))).await;
        let result = client.frame("control_response").await;
        assert_eq!(result["response"]["subtype"], "error", "{bad}: {result}");
        client.send(initialize_request("retry", json!({}))).await;
        let result = client.frame("control_response").await;
        assert_eq!(result["response"]["subtype"], "success", "{result}");
        assert!(!result.to_string().contains("MUST_NOT_REGISTER"));
        client.send(user("Check current system")).await;
        client.result().await;
        let requests = server.fixture.requests.lock().unwrap();
        assert!(requests[0].to_string().contains("ORIGINAL_SYSTEM"));
        assert!(!requests[0].to_string().contains("MUST_NOT_APPLY"));
        drop(requests);
        assert!(client.finish().await.0.success());
    }
}

#[tokio::test]
async fn sdk_agent_fields_reach_the_child_request() {
    for anthropic in [false, true] {
        let server = Server::start(anthropic, Mode::RuntimeAgent).await;
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir_all(data.join("skills/sdk-skill")).unwrap();
        std::fs::write(
            data.join("skills/sdk-skill/SKILL.md"),
            "---
name: sdk-skill
description: fixture skill
---
SKILL_SENTINEL",
        )
        .unwrap();
        std::fs::create_dir_all(data.join("agent-memory/sdk-child")).unwrap();
        std::fs::write(
            data.join("agent-memory/sdk-child/notes.md"),
            "MEMORY_SENTINEL",
        )
        .unwrap();
        enable_delegation_tools(&data);
        let mut client = Client::start(root.path(), &server, &[]);
        client
            .send(initialize_request(
                "init",
                json!({"agents":{"sdk-child":{
                    "description":"SDK_CHILD_DESCRIPTION",
                    "prompt":"SDK_CHILD_PROMPT_SENTINEL",
                    "skills":["sdk-skill", "task-template"],
                    "memory":"user",
                    "effort":"high",
                    "permissionMode":"acceptEdits",
                    "criticalSystemReminder_EXPERIMENTAL":"REMINDER_SENTINEL"
                }}}),
            ))
            .await;
        let initialized = client.frame("control_response").await;
        assert_eq!(
            initialized["response"]["subtype"], "success",
            "{initialized}"
        );
        client.send(user("Delegate the task to sdk-child")).await;
        let result = client.result().await;
        assert_eq!(result["is_error"], false, "{result}");
        let requests = server.fixture.requests.lock().unwrap();
        let child = requests[1].to_string();
        for sentinel in [
            "SDK_CHILD_PROMPT_SENTINEL",
            "SKILL_SENTINEL",
            "# Preloaded skill: task-template",
            "**Exact change**",
            "requirement → evidence → unverified",
            "MEMORY_SENTINEL",
            "REMINDER_SENTINEL",
        ] {
            assert!(child.contains(sentinel), "missing {sentinel}: {child}");
        }
        if anthropic {
            // A compatible endpoint's model keeps the selected effort, without a token budget.
            assert_eq!(requests[1]["thinking"]["type"], "adaptive");
            assert_eq!(requests[1]["output_config"]["effort"], "high");
        } else {
            assert_eq!(requests[1]["reasoning_effort"], "high");
        }
        drop(requests);
        assert!(client.finish().await.0.success());
    }
}

#[tokio::test]
async fn sdk_main_thread_agent_and_prompt_suggestions_apply() {
    let server = prompt_suggestion::Endpoint::start("chat").await;
    let root = tempfile::tempdir().unwrap();
    use deepseek_code_core::services::{
        memory_files::FileMemory, EnvironmentCredentials, ServiceContext,
    };
    let context = ServiceContext::open(
        deepseek_code_core::runtime::RuntimePaths::new(root.path().join("data")).unwrap(),
        std::sync::Arc::new(EnvironmentCredentials),
    )
    .unwrap();
    let memory = FileMemory::workspace(&context, root.path()).unwrap();
    memory.put("saffron.md", "---\nname: saffron\ndescription: saffron\nmetadata:\n  type: user\n---\nEXPANSION_ONLY_RECALL\n", None).unwrap();
    let mut client = server.client(root.path(), &[]);
    client
        .send(initialize_request(
            "init",
            json!({
                "agents":{"main":{
                    "description":"MAIN_AGENT_DESCRIPTION",
                    "prompt":"MAIN_AGENT_SYSTEM_SENTINEL",
                    "initialPrompt":"INITIAL_PROMPT_SENTINEL saffron"
                }},
                "agent":"main",
                "promptSuggestions":true
            }),
        ))
        .await;
    let initialized = client.frame("control_response").await;
    assert_eq!(
        initialized["response"]["subtype"], "success",
        "{initialized}"
    );
    client.send(user("hello")).await;
    let result = client.result().await;
    assert_eq!(result["is_error"], false, "{result}");
    let suggestion = client.frame("prompt_suggestion").await;
    assert_eq!(suggestion["suggestion"], "run the checks");
    assert_eq!(suggestion["session_id"], result["session_id"]);
    {
        let requests = server.requests.lock().unwrap();
        let first = &requests[0].1;
        assert!(first.contains("MAIN_AGENT_SYSTEM_SENTINEL"), "{first}");
        assert!(first.contains("INITIAL_PROMPT_SENTINEL saffron"), "{first}");
        assert!(!first.contains("EXPANSION_ONLY_RECALL"), "{first}");
    }
    assert!(client.finish().await.0.success());
}

#[tokio::test]
async fn sdk_agent_definition_unsupported_fields_are_explicit_errors() {
    let server = Server::start(false, Mode::Text).await;
    let root = tempfile::tempdir().unwrap();
    let mut client = Client::start(root.path(), &server, &[]);
    for agent in [
        json!({"description":"d","prompt":"p","background":true}),
        json!({"description":"d","prompt":"p","mcpServers":[{"inline":{"command":"x"}}]}),
        json!({"description":"d","prompt":"p","effort":3}),
        json!({"description":"d","prompt":"p","memory":"global"}),
        json!({"description":"d","prompt":"p","skills":["missing-skill"]}),
    ] {
        client
            .send(initialize_request("bad", json!({"agents":{"x":agent}})))
            .await;
        let response = client.frame("control_response").await;
        assert_eq!(
            response["response"]["subtype"], "error",
            "{agent}: {response}"
        );
    }
    assert!(client.finish().await.0.success());
}

fn request_tool_names(body: &Value, anthropic: bool) -> Vec<String> {
    body["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .map(|tool| {
                    let name = if anthropic { &tool["name"] } else { &tool["function"]["name"] };
                    name.as_str().unwrap_or_default().to_owned()
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The real binary: the first request carries the default core tools only, and a
/// successful ToolLoad adds an on-demand tool to the next request.
#[tokio::test]
async fn sdk_cli_requests_default_core_tools_and_loads_an_on_demand_one() {
    for anthropic in [false, true] {
        let server = Server::start(anthropic, Mode::ToolLoad).await;
        let root = tempfile::tempdir().unwrap();
        let mut client = Client::start(root.path(), &server, &["--permission-mode", "bypass"]);
        client.send(initialize_request("init", json!({}))).await;
        assert_eq!(
            client.frame("control_response").await["response"]["subtype"],
            "success"
        );
        client.send(user("Summarize the fixture code")).await;
        let init = client.frame("system").await;
        assert_eq!(init["subtype"], "init");
        let advertised = init["tools"].as_array().unwrap();
        assert_eq!(
            advertised.iter().filter(|name| *name == "ToolLoad").count(),
            1
        );
        let result = client.result().await;
        assert_eq!(result["is_error"], false, "{result}");
        let requests = server.fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let schema = requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|tool| {
                if anthropic && tool["name"] == "ToolLoad" {
                    Some(&tool["input_schema"])
                } else if !anthropic && tool["function"]["name"] == "ToolLoad" {
                    Some(&tool["function"]["parameters"])
                } else {
                    None
                }
            })
            .expect("ToolLoad definition");
        assert_eq!(schema["required"], json!(["names"]));
        assert_eq!(schema["properties"]["names"]["items"]["type"], "string");
        let first = request_tool_names(&requests[0], anthropic);
        for request in requests.iter() {
            let system = if anthropic {
                &request["system"]
            } else {
                &request["messages"][0]["content"]
            }
            .to_string();
            assert!(system.contains("Write to create and Read, then Edit to update"));
            assert!(!system.contains("ApplyPatch"));
        }
        // Exactly the built-in defaults, each once. MCP tools keep their own
        // loading rules and are not part of the switches.
        let mut core: Vec<_> = deepseek_code_core::services::customization::CORE_TOOLS
            .iter()
            .copied()
            .filter(|name| *name != "CompactContext") // requires an interactive terminal
            .collect();
        let seen: Vec<String> = first
            .iter()
            .filter(|name| !name.starts_with("mcp__") && !matches!(name.as_str(), "ListMcpResources" | "ReadMcpResource"))
            .cloned()
            .collect();
        core.sort_unstable();
        assert_eq!(seen, core, "{first:?}");
        let mut unique = first.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), first.len(), "duplicate tool: {first:?}");
        for name in ["brief", "ListDir", "Workflow"] {
            assert!(!first.contains(&name.to_owned()), "{name}: {first:?}");
        }
        // Retired model-facing tools: plan_mode is gone, and TaskOutput was
        // merged into TaskGet, so neither may be offered on either protocol.
        for name in ["plan_mode", "TaskOutput"] {
            assert!(!first.contains(&name.to_owned()), "retired {name}: {first:?}");
        }
        let second = request_tool_names(&requests[1], anthropic);
        let mut expected = first;
        expected.push("brief".into());
        assert_eq!(second, expected);
        // The result contains the line count computed by the loaded tool.
        assert!(requests[2].to_string().contains("Code file with 2 lines"));
        drop(requests);
        assert!(client.finish().await.0.success());
    }
}

/// A real process exit and restart: the same session still carries the tool it
/// searched earlier, and a new session in the same data directory does not.
#[tokio::test]
async fn sdk_cli_resumes_a_searched_tool_after_the_process_restarts() {
    for anthropic in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let server = Server::start(anthropic, Mode::ToolLoad).await;
        let mut client = Client::start(root.path(), &server, &["--permission-mode", "bypass"]);
        client.send(initialize_request("init", json!({}))).await;
        assert_eq!(
            client.frame("control_response").await["response"]["subtype"],
            "success"
        );
        client.send(user("Summarize the fixture code")).await;
        let result = client.result().await;
        assert_eq!(result["is_error"], false, "{result}");
        let session = result["session_id"].as_str().unwrap().to_owned();
        assert!(client.finish().await.0.success());
        server.task.abort();

        // A brand-new process on the same data directory, resuming the session.
        let resumed = Server::start(anthropic, Mode::ToolLoad).await;
        let mut client = Client::start(root.path(), &resumed, &["--permission-mode", "bypass", "--resume", &session]);
        client.send(user("Continue from the earlier search")).await;
        let result = client.result().await;
        assert_eq!(result["is_error"], false, "{result}");
        let requests = resumed.fixture.requests.lock().unwrap();
        let names = request_tool_names(&requests[0], anthropic);
        assert!(names.contains(&"brief".to_owned()), "restored: {names:?}");
        drop(requests);
        assert!(client.finish().await.0.success());
        resumed.task.abort();

        // A new session in the same data directory starts from the defaults.
        let fresh = Server::start(anthropic, Mode::ToolLoad).await;
        let mut client = Client::start(root.path(), &fresh, &["--permission-mode", "bypass"]);
        client.send(user("Summarize the fixture code")).await;
        let result = client.result().await;
        assert_eq!(result["is_error"], false, "{result}");
        let requests = fresh.fixture.requests.lock().unwrap();
        let names = request_tool_names(&requests[0], anthropic);
        assert!(!names.contains(&"brief".to_owned()), "isolated: {names:?}");
        drop(requests);
        assert!(client.finish().await.0.success());
        fresh.task.abort();
    }
}

/// The same restart chain in the Responses protocol: the search is persisted,
/// the process exits, and the resumed process's very first request carries the
/// tool the earlier process searched.
#[tokio::test]
async fn sdk_cli_resumes_a_searched_tool_in_the_responses_protocol() {
    let root = tempfile::tempdir().unwrap();
    let server = ResponsesServer::start().await;
    write_responses_provider(root.path(), &server.url);
    let args = [
        "--permission-mode",
        "bypass",
        "--provider",
        "responses-fixture",
        "--model",
        "fixture-model",
    ];
    let mut client = Client::start_configured(root.path(), &args);
    client.send(initialize_request("init", json!({}))).await;
    assert_eq!(
        client.frame("control_response").await["response"]["subtype"],
        "success"
    );
    client.send(user("Summarize the fixture code")).await;
    let result = client.result().await;
    assert_eq!(result["is_error"], false, "{result}");
    let session = result["session_id"].as_str().unwrap().to_owned();
    assert!(client.finish().await.0.success());
    {
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 3, "{requests:#?}");
        assert!(!responses_tool_names(&requests[0]).contains(&"brief".to_owned()));
        assert!(responses_tool_names(&requests[1]).contains(&"brief".to_owned()));
    }
    server.task.abort();

    let resumed = ResponsesServer::start().await;
    write_responses_provider(root.path(), &resumed.url);
    let mut extra = args.to_vec();
    extra.extend(["--resume", session.as_str()]);
    let mut client = Client::start_configured(root.path(), &extra);
    client.send(user("Continue from the earlier search")).await;
    let result = client.result().await;
    assert_eq!(result["is_error"], false, "{result}");
    let requests = resumed.requests.lock().unwrap();
    assert!(!requests.is_empty(), "the resumed process sent no request");
    let names = responses_tool_names(&requests[0]);
    assert!(names.contains(&"brief".to_owned()), "restored: {names:?}");
    drop(requests);
    assert!(client.finish().await.0.success());
}

#[tokio::test]
async fn responses_toolscript_can_call_resident_apply_patch_without_loading_it() {
    let root = tempfile::tempdir().unwrap();
    let server = ResponsesServer::scripted(|step| match step {
        1 => responses_tool_call("load", "ToolLoad", json!({"names":["ToolScript"]})),
        2 => responses_tool_call("script", "ToolScript", json!({
            "source":"return await tools.call('ApplyPatch', args);",
            "args":{"patch":"*** Begin Patch\n*** Add File: nested.txt\n+from worker\n*** End Patch"}
        })),
        _ => responses_text("done"),
    }).await;
    write_responses_model(root.path(), &server.url, "gpt-4.1");
    let mut client = Client::start_configured(root.path(), &[
        "--provider", "responses-fixture", "--model", "gpt-4.1", "--permission-mode", "bypass",
    ]);
    client.send(user("Apply the patch from a script")).await;
    let result = client.result().await;
    assert_eq!(result["is_error"], false, "{result}");
    assert!(client.finish().await.0.success());
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(responses_tool_names(&requests[0]).iter().any(|n| n == "ApplyPatch"));
    assert!(responses_tool_names(&requests[1]).iter().any(|n| n == "ToolScript"));
    for request in requests.iter() {
        let system = request["instructions"].as_str().unwrap();
        assert!(
            system.contains("ApplyPatch (Add File)") && system.contains("ApplyPatch (Update File)")
        );
        assert!(!system
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| matches!(w, "Edit" | "Write")));
    }
    assert_eq!(std::fs::read(root.path().join("nested.txt")).unwrap(), b"from worker\n");
}

/// With both switches off the tool is neither discoverable nor callable.
#[tokio::test]
async fn sdk_cli_rejects_a_tool_with_both_switches_off() {
    for anthropic in [false, true] {
        let server = Server::start(anthropic, Mode::ToolLoad).await;
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        deepseek_code_core::services::customization::save(
            &data,
            &deepseek_code_core::services::customization::Customization {
                tool_loading: [("brief".to_owned(), deepseek_code_core::services::customization::ToolLoading { enabled: false, on_demand: false })]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            &[],
        )
        .unwrap();
        let mut client = Client::start(root.path(), &server, &["--permission-mode", "bypass"]);
        client.send(initialize_request("init", json!({}))).await;
        assert_eq!(
            client.frame("control_response").await["response"]["subtype"],
            "success"
        );
        client.send(user("Summarize the fixture code")).await;
        let result = client.result().await;
        assert_eq!(result["is_error"], false, "{result}");
        let requests = server.fixture.requests.lock().unwrap();
        assert!(!request_tool_names(&requests[1], anthropic).contains(&"brief".to_owned()));
        // The explicitly named tool is reported with its reason, not a generic miss.
        assert!(
            requests[1].to_string().contains("disabled by tool settings"),
            "{:?}",
            requests[1]
        );
        assert!(requests[2].to_string().contains("turned off"), "{:?}", requests[2]);
        drop(requests);
        assert!(client.finish().await.0.success());
    }
}

#[path = "sdk/hook_callbacks.rs"]
mod hook_callbacks;

#[path = "sdk/mcp_transport.rs"]
mod mcp_transport;

#[path = "sdk/launch_permissions.rs"]
mod launch_permissions;

#[path = "sdk/permission_updates.rs"]
mod permission_updates;

#[path = "sdk/messages.rs"]
mod messages;

#[path = "sdk/controls.rs"]
mod controls;
