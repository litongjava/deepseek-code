use super::*;
use deepseek_code_core::tools::tasks;

#[tokio::test]
async fn foreground_and_background_exec_keep_the_same_worker() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    // Select the embedded path in this fixture; the OS sandbox already uses a standalone brush.
    std::fs::create_dir(workspace.join(".agents")).unwrap();
    std::fs::write(
        workspace.join(".agents/settings.json"),
        r#"{"sandbox":{"enabled":false}}"#,
    )
    .unwrap();
    let paths = RuntimePaths::new(temp.path().join("data")).unwrap();
    let session = SessionStore::new(paths.open_database().unwrap())
        .create(&workspace, "fixture", "cli-runtime")
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/v1/chat/completions", post(scope_respond))
        .with_state(Arc::new(Mutex::new(Vec::new())));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let host = worker::ensure_worker(
        &paths.data_dir,
        &test_cli_executable(),
        &session,
        &workspace,
    )
    .await
    .unwrap();
    let _cleanup = Cleanup(vec![host.supervisor_pid.unwrap()]);
    let pid = host.child_pid.unwrap();

    for (label, background, script) in [
        (
            "foreground",
            false,
            "exec /bin/sh -c 'echo fg-error >&2; exit 7'",
        ),
        (
            "background",
            true,
            "exec /bin/sh -c 'echo bg-error >&2; exit 9'",
        ),
        (
            "next",
            false,
            "builtin ls nonexistent; builtin cat nonexistent; echo still-here",
        ),
    ] {
        let command = format!("echo {label} >> calls; {script}; echo {label} >> after");
        let prompt = json!([{"name":"Bash","input":{"shell":"brush","command":command,"run_in_background":background}}]).to_string();
        let id = submit(&host, &endpoint, &prompt, "fixture", 256).await;
        let job = completed(&paths.data_dir, &id).await;
        assert_eq!(job.status, "completed", "{label}: {:?}", job.error);
        let (_, _, events) = jobs::events_since(&paths.data_dir, &id, &session, 0).unwrap();
        let result = events
            .iter()
            .find(|e| e["type"] == "tool_result" && e["name"] == "Bash")
            .unwrap();
        let output = result["output"].as_str().unwrap();
        if background {
            let started: Value = serde_json::from_str(output).unwrap();
            let done = tasks::execute_for_session_async(
                "TaskGet",
                json!({
                    "id":started["task_id"], "block":true, "timeout":5000
                }),
                &paths.data_dir,
                &session,
            )
            .await
            .unwrap();
            assert_eq!(done["status"], "failed", "{done}");
            assert!(
                done["result"].as_str().unwrap().contains("Exit code: 9"),
                "{done}"
            );
            assert_eq!(
                std::fs::read_to_string(started["stderr_file"].as_str().unwrap()).unwrap(),
                "bg-error\n"
            );
        } else if label == "foreground" {
            let finished: Value =
                serde_json::from_str(output.strip_prefix("Error: ").unwrap_or(output)).unwrap();
            assert_eq!(finished["exit_code"], 7, "{finished}");
            assert_eq!(finished["stderr"], "fg-error\n");
            assert!(
                finished.get("pipeline_sigpipe").is_none(),
                "expected embedded brush, got subprocess output: {finished}"
            );
        } else {
            assert!(output.contains("still-here"), "{output}");
            let finished: Value = serde_json::from_str(output).unwrap();
            let stderr = finished["stderr"].as_str().unwrap();
            let prefixes: Vec<_> = stderr.lines().map(|line| line.split(':').next()).collect();
            assert_eq!(prefixes, [Some("ls"), Some("cat")], "{stderr}");
        }
        let status = worker::runtime_status(&paths.data_dir, &session).await;
        assert_eq!(status.state, "reachable");
        assert_eq!(status.pid, Some(pid));
    }
    assert_eq!(
        std::fs::read_to_string(workspace.join("calls")).unwrap(),
        "foreground\nbackground\nnext\n"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("after")).unwrap(),
        "next\n"
    );
    worker::shutdown(&paths.data_dir, &session).await.unwrap();
    server.abort();
}
