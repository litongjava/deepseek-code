use super::*;

fn recorded_request(fake: &Fake, n: usize) -> Value {
    assert_eq!(fake.argv_at(n), ["api", "graphql", "--input", "-"]);
    serde_json::from_str(&fake.stdin_at(n)).unwrap()
}

#[tokio::test]
async fn thread_pages_filter_clip_and_preserve_the_cursor() {
    let fake = Fake::new();
    let cursor = "opaque/\"$next=";
    let mut open = json!({"id":"T1","path":"lib.rs","line":7,"originalLine":6,"diffSide":"RIGHT",
        "isResolved":false,"isOutdated":false,"comments":{"nodes":[],"totalCount":0}});
    let mut outdated = open.clone();
    outdated["id"] = json!("T2");
    outdated["isOutdated"] = json!(true);
    outdated["line"] = Value::Null;
    let mut resolved = open.clone();
    resolved["id"] = json!("T3");
    resolved["isResolved"] = json!(true);
    let comment = json!({"author":{"login":"octo"},"createdAt":"2026-12-10T01:02:03Z","body":"日".repeat(3000)});
    let mut comments = vec![json!({"author":null,"body":"ok","createdAt":"now"}); 30];
    comments[0] = comment;
    open["comments"] = json!({"nodes":comments,"totalCount":31});
    let page = |nodes: Value, more: bool| {
        json!({"data":{"repository":{"pullRequest":{"reviewThreads":{
        "totalCount":4,"pageInfo":{"hasNextPage":more,"endCursor":if more {cursor} else {"last"}},"nodes":nodes
    }}}}}).to_string()
    };
    fake.sequence(&[
        Step {stdout: page(json!([open,outdated,resolved]), true),stderr:String::new(),exit:0},
        Step {stdout: page(json!([{"id":"T4","path":"main.rs","line":2,"isResolved":true,"isOutdated":false,"comments":{"nodes":[],"totalCount":0}}]), false),stderr:String::new(),exit:0},
    ]);
    let mut input =
        json!({"operation":"pr_review_threads","repo":"owner123/repo123","number":19,"per_page":3});
    let result = fake.run(input.clone()).await;
    assert_eq!(result["total_count"], 4, "{result}");
    assert_eq!(result["unresolved_count"], 2);
    assert_eq!(result["next_cursor"], cursor);
    let threads = result["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 2);
    assert_eq!(threads[0]["thread_id"], "T1");
    assert_eq!(threads[0]["line"], 7);
    assert_eq!(threads[0]["comments_truncated"], true);
    let clipped = &threads[0]["comments"][0];
    assert_eq!(clipped["author"], "octo");
    assert_eq!(clipped["created_at"], "2026-12-10T01:02:03Z");
    assert_eq!(clipped["body_truncated"], true);
    assert!(clipped["body"]
        .as_str()
        .unwrap()
        .ends_with("[body truncated: 8190 of 9000 bytes shown]"));
    assert_eq!(
        threads[1],
        json!({"thread_id":"T2","resolved":false,"outdated":true,"path":"lib.rs","line":6,"comments":[],"comments_truncated":false})
    );
    let req = recorded_request(&fake, 1);
    assert_eq!(
        req["variables"],
        json!({"owner":"owner123","name":"repo123","number":19,"first":3,"cursor":null})
    );
    let query = req["query"].as_str().unwrap();
    for field in [
        "owner:$owner",
        "name:$name",
        "number:$number",
        "first:$first",
        "after:$cursor",
        "comments(first:30)",
    ] {
        assert!(query.contains(field), "{query}");
    }
    input["include_resolved"] = json!(true);
    input["cursor"] = result["next_cursor"].clone();
    let last = fake.run(input).await;
    assert_eq!(last["threads"][0]["resolved"], true);
    assert_eq!(last["unresolved_count"], 0);
    assert_eq!(last["next_cursor"], Value::Null);
    let req2 = recorded_request(&fake, 2);
    assert_eq!(req2["variables"]["cursor"], cursor);
    assert_eq!(req2["query"], query);
    assert!(!query.contains("owner123"));
    assert_eq!(fake.invocations(), 2);
}

#[tokio::test]
async fn thread_listing_uses_the_cwd_repository() {
    let fake = Fake::new();
    fake.sequence(&[
        Step {stdout:r#"{"nameWithOwner":"octo/demo"}"#.into(),stderr:String::new(),exit:0},
        Step {stdout:r#"{"data":{"repository":{"pullRequest":null}},"errors":[{"message":"PR not found"}]}"#.into(),stderr:String::new(),exit:0},
    ]);
    let result = fake
        .run(json!({"operation":"pr_review_threads","number":2,"per_page":999}))
        .await;
    assert_eq!(fake.argv(), ["repo", "view", "--json", "nameWithOwner"]);
    let vars = &recorded_request(&fake, 2)["variables"];
    assert_eq!(
        vars,
        &json!({"owner":"octo","name":"demo","number":2,"first":100,"cursor":null})
    );
    assert_eq!(result["is_error"], true);
    assert!(result["error"].as_str().unwrap().contains("PR not found"));
}

#[tokio::test]
async fn thread_reply_sends_literal_variables_and_returns_the_comment_url() {
    let fake = Fake::new();
    let id = "T_\"$id";
    let body = "  Don't expand \"$HOME\".\n\n--flag ✓\r\n";
    let url = "https://github.com/octo/demo/pull/7#discussion_r8";
    fake.emit(
        &json!({"data":{"addPullRequestReviewThreadReply":{"comment":{"url":url}}}}).to_string(),
        "",
        0,
    );
    let result = fake
        .run(json!({"operation":"pr_reply","thread_id":id,"body":body}))
        .await;
    assert_eq!(
        result,
        json!({"operation":"pr_reply","is_error":false,"outcome":"succeeded","url":url})
    );
    let req = recorded_request(&fake, 1);
    assert_eq!(req["variables"], json!({"id":id,"body":body}));
    let query = req["query"].as_str().unwrap();
    assert!(query.contains(
        "addPullRequestReviewThreadReply(input:{pullRequestReviewThreadId:$id, body:$body})"
    ));
    assert!(!query.contains(id) && !query.contains("$HOME"));
    assert_eq!(fake.invocations(), 1);
}

#[tokio::test]
async fn thread_reply_transport_failure_is_unknown_and_never_retried() {
    let fake = Fake::new();
    fake.emit("", "Post graphql: connection reset by peer", 1);
    let result = fake
        .run(json!({"operation":"pr_reply","thread_id":"T","body":"ok"}))
        .await;
    assert_eq!(result["is_error"], true);
    assert_eq!(result["outcome"], "unknown");
    assert_eq!(fake.invocations(), 1);
}

#[tokio::test]
async fn thread_resolve_and_unresolve_confirm_the_returned_state() {
    for (resolve, mutation) in [
        (true, "resolveReviewThread"),
        (false, "unresolveReviewThread"),
    ] {
        let fake = Fake::new();
        let mut input = json!({"operation":"pr_resolve_thread","thread_id":"T1"});
        if !resolve {
            input["resolve"] = json!(false);
        }
        fake.emit(
            &json!({"data":{mutation:{"thread":{"id":"T1","isResolved":resolve}}}}).to_string(),
            "",
            0,
        );
        let result = fake.run(input).await;
        assert_eq!(
            result,
            json!({"operation":"pr_resolve_thread","is_error":false,"outcome":"succeeded","thread_id":"T1","resolved":resolve})
        );
        let req = recorded_request(&fake, 1);
        assert_eq!(req["variables"], json!({"id":"T1"}));
        assert!(req["query"]
            .as_str()
            .unwrap()
            .contains(&format!(" {mutation}(input:{{threadId:$id}})")));
        assert_eq!(fake.invocations(), 1);
    }
}

#[tokio::test]
async fn thread_writes_validate_id_and_body_before_gh_runs() {
    let fake = Fake::new();
    fake.emit("", "", 0);
    for (input, message) in [
        (
            json!({"operation":"pr_reply","body":"x"}),
            "thread_id is required",
        ),
        (
            json!({"operation":"pr_resolve_thread"}),
            "thread_id is required",
        ),
        (
            json!({"operation":"pr_reply","thread_id":"T","body":" \n"}),
            "body must not be empty",
        ),
        (
            json!({"operation":"pr_reply","thread_id":"T","body":"x".repeat(MAX_WRITE_BODY+1)}),
            "at most",
        ),
        (
            json!({"operation":"pr_resolve_thread","thread_id":"T","resolve":"false"}),
            "resolve must be a boolean",
        ),
    ] {
        let error = execute_with(Some(&fake.program), input, fake.cwd().to_str().unwrap())
            .await
            .unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
    }
    assert_eq!(fake.invocations(), 0);
}
