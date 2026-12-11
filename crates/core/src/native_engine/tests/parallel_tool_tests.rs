use super::*;

fn provider() -> ResolvedProvider {
    ResolvedProvider {
        provider: serde_json::from_value(json!({"id":"fixture","name":"fixture","base_url":"http://127.0.0.1:1","api_key":"unused","api_format":"openai","models":[],"enabled":true})).unwrap(),
        model: serde_json::from_value(json!({"id":"fixture","name":"fixture","enabled":true,"supports_vision":false,"supports_web_search":false})).unwrap(),
    }
}

fn executor(root: &std::path::Path) -> ToolLoopExecutor {
    let (tx, _rx) = mpsc::channel(64);
    let manager = crate::runtime::default_permissions();
    manager.set_mode(crate::permissions::PermissionMode::BypassPermissions);
    ToolLoopExecutor::new(
        provider(),
        vec![],
        None,
        128,
        tx,
        root.to_string_lossy().into_owned(),
        ReasoningMode::Standard,
    )
    .with_conv_id("parallel-fixture".into())
    .with_permission_manager(manager)
}

fn call(id: &str, name: &str, input: Value, concurrent: bool) -> PendingToolCall {
    PendingToolCall {
        provider_id: id.into(),
        id: id.into(),
        name: name.into(),
        input,
        concurrent,
    }
}

#[tokio::test]
async fn codegraph_body_is_read_evidence_before_edit_and_external_changes_still_fail() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join(".codegraph")).unwrap();
    let file = temp.path().join("sample.rs");
    std::fs::write(&file, "fn old() {}\n").unwrap();
    let mut executor = executor(temp.path());
    let source = "**Source Code**\n**`sample.rs`** — old\n```rust\n1\tfn old() {}\n```";
    executor
        .complete_tool_call(
            "mcp__codegraph__codegraph_explore",
            "explore",
            None,
            (json!({}), source.into(), false),
        )
        .await;
    let result = executor
        .execute_tool_call(
            "Edit",
            &json!({"file_path":"sample.rs","old_string":"old","new_string":"new"}),
            "edit",
        )
        .await;
    assert!(!result.2, "{}", result.1);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "fn new() {}\n");
    std::fs::write(&file, "externally changed\n").unwrap();
    let result = executor
        .execute_tool_call(
            "Write",
            &json!({"file_path":"sample.rs","content":"overwrite"}),
            "write",
        )
        .await;
    assert!(result.2);
    assert!(result.1.contains("modified since read"));
}

#[tokio::test]
async fn codegraph_read_hints_follow_visible_mcp_ranges_and_edits() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let file = temp.path().join("sample.rs");
    std::fs::write(&file, "one\ntwo\nthree\nfour\nfive\nsix\n")?;
    let mut executor = executor(temp.path());
    let name = "mcp__codegraph__codegraph_explore";
    let view = "**Source Code**\n**`sample.rs`** — old\n```rust\n1\tone\n2\ttwo\n... (gap) ...\n5\tfive\n6\tsix\n```";
    let content = McpOutput::from_transport(&json!({"content":[{"type":"text","text":view}]}))?;
    executor.finish_mcp_output("explore", name, &json!({}), view, false, Some(content))?;
    let hint = "CodeGraph already returned lines 1-2, 5-6 of this file in this session; next time Read only the lines outside those ranges (offset/limit).";
    for (bounds, expect_hint) in [
        (json!({}), true),
        (json!({"offset":0,"limit":3}), true),
        (json!({"offset":2,"limit":2}), false), // exactly half
        (json!({"offset":3,"limit":2}), false), // just the gap
        (json!({"offset":5}), true),            // clip default limit at EOF
        (json!({"offset":7}), false),
    ] {
        let mut input = bounds;
        input["file_path"] = json!(file);
        let original = crate::tools::read::execute(input.clone(), temp.path().to_str().unwrap())?;
        let (_, output, failed) = executor.execute_tool_call("Read", &input, "read").await;
        assert!(!failed, "{output}");
        let read: Value = serde_json::from_str(&output)?;
        let body = original["content"].as_str().unwrap();
        assert_eq!(
            read["content"],
            if expect_hint {
                format!("{body}\n{hint}")
            } else {
                body.into()
            }
        );
    }
    let batch = json!({"files":[{"file_path":"missing.rs"},{"file_path":"sample.rs"}]});
    let (_, output, _) = executor.execute_tool_call("Read", &batch, "batch").await;
    assert!(serde_json::from_str::<Value>(&output)?["content"]
        .as_str()
        .unwrap()
        .ends_with(&format!("sample.rs: {hint}")));
    let (_, output, failed) = executor
        .execute_tool_call(
            "Edit",
            &json!({"file_path":"sample.rs","old_string":"one","new_string":"new"}),
            "edit",
        )
        .await;
    assert!(!failed, "{output}");
    let (_, output, failed) = executor
        .execute_tool_call("Read", &json!({"file_path":"sample.rs"}), "after-edit")
        .await;
    assert!(!failed && !output.contains("CodeGraph"), "{output}");
    Ok(())
}

#[test]
fn codegraph_bash_tracks_the_preview_not_the_saved_output() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let project = temp.path().join("other project");
    std::fs::create_dir(&project)?;
    let file = project.join("test.txt");
    std::fs::write(&file, "visible\nhidden\n")?;
    let paths = crate::runtime::RuntimePaths::new(temp.path().join("data"))?;
    let mut executor =
        executor(temp.path()).with_search_config_path(paths.layout().config_file("config.json"));
    let stdout = format!(
        "**Source Code**\n**`test.txt`**\n```text\n1\tvisible\n{}\n2\thidden\n{}\n```",
        " ".repeat(40000),
        " ".repeat(40000)
    );
    let raw = json!({"stdout":stdout,"stderr":"","exit_code":0,"cwd":temp.path()}).to_string();
    let read = json!({"file_path":file});
    for (command, failed, hint) in [
        ("echo 'codegraph explore'", false, false),
        ("codegraph explore -p 'other project' x", true, false),
        ("codegraph explore -p 'other project' x", false, true),
    ] {
        let input = json!({"command":command});
        let tc = call("bash", "Bash", input.clone(), false);
        let preview = executor.completed_model_text(&tc, &input, &raw, failed)?;
        assert!(!preview.contains("2\thidden"));
        let result = crate::tools::read::execute(read.clone(), temp.path().to_str().unwrap())?;
        let (out, _) = executor.finish_builtin("Read", &read, "read", Ok(result));
        assert_eq!(
            out.contains("CodeGraph already returned lines 1-1 of this file"),
            hint,
            "{out}"
        );
    }
    Ok(())
}

#[test]
fn batches_group_only_consecutive_concurrency_safe_calls() {
    let calls: Vec<_> = [true, true, false, true, false, true, true]
        .into_iter()
        .enumerate()
        .map(|(index, concurrent)| call(&index.to_string(), "Read", json!({}), concurrent))
        .collect();
    let sizes: Vec<_> = tool_batches(&calls)
        .iter()
        .map(|batch| batch.len())
        .collect();
    assert_eq!(sizes, [2, 1, 1, 1, 2]);
    assert!(tool_batches(&[]).is_empty());
}

#[test]
fn only_reading_calls_are_concurrency_safe() {
    let temp = tempfile::tempdir().unwrap();
    let executor = executor(temp.path());
    for (name, input, safe) in [
        ("Read", json!({"file_path":"a"}), true),
        ("Grep", json!({"pattern":"a"}), true),
        ("WebFetch", json!({"url":"https://example.com"}), true),
        ("Bash", json!({"command":"git status && ls -la"}), true),
        ("Bash", json!({"command":"rm -rf build"}), false),
        ("Bash", json!({"command":"cat a > b"}), false),
        (
            "Bash",
            json!({"command":"ls","run_in_background":true}),
            false,
        ),
        ("Write", json!({"file_path":"a","content":""}), false),
        ("Edit", json!({"file_path":"a"}), false),
        ("Agent", json!({"prompt":"x"}), false),
        ("AskUserQuestion", json!({}), false),
        ("mcp__server__read", json!({}), false),
    ] {
        assert_eq!(
            executor.is_concurrency_safe(name, &input),
            safe,
            "{name} {input}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn parallel_tool_durations_measure_each_body() {
    use super::occurrence_identity_tests::*;
    use std::process::Command;

    for anthropic in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        assert!(Command::new("mkfifo")
            .arg(temp.path().join("slow"))
            .status()
            .unwrap()
            .success());
        // The writer's open waits for cat, so the sleep is inside the slow call.
        let mut writer = tokio::process::Command::new("sh")
            .current_dir(temp.path())
            .args(["-c", "{ sleep 1; echo slow; } > slow"])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let calls = [
            (
                "slow",
                "Bash",
                json!({"command":"cat slow", "shell":"bash", "timeout":5000}),
            ),
            ("fast", "Read", json!({"file_path":"first.txt"})),
        ];
        let responses = if anthropic {
            vec![anthropic_two_tool_uses(&calls), anthropic_text("DONE")]
        } else {
            vec![openai_two_tool_calls(&calls), openai_text("DONE")]
        };
        let (done, requests) = run_fixture_in(temp.path(), anthropic, responses).await;
        assert_eq!(result_ids(&requests[1], anthropic), ["slow", "fast"]);
        assert_eq!(done.len(), 2);
        assert_eq!((&*done[0].name, &*done[1].name), ("Bash", "Read"));
        let (slow, fast) = (done[0].duration_ms.unwrap(), done[1].duration_ms.unwrap());
        assert!(
            slow > 900 && fast < 300,
            "anthropic={anthropic}: slow={slow} ms, fast={fast} ms"
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), writer.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn serial_tool_durations_exclude_earlier_calls_on_both_protocols() {
    use super::occurrence_identity_tests::*;

    for anthropic in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        // Write forces a batch boundary on each side. ToolLoad runs inline
        // during dispatch, whereas Bash and Write are prepared builtins.
        let calls = [
            ("slow", "Bash", json!({"command":"sleep 1", "shell":"bash"})),
            (
                "write",
                "Write",
                json!({"file_path":"marker", "content":"written"}),
            ),
            ("load", "ToolLoad", json!({"names":["Read"]})),
        ];
        let responses = if anthropic {
            vec![anthropic_two_tool_uses(&calls), anthropic_text("DONE")]
        } else {
            vec![openai_two_tool_calls(&calls), openai_text("DONE")]
        };
        let (done, requests) = run_fixture_in(temp.path(), anthropic, responses).await;
        assert_eq!(
            result_ids(&requests[1], anthropic),
            ["slow", "write", "load"]
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("marker")).unwrap(),
            "written"
        );
        let durations: Vec<_> = done.iter().map(|call| call.duration_ms.unwrap()).collect();
        assert!(
            matches!(durations.as_slice(), [slow, write, load] if *slow > 900 && *write < 300 && *load < 300),
            "anthropic={anthropic}: {durations:?} ms"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_batch_runs_together_with_hooks_and_ordered_results() {
    crate::config::OrchestrationConfig::init_global().unwrap();
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join(".claude")).unwrap();
    let hook = json!({"type":"command","shell":"sh","command":"cat >> hooks.jsonl; echo >> hooks.jsonl","timeout":10});
    std::fs::write(
        temp.path().join(".claude/settings.json"),
        json!({"hooks":{"PreToolUse":[{"matcher":"^Bash$","hooks":[hook]}],"PostToolUse":[{"matcher":"^Bash$","hooks":[hook]}]}}).to_string(),
    )
    .unwrap();
    let hooks =
        crate::services::tool_hooks::HookRunner::load(&temp.path().join("data"), temp.path())
            .unwrap();
    let mut executor = executor(temp.path()).with_hooks(hooks);
    // Each command waits for the other's marker, so they only both finish when they overlap.
    let rendezvous = |own: &str, other: &str| json!({"command": format!("touch {own}.ready; for i in $(seq 200); do [ -f {other}.ready ] && echo {own}-done && exit 0; sleep 0.05; done; exit 1")});
    let calls = [
        call("first", "Bash", rendezvous("a", "b"), true),
        call("second", "Bash", rendezvous("b", "a"), true),
    ];
    let results = executor.execute_tool_batch(&calls).await;
    assert_eq!(results.len(), 2);
    assert!(
        !results[0].2 && results[0].1.contains("a-done"),
        "{}",
        results[0].1
    );
    assert!(
        !results[1].2 && results[1].1.contains("b-done"),
        "{}",
        results[1].1
    );
    let events: Vec<Value> = std::fs::read_to_string(temp.path().join("hooks.jsonl"))
        .unwrap()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let seen: Vec<_> = events
        .iter()
        .map(|event| {
            format!(
                "{}:{}",
                event["hook_event_name"].as_str().unwrap(),
                event["tool_use_id"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            "PreToolUse:first",
            "PreToolUse:second",
            "PostToolUse:first",
            "PostToolUse:second"
        ]
    );
}

#[tokio::test]
async fn image_reads_preserve_content_with_legacy_text_only_metadata() {
    crate::config::OrchestrationConfig::init_global().unwrap();
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("a.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    let mut executor = executor(temp.path());
    let (_, output, failed) = executor
        .execute_tool_call("Read", &json!({"file_path":"a.png"}), "read-image")
        .await;
    assert!(!failed, "{output}");
    let results = executor
        .execute_tool_batch(&[
            call("image-a", "Read", json!({"file_path":"a.png"}), true),
            call("image-b", "Read", json!({"file_path":"a.png"}), true),
        ])
        .await;
    assert!(results.iter().all(|result| !result.2));
    let mut value =
        json!({"content":"image", "image":{"media_type":"image/png", "data":"iVBORw0KGgo="}});
    let (_, content) = take_read_image("Read", &mut value).unwrap().unwrap();
    assert!(content.has_images());
}

#[test]
fn computer_use_screenshot_attaches_image_without_requiring_read() {
    let temp = tempfile::tempdir().unwrap();
    let screenshot = temp.path().join("shot.jpg");
    let jpeg_bytes = b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xd9";
    std::fs::write(&screenshot, jpeg_bytes).unwrap();

    let mut value = json!({
        "success": true,
        "action": "Screenshot",
        "screenshot_path": screenshot.to_string_lossy(),
        "mime_type": "image/jpeg",
        "error": null,
        "duration_ms": 0
    });
    // The model sees the plain-text summary; the image rides alongside it.
    let expected_text = "Screenshot completed\n[screenshot attached]";
    let (text, content) = take_read_image("computer_use", &mut value).unwrap().unwrap();
    assert_eq!(text, expected_text);
    assert_eq!(content.openai_text(), expected_text);
    assert!(content.has_images());

    let parts = content.openai_images("call-shot");
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["text"], "Image content from tool result call-shot:");
    let url = parts[1]["image_url"]["url"].as_str().unwrap();
    assert!(url.starts_with("data:image/jpeg;base64,"));

    let mut executor = executor(temp.path());
    let (output, failed) = executor.finish_builtin(
        "computer_use",
        &json!({"action_type": "Screenshot"}),
        "call-shot",
        Ok(value),
    );
    assert!(!failed);
    assert_eq!(output, expected_text);
    let stored = executor.mcp_outputs.remove("call-shot").unwrap();
    assert!(stored.has_images());
    assert_eq!(stored.openai_images("call-shot").len(), 2);

    let mut no_screenshot = json!({
        "success": true,
        "action": "TypeText",
        "screenshot_path": null,
        "mime_type": null,
        "error": null,
        "duration_ms": 1
    });
    assert!(take_read_image("computer_use", &mut no_screenshot).is_none());

    let mut failed_shot = json!({
        "success": false,
        "action": "Screenshot",
        "screenshot_path": screenshot.to_string_lossy(),
        "mime_type": "image/jpeg",
        "error": "failed",
        "duration_ms": 1
    });
    assert!(take_read_image("computer_use", &mut failed_shot).is_none());
}

#[tokio::test]
async fn files_read_in_a_batch_can_be_edited_afterwards() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("a.txt"), "alpha").unwrap();
    std::fs::write(temp.path().join("b.txt"), "beta").unwrap();
    let mut executor =
        executor(temp.path()).with_search_config_path(temp.path().join("settings.json"));
    let reads = [
        call("read-a", "Read", json!({"file_path":"a.txt"}), true),
        call("read-b", "Read", json!({"file_path":"b.txt"}), true),
    ];
    let results = executor.execute_tool_batch(&reads).await;
    assert!(results[0].1.contains("alpha") && results[1].1.contains("beta"));
    assert!(results.iter().all(|result| !result.2));
    let (_, output, failed) = executor
        .execute_tool_call(
            "Edit",
            &json!({"file_path":"b.txt","old_string":"beta","new_string":"gamma"}),
            "edit-b",
        )
        .await;
    assert!(!failed, "{output}");
    assert_eq!(
        std::fs::read_to_string(temp.path().join("b.txt")).unwrap(),
        "gamma"
    );
}
