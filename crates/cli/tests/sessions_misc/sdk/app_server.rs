//! `dcl app-server` end to end: a real server process speaking the Codex
//! app-server protocol, whose turns run against a local model server.
//! Covers streamed items, approvals, interruption, the thread catalog,
//! history reads and resuming after a restart.
use super::acp::{project, write_provider};
use super::*;

struct AppServer {
    child: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    next_id: i64,
    /// Notifications received since the last `take_notes`.
    notes: Vec<Value>,
}

impl AppServer {
    fn start(root: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_dcl"))
            .args([
                "--data-dir",
                root.join("data").to_str().unwrap(),
                "app-server",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap()).lines();
        Self {
            child,
            input,
            output,
            next_id: 0,
            notes: Vec::new(),
        }
    }

    async fn send(&mut self, value: Value) {
        self.input
            .write_all(format!("{value}\n").as_bytes())
            .await
            .unwrap();
        self.input.flush().await.unwrap();
    }

    async fn request(&mut self, method: &str, params: Value) -> i64 {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"id":id,"method":method,"params":params}))
            .await;
        id
    }

    /// The next response or server request; notifications are collected.
    async fn message(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let line = self
                    .output
                    .next_line()
                    .await
                    .unwrap()
                    .expect("dcl app-server exited");
                let message: Value = serde_json::from_str(&line).unwrap();
                assert!(
                    message.get("jsonrpc").is_none(),
                    "Codex messages carry no jsonrpc field: {message}"
                );
                if message.get("id").is_none() {
                    self.notes.push(message);
                } else {
                    return message;
                }
            }
        })
        .await
        .expect("timed out waiting for an app-server message")
    }

    async fn response(&mut self, id: i64) -> Value {
        let message = self.message().await;
        assert_eq!(message["id"], id, "unexpected message: {message}");
        assert!(message.get("error").is_none(), "{message}");
        message["result"].clone()
    }

    async fn error(&mut self, method: &str, params: Value) -> Value {
        let id = self.request(method, params).await;
        let message = self.message().await;
        assert_eq!(message["id"], id, "unexpected message: {message}");
        message["error"].clone()
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.request(method, params).await;
        self.response(id).await
    }

    /// Collects notifications until one with `method` arrives.
    async fn until(&mut self, method: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if let Some(note) = self.notes.iter().find(|note| note["method"] == method) {
                    return note.clone();
                }
                let line = self
                    .output
                    .next_line()
                    .await
                    .unwrap()
                    .expect("dcl app-server exited");
                let message: Value = serde_json::from_str(&line).unwrap();
                assert!(
                    message.get("id").is_none(),
                    "unexpected request or response: {message}"
                );
                self.notes.push(message);
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {method}"))
    }

    fn take_notes(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.notes)
    }

    async fn initialize(&mut self) -> Value {
        let result = self
            .call("initialize", json!({"clientInfo":{"name":"test","title":null,"version":"0"},"capabilities":{"experimentalApi":true}}))
            .await;
        self.send(json!({"method":"initialized"})).await;
        result
    }

    async fn start_thread(&mut self, cwd: &str, extra: Value) -> String {
        let mut params = json!({"cwd": cwd});
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().cloned().unwrap_or_default());
        let started = self.call("thread/start", params).await;
        started["thread"]["id"].as_str().unwrap().to_owned()
    }

    /// Starts a turn and returns its id; the turn keeps running.
    async fn start_turn(&mut self, thread: &str, text: &str) -> String {
        let result = self
            .call(
                "turn/start",
                json!({"threadId":thread,"input":[{"type":"text","text":text,"text_elements":[]}]}),
            )
            .await;
        assert_eq!(result["turn"]["status"], "inProgress", "{result}");
        result["turn"]["id"].as_str().unwrap().to_owned()
    }

    /// Runs a turn to completion and returns its notifications.
    async fn turn(&mut self, thread: &str, text: &str) -> Vec<Value> {
        self.start_turn(thread, text).await;
        self.until("turn/completed").await;
        self.take_notes()
    }

    async fn close(mut self) {
        drop(self.input);
        let status = tokio::time::timeout(Duration::from_secs(30), self.child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(status.success(), "{status}");
    }
}

/// Completed items of one type.
fn completed<'a>(notes: &'a [Value], kind: &str) -> Vec<&'a Value> {
    notes
        .iter()
        .filter(|note| note["method"] == "item/completed" && note["params"]["item"]["type"] == kind)
        .map(|note| &note["params"]["item"])
        .collect()
}

fn agent_text(notes: &[Value]) -> String {
    completed(notes, "agentMessage")
        .iter()
        .map(|item| item["text"].as_str().unwrap())
        .collect()
}

fn note<'a>(notes: &'a [Value], method: &str) -> &'a Value {
    notes
        .iter()
        .find(|note| note["method"] == method)
        .unwrap_or_else(|| panic!("no {method} in {notes:?}"))
}

#[tokio::test]
async fn app_server_threads_stream_list_and_resume_after_restart() {
    let root = tempfile::tempdir().unwrap();
    let server = Server::start(false, Mode::Text).await;
    write_provider(root.path(), &server.url);
    let cwd = project(root.path());

    let mut app = AppServer::start(root.path());
    let init = app.initialize().await;
    assert!(
        init["userAgent"]
            .as_str()
            .unwrap()
            .starts_with("deepseek-code/"),
        "{init}"
    );
    let account = app
        .call("account/read", json!({"refreshToken":false}))
        .await;
    assert_eq!(
        account,
        json!({"account":null,"userId":null,"requiresOpenaiAuth":false})
    );
    let models = app
        .call("model/list", json!({"limit":100,"includeHidden":false}))
        .await;
    assert_eq!(
        models["data"][0]["id"], "fixture-provider::fixture",
        "{models}"
    );
    assert_eq!(models["data"][0]["isDefault"], true);
    // A workspace the client creates must still accept new sessions.
    let created = app
        .call(
            "project/create",
            json!({"name":"fixture","roots":[{"path":cwd}],"idempotencyKey":"fixture-project-0001"}),
        )
        .await;
    // Project roots and listed sessions use ordinary Windows paths.
    let display_cwd = deepseek_code_core::fs::display_paths(&cwd);
    let project_roots = json!([{"path":display_cwd}]);
    assert_eq!(created["project"]["roots"], project_roots, "{created}");
    let again = app
        .call(
            "project/create",
            json!({"name":"fixture","roots":[{"path":cwd}],"idempotencyKey":"fixture-project-0002"}),
        )
        .await;
    assert_eq!(again["project"]["id"], created["project"]["id"]);

    let thread = app
        .start_thread(
            &cwd,
            json!({"approvalPolicy":"on-request","sandbox":"workspace-write"}),
        )
        .await;
    let started = note(&app.take_notes(), "thread/started").clone();
    assert_eq!(started["params"]["thread"]["id"], thread);
    // Before the first turn the thread is empty, not missing.
    let empty = app
        .call(
            "thread/read",
            json!({"threadId":thread,"includeTurns":true}),
        )
        .await;
    assert_eq!(empty["thread"]["turns"], json!([]));

    let notes = app.turn(&thread, "first question").await;
    assert_eq!(agent_text(&notes), "reply-1");
    let user = completed(&notes, "userMessage");
    assert_eq!(user[0]["content"][0]["text"], "first question");
    assert!(
        notes
            .iter()
            .any(|n| n["method"] == "item/agentMessage/delta"),
        "{notes:?}"
    );
    assert_eq!(
        note(&notes, "turn/completed")["params"]["turn"]["status"],
        "completed"
    );
    let statuses: Vec<_> = notes
        .iter()
        .filter(|n| n["method"] == "thread/status/changed")
        .map(|n| n["params"]["status"]["type"].clone())
        .collect();
    assert_eq!(statuses, ["active", "idle"]);

    assert_eq!(
        agent_text(&app.turn(&thread, "second question").await),
        "reply-2"
    );
    let second = server.fixture.requests.lock().unwrap()[1].to_string();
    assert!(
        second.contains("first question") && second.contains("reply-1"),
        "{second}"
    );

    let listed = app
        .call(
            "thread/list",
            json!({"limit":100,"sortKey":"updated_at","sortDirection":"desc","archived":false}),
        )
        .await;
    let data = listed["data"].as_array().unwrap();
    assert_eq!(data.len(), 1, "{listed}");
    assert_eq!(data[0]["id"], thread);
    assert_eq!(data[0]["cwd"], display_cwd.as_ref());
    assert_eq!(data[0]["status"]["type"], "idle");
    let projects = app.call("project/list", json!({"limit":100})).await;
    assert_eq!(projects["data"][0]["roots"], project_roots, "{projects}");

    let history = app
        .call(
            "thread/turns/list",
            json!({"threadId":thread,"limit":100,"sortDirection":"asc","itemsView":"full"}),
        )
        .await;
    let turns = history["data"].as_array().unwrap();
    assert_eq!(turns.len(), 2, "{history}");
    assert_eq!(turns[0]["itemsView"], "full");
    assert_eq!(turns[0]["items"][0]["content"][0]["text"], "first question");
    assert_eq!(
        turns[1]["items"].as_array().unwrap().last().unwrap()["text"],
        "reply-2"
    );
    app.close().await;

    // A new server process resumes the saved thread.
    let mut app = AppServer::start(root.path());
    app.initialize().await;
    let listed = app.call("thread/list", json!({})).await;
    assert_eq!(listed["data"][0]["status"]["type"], "notLoaded");
    let resumed = app.call("thread/resume", json!({"threadId":thread,"cwd":cwd,"approvalPolicy":"on-request","sandbox":"workspace-write","excludeTurns":true})).await;
    assert_eq!(resumed["thread"]["id"], thread);
    assert_eq!(resumed["thread"]["turns"], json!([]));
    assert_eq!(resumed["sandbox"]["type"], "workspaceWrite");
    assert_eq!(
        agent_text(&app.turn(&thread, "third question").await),
        "reply-3"
    );
    let third = server.fixture.requests.lock().unwrap()[2].to_string();
    assert!(
        third.contains("second question") && third.contains("reply-2"),
        "{third}"
    );

    let missing = app
        .error(
            "thread/read",
            json!({"threadId":"00000000-0000-4000-8000-000000000000"}),
        )
        .await;
    assert!(
        missing["message"].as_str().unwrap().contains("not found"),
        "{missing}"
    );
    app.close().await;
}

#[tokio::test]
async fn app_server_declined_change_does_not_run_and_an_accepted_command_does() {
    let root = tempfile::tempdir().unwrap();
    let server = Server::start(false, Mode::Approval).await;
    write_provider(root.path(), &server.url);
    let cwd = project(root.path());

    let mut app = AppServer::start(root.path());
    app.initialize().await;
    let thread = app
        .start_thread(
            &cwd,
            json!({"approvalPolicy":"untrusted","sandbox":"workspace-write"}),
        )
        .await;
    let turn = app.start_turn(&thread, "write it").await;
    let request = app.message().await;
    assert_eq!(
        request["method"], "item/fileChange/requestApproval",
        "{request}"
    );
    assert_eq!(
        (
            request["params"]["threadId"].as_str(),
            request["params"]["turnId"].as_str()
        ),
        (Some(thread.as_str()), Some(turn.as_str()))
    );
    let waiting = app.until("thread/status/changed").await;
    assert_eq!(waiting["params"]["status"]["type"], "active");
    app.send(json!({"id":request["id"],"result":{"decision":"decline"}}))
        .await;
    app.until("turn/completed").await;
    let notes = app.take_notes();
    let change = completed(&notes, "fileChange");
    assert_eq!(change[0]["id"], request["params"]["itemId"]);
    assert_eq!(change[0]["status"], "declined", "{notes:?}");
    assert!(change[0]["changes"][0]["path"]
        .as_str()
        .unwrap()
        .ends_with("approval.txt"));
    assert!(
        notes.iter().any(|n| n["method"] == "thread/status/changed"
            && n["params"]["status"]["activeFlags"] == json!(["waitingOnApproval"])),
        "{notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|n| n["method"] == "serverRequest/resolved"),
        "{notes:?}"
    );
    assert!(
        !Path::new(&cwd).join("approval.txt").exists(),
        "a declined Write ran"
    );
    app.close().await;

    // A shell command the client accepts runs.
    let root = tempfile::tempdir().unwrap();
    let server = Server::start(false, Mode::ShellApproval).await;
    write_provider(root.path(), &server.url);
    let cwd = project(root.path());
    let mut app = AppServer::start(root.path());
    app.initialize().await;
    let thread = app
        .start_thread(&cwd, json!({"approvalPolicy":"untrusted"}))
        .await;
    app.start_turn(&thread, "run it").await;
    let request = app.message().await;
    assert_eq!(
        request["method"], "item/commandExecution/requestApproval",
        "{request}"
    );
    assert_eq!(
        request["params"]["command"],
        "printf should-not-run > approval-shell.txt"
    );
    app.send(json!({"id":request["id"],"result":{"decision":"accept"}}))
        .await;
    app.until("turn/completed").await;
    let notes = app.take_notes();
    let command = completed(&notes, "commandExecution");
    assert_eq!(command[0]["status"], "completed", "{notes:?}");
    assert_eq!(command[0]["exitCode"], 0);
    assert_eq!(
        std::fs::read_to_string(Path::new(&cwd).join("approval-shell.txt")).unwrap(),
        "should-not-run"
    );
    app.close().await;
}

#[tokio::test]
async fn app_server_session_approval_is_remembered_and_on_request_uses_auto_mode() {
    // `acceptForSession` on a command lets the next turn run the same
    // command without asking; `until` fails on any further approval request.
    let root = tempfile::tempdir().unwrap();
    let server = Server::start(false, Mode::RepeatShellApproval).await;
    write_provider(root.path(), &server.url);
    let cwd = project(root.path());
    let mut app = AppServer::start(root.path());
    app.initialize().await;
    let thread = app
        .start_thread(&cwd, json!({"approvalPolicy":"untrusted"}))
        .await;
    app.start_turn(&thread, "run it").await;
    let request = app.message().await;
    assert_eq!(
        request["method"], "item/commandExecution/requestApproval",
        "{request}"
    );
    app.send(json!({"id":request["id"],"result":{"decision":"acceptForSession"}}))
        .await;
    app.until("turn/completed").await;
    app.take_notes();
    std::fs::remove_file(Path::new(&cwd).join("repeat-shell.txt")).unwrap();
    let notes = app.turn(&thread, "run it again").await;
    assert_eq!(
        completed(&notes, "commandExecution")[0]["status"],
        "completed",
        "{notes:?}"
    );
    assert!(Path::new(&cwd).join("repeat-shell.txt").exists());
    app.close().await;

    // A file edit allowed for the session is still asked about next time,
    // since a tool-wide rule would also cover protected paths.
    let root = tempfile::tempdir().unwrap();
    let server = Server::start(false, Mode::Approval).await;
    write_provider(root.path(), &server.url);
    let cwd = project(root.path());
    let mut app = AppServer::start(root.path());
    app.initialize().await;
    let thread = app
        .start_thread(&cwd, json!({"approvalPolicy":"untrusted"}))
        .await;
    for _ in 0..2 {
        app.start_turn(&thread, "write it").await;
        let request = app.message().await;
        assert_eq!(
            request["method"], "item/fileChange/requestApproval",
            "{request}"
        );
        app.send(json!({"id":request["id"],"result":{"decision":"acceptForSession"}}))
            .await;
        app.until("turn/completed").await;
        app.take_notes();
    }
    app.close().await;

    // Codex's default policy runs an ordinary Write without asking.
    let root = tempfile::tempdir().unwrap();
    let server = Server::start(false, Mode::Approval).await;
    write_provider(root.path(), &server.url);
    let cwd = project(root.path());
    let mut app = AppServer::start(root.path());
    app.initialize().await;
    let thread = app
        .start_thread(&cwd, json!({"approvalPolicy":"on-request"}))
        .await;
    let notes = app.turn(&thread, "write it").await;
    assert_eq!(
        completed(&notes, "fileChange")[0]["status"],
        "completed",
        "{notes:?}"
    );
    assert!(Path::new(&cwd).join("approval.txt").exists());
    app.close().await;
}

#[tokio::test]
async fn app_server_interrupt_during_approval_records_an_interrupted_turn() {
    let root = tempfile::tempdir().unwrap();
    let server = Server::start(false, Mode::Approval).await;
    write_provider(root.path(), &server.url);
    let cwd = project(root.path());

    let mut app = AppServer::start(root.path());
    app.initialize().await;
    let thread = app
        .start_thread(&cwd, json!({"approvalPolicy":"untrusted"}))
        .await;
    let turn = app.start_turn(&thread, "write it").await;
    let request = app.message().await;
    assert_eq!(
        request["method"], "item/fileChange/requestApproval",
        "{request}"
    );
    let occurrence = request["params"]["itemId"].as_str().unwrap().to_owned();
    let asked = std::time::Instant::now();
    assert_eq!(
        app.call("turn/interrupt", json!({"threadId":thread,"turnId":turn}))
            .await,
        json!({})
    );
    let done = app.until("turn/completed").await;
    // The stopped turn exits by itself instead of waiting to be killed.
    assert!(
        asked.elapsed() < std::time::Duration::from_secs(5),
        "interrupt took {:?}",
        asked.elapsed()
    );
    assert_eq!(done["params"]["turn"]["id"], turn);
    assert_eq!(done["params"]["turn"]["status"], "interrupted");
    assert!(
        !Path::new(&cwd).join("approval.txt").exists(),
        "an interrupted Write ran"
    );
    approval_cancellation::assert_cancelled_call(root.path(), &thread, &occurrence, "Write");
    let history = app
        .call(
            "thread/turns/list",
            json!({"threadId":thread,"sortDirection":"asc"}),
        )
        .await;
    assert_eq!(history["data"][0]["status"], "interrupted", "{history}");
    app.take_notes();

    // The thread keeps working after the interrupted turn.
    assert_eq!(agent_text(&app.turn(&thread, "continue").await), "reply-2");
    let idle = app
        .error("turn/interrupt", json!({"threadId":thread,"turnId":turn}))
        .await;
    assert!(
        idle["message"].as_str().unwrap().contains("no active turn"),
        "{idle}"
    );
    app.close().await;
}

/// The `dcl` children the server runs (Linux exposes them in `/proc`).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn app_server_read_only_sandbox_reaches_the_child_and_refuses_writes() {
    let root = tempfile::tempdir().unwrap();
    let server = Server::start(false, Mode::Approval).await;
    write_provider(root.path(), &server.url);
    let cwd = project(root.path());
    let mut app = AppServer::start(root.path());
    app.initialize().await;
    let thread = app
        .start_thread(
            &cwd,
            json!({"approvalPolicy":"on-request","sandbox":"read-only"}),
        )
        .await;
    let notes = app.turn(&thread, "write it").await;
    assert_ne!(
        completed(&notes, "fileChange")
            .first()
            .map(|item| item["status"].clone()),
        Some(json!("completed")),
        "{notes:?}"
    );
    assert!(!Path::new(&cwd).join("approval.txt").exists());
    #[cfg(target_os = "linux")]
    {
        let child = children(&app)[0];
        let argv = std::fs::read(format!("/proc/{child}/cmdline")).unwrap();
        let argv: Vec<_> = argv
            .split(|b| *b == 0)
            .map(String::from_utf8_lossy)
            .collect();
        let at = argv
            .iter()
            .position(|arg| arg == "--sandbox")
            .expect("--sandbox");
        assert_eq!(argv[at + 1], "read-only", "{argv:?}");
    }
    app.close().await;
}

fn children(app: &AppServer) -> Vec<u32> {
    let pid = app.child.id().unwrap();
    let mut found = Vec::new();
    for task in std::fs::read_dir(format!("/proc/{pid}/task")).unwrap() {
        let list =
            std::fs::read_to_string(task.unwrap().path().join("children")).unwrap_or_default();
        found.extend(list.split_whitespace().map(|p| p.parse::<u32>().unwrap()));
    }
    found.sort();
    found
}

#[tokio::test]
async fn app_server_keeps_one_dcl_per_thread_and_records_an_early_stop() {
    let root = tempfile::tempdir().unwrap();
    let server = Server::start(false, Mode::Text).await;
    write_provider(root.path(), &server.url);
    let cwd = project(root.path());
    let mut app = AppServer::start(root.path());
    app.initialize().await;
    let thread = app
        .start_thread(
            &cwd,
            json!({"approvalPolicy":"never","sandbox":"workspace-write"}),
        )
        .await;
    app.take_notes();

    assert_eq!(agent_text(&app.turn(&thread, "first").await), "reply-1");
    #[cfg(target_os = "linux")]
    let first = children(&app);
    #[cfg(target_os = "linux")]
    assert_eq!(first.len(), 1, "one child serves the thread: {first:?}");
    assert_eq!(agent_text(&app.turn(&thread, "second").await), "reply-2");
    #[cfg(target_os = "linux")]
    assert_eq!(children(&app), first, "the second turn reused the child");

    // Other settings need a new child, which resumes the saved session.
    let id = app
        .request(
            "turn/start",
            json!({"threadId":thread,"effort":"high","input":[{"type":"text","text":"third"}]}),
        )
        .await;
    app.response(id).await;
    app.until("turn/completed").await;
    assert_eq!(agent_text(&app.take_notes()), "reply-3");
    #[cfg(target_os = "linux")]
    {
        let now = children(&app);
        assert_eq!(now.len(), 1, "{now:?}");
        assert_ne!(now, first, "a changed effort started a new child");
    }

    // A stop sent before the turn starts still records the message.
    let restarted = app
        .request(
            "turn/start",
            json!({"threadId":thread,"effort":"low","input":[{"type":"text","text":"stopped early"}]}),
        )
        .await;
    let turn = app.response(restarted).await["turn"]["id"].clone();
    assert_eq!(
        app.call("turn/interrupt", json!({"threadId":thread,"turnId":turn}))
            .await,
        json!({})
    );
    let done = app.until("turn/completed").await;
    assert_eq!(done["params"]["turn"]["status"], "interrupted", "{done}");
    app.take_notes();
    let history = app
        .call(
            "thread/turns/list",
            json!({"threadId":thread,"sortDirection":"asc"}),
        )
        .await;
    let turns = history["data"].as_array().unwrap();
    assert_eq!(turns.len(), 4, "{history}");
    assert_eq!(turns[3]["status"], "interrupted", "{history}");
    assert_eq!(
        turns[3]["items"][0]["content"][0]["text"], "stopped early",
        "{history}"
    );

    // The thread keeps working on the same child after the stop.
    #[cfg(target_os = "linux")]
    let before = children(&app);
    assert_eq!(agent_text(&app.turn(&thread, "after").await), "reply-4");
    #[cfg(target_os = "linux")]
    assert_eq!(children(&app), before);
    app.close().await;
}
