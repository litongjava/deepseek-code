use super::{workflow::*, *};

#[tokio::test]
async fn create_qualifies_fork_and_pushes_before_submission_over_ssh_or_https() {
    for https in [false, true] {
        let f = fixture();
        // Leave only the mapping for the expected protocol active.
        let key = format!("url.{}.insteadOf", f.path("bare.git").display());
        let url = if https {
            set(&f, "https", json!(true));
            "https://git.example/dev/fork.git"
        } else {
            "git@git.example:dev/fork.git"
        };
        git(&f, &["config", "--local", "--replace-all", &key, url]);
        let mut input = create_input();
        input["push"] = json!(true);
        let r = f.run(input.clone()).await;
        assert_eq!(r["outcome"], "succeeded", "{r}");
        assert_eq!(r["pushed"], true);
        let argv = text(&f, "create-argv");
        assert!(
            argv.contains("--repo\ngit.example/org/upstream\n")
                && argv.contains("--head\ndev:feat/test\n")
        );
        assert!(argv.contains("--base\nmain\n") && argv.contains("--draft\n"));
        assert_eq!(text(&f, "submitted"), input["body"].as_str().unwrap());
        assert_eq!(
            text(&f, "at-create").trim(),
            git(&f, &["rev-parse", "HEAD"])
        );
    }
}

#[tokio::test]
async fn create_refuses_non_fast_forward_and_never_forces_or_creates() {
    let f = fixture();
    git(&f, &["checkout", "-b", "side"]);
    git(&f, &["commit", "--allow-empty", "-m", "already pushed"]);
    git(&f, &["push", "./bare.git", "side:refs/heads/feat/test"]);
    git(&f, &["checkout", "feat/test"]);
    let mut input = create_input();
    input["push"] = json!(true);
    let r = f.run(input).await;
    assert_eq!(r["outcome"], "not_applied");
    assert_eq!(r["error_kind"], "push_failed");
    assert!(r["stderr"].as_str().unwrap().contains("[rejected]"), "{r}");
    assert_eq!(
        git(&f, &["--git-dir=bare.git", "rev-parse", "feat/test"]),
        git(&f, &["rev-parse", "side"])
    );
    assert!(!text(&f, "calls").contains("pr create"));
}

#[tokio::test]
async fn create_without_push_refuses_missing_or_mismatched_sha() {
    let f = fixture();
    for missing in [true, false] {
        if !missing {
            set(&f, "remote", json!({"commit":{"sha":"a".repeat(40)}}));
        }
        let r = f.run(create_input()).await;
        assert_eq!(r["outcome"], "not_applied");
        assert_eq!(r["pushed"], false);
        assert!(r["error"]
            .as_str()
            .unwrap()
            .contains("push:true or push first"));
    }
    assert!(!text(&f, "calls").contains("pr create"));
}

#[tokio::test]
async fn create_reuses_only_same_owner_and_base_before_any_write() {
    let f = fixture();
    let pr = |owner: &str, base: &str, n: u32| json!({"number":n,"url":format!("{URL}/{n}"),"headRepositoryOwner":{"login":owner},"baseRefName":base});
    set(
        &f,
        "prs",
        json!([
            pr("someone", "main", 1),
            pr("dev", "stable", 2),
            pr("DEV", "main", 3)
        ]),
    );
    let mut input = create_input();
    input["push"] = json!(true);
    let r = f.run(input).await;
    assert_eq!(
        r,
        json!({"outcome":"existing","number":3,"url":format!("{URL}/3"),"pushed":false})
    );
    assert!(!text(&f, "calls").contains("pr create"));
    assert_eq!(
        git(&f, &["--git-dir=bare.git", "for-each-ref", "refs/heads"]),
        ""
    );
}

#[tokio::test]
async fn create_transport_failure_after_push_is_unknown_without_retry() {
    let f = fixture();
    set(&f, "disconnected", json!(true));
    let mut input = create_input();
    input["push"] = json!(true);
    let r = f.run(input).await;
    assert_eq!(r["outcome"], "unknown");
    assert_eq!(r["pushed"], true);
    assert_eq!(text(&f, "calls").matches("pr create").count(), 1);
}

#[tokio::test]
async fn create_does_not_treat_failed_dedupe_as_an_empty_list() {
    let f = fixture();
    set(&f, "prs", json!({"error":"unavailable"}));
    let mut input = create_input();
    input["push"] = json!(true);
    let r = f.run(input).await;
    assert_eq!(r["outcome"], "not_applied");
    assert_eq!(r["pushed"], false);
    assert!(!text(&f, "calls").contains("pr create"));
    assert_eq!(
        git(&f, &["--git-dir=bare.git", "for-each-ref", "refs/heads"]),
        ""
    );
}

#[tokio::test]
async fn push_approval_names_and_guards_the_head_repository_not_the_parent() {
    let f = fixture();
    let cmd = pr_context::Commands::new(
        &f.program,
        f.cwd().to_str().unwrap(),
        Duration::from_secs(10),
    );
    let mut input = create_input();
    input["push"] = json!(true);
    let actual = super::super::create::approval_input(&cmd, &input)
        .await
        .unwrap();
    assert_eq!(
        actual["approval_summary"],
        "push feat/test to dev/fork on git.example"
    );
    let mut repo: Value = serde_json::from_str(&text(&f, "repo")).unwrap();
    repo["nameWithOwner"] = json!("dev/another");
    set(&f, "repo", repo);
    let r = f.run(actual).await;
    assert_eq!(r["outcome"], "not_applied");
    assert!(r["error"].as_str().unwrap().contains("destination changed"));
    assert!(!text(&f, "calls").contains("pr create"));
}
