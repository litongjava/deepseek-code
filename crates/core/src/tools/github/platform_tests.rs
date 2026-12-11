//! Platform-neutral checks: no child process, no POSIX shell. These run on
//! every test target, so the operation contract and its validation stay covered
//! where a `.sh` fixture cannot run. Windows executable and CLI integration
//! remain unverified until a Windows agent runs them.

use super::*;
use serde_json::json;

#[test]
fn only_read_operations_are_classified_as_reads() {
    for operation in ["pr_status", "pr_prepare", "pr_review_threads"] {
        assert!(super::is_read_operation(Some(operation)), "{operation}");
    }
    for operation in [
        "issue_create",
        "issue_comment",
        "pr_create",
        "pr_comment",
        "pr_merge",
        "pr_reply",
        "pr_resolve_thread",
        "repo_delete",
    ] {
        assert!(!super::is_read_operation(Some(operation)), "{operation}");
    }
    assert!(!super::is_read_operation(None));
    for operation in OPERATIONS {
        assert!(super::is_known_operation(operation), "{operation}");
    }
    assert!(!super::is_known_operation("repo_delete"));
}

#[test]
fn the_schema_exposes_exactly_the_supported_operations() {
    let definition = super::definition();
    assert_eq!(definition.name, "GitHub");
    let schema = &definition.input_schema;
    let operations: Vec<&str> = schema["properties"]["operation"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert_eq!(operations, OPERATIONS);
    for forbidden in [
        "token", "url", "host", "confirm", "command", "args", "shell", "state", "page",
    ] {
        assert!(
            schema["properties"].get(forbidden).is_none(),
            "{forbidden} must not be an input: {schema}"
        );
    }
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["required"], json!(["operation"]));
    assert_eq!(
        schema["properties"]["merge_method"]["enum"],
        json!(["merge", "squash", "rebase"])
    );
    assert_eq!(schema["properties"]["per_page"]["maximum"], MAX_PER_PAGE);
}

#[test]
fn pr_detail_normalizes_comments_and_merged_state() {
    let gh =
        json!({"comments":[{"id":"IC_1"}], "state":"MERGED", "mergedAt":"2026-01-01T00:00:00Z"});
    let rest = json!({"comments":1, "state":"closed", "merged_at":"2026-01-01T00:00:00Z"});
    for value in [&gh, &rest] {
        let pr = project_pull_request(value);
        assert_eq!(pr["state"], "merged");
        assert_eq!(pr["comments"], 1);
    }
}

#[test]
fn a_repository_must_be_a_plain_owner_and_name() {
    assert_eq!(
        super::repository(&json!({"repo":"octo/demo"})).unwrap(),
        Some("octo/demo".into())
    );
    assert_eq!(super::repository(&json!({})).unwrap(), None);
    for repo in [
        "../../etc",
        "octo",
        "octo/de mo",
        "octo/demo/extra",
        "-R/--repo",
        "octo/-x",
        "./demo",
        "octo/demo?x=1",
    ] {
        assert!(
            super::repository(&json!({"repo":repo})).is_err(),
            "{repo} was accepted"
        );
    }
}

#[test]
fn merge_rejects_unknown_methods_and_never_builds_a_forcing_flag() {
    assert_eq!(super::merge_method(&json!({})).unwrap(), "merge");
    assert_eq!(
        super::merge_method(&json!({"merge_method":"squash"})).unwrap(),
        "squash"
    );
    assert!(super::merge_method(&json!({"merge_method":"force"})).is_err());
    let (args, body) = super::write_arguments(
        "pr_merge",
        Some("octo/demo"),
        &json!({"number":4,"merge_method":"rebase","match_head_commit":"abc1234"}),
    )
    .unwrap();
    assert!(body.is_none(), "a merge carries no body");
    assert!(args.contains(&"--rebase".to_owned()), "{args:?}");
    for forbidden in ["--admin", "--auto", "--delete-branch", "--disable-auto"] {
        assert!(!args.contains(&forbidden.to_owned()), "{args:?}");
    }
    assert!(super::write_arguments(
        "pr_merge",
        None,
        &json!({"number":4,"match_head_commit":"not hex"})
    )
    .is_err());
}

#[test]
fn a_create_body_is_never_an_argument() {
    let (args, body) = super::write_arguments(
        "issue_create",
        Some("octo/demo"),
        &json!({"title":"t","body":"line 1
--looks-like-a-flag"}),
    )
    .unwrap();
    assert_eq!(
        body.as_deref(),
        Some(
            "line 1
--looks-like-a-flag"
        )
    );
    assert!(args.iter().any(|arg| arg == "--body-file"), "{args:?}");
    assert!(args.iter().all(|arg| !arg.contains("line 1")), "{args:?}");
    // A comment must have text; a merge must not.
    assert!(super::write_arguments("issue_comment", None, &json!({"number":1})).is_err());
}

#[test]
fn stderr_tokens_are_redacted() {
    let text = "403 from ghp_S3CR3T and github_pat_S3CR3T tail";
    let redacted = super::redact(text);
    assert!(!redacted.contains("S3CR3T"), "{redacted}");
    assert_eq!(
        redacted.matches("[redacted token]").count(),
        2,
        "{redacted}"
    );
    assert!(redacted.ends_with("tail"), "{redacted}");
}

#[test]
fn branch_names_cannot_change_the_api_path() {
    assert_eq!(super::percent_encode("feat/a&b=c"), "feat%2Fa%26b%3Dc");
}

#[tokio::test]
async fn removed_reads_name_the_bash_command_even_without_gh() {
    for (op, command) in [
        ("repo_view", "gh repo view"),
        ("issue_list", "gh issue list"),
        ("issue_view", "gh issue view <n>"),
        ("pr_list", "gh pr list"),
        ("pr_view", "gh pr view <n>"),
    ] {
        assert!(!is_known_operation(op));
        assert!(!is_read_operation(Some(op)));
        let error = execute_with(None, json!({"operation":op}), ".")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(&format!("{op} was removed: run \"{command} --json ")),
            "{error}"
        );
        assert!(error.ends_with("\" in Bash"), "{error}");
    }
}
