//! Exercise the actual replay/projection, tool runner, billing and recorder.
use serde_json::{json, Value};
use std::{fs, path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

#[path = "../../../core/tests/support/codex_server.rs"]
mod mock;

const CALLS: usize = 5;

fn cli(data: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dcl"));
    command
        .arg("--data-dir")
        .arg(data)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("DEEPSEEK_CODE") {
            command.env_remove(key);
        }
    }
    command
}

async fn exercise(root: &Path, mode: &str) -> Value {
    let mut script = (0..CALLS).map(mock::tool).collect::<Vec<_>>();
    script.push(mock::answer());
    let server = mock::Server::start(None, script).await;
    let data = root.join(mode);
    let id = uuid::Uuid::new_v4().to_string();
    let proxy = mode == "proxy";
    let websocket = mode == "auto";
    let base = if proxy {
        "http://127.0.0.1:1/v1"
    } else {
        &server.base
    };
    deepseek_code_core::data_layout::write_config_file(data.join("config/providers.json"),json!([{
        "id":"fixture","name":"Fixture","base_url":base,"api_key":"fixture-key-not-for-records","api_format":"openai","builtin_id":"openai","enabled":true,
        "models":[{"id":"gpt-5.4","name":"Fixture","api":"openai-codex-responses","enabled":true,"context_window":128000,"max_tokens":4096,"supports_web_search":false,"supports_vision":false}]
    }]).to_string()).unwrap();
    let mut cmd = cli(&data);
    if proxy {
        cmd.env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env_remove("http_proxy")
            .env("HTTP_PROXY", server.base.trim_end_matches("/v1"));
    } else if mode == "http" {
        cmd.env("DEEPSEEK_CODE_CODEX_TRANSPORT", "http");
    }
    cmd.arg("--path").arg(root).args([
        "--print",
        "--output-format",
        "stream-json",
        "--provider",
        "fixture",
        "--model",
        "gpt-5.4",
        "--record-requests",
        "--session-id",
        &id,
        "Read the five proof files.",
    ]);
    let out = tokio::time::timeout(Duration::from_secs(45), cmd.output())
        .await
        .unwrap()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        out.status.success(),
        "{mode}: {}\n{stdout}",
        String::from_utf8_lossy(&out.stderr)
    );
    let events = stdout
        .lines()
        .filter(|l| l.starts_with('{'))
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .collect::<Vec<_>>();
    let result = events.iter().find(|e| e["type"] == "result").unwrap();
    assert_eq!(result["result"], "FINAL_ANSWER", "{result}");
    assert_eq!(result["usage"]["input_including_cache"], 600, "{result}");
    assert_eq!(result["usage"]["output"], 42);
    let mut blocks = Vec::new();
    let mut invocations = Vec::new();
    for event in events
        .iter()
        .filter(|e| matches!(e["type"].as_str(), Some("assistant" | "user")))
    {
        for block in event["message"]["content"].as_array().unwrap() {
            // The SDK generates a fresh per-turn UUID, not the provider call_id.
            // Check each result link before comparing occurrence order across runs.
            let mut block = block.clone();
            if block["type"] == "tool_use" {
                assert!(block["id"].is_string() && !invocations.contains(&block["id"]));
                invocations.push(block["id"].clone());
                block["id"] = json!(invocations.len() - 1);
            } else if block["type"] == "tool_result" {
                let index = invocations
                    .iter()
                    .position(|id| id == &block["tool_use_id"])
                    .unwrap();
                block["tool_use_id"] = json!(index);
            }
            blocks.push(block);
        }
    }
    assert_eq!(
        blocks
            .iter()
            .filter(|b| b["type"] == "tool_use" && b["name"] == "Read")
            .count(),
        CALLS
    );
    for index in 0..CALLS {
        assert!(
            blocks.iter().any(|b| b["type"] == "tool_result"
                && b["tool_use_id"] == index
                && b["content"]
                    .as_str()
                    .is_some_and(|s| s.contains(&format!("READ_PROOF_{index}")))),
            "{blocks:?}"
        );
    }
    let transport = if websocket { "websocket" } else { "http" };
    let listed = cli(&data).args(["requests", &id]).output().await.unwrap();
    assert!(listed.status.success());
    let listing = String::from_utf8(listed.stdout).unwrap();
    assert_eq!(
        listing.matches(&format!("transport={transport}")).count(),
        CALLS + 1,
        "{listing}"
    );
    let mut records = fs::read_dir(data.join("diagnostics/request-records").join(&id))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().ends_with(".meta.json"))
        .collect::<Vec<_>>();
    records.sort();
    let log = server.log.lock().unwrap();
    assert_eq!(records.len(), CALLS + 1);
    assert_eq!(log.sends.len(), records.len());
    let mut incremental = 0;
    let mut prefix = Vec::new();
    for (i, (path, send)) in records.iter().zip(&log.sends).enumerate() {
        let read = |suffix: &str| {
            let path = path.to_string_lossy().replace(".meta.json", suffix);
            let text = fs::read_to_string(path).unwrap();
            assert!(
                !text.contains("fixture-key-not-for-records")
                    && !text.contains("\"authorization\"")
            );
            serde_json::from_str::<Value>(&text).unwrap()
        };
        let meta = read(".meta.json");
        let full = read(".request.json");
        read(".headers.json");
        assert_eq!(meta["transport"], transport);
        assert_eq!(meta["sends"].as_array().unwrap().len(), 1);
        assert_eq!(meta["stream_completed"], true);
        assert_eq!(meta["bytes_sent"], send.bytes);
        assert_eq!(
            meta["previous_response_id"],
            send.body["previous_response_id"]
        );
        assert_eq!(
            meta["incremental"],
            send.body["previous_response_id"].is_string()
        );
        assert_eq!(send.socket, websocket.then_some(1));
        assert!(full["input"].as_array().unwrap().len() >= 2 + i * 3);
        assert_eq!(full["stream"], true);
        assert!(full.get("previous_response_id").is_none());
        println!(
            "mode={mode} request={} incremental={} reason={} bytes={} logical_bytes={}",
            i + 1,
            meta["incremental"],
            meta["full_reason"],
            send.bytes,
            full.to_string().len()
        );
        if meta["incremental"] == true {
            incremental += 1;
            assert_eq!(meta["previous_response_id"], format!("resp_{}", i - 1));
            // dcl may append a reminder after the tool result. Check the entire
            // suffix against the record, not just a guessed last input item.
            let delta = full["input"]
                .as_array()
                .unwrap()
                .strip_prefix(prefix.as_slice())
                .unwrap();
            let output = &delta[0];
            assert_eq!(output["type"], "function_call_output");
            assert_eq!(output["call_id"], format!("call_{}", i - 1));
            assert_eq!(send.body["input"], json!(delta));
            println!("request={} exact_delta_items={}", i + 1, delta.len());
        } else {
            assert_eq!(send.body["input"], full["input"]);
        }
        prefix = full["input"].as_array().unwrap().clone();
        prefix.extend(
            mock::tool(i)[3]["response"]["output"]
                .as_array()
                .unwrap()
                .iter()
                .cloned(),
        );
    }
    assert_eq!(log.gets.len(), usize::from(websocket));
    assert_eq!(incremental, if websocket { CALLS } else { 0 });
    json!({"messages":blocks,"usage":result["usage"],"result":result["result"]})
}

#[tokio::test]
async fn dcl_tool_loop_incremental_recording_and_http_equivalence() {
    let root = tempfile::tempdir().unwrap();
    for i in 0..CALLS {
        fs::write(
            root.path().join(format!("proof{i}.txt")),
            format!("READ_PROOF_{i}\n"),
        )
        .unwrap();
    }
    let ws = exercise(root.path(), "auto").await;
    assert_eq!(ws, exercise(root.path(), "http").await);
    assert_eq!(ws, exercise(root.path(), "proxy").await);
}
