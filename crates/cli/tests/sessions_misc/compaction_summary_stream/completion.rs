//! Compare a committed notice with requests and frames observed outside dcl.
use super::*;
use axum::{
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use deepseek_code_core::{
    db::session_store::settings::{Preferences, PREFERENCES},
    native_engine::request_context::ContextUsage,
};

const SCHEMA: &str = r#"{"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"],"additionalProperties":false}"#;
const SUMMARY_TEXT: &str = "Resume the implementation using the saved findings.";
const HOST_PROMPT: &str = "Use the current compaction host settings for this continuation.";
const FOLLOW: &str = "Continue from the boundary.";
const OVERFLOW: &str = "Retry this specific input after compaction.";

type Requests = Arc<Mutex<Vec<(String, Value)>>>;

#[derive(Clone, Copy, Debug)]
enum Protocol {
    Chat,
    Responses,
    Native,
}

impl Protocol {
    fn api(self) -> &'static str {
        match self {
            Self::Chat => "openai-completions",
            _ => "openai-responses",
        }
    }
    fn model(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Responses => "responses-text",
            Self::Native => "gpt-known",
        }
    }
}

#[derive(Clone)]
struct Mock {
    requests: Requests,
    measured: bool,
}
const READ: &str = "Read evidence.txt and finish.";

fn prompt_schema(body: &Value) -> bool {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|row| {
            matches!(row["role"].as_str(), Some("system" | "developer"))
                && row["content"].to_string().contains("<json_schema>")
        })
}

async fn reply(
    State(mock): State<Mock>,
    uri: Uri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let kind = headers["x-dcl-request-kind"].to_str().unwrap();
    let mut requests = mock.requests.lock().unwrap();
    let reject = kind == "turn"
        && body.to_string().contains(OVERFLOW)
        && !requests
            .iter()
            .any(|(_, prior)| prior.to_string().contains(OVERFLOW));
    let tool_call = kind == "turn"
        && body.to_string().contains(READ)
        && !requests.iter().any(|(kind, _)| kind == "turn");
    requests.push((kind.to_string(), body.clone()));
    if reject {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":{
                "message":"This model's maximum context length is 32000 tokens",
                "code":"context_length_exceeded"
            }})),
        )
            .into_response();
    }
    let input = if tool_call {
        110_000
    } else if kind == "compaction" && body.to_string().contains("large compact usage") {
        312_554
    } else if kind == "compaction" {
        31_000
    } else if body.to_string().contains("threshold seed.") {
        // The 10% trigger uses reported input, not the seed's byte length.
        17_000
    } else {
        2000
    };
    let mut usage = json!({"output_tokens":5});
    if kind != "compaction" || mock.measured {
        usage["input_tokens"] = json!(input);
    }
    if uri.path().ends_with("/responses/compact") {
        usage["output_tokens"] = json!(24_000);
        return Json(json!({"object":"response.compaction","output":[{
            "type":"compaction","id":"cmp","encrypted_content":"opaque"
        }],"usage":usage}))
        .into_response();
    }
    let answer = if prompt_schema(&body) || body["response_format"]["type"] == "json_schema" {
        r#"{"ok":true}"#
    } else if kind == "compaction" {
        SUMMARY_TEXT
    } else {
        "Finished."
    };
    let events = if uri.path().ends_with("/responses") {
        let output = if tool_call {
            json!([{"type":"function_call","id":"fc-read","call_id":"read1","name":"Read","arguments":r#"{"file_path":"evidence.txt"}"#}])
        } else {
            json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":answer}]}])
        };
        let done = json!({"type":"response.completed","response":{"id":"r","status":"completed","output":output,"usage":usage}});
        let mut frames = String::new();
        if !tool_call {
            let delta = json!({"type":"response.output_text.delta","delta":answer});
            frames.push_str(&format!("data: {delta}\n\n"));
        }
        format!("{frames}data: {done}\n\n")
    } else {
        let (delta, reason) = if tool_call {
            (
                json!({"tool_calls":[{"index":0,"id":"read1","type":"function","function":{
                "name":"Read","arguments":r#"{"file_path":"evidence.txt"}"#}}]}),
                "tool_calls",
            )
        } else {
            (json!({"content":answer}), "stop")
        };
        let mut done = json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}]});
        if let Some(tokens) = usage["input_tokens"].as_u64() {
            done["usage"] = json!({"prompt_tokens":tokens,"completion_tokens":5});
        }
        frame(delta, Value::Null) + &format!("data: {done}\n\ndata: [DONE]\n\n")
    };
    ([("content-type", "text/event-stream")], events).into_response()
}

struct Gateway {
    root: tempfile::TempDir,
    paths: RuntimePaths,
    store: SessionStore,
    id: String,
    requests: Requests,
    server: tokio::task::JoinHandle<()>,
}

impl Gateway {
    async fn open(protocol: Protocol, base_path: &str, measured: bool) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}{base_path}", listener.local_addr().unwrap());
        let requests = Requests::default();
        let app = Router::new().fallback(post(reply)).with_state(Mock {
            requests: requests.clone(),
            measured,
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path().join("data")).unwrap();
        let api = protocol.api();
        let model = protocol.model();
        std::fs::write(
            root.path().join("evidence.txt"),
            "evidence line\n".repeat(500),
        )
        .unwrap();
        deepseek_code_core::data_layout::write_config_file(
            paths.data_dir.join("config/startup-prompts.json"),
            json!({"trusted_folders":[root.path()]}).to_string(),
        )
        .unwrap();
        let provider = json!([{"id":"local","name":"Local","builtin_id":"openai","api_format":"openai",
        "enabled":true,"base_url":url,"api_key":"fixture","models":[
            {"id":model,"name":model,"api":api,"enabled":true,"context_window":128000,"max_tokens":2048,"supports_web_search":false}
        ]}]);
        deepseek_code_core::data_layout::write_config_file(
            paths.data_dir.join("config/providers.json"),
            provider.to_string(),
        )
        .unwrap();
        let store = SessionStore::new(paths.open_database().unwrap());
        let id = store.create(root.path(), model, "local").unwrap();
        Self {
            root,
            paths,
            store,
            id,
            requests,
            server,
        }
    }

    async fn print(&self, prompt: &str, schema: bool) {
        let mut cli = resumed_command(&self.paths, self.root.path(), &self.id);
        if !schema && matches!(prompt, "/compact" | FOLLOW) {
            cli.args(["--system-prompt", HOST_PROMPT]);
        }
        if schema {
            cli.args(["--json-schema", SCHEMA]);
        }
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            cli.args(["--print", prompt]).stdin(Stdio::null()).output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    fn boundary(&self) -> deepseek_code_core::services::compaction::CompactionResult {
        let shard = self.store.db.open_session(&self.id).unwrap();
        let rows = shard.repository().messages().unwrap();
        let saved: Vec<_> = rows.iter().filter(|row| row.is_compact_boundary).collect();
        assert_eq!(saved.len(), 1);
        shard
            .read(|r| r.compaction_notice(&saved[0].id))
            .unwrap()
            .unwrap()
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[tokio::test]
async fn pre_turn_and_native_compaction_keep_the_taskget_preview() {
    use deepseek_code_core::db::message_repo::{get_tool_calls_for_message, insert_tool_call};
    let g = Gateway::open(Protocol::Native, "/v1", true).await;
    g.store.append(&g.id, "user", "Check the task.").unwrap();
    let message = g.store.append(&g.id, "assistant", "").unwrap();
    // Even the engine's hard preflight must size the preview, not this >128k-token log.
    let raw = json!({"status":"completed","output":"task output line\n".repeat(30000)}).to_string();
    g.store
        .db
        .shard_sql(&g.id, |db| {
            insert_tool_call(
                db,
                "task",
                &message,
                "TaskGet",
                Some("{}"),
                Some(&raw),
                false,
                0,
            )
        })
        .unwrap()
        .unwrap();
    g.print("Summarize the task result.", false).await;
    // The stored result exceeds 10% of the window, but the main request reported 2k.
    g.store
        .db
        .open_session(&g.id)
        .unwrap()
        .write(|w| {
            w.set_setting(
                PREFERENCES,
                &Preferences {
                    autocompact_percent: Some(10.try_into().unwrap()),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    g.print(FOLLOW, false).await;
    g.print("/compact", false).await;
    let calls = g.requests.lock().unwrap();
    assert_eq!(
        calls.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        ["turn", "turn", "compaction"]
    );
    let mut outputs = calls.iter().map(|(_, body)| {
        body["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call_output" && item["call_id"] == "task")
            .unwrap()["output"]
            .as_str()
            .unwrap()
    });
    let preview = outputs.next().unwrap();
    assert!(preview.len() <= 16_000 && preview.contains("Saved tool result"));
    assert!(outputs.all(|text| text == preview));
    let stored = g
        .store
        .db
        .shard_sql(&g.id, |db| get_tool_calls_for_message(db, &message))
        .unwrap()
        .unwrap();
    assert_eq!(stored[0].output.as_deref(), Some(raw.as_str()));
}

#[tokio::test]
async fn first_replay_respects_the_cli_threshold() {
    let g = Gateway::open(Protocol::Native, "/v1", true).await;
    // Above the legacy 0.9 * 0.7 replay cutoff, below 80% and the hard budget.
    g.store
        .append(&g.id, "user", &"evidence ".repeat(28_000))
        .unwrap();
    g.store.append(&g.id, "assistant", "Reviewed.").unwrap();
    g.print(FOLLOW, false).await;
    let calls = g.requests.lock().unwrap();
    assert_eq!(
        calls.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        ["turn"]
    );
    assert!(calls[0].1.to_string().contains("Reviewed."));
}

#[tokio::test]
async fn partial_wire_counts_use_reported_input_plus_text_growth() {
    let g = Gateway::open(Protocol::Native, "/v1", true).await;
    g.store
        .append(&g.id, "user", &"evidence ".repeat(28_000))
        .unwrap();
    g.store.append(&g.id, "assistant", "Reviewed.").unwrap();
    g.print(FOLLOW, false).await;
    // Simulate an opaque part: the previous input is measured, not fully estimable.
    let changed = g
        .store
        .db
        .shard_sql(&g.id, |db| {
            db.execute(
                "UPDATE deepseek_code_message_trajectory_requests SET extra_json=json_set(extra_json,
                 '$.contextUsage.estimated_input_tokens',NULL,'$.contextUsage.history.unknown_parts',1)
                 WHERE json_extract(extra_json,'$.contextUsage.version')=1",
                [],
            )
        })
        .unwrap()
        .unwrap();
    assert_eq!(changed, 1);
    g.store
        .append(&g.id, "user", &"additional evidence ".repeat(6500))
        .unwrap();
    g.print(FOLLOW, false).await;
    let calls = g.requests.lock().unwrap();
    assert_eq!(
        calls.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        ["turn", "turn"]
    );
    assert!(
        ContextUsage::from_body("openai-responses", &calls[1].1, None, 0).text_subtotal() > 128_000
    );
}

#[tokio::test]
async fn compact_replays_cleared_results_and_bounds_oversized_tool_history() {
    use deepseek_code_core::db::{
        message_repo::insert_tool_call,
        session_store::settings::{Microcompact, MICROCOMPACT},
    };
    for saved in [true, false] {
        let g = Gateway::open(Protocol::Native, "/v1", true).await;
        let count = if saved { 12 } else { 40 };
        let output = "result line\n".repeat(1000);
        g.store.append(&g.id, "user", "Read the results.").unwrap();
        let message = g.store.append(&g.id, "assistant", "Checking.").unwrap();
        g.store
            .db
            .shard_sql(&g.id, |db| -> anyhow::Result<()> {
                for i in 0..count {
                    insert_tool_call(
                        db,
                        &format!("read-{i}"),
                        &message,
                        "Read",
                        Some("{}"),
                        Some(&output),
                        false,
                        i,
                    )?;
                }
                Ok(())
            })
            .unwrap()
            .unwrap();
        g.store.append(&g.id, "assistant", "Received.").unwrap();
        let shard = g.store.db.open_session(&g.id).unwrap();
        if saved {
            shard
                .repository()
                .set_preference(
                    MICROCOMPACT,
                    Some(&Microcompact {
                        through: 0,
                        cleared_results: 1,
                        boundary: String::new(),
                    }),
                )
                .unwrap();
            g.print(FOLLOW, false).await;
            g.print("/compact", false).await;
        } else {
            // Suppress the soft threshold; the rendered request really exceeds 128k.
            shard
                .write(|w| {
                    w.set_setting(
                        PREFERENCES,
                        &Preferences {
                            autocompact_off: true,
                            ..Default::default()
                        },
                    )
                })
                .unwrap();
            let frames = g.sdk(FOLLOW).await;
            assert!(frames.iter().any(|f| f["message"]
                .as_str()
                .is_some_and(|s| s.contains("Estimated request exceeds the context budget"))));
        }
        let calls = g.requests.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let (kind, compact) = &calls[usize::from(saved)];
        assert_eq!(kind, "compaction");
        let outputs: Vec<_> = compact["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .map(|item| item["output"].as_str().unwrap())
            .collect();
        assert_eq!(outputs.len(), count as usize);
        let (_, path) = outputs[0].split_once("\noutput_file: ").unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), output);
        assert!(outputs.iter().rev().take(10).all(|text| **text == output));
        if saved {
            assert!(calls[0].1["input"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["output"] == outputs[0]));
        } else {
            assert!(
                ContextUsage::from_body("openai-responses", compact, None, 0)
                    .estimated_input_tokens
                    .unwrap()
                    <= 128_000
            );
            assert!(calls[1].1.to_string().contains(FOLLOW));
        }
    }
}

#[tokio::test]
async fn overflow_reports_compact_usage_not_a_synthetic_main_window() {
    let g = Gateway::open(Protocol::Native, "/v1", true).await;
    g.print("Expect large compact usage.", false).await;
    g.sdk(OVERFLOW).await;
    let report = g.boundary();
    assert_eq!(report.context_tokens_before, Some(312_554));
    assert!(report.input_tokens_measured);
    let label = "compaction input 312.6k → retained context ~";
    assert!(report.statistics().contains(label));
    assert!(report.notice().join("\n").contains(label));
}

#[tokio::test]
async fn schema_turn_compacts_as_free_text() {
    for (path, embedded) in [("/v1", false), ("/deepseek.com/v1", true)] {
        let gateway = Gateway::open(Protocol::Chat, path, true).await;
        gateway.print("Report status.", true).await;
        gateway.print("/compact", false).await;
        gateway.boundary();
        gateway.print(FOLLOW, true).await;
        let calls = gateway.requests.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .map(|(kind, _)| kind.as_str())
                .collect::<Vec<_>>(),
            ["turn", "compaction", "turn"]
        );
        let summary = &calls[1].1;
        assert!(!prompt_schema(summary) && summary.get("response_format").is_none());
        for request in [&calls[0].1, &calls[2].1] {
            assert_eq!(prompt_schema(request), embedded);
            assert_eq!(
                request["response_format"]["type"] == "json_schema",
                !embedded
            );
        }
        assert!(calls[2].1["messages"].to_string().contains(SUMMARY_TEXT));
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Entry {
    Print,
    Sessions,
    Terminal,
    SdkManual,
    Threshold,
    Rejection,
    SdkMidTurn,
    WorkerMidTurn,
}

#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../../support/linux_terminal.rs"]
mod linux_terminal;

impl Gateway {
    async fn sdk(&self, prompt: &str) -> Vec<Value> {
        let run = sdk_prompt(&self.paths, self.root.path(), &self.id, prompt).await;
        let stderr = String::from_utf8(run.stderr).unwrap();
        assert!(run.status.success(), "{stderr}");
        let frames: Vec<Value> = std::str::from_utf8(&run.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(frames.last().unwrap()["is_error"], false, "{stderr}");
        assert!(!stderr.contains("messages summarized"));
        frames
    }

    #[cfg(target_os = "linux")]
    async fn submit(terminal: &mut linux_terminal::Terminal, command: &str) {
        terminal.clear_output();
        terminal.send(command.as_bytes());
        terminal.wait_output(command.as_bytes(), true).await;
        // The terminal accepts an Enter immediately following a text burst as a
        // multiline paste. Send it as a separate keypress, as a user would.
        tokio::time::sleep(Duration::from_millis(550)).await;
        terminal.send(b"\r");
    }

    #[cfg(target_os = "linux")]
    async fn terminal_case(&self, entry: Entry) {
        let mut cmd = portable_pty::CommandBuilder::new(env!("CARGO_BIN_EXE_dcl"));
        cmd.cwd(self.root.path());
        cmd.env_clear();
        cmd.env("HOME", self.root.path());
        cmd.env("PATH", std::env::var_os("PATH").unwrap());
        cmd.env("TERM", "xterm-256color");
        cmd.args(["--resume", &self.id, "--data-dir"]);
        cmd.arg(&self.paths.data_dir);
        let mut terminal = linux_terminal::Terminal::spawn(cmd);
        terminal.wait_output(linux_terminal::PROMPT, true).await;
        if entry == Entry::Terminal {
            Self::submit(&mut terminal, "Seed a completed turn.").await;
            terminal.wait_output(b"Finished.", true).await;
            terminal.wait_output(b"done", true).await;
            Self::submit(&mut terminal, "/compact").await;
            let saved = b"records compacted;";
            terminal.wait_output(saved, true).await;
            // Slash output temporarily releases the editor. Wait for the new
            // input row and status footer before sending the next user's text.
            let offset = terminal
                .transcript
                .windows(saved.len())
                .position(|w| w == saved)
                .unwrap()
                + saved.len();
            terminal.wait_output_since(offset, b"code |", true).await;
            Self::submit(&mut terminal, FOLLOW).await;
        } else {
            Self::submit(&mut terminal, READ).await;
        }
        terminal.wait_output(b"Finished.", true).await;
        terminal.wait_output(b"done", true).await;
        // This fixture owns the observed resident worker. Address it directly:
        // session recovery contends with the still-attached terminal's polling.
        use deepseek_code_core::services::session_worker;
        let worker = session_worker::current(&self.paths.data_dir, &self.id)
            .unwrap()
            .expect("resident worker that completed this turn");
        drop(terminal);
        session_worker::shutdown_worker(&worker).await.unwrap();
    }

    async fn exercise(&self, entry: Entry) -> Vec<Value> {
        if matches!(entry, Entry::Terminal | Entry::WorkerMidTurn) {
            #[cfg(target_os = "linux")]
            self.terminal_case(entry).await;
            return Vec::new();
        }
        if entry == Entry::SdkMidTurn {
            return self.sdk(READ).await;
        }
        let seed = if entry == Entry::Threshold {
            "Report a threshold seed."
        } else {
            "Seed a completed turn."
        };
        self.print(seed, false).await;
        let mut frames = Vec::new();
        match entry {
            Entry::Print => self.print("/compact", false).await,
            Entry::Sessions => {
                let run = workspace_command(&self.paths, self.root.path())
                    .args(["--system-prompt", HOST_PROMPT])
                    .args(["sessions", "compact", &self.id])
                    .output()
                    .await
                    .unwrap();
                assert!(
                    run.status.success(),
                    "{}",
                    String::from_utf8_lossy(&run.stderr)
                );
                let output: Value = serde_json::from_slice(&run.stdout).unwrap();
                assert_eq!(output["message_id"], self.boundary().message_id);
            }
            Entry::SdkManual => frames = self.sdk("/compact").await,
            Entry::Threshold => {
                self.store
                    .db
                    .open_session(&self.id)
                    .unwrap()
                    .write(|w| {
                        w.set_setting(
                            PREFERENCES,
                            &Preferences {
                                autocompact_percent: Some(10.try_into().unwrap()),
                                ..Default::default()
                            },
                        )
                    })
                    .unwrap();
                return self.sdk(FOLLOW).await;
            }
            Entry::Rejection => return self.sdk(OVERFLOW).await,
            _ => unreachable!(),
        }
        if entry == Entry::SdkManual {
            self.sdk(FOLLOW).await;
        } else {
            self.print(FOLLOW, false).await;
        }
        frames
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compaction_accounting_matrix() {
    use Entry::*;
    let entries = [
        #[cfg(target_os = "linux")]
        Terminal,
        #[cfg(target_os = "linux")]
        WorkerMidTurn,
        Print,
        Sessions,
        SdkManual,
        Threshold,
        Rejection,
        SdkMidTurn,
    ];
    for entry in entries {
        let cases = [Protocol::Chat, Protocol::Responses, Protocol::Native]
            .into_iter()
            .flat_map(|protocol| [false, true].map(|measured| (protocol, measured)));
        use futures::StreamExt;
        // A PTY must answer cursor probes while the child initializes. Each
        // terminal gets the driver's undivided attention until its worker exits.
        let concurrency = if matches!(entry, Terminal | WorkerMidTurn) {
            1
        } else {
            3
        };
        futures::stream::iter(cases)
            .for_each_concurrent(concurrency, |(protocol, measured)| async move {
                let case = format!("{entry:?}/{protocol:?}/measured={measured}");
                eprintln!("testing {case}");
                let gateway = Gateway::open(protocol, "/v1", measured).await;
                let frames = gateway.exercise(entry).await;
                let report = gateway.boundary();
                let calls = gateway.requests.lock().unwrap();
                let summaries: Vec<_> = calls
                    .iter()
                    .filter(|(kind, _)| kind == "compaction")
                    .collect();
                assert_eq!(summaries.len(), 1, "{case}");
                let compact = &summaries[0].1;
                let native = matches!(protocol, Protocol::Native);
                if native {
                    assert!(
                        compact["input"].is_array() && compact.get("tools").is_none(),
                        "{case}"
                    );
                }
                let estimate = |body: &Value| {
                    ContextUsage::from_body(protocol.api(), body, None, 0).estimated_input_tokens
                };
                let before = if measured {
                    Some(31_000)
                } else {
                    estimate(compact)
                };
                assert!(before.is_some(), "{case}");
                assert_eq!(report.input_tokens_measured, measured, "{case}");
                assert_eq!(report.context_tokens_before, before, "{case}");
                let (kind, body) = calls.last().unwrap();
                assert_eq!(kind, "turn", "{case}");
                if matches!(entry, Print | Sessions) {
                    assert!(body.to_string().contains(HOST_PROMPT), "{case}");
                }
                let mut next = body.clone();
                let key = if matches!(protocol, Protocol::Chat) {
                    "messages"
                } else {
                    "input"
                };
                let rows = next[key].as_array_mut().unwrap();
                if !matches!(entry, SdkMidTurn | WorkerMidTurn) {
                    let new_user = rows.pop().unwrap();
                    assert_eq!(new_user["role"], "user", "{case}");
                    let marker = if entry == Rejection { OVERFLOW } else { FOLLOW };
                    assert!(new_user["content"].to_string().contains(marker), "{case}");
                    assert!(!compact.to_string().contains(marker), "{case}");
                }
                let returned = if native {
                    let i = rows.iter().position(|r| r["type"] == "compaction").unwrap();
                    assert_eq!(rows.remove(i)["encrypted_content"], "opaque", "{case}");
                    24_000
                } else {
                    0
                };
                let after = estimate(&next).unwrap() + returned;
                // A separate process cannot know which host continues the session.
                let expected = (entry != Sessions).then_some(after);
                assert_eq!(report.context_tokens_after, expected, "{case}");
                assert_eq!(
                    report.summary_tokens,
                    (!native).then_some(SUMMARY_TEXT.len().div_ceil(3) as u64),
                    "{case}"
                );
                if !frames.is_empty() {
                    let resets: Vec<_> = frames
                        .iter()
                        .filter(|f| f["type"] == "context_reset")
                        .collect();
                    assert_eq!(resets.len(), 1, "{case}");
                    assert_eq!(resets[0]["session_id"], gateway.id);
                    assert_eq!(resets[0]["boundary_id"], report.message_id);
                    let done: Vec<_> = frames
                        .iter()
                        .filter(|f| f["type"] == "compaction_notice")
                        .filter_map(|f| f["message"].as_str())
                        .filter(|m| m.contains("messages summarized"))
                        .collect();
                    assert_eq!(done, [report.notice().join("\n")], "{case}");
                }
                eprintln!("passed {case}: {before:?} -> {after}");
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_compaction_uses_its_provider_and_leaves_the_session_settings() {
    use deepseek_code_core::services::session_permission_mode as mode;
    let gateway = Gateway::open(Protocol::Chat, "/v1", true).await;
    gateway.print("Seed a completed turn.", false).await;
    let bypass = mode::parse("bypass").unwrap();
    let permissions = deepseek_code_core::runtime::default_permissions();
    mode::set(&gateway.store.db, &gateway.id, &permissions, bypass).unwrap();
    let binding = || {
        let session = gateway.store.resume(&gateway.id).unwrap();
        (session.provider, session.model)
    };
    let before = binding();

    // The alternate gateway first rejects the credentials, then summarizes.
    let alternate = Requests::default();
    let accept = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let app = Router::new().fallback(post({
        let mock = Mock {
            requests: alternate.clone(),
            measured: true,
        };
        let accept = accept.clone();
        move |uri: Uri, headers: HeaderMap, body: Json<Value>| async move {
            if accept.load(std::sync::atomic::Ordering::SeqCst) {
                reply(State(mock), uri, headers, body).await
            } else {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({"error":{"message":"bad key"}})),
                )
                    .into_response()
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let path = gateway.paths.data_dir.join("config/providers.json");
    let mut providers: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let mut other = providers[0].clone();
    other["id"] = json!("alternate");
    other["name"] = json!("Alternate");
    other["base_url"] = json!(url);
    other["models"][0]["id"] = json!("alternate-summary");
    other["models"][0]["name"] = json!("alternate-summary");
    providers.as_array_mut().unwrap().push(other);
    deepseek_code_core::data_layout::write_config_file(path, providers.to_string()).unwrap();

    let original = gateway.requests.lock().unwrap().len();
    for succeeds in [false, true] {
        accept.store(succeeds, std::sync::atomic::Ordering::SeqCst);
        let run = tokio::time::timeout(
            Duration::from_secs(30),
            workspace_command(&gateway.paths, gateway.root.path())
                .args(["--provider", "alternate", "--model", "alternate-summary"])
                .args(["sessions", "compact", &gateway.id])
                .stdin(Stdio::null())
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert_eq!(run.status.success(), succeeds, "{stderr}");
        assert_eq!(
            mode::load(&gateway.store.db, &gateway.id).unwrap(),
            Some(bypass),
            "succeeds={succeeds}"
        );
        assert_eq!(binding(), before, "succeeds={succeeds}");
    }
    {
        let sent = alternate.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "compaction");
        assert_eq!(sent[0].1["model"], "alternate-summary");
        assert_eq!(gateway.requests.lock().unwrap().len(), original);
    }
    let report = gateway.boundary();
    assert_eq!(report.context_tokens_before, Some(31_000));
    assert_eq!(report.context_tokens_after, None);
    assert!(!report.notice().join("\n").contains("context "));

    gateway.print(FOLLOW, false).await;
    let calls = gateway.requests.lock().unwrap();
    assert_eq!(calls.len(), original + 1);
    assert_eq!(calls.last().unwrap().1["model"], Protocol::Chat.model());
    server.abort();
}

#[tokio::test]
async fn standalone_compaction_requires_the_execution_lease() {
    let gateway = Gateway::open(Protocol::Chat, "/v1", true).await;
    gateway.print("Seed the transcript.", false).await;
    let shard = gateway.store.db.open_session(&gateway.id).unwrap();
    let _owner = shard.acquire_execution().unwrap();
    let output = workspace_command(&gateway.paths, gateway.root.path())
        .args(["sessions", "compact", &gateway.id])
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("execution lease"));
    assert!(gateway
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|(kind, _)| kind != "compaction"));
    assert!(shard
        .repository()
        .messages()
        .unwrap()
        .iter()
        .all(|m| !m.is_compact_boundary));
}

#[cfg(unix)]
#[tokio::test]
async fn standalone_interrupt_reports_only_a_committed_boundary() {
    for (hook, committed) in [("PreCompact", false), ("PostCompact", true)] {
        let gateway = Gateway::open(Protocol::Chat, "/v1", true).await;
        gateway.print("Seed the transcript.", false).await;
        std::fs::write(gateway.paths.data_dir.join("config/settings.json"), json!({"hooks": {
            (hook): [{"matcher":"^manual$", "hooks":[{"type":"command", "command":"touch hook-started && sleep 10"}]}]
        }}).to_string()).unwrap();
        let mut cmd = workspace_command(&gateway.paths, gateway.root.path());
        let child = cmd
            .args(["sessions", "compact", &gateway.id])
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            while !gateway.root.path().join("hook-started").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("compact hook started");
        let shard = gateway.store.db.open_session(&gateway.id).unwrap();
        assert!(shard.acquire_execution().is_err(), "release during {hook}");
        let pid = i32::try_from(child.id().unwrap()).unwrap();
        assert!(pid > 0);
        assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
        let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if committed {
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["message_id"], gateway.boundary().message_id);
            assert_eq!(
                report["summarized_messages"],
                gateway.boundary().summarized_messages
            );
        } else {
            assert!(output.stdout.is_empty());
            assert!(shard
                .repository()
                .messages()
                .unwrap()
                .iter()
                .all(|m| !m.is_compact_boundary));
        }
    }
}
