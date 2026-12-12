//! A real managed Bash task in the interactive CLI, observed during and after its turn.
mod supervisor;

use super::linux_terminal::{write_provider, Terminal, READY_TIMEOUT};
use axum::{extract::State, response::IntoResponse, routing::post, Json, Router};
use portable_pty::CommandBuilder;
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::watch;

const SCRIPT: &str = "label='检查后台任务'; printf '%s' \"$label\" > /dev/null; sleep 90; printf '%s\\n' 'the complete final clause is visible in the background task details'";
const COUNT: &str = "1 shell · ↓ to manage";
const PROMPT: &str = "start the panel fixture";

async fn model(
    State((mut release, script)): State<(watch::Receiver<bool>, String)>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let messages = body["messages"].as_array().unwrap();
    let last_user = messages
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .map(|m| m["content"].to_string())
        .unwrap_or_default();
    let main_request = last_user.contains(PROMPT)
        && body["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty());
    let (delta, finish) = if main_request && !messages.iter().any(|m| m["role"] == "tool") {
        (
            json!({"tool_calls":[{"index":0,"id":"panel-bash","type":"function","function":{
                "name":"Bash","arguments":json!({"command":script,"description":"Panel shell","run_in_background":true}).to_string()
            }}]}),
            "tool_calls",
        )
    } else {
        if main_request && messages.last().is_some_and(|m| m["role"] == "tool") {
            release.wait_for(|released| *released).await.unwrap();
        }
        let reply = if last_user.contains("<task-notification>") {
            "PANEL_STOP_HANDLED"
        } else {
            "PANEL_FIXTURE_READY"
        };
        (json!({"content":reply}), "stop")
    };
    stream(delta, finish)
}

async fn serve_shell(
    data: &Path,
    gate: watch::Receiver<bool>,
    script: &str,
) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    write_provider(data, &format!("http://{}", listener.local_addr().unwrap()));
    let app = Router::new()
        .route("/v1/chat/completions", post(model))
        .with_state((gate, script.to_owned()));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() })
}

fn stream(delta: Value, finish: &str) -> impl IntoResponse {
    let first = json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]});
    let last = json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]});
    (
        [("content-type", "text/event-stream")],
        format!("data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n"),
    )
}

async fn screen(
    tty: &mut Terminal,
    description: &str,
    matches: impl Fn(&[String]) -> bool,
) -> Vec<String> {
    screen_at(tty, 120, description, matches).await
}

/// A read can end inside a synchronized update. A real terminal shows nothing
/// of that frame until it closes, so its rows must not be checked yet.
fn frame_complete(transcript: &[u8]) -> bool {
    let last = |mark: &[u8]| transcript.windows(mark.len()).rposition(|w| w == mark);
    last(b"\x1b[?2026h") <= last(b"\x1b[?2026l")
}

async fn screen_at(
    tty: &mut Terminal,
    cols: u16,
    description: &str,
    matches: impl Fn(&[String]) -> bool,
) -> Vec<String> {
    let deadline = Instant::now() + READY_TIMEOUT;
    let mut parser = vt100::Parser::new(40, cols, 0);
    let mut consumed = 0;
    loop {
        tty.pump(true);
        parser.process(&tty.transcript[consumed..]);
        consumed = tty.transcript.len();
        let rows: Vec<_> = parser.screen().rows(0, cols).collect();
        if frame_complete(&tty.transcript) && matches(&rows) {
            return rows;
        }
        assert!(
            Instant::now() < deadline,
            "waiting for {description}\n{}",
            rows.join("\n")
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// A completed turn can briefly return its PTY to cooked mode before the next
// editor paints. Wait for an actual draft and delimit the paste from Enter.
async fn submit_idle(tty: &mut Terminal, line: &str) {
    tty.send(format!("\x1b[200~{line}\x1b[201~").as_bytes());
    let draft = format!("❯ {line}");
    screen(tty, "rendered idle draft", |rows| {
        // The same slash command may also appear in the preceding transcript.
        rows.iter()
            .rev()
            .find(|row| row.trim_start().starts_with('❯'))
            .is_some_and(|row| row.trim() == draft)
    })
    .await;
    tty.send(b"\r");
}

fn has_footer(rows: &[String]) -> bool {
    rows.iter()
        .any(|row| row.trim_end().ends_with(&format!(" | {COUNT}")))
        && rows.iter().any(|row| row.contains("bypass"))
}

async fn list(tty: &mut Terminal) {
    let rows = screen(tty, "selected running shell", |rows| {
        rows.iter()
            .any(|row| row.trim() == "↑/↓ to select · Enter to view · x to stop · Esc to close")
            && rows
                .iter()
                .any(|row| row.contains('…') && row.ends_with("running") && row.contains("❯ ●"))
    })
    .await;
    let start = rows
        .iter()
        .position(|row| row.trim() == "Background")
        .unwrap();
    let end = rows
        .iter()
        .position(|row| row.trim() == "↑/↓ to select · Enter to view · x to stop · Esc to close")
        .unwrap();
    assert_eq!(rows[start + 1].trim(), "1 active shell");
    assert!(rows[start..end]
        .iter()
        .any(|row| row.trim() == "Earlier in this session (0)"));
    eprintln!("LIST\n{}", rows[start.saturating_sub(1)..=end].join("\n"));
}

async fn detail(tty: &mut Terminal) {
    tty.send(b"\r");
    let rows = screen(tty, "complete shell detail", |rows| {
        rows.iter()
            .any(|row| row.contains("Esc/Enter/Space to close · x to stop"))
            && rows.iter().any(|row| row.trim() == "No output available")
    })
    .await;
    let start = rows
        .iter()
        .position(|row| row.trim() == "Shell details")
        .unwrap();
    let script = rows
        .iter()
        .position(|row| row.starts_with("  Script:   "))
        .unwrap();
    let mut full = rows[script]["  Script:   ".len()..].to_owned();
    let mut parts = 1;
    for row in &rows[script + 1..] {
        if row.trim().is_empty() {
            break;
        }
        full.push_str(row.strip_prefix("            ").expect("hanging indent"));
        parts += 1;
    }
    assert!(parts > 1);
    assert_eq!(full, SCRIPT);
    let end = rows
        .iter()
        .position(|row| row.contains("Esc/Enter/Space to close"))
        .unwrap();
    // The PTY runs in color. Read the terminal's foreground attribute on the actual value.
    let mut parser = vt100::Parser::new(40, 120, 0);
    parser.process(&tty.transcript);
    assert_eq!(
        parser.screen().cell(script as u16, 12).unwrap().fgcolor(),
        vt100::Color::Default
    );
    eprintln!("DETAIL\n{}", rows[start..=end].join("\n"));
}

fn launch(temp: &tempfile::TempDir, work: &Path, data: &Path, cols: u16) -> Terminal {
    deepseek_code_core::data_layout::write_config_file(
        data.join("config/startup-prompts.json"),
        json!({"trusted_folders":[work],"bypass_accepted":true}).to_string(),
    )
    .unwrap();
    let mut command = Terminal::command_with_permission(
        CommandBuilder::new(env!("CARGO_BIN_EXE_dcl")),
        work,
        data,
        &temp.path().join("coord"),
        true,
        false,
        "bypass",
    );
    command.env_remove("NO_COLOR");
    Terminal::spawn_at(command, 40, cols)
}

fn task_db(data: &Path) -> rusqlite::Connection {
    let path = std::fs::read_dir(data.join("data/session-tasks"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "sqlite3"))
        .unwrap();
    rusqlite::Connection::open(path).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn down_and_tasks_share_the_full_script_and_navigation() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let work = temp.path().join("workspace");
    std::fs::create_dir(&work).unwrap();
    let (release, gate) = watch::channel(false);
    let server = serve_shell(&data, gate, SCRIPT).await;
    let mut tty = launch(&temp, &work, &data, 120);
    screen(&mut tty, "first prompt", |rows| {
        rows.iter().any(|r| r.trim() == "❯")
    })
    .await;
    tty.submit(PROMPT, false).await;
    let rows = screen(
        &mut tty,
        "background footer during the gated turn",
        has_footer,
    )
    .await;
    let count = rows
        .iter()
        .position(|r| r.trim_end().ends_with(COUNT))
        .unwrap();
    let mode = rows[..=count]
        .iter()
        .rposition(|r| r.contains("bypass"))
        .unwrap();
    assert!(count - mode <= 1);
    eprintln!("FOOTER\n{}", rows[mode..=count].join("\n"));

    // A failed poll crosses SQLite's five-second busy timeout. The same
    // live composer must retain its previous count and echo input before unlock.
    let db = task_db(&data);
    db.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let reader = task_db(&data);
    reader.busy_timeout(Duration::ZERO).unwrap();
    let blocked = reader
        .query_row("SELECT count(*) FROM deepseek_code_tasks", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap_err();
    assert!(matches!(
        blocked.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    ));
    tokio::time::sleep(Duration::from_millis(6300)).await;
    let before = Instant::now();
    tty.send(b"typing under lock");
    tokio::time::timeout(
        Duration::from_secs(1),
        screen(&mut tty, "draft during exclusive lock", |rows| {
            has_footer(rows) && rows.iter().any(|r| r.ends_with("typing under lock"))
        }),
    )
    .await
    .expect("task database blocked live input");
    eprintln!(
        "LOCK: draft and retained count visible in {:?}",
        before.elapsed()
    );
    db.execute_batch("ROLLBACK").unwrap();
    tty.send(b"\x15");
    screen(&mut tty, "cleared locked draft", |rows| {
        has_footer(rows) && rows.iter().any(|r| r.trim() == "❯")
    })
    .await;

    tty.send(b"\x1b[B");
    list(&mut tty).await;
    detail(&mut tty).await;
    tty.send(b"\x1b[D");
    list(&mut tty).await;
    tty.send(b"\x1b");
    screen(&mut tty, "return to working prompt", has_footer).await;
    release.send(true).unwrap();
    screen(&mut tty, "idle after the gated turn", |rows| {
        has_footer(rows)
            && rows.iter().any(|r| r.contains("PANEL_FIXTURE_READY"))
            && rows.iter().any(|r| r.contains("done"))
    })
    .await;

    tty.send(b"\x1b[A");
    screen(&mut tty, "previous prompt", |rows| {
        rows.iter().rev().take(5).any(|r| r.ends_with(PROMPT))
    })
    .await;
    tty.send(b"\x1b[B");
    screen(&mut tty, "newest empty draft", |rows| {
        rows.iter().rev().take(5).any(|r| r.trim() == "❯")
    })
    .await;

    tty.send(b"first column");
    screen(&mut tty, "first draft line", |rows| {
        rows.iter().any(|r| r.ends_with("first column"))
    })
    .await;
    tty.send(b"\x0asecond line");
    screen(&mut tty, "two-line draft", |rows| {
        rows.iter().any(|r| r.trim() == "second line")
    })
    .await;
    tty.send(b"\x1b[A\x1b[B\x1b[B!");
    screen(
        &mut tty,
        "Down stays in a nonempty draft on its last row",
        |rows| has_footer(rows) && rows.iter().any(|r| r.trim() == "second line!"),
    )
    .await;
    tty.send(b"\x15");
    screen(&mut tty, "cleared multiline draft", |rows| {
        rows.iter().rev().take(5).any(|r| r.trim() == "❯")
    })
    .await;

    for (open, close) in [
        (b"\x1b[B".as_slice(), b" ".as_slice()),
        (b"/tasks", b"\r"),
        (b"\x1b[B", b"\x1b"),
    ] {
        if open == b"/tasks" {
            tty.submit("/tasks", false).await;
        } else {
            tty.send(open);
        }
        list(&mut tty).await;
        detail(&mut tty).await;
        tty.send(close);
        screen(&mut tty, "closed details", has_footer).await;
    }

    tty.send(b"\x1b[B");
    list(&mut tty).await;
    detail(&mut tty).await;
    tty.send(b"x");
    screen(&mut tty, "last shell stopped", |rows| {
        !has_footer(rows)
            && !rows
                .iter()
                .any(|r| r.contains("Esc/Enter/Space to close") || r.trim() == "Background")
            && rows.iter().rev().take(5).any(|r| r.trim() == "❯")
    })
    .await;
    // A shell the user stopped is only announced; it does not wake the model.
    screen(&mut tty, "stop notice", |rows| {
        rows.iter()
            .any(|r| r.contains("Background command \"Panel shell\" was stopped"))
            && rows.iter().rev().take(5).any(|r| r.trim() == "❯")
    })
    .await;
    assert!(!String::from_utf8_lossy(&tty.transcript).contains("PANEL_STOP_HANDLED"));
    submit_idle(&mut tty, "exit").await;
    tty.wait_success().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_show_and_logs_keep_the_first_and_last_markers_of_each_stream() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let work = temp.path().join("workspace");
    std::fs::create_dir(&work).unwrap();
    let (_release, gate) = watch::channel(true);
    // Each stream is over 64 KiB and within the explicit command's 1 MiB window.
    let script = "for stream in stdout stderr; do { echo FIRST-$stream; seq -f 'numbered-output-%06g' 4000; echo LAST-$stream; } > $stream; done; cat stdout; cat stderr >&2";
    let server = serve_shell(&data, gate, script).await;
    let mut tty = launch(&temp, &work, &data, 120);
    screen(&mut tty, "initial prompt", |rows| {
        rows.iter().any(|r| r.trim() == "❯")
    })
    .await;
    tty.submit(PROMPT, false).await;
    idle_reply(&mut tty, "PANEL_STOP_HANDLED").await;
    let record = task_record(&task_db(&data), false);
    let id = record["id"].as_str().unwrap();
    for command in ["show", "logs"] {
        let start = tty.transcript.len();
        submit_idle(&mut tty, &format!("/tasks {command} {id}")).await;
        tty.wait_output_since(start, b"LAST-stderr", true).await;
        let transcript = String::from_utf8_lossy(&tty.transcript[start..]);
        let (_, output) = transcript
            .split_once(&format!("Shell {id} · "))
            .expect("explicit shell output");
        for stream in ["stdout", "stderr"] {
            assert!(
                output.contains(&format!("FIRST-{stream}")),
                "{command} lost the start of {stream}"
            );
            assert!(
                output.contains(&format!("LAST-{stream}")),
                "{command} lost the end of {stream}"
            );
        }
        screen(&mut tty, "idle after explicit command", |rows| {
            rows.iter().rev().take(5).any(|r| r.trim() == "❯")
        })
        .await;
    }
    server.abort();
}

// Compare exactly what the PTY painted. The numbered script has no whitespace
// within the first two pages, so wrapped rows can be joined unambiguously.
fn compact(rows: &[String]) -> String {
    rows.iter()
        .flat_map(|row| row.chars())
        .filter(|ch| !ch.is_whitespace() && *ch != '·')
        .collect()
}

async fn narrow_live_page(cols: u16, alternate: bool) {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let work = temp.path().join("workspace");
    std::fs::create_dir(&work).unwrap();
    let script = format!(
        "v={}; sleep 90",
        (0..500).map(|i| format!("{i:03}中")).collect::<String>()
    );
    let (release, gate) = watch::channel(false);
    let server = serve_shell(&data, gate, &script).await;
    deepseek_code_core::services::statusline_setup::save_display(
        &data,
        true,
        vec!["permission-mode".into()],
    )
    .unwrap();
    let mut tty = launch(&temp, &work, &data, cols);
    screen_at(&mut tty, cols, "initial narrow prompt", |rows| {
        rows.iter().any(|r| r.trim() == "❯")
    })
    .await;
    tty.send(PROMPT.as_bytes());
    screen_at(&mut tty, cols, "narrow draft", |rows| {
        compact(rows).contains("startthepanelfixture")
    })
    .await;
    tty.send(b"\r");
    let visible: String = COUNT.chars().take(usize::from(cols - 1)).collect();
    let footer = screen_at(
        &mut tty,
        cols,
        "live task count at the available width",
        |rows| rows.iter().any(|r| r.trim_end() == visible.trim_end()),
    )
    .await;
    eprintln!(
        "STATUS {cols} columns: {}",
        footer
            .iter()
            .find(|r| r.trim_end() == visible.trim_end())
            .unwrap()
    );
    if alternate {
        let start = tty.transcript.len();
        tty.send(b"\x1bm"); // Alt+M opens the compact alternate screen.
        tty.wait_output_since(start, b"\x1b[?1049h", true).await;
    }
    tty.send(b"\x1b[B");
    screen_at(&mut tty, cols, "initial list selection", |rows| {
        let page = compact(rows);
        page.contains("❯●") && page.contains("Earlierinthissession(0)")
    })
    .await;
    tty.send(b"\r");
    let first = screen_at(&mut tty, cols, "full first script page", |rows| {
        compact(rows).contains("Script:v=000")
    })
    .await;
    const KEYS: &str = "←togobackEsc/Enter/Spacetoclosextostop";
    let body = |rows: &[String]| {
        let page = compact(rows);
        let (_, content) = page
            .split_once("Shelldetails")
            .expect("complete physical heading");
        content
            .strip_suffix(KEYS)
            .expect("all bottom controls")
            .to_owned()
    };
    if alternate {
        assert_eq!(first[0].trim(), "Shell details");
        assert_eq!(first[39].trim(), "x to stop");
    }
    let first_body = body(&first);
    let (_, first_script) = first_body.split_once("Script:").unwrap();
    assert!(script.starts_with(first_script) && first_script.contains('中'));
    tty.send(b"\x1b[6~");
    let next = screen_at(&mut tty, cols, "next physical page", |rows| {
        let page = compact(rows);
        page.ends_with(KEYS) && !page.contains("Script:v=")
    })
    .await;
    let following = body(&next);
    assert!(
        !following.is_empty() && script[first_script.len()..].starts_with(&following),
        "page break after {first_script:?}, followed by {following:?}"
    );
    tty.send(b"\x1b[5~");
    let back = screen_at(&mut tty, cols, "restored first page", |rows| {
        compact(rows).contains("Script:v=000")
    })
    .await;
    assert_eq!(body(&back).split_once("Script:").unwrap().1, first_script);
    eprintln!(
        "PHYSICAL {cols}x40 alternate={alternate}\n{}\nNEXT PAGE\n{}",
        first.join("\n"),
        next.join("\n")
    );
    tty.send(b"x");
    screen_at(&mut tty, cols, "narrow panel closed after stop", |rows| {
        !compact(rows).contains("Shelldetails") && rows.iter().any(|r| r.trim() == "❯")
    })
    .await;
    release.send(true).unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_live_pages_preserve_the_physical_heading_script_and_controls() {
    narrow_live_page(28, false).await;
    narrow_live_page(15, false).await;
    narrow_live_page(28, true).await;
}

const LIFECYCLE: &str = "start the shell and monitor lifecycle fixture";
type Notices = Arc<Mutex<Vec<String>>>;

async fn lifecycle_model(
    State(notices): State<Notices>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let messages = body["messages"].as_array().unwrap();
    let user = messages
        .iter()
        .rposition(|m| m["role"] == "user")
        .unwrap_or(0);
    let last_user = messages[user]["content"].to_string();
    let step = messages[user + 1..]
        .iter()
        .filter(|m| m["role"] == "tool")
        .count();
    let main = body["tools"].as_array().is_some_and(|t| !t.is_empty());
    if main && last_user.contains("inspect owner failure ") {
        if step == 0 {
            let id = last_user.split("inspect owner failure ").nth(1).unwrap();
            let id = &id[..36];
            return stream(
                json!({"tool_calls":[{"index":0,"id":"inspect-owner","type":"function",
                "function":{"name":"TaskGet","arguments":json!({"task_id":id}).to_string()}}]}),
                "tool_calls",
            );
        }
        let result = messages.last().unwrap()["content"].to_string();
        assert!(
            result.contains("supervisor_recorded_ms") && result.contains("owner_lost"),
            "{result}"
        );
        return stream(json!({"content":"MODEL_READ_OWNER_FAILURE"}), "stop");
    }
    let tools = [
        ("ToolLoad", json!({"names":["Monitor"]})),
        (
            "Bash",
            json!({"command":"while [ ! -f finish-shell ]; do sleep 0.1; done; echo FINISHED_SHELL",
          "description":"observed shell","run_in_background":true,"timeout":90000}),
        ),
        (
            "Monitor",
            json!({"command":"while [ ! -f finish-monitor ]; do sleep 0.1; done",
          "description":"independent monitor","timeout_ms":90000}),
        ),
    ];
    if main && last_user.contains(LIFECYCLE) && step < tools.len() {
        let (name, args) = &tools[step];
        return stream(
            json!({"tool_calls":[{"index":0,"id":format!("task-{step}"),"type":"function",
            "function":{"name":name,"arguments":args.to_string()}}]}),
            "tool_calls",
        );
    }
    // A resource warning can arrive after a shell or monitor in the same turn.
    // Inspect the whole new batch, without counting notices from earlier turns.
    let delivered: Vec<_> = messages
        .iter()
        .rev()
        .take_while(|msg| msg["role"] == "user")
        .map(|msg| msg["content"].to_string())
        .filter(|content| content.contains("<task-notification>"))
        .collect();
    let reply = if main && !delivered.is_empty() {
        let has_status = |status: &str| delivered.iter().any(|notice| notice.contains(status));
        let reply = if has_status("<status>exited</status>") {
            "MONITOR_NOTICE_RECEIVED"
        } else if has_status("<status>completed</status>") {
            "SHELL_NOTICE_RECEIVED"
        } else {
            "OTHER_NOTICE_RECEIVED"
        };
        notices.lock().unwrap().extend(delivered);
        reply
    } else {
        "LIFECYCLE_READY"
    };
    stream(json!({"content":reply}), "stop")
}

fn task_record(db: &rusqlite::Connection, monitor: bool) -> Value {
    let body: String = db.query_row("SELECT body FROM deepseek_code_tasks WHERE
        coalesce(json_extract(body,'$.metadata.monitor'),0)=?1 AND (json_extract(body,'$.metadata.managed_shell')=1 OR json_extract(body,'$.metadata.monitor')=1)",
        [monitor], |r| r.get(0)).unwrap();
    serde_json::from_str(&body).unwrap()
}

fn assert_unclaimed(db: &rusqlite::Connection, shell: &str) {
    let exists: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='deepseek_code_shell_notification_claims')", [], |r| r.get(0)).unwrap();
    if exists {
        let claimed: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM deepseek_code_shell_notification_claims WHERE task_id=?1)",[shell], |r| r.get(0)).unwrap();
        assert!(
            !claimed,
            "view claimed {shell} before the independent collector ran"
        );
    }
}

async fn completed_details(
    tty: &mut Terminal,
    data: &Path,
    db: &rusqlite::Connection,
    monitor: bool,
) {
    let heading = if monitor {
        "Monitor details"
    } else {
        "Shell details"
    };
    let rows = screen(tty, heading, |rows| {
        rows.iter().any(|r| r.trim() == heading)
            && rows.iter().any(|r| r.trim() == "Status:   completed")
            && rows
                .iter()
                .any(|r| r.trim() == "← to go back · Esc/Enter/Space to close")
    })
    .await;
    let record = task_record(db, monitor);
    let end = chrono::DateTime::parse_from_rfc3339(record["finishedAt"].as_str().unwrap())
        .unwrap()
        .timestamp_millis() as u64;
    let elapsed = end.saturating_sub(record["metadata"]["started_ms"].as_u64().unwrap()) / 1000;
    let duration = if elapsed < 60 {
        format!("{elapsed}s")
    } else {
        format!("{}m {}s", elapsed / 60, elapsed % 60)
    };
    assert!(rows
        .iter()
        .any(|r| r.trim() == format!("Runtime:  {duration}")));
    if !monitor {
        assert!(rows.iter().any(|r| r.trim() == "FINISHED_SHELL"));
    }
    // Cross a displayed second, then edit through the same TaskUpdate the model calls.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let session = Path::new(db.path().unwrap())
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap();
    let renamed = format!("{} renamed", record["subject"].as_str().unwrap());
    let updated = deepseek_code_core::tools::tasks::execute_for_session(
        "TaskUpdate",
        json!({"taskId":record["id"],"subject":renamed}),
        data,
        session,
    )
    .unwrap();
    assert_eq!(updated["finishedAt"], record["finishedAt"]);
    assert_ne!(updated["updatedAt"], record["updatedAt"]);
    tty.send(b"\x1b[D");
    let title = if monitor {
        renamed.as_str()
    } else {
        record["metadata"]["command"].as_str().unwrap()
    };
    // The list cuts titles at 50 columns, the last one being `…`.
    let title: String = title.chars().take(49).collect();
    screen(tty, "same selection after rename", |rows| {
        rows.iter().any(|r| r.contains('❯') && r.contains(&title))
    })
    .await;
    tty.send(b"\r");
    screen(tty, "same runtime after renaming and reopening", |rows| {
        rows.iter().any(|r| r.trim() == heading)
            && rows
                .iter()
                .any(|r| r.trim() == format!("Runtime:  {duration}"))
    })
    .await;
    eprintln!(
        "{} {}: stored runtime {duration}\n{}",
        heading,
        record["id"],
        rows.iter()
            .skip_while(|r| r.trim() != heading)
            .take_while(|r| !r.contains("Esc/Enter/Space"))
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

async fn idle_reply(tty: &mut Terminal, reply: &str) {
    screen(tty, reply, |rows| {
        rows.iter()
            .position(|r| r.contains(reply))
            .is_some_and(|i| rows[i + 1..].iter().any(|r| r.contains(" · done ")))
            && rows.iter().rev().take(5).any(|r| r.trim() == "❯")
    })
    .await;
}

async fn mixed_session(
    temp: &tempfile::TempDir,
    work: &Path,
    data: &Path,
    notices: Notices,
) -> (Terminal, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    write_provider(data, &format!("http://{}", listener.local_addr().unwrap()));
    let app = Router::new()
        .route("/v1/chat/completions", post(lifecycle_model))
        .with_state(notices);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut tty = launch(temp, work, data, 120);
    screen(&mut tty, "first prompt", |rows| {
        rows.iter().any(|r| r.trim() == "❯")
    })
    .await;
    tty.submit(LIFECYCLE, false).await;
    idle_reply(&mut tty, "LIFECYCLE_READY").await;
    screen(&mut tty, "mixed footer at idle", |rows| {
        rows.iter().any(|r| {
            r.trim_end()
                .ends_with(" | 1 shell, 1 monitor · ↓ to manage")
        })
    })
    .await;
    (tty, server)
}

async fn lifecycle_run(open_shell: bool) {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let work = temp.path().join("workspace");
    std::fs::create_dir(&work).unwrap();
    let notices = Notices::default();
    let (mut tty, server) = mixed_session(&temp, &work, &data, notices.clone()).await;
    tty.send(b"\x1b[B");
    screen(&mut tty, "mixed opening selection", |rows| {
        rows.iter().any(|r| r.trim() == "2 active shells")
            && rows
                .iter()
                .any(|r| r.contains("❯ ● independent monitor") && r.ends_with("running"))
            && rows
                .iter()
                .any(|r| r.trim() == "Earlier in this session (0)")
    })
    .await;

    let db = task_db(&data);
    if open_shell {
        db.execute_batch("BEGIN EXCLUSIVE").unwrap();
        tokio::time::sleep(Duration::from_millis(800)).await;
        tty.send(b"\x1b[B");
        tokio::time::timeout(
            Duration::from_millis(650),
            screen(&mut tty, "move under lock", |rows| {
                rows.iter()
                    .any(|r| r.contains("❯ ● while [ ! -f finish-shell") && r.ends_with("running"))
            }),
        )
        .await
        .expect("passive idle refresh blocked selection");
        tty.send(b"\x1b");
        tokio::time::timeout(
            Duration::from_millis(650),
            screen(&mut tty, "close under lock", |rows| {
                !rows
                    .iter()
                    .any(|r| r.contains("Esc to close") || r.trim() == "Background")
            }),
        )
        .await
        .expect("passive idle refresh blocked Esc");
        db.execute_batch("ROLLBACK").unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        screen(&mut tty, "discarded refresh after close", |rows| {
            !rows.iter().any(|r| r.contains("Esc to close"))
                && rows.iter().rev().take(5).any(|r| r.trim() == "❯")
        })
        .await;
        tty.send(b"\x1b[B");
        screen(&mut tty, "reopened idle list", |rows| {
            rows.iter()
                .any(|r| r.contains("❯ ● independent monitor") && r.ends_with("running"))
        })
        .await;
    }
    tty.send(b"\x1b[B\x1b[B");
    screen(&mut tty, "history heading selected", |rows| {
        rows.iter()
            .any(|r| r.trim() == "❯   Earlier in this session (0)")
    })
    .await;
    let shell = task_record(&db, false)["id"].as_str().unwrap().to_owned();
    let monitor = task_record(&db, true)["id"].as_str().unwrap().to_owned();
    std::fs::write(work.join("finish-shell"), []).unwrap();
    screen(&mut tty, "shell automatically moved to Earlier", |rows| {
        rows.iter().any(|r| r.trim() == "1 active shell")
            && rows
                .iter()
                .any(|r| r.trim() == "❯   Earlier in this session (1)")
    })
    .await;
    assert_unclaimed(&db, &shell);
    if open_shell {
        tty.send(b"\r\x1b[B\r");
        completed_details(&mut tty, &data, &db, false).await;
        assert_unclaimed(&db, &shell);
    }
    tty.send(b"\x1b");
    idle_reply(&mut tty, "SHELL_NOTICE_RECEIVED").await;

    screen(&mut tty, "monitor-only footer at idle", |rows| {
        rows.iter()
            .any(|r| r.trim_end().ends_with(" | 1 monitor · ↓ to manage"))
    })
    .await;
    tty.send(b"\x1b[B");
    screen(&mut tty, "remaining monitor", |rows| {
        rows.iter()
            .any(|r| r.contains("❯ ● independent monitor") && r.ends_with("running"))
            && rows
                .iter()
                .any(|r| r.trim() == "Earlier in this session (1)")
    })
    .await;
    tty.send(b"\r");
    screen(&mut tty, "active monitor details", |rows| {
        rows.iter().any(|r| r.trim() == "Monitor details")
            && rows
                .iter()
                .any(|r| r.contains("Esc/Enter/Space to close · x to stop"))
    })
    .await;
    std::fs::write(work.join("finish-monitor"), []).unwrap();
    completed_details(&mut tty, &data, &db, true).await;
    tty.send(b"x\x1b[D");
    screen(
        &mut tty,
        "selection follows the finished monitor into history",
        |rows| {
            rows.iter()
                .any(|r| r.trim() == "Earlier in this session (2)")
                && rows
                    .iter()
                    .any(|r| r.contains("❯ ● independent monitor") && r.ends_with("completed"))
        },
    )
    .await;
    tty.send(b"\x1b");
    idle_reply(&mut tty, "MONITOR_NOTICE_RECEIVED").await;
    {
        let received = notices.lock().unwrap();
        for (id, status) in [(&shell, "completed"), (&monitor, "exited")] {
            let matching = received
                .iter()
                .filter(|n| {
                    n.contains(&format!("<task-id>{id}</task-id>"))
                        && n.contains(&format!("<status>{status}</status>"))
                })
                .count();
            assert_eq!(matching, 1, "{received:?}");
            eprintln!("open_shell={open_shell}: model received {id} {status} exactly once");
        }
    }
    // Both owners have exited and the model has acknowledged both notices.
    // The PTY fixture reaps the frontend when this independent run ends.
    drop(tty);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reading_a_finished_shell_preserves_the_model_notification_in_both_runs() {
    lifecycle_run(false).await;
    lifecycle_run(true).await;
}
