//! An admitted turn can lose a project root without moving or expanding the others.
use super::*;
use std::{fs, path::PathBuf};

fn last_result(request: &Value) -> String {
    request["messages"]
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
}

#[derive(Clone, Copy, PartialEq)]
enum Case {
    Removed,
    TwoRoots,
    Replaced,
}

async fn check(protocol: &'static str, case: Case) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let data = root.join("data");
    let primary = root.join("primary");
    let docs = root.join("docs");
    let other = root.join("other");
    let outside = root.join("outside");
    for dir in [&primary, &docs, &other, &outside] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(primary.join("local.txt"), "primary marker").unwrap();
    fs::write(other.join("other.txt"), "surviving marker").unwrap();
    fs::write(outside.join("private.txt"), "outside marker").unwrap();
    fs::write(root.join("parent.txt"), "parent marker").unwrap();

    let remove = if case == Case::Replaced {
        "rmdir ../docs && ln -s outside ../docs"
    } else {
        "rmdir ../docs"
    };
    let mut calls = vec![
        ("Bash", json!({"shell":"bash", "command":remove})),
        ("Read", json!({"file_path":"local.txt"})),
    ];
    if case == Case::TwoRoots {
        calls.extend([
            ("Read", json!({"file_path":other.join("other.txt")})),
            ("Read", json!({"file_path":root.join("parent.txt")})),
            ("Read", json!({"file_path":docs.join("absent.txt")})),
            (
                "Bash",
                json!({"shell":"bash", "command":"ln -s outside ../docs"}),
            ),
        ]);
    }
    if case != Case::Removed {
        calls.push(("Read", json!({"file_path":docs.join("private.txt")})));
    }
    let (mock, base, _server) = serve(protocol, calls).await;
    let mode = if case == Case::Removed {
        "bypass"
    } else {
        "dontAsk"
    };
    let cli = || cli_command(&data, &primary, &base, protocol, mode, "fixture");
    let mut command = cli();
    command.arg("-C").arg(&primary).arg("--add-dir").arg(&docs);
    let mut expected = vec![primary.clone(), docs.clone()];
    if case == Case::TwoRoots {
        command.arg("--add-dir").arg(&other);
        expected.push(other);
    }
    // No bind mount for the test-owned empty directory. Read still enforces roots in dontAsk.
    command.args([
        "--sandbox",
        "danger-full-access",
        "--allowed-tools",
        "Bash",
        "Read",
        "--",
        "Remove docs and report",
    ]);
    let output = finish(command).await;
    let result = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|e| e["type"] == "result")
        .unwrap();
    assert_eq!(result["is_error"], false);
    assert_eq!(result["result"], "verified");
    let id = result["session_id"].as_str().unwrap();
    {
        let requests = mock.requests.lock().unwrap();
        assert_eq!(requests.len(), mock.calls.len() + 1);
        let notice = format!(
            "<system-reminder>\nThe additional directory was removed: {}.",
            docs.display()
        );
        for (step, request) in requests.iter().enumerate() {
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
                usize::from(step > 0),
                "{protocol} step {step}"
            );
            assert!(!request.to_string().contains("The workspace was removed"));
            assert!(!request.to_string().contains("outside marker"));
            assert!(!request.to_string().contains("parent marker"));
        }
        assert!(last_result(&requests[2]).contains("primary marker"));
        let denied = |i| {
            let text = last_result(&requests[i]);
            assert!(
                text.contains("outside allowed directories"),
                "step {i}: {text}"
            );
        };
        if case == Case::TwoRoots {
            assert!(last_result(&requests[3]).contains("surviving marker"));
            denied(4);
            denied(5);
        }
        if case == Case::Removed {
            assert!(!docs.exists());
        } else {
            assert!(docs.is_symlink());
            assert_eq!(docs.canonicalize().unwrap(), outside);
            denied(mock.calls.len());
        }
    }

    let db = rusqlite::Connection::open_with_flags(
        data.join("global.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let mut query = db.prepare("SELECT f.path, f.trusted FROM deepseek_code_project_folders f
        JOIN deepseek_code_conversations c ON c.project_id=f.project_id WHERE c.id=?1 ORDER BY f.sort_order").unwrap();
    let saved = query
        .query_map([id], |r| {
            Ok((PathBuf::from(r.get::<_, String>(0)?), r.get::<_, bool>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        saved,
        expected.into_iter().map(|p| (p, true)).collect::<Vec<_>>()
    );

    let mut launches = vec![(vec!["--resume", id], "Project folders have changed")];
    if case == Case::Removed {
        launches = vec![
            (
                vec!["--resume", id],
                "Folder must be an existing absolute directory",
            ),
            (
                vec!["--add-dir", docs.to_str().unwrap()],
                "--add-dir is unavailable",
            ),
        ];
    }
    for (args, error) in launches {
        let out = cli()
            .args(args)
            .args(["--", "Never sent"])
            .output()
            .await
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(error), "{stderr}");
    }
    assert_eq!(mock.requests.lock().unwrap().len(), mock.calls.len() + 1);
}

#[tokio::test]
async fn removed_openai() {
    check("openai", Case::Removed).await;
}

#[tokio::test]
async fn removed_anthropic() {
    check("anthropic", Case::Removed).await;
}

#[tokio::test]
async fn surviving_root_and_late_symlink() {
    for protocol in ["openai", "anthropic"] {
        check(protocol, Case::TwoRoots).await;
    }
}

#[tokio::test]
async fn immediate_symlink_replacement() {
    for protocol in ["openai", "anthropic"] {
        check(protocol, Case::Replaced).await;
    }
}
