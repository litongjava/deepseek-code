//! Real dcl process and captured provider requests, using the scripted tool fixture.
use super::*;

#[cfg(unix)]
async fn check_recovery(protocol: &'static str, saved_cwd: bool) {
    // Remove only empty test-owned directories. With no cd, even the shell's
    // own cwd is gone, and the nearest surviving ancestor is two levels up.
    let command = if saved_cwd {
        r#"here=$PWD; cd ../../checkout && rmdir "$here" "${here%/*}""#
    } else {
        r#"here=$PWD; rmdir "$here" "${here%/*}""#
    };
    let (mock, base, _server) = serve(
        protocol,
        vec![
            ("Bash", json!({"shell":"bash", "command":command})),
            ("Read", json!({"file_path":"marker.txt"})),
            ("Bash", json!({"command":"pwd"})),
        ],
    )
    .await;
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().canonicalize().unwrap();
    let data = parent.join("data");
    let workspace = parent.join("trees/worktree");
    let checkout = parent.join("checkout");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir(&checkout).unwrap();
    let expected = if saved_cwd { &checkout } else { &parent };
    std::fs::write(expected.join("marker.txt"), "fallback marker").unwrap();
    // The workspace-write sandbox bind-mounts the workspace. A mount point
    // cannot be unlinked from inside that sandbox, even when it is empty.
    let cli = || cli_command(&data, &parent, &base, protocol, "bypass", "fixture");
    let mut command = cli();
    command.arg("-C").arg(&workspace).args([
        "--sandbox",
        "danger-full-access",
        "--",
        "Remove the workspace and report",
    ]);
    let output = finish(command).await;
    assert!(!workspace.parent().unwrap().exists());
    let result = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|e| e["type"] == "result")
        .unwrap();
    assert_eq!(result["is_error"], false);
    assert_eq!(result["result"], "verified");
    {
        let requests = mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        let notice = format!(
            "<system-reminder>\nThe workspace was removed: {}. Tools now use {}",
            workspace.display(),
            expected.display()
        );
        for request in &requests[1..] {
            let texts = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["role"] == "user")
                .flat_map(|m| {
                    m["content"].as_str().into_iter().chain(
                        m["content"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|b| b["text"].as_str()),
                    )
                });
            assert_eq!(
                texts.filter(|s| s.starts_with(&notice)).count(),
                1,
                "{protocol}"
            );
        }
        let tool_result = |i: usize| {
            requests[i]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find_map(|m| {
                    if m["role"] == "tool" {
                        return Some(m["content"].to_string());
                    }
                    m["content"]
                        .as_array()?
                        .iter()
                        .find(|b| b["type"] == "tool_result")
                        .map(|b| b["content"].to_string())
                })
                .unwrap()
        };
        assert!(tool_result(2).contains("fallback marker"));
        assert!(tool_result(3).contains(expected.to_str().unwrap()));
    }

    // The fallback must not change the session's saved workspace binding.
    let id = result["session_id"].as_str().unwrap();
    let resumed = cli()
        .args(["--resume", id, "--", "Never sent"])
        .output()
        .await
        .unwrap();
    assert_eq!(resumed.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&resumed.stderr)
            .contains("Folder must be an existing absolute directory"),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert_eq!(mock.requests.lock().unwrap().len(), 4);
}

#[cfg(unix)]
#[tokio::test]
async fn uses_saved_shell_cwd() {
    check_recovery("openai", true).await;
}

#[cfg(unix)]
#[tokio::test]
async fn uses_nearest_existing_ancestor() {
    check_recovery("anthropic", false).await;
}

#[tokio::test]
async fn missing_at_launch_still_fails() {
    let temp = tempfile::tempdir().unwrap();
    let (mock, base, _server) = serve("openai", vec![]).await;
    let output = cli_command(
        &temp.path().join("data"),
        temp.path(),
        &base,
        "openai",
        "bypass",
        "fixture",
    )
    .args(["-C", "missing", "--", "Never sent"])
    .output()
    .await
    .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Cannot open project directory"));
    assert!(mock.requests.lock().unwrap().is_empty());
}
