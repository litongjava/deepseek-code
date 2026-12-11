use super::{workflow::*, *};

#[tokio::test]
async fn prepare_resolves_fork_parent_nonfork_and_explicit_target() {
    let f = fixture();
    let input = json!({"operation":"pr_prepare"});
    let r = f.run(input.clone()).await;
    assert_eq!(
        r["repos"],
        json!({"current":{"name":"dev/fork","fork":true,"parent":"org/upstream"},"target":"org/upstream","base":"main"})
    );
    assert_eq!(r["auth"], json!({"login":"dev","git_protocol":"ssh"}));
    assert_eq!(r["head"]["branch"], "feat/test");
    assert_eq!(r["head"]["state"], "not_pushed");
    assert!(r["head"]["remote_sha"].is_null() && r["compare"].is_null());
    assert!(!text(&f, "calls").contains("/compare/"));
    assert_eq!(r["template"]["pull_request"]["exists"], false);
    assert_eq!(r["template"]["contributing"]["exists"], false);
    let mut repo: Value = serde_json::from_str(&text(&f, "repo")).unwrap();
    repo["isFork"] = json!(false);
    repo["parent"] = Value::Null;
    set(&f, "repo", repo);
    let r = f.run(input).await;
    assert_eq!(r["repos"]["target"], "dev/fork");
    assert_eq!(r["repos"]["base"], "trunk");
    let r = f
        .run(json!({"operation":"pr_prepare","repo":"other/target","base":"stable"}))
        .await;
    assert_eq!(r["repos"]["target"], "other/target");
    assert_eq!(r["repos"]["base"], "stable");
    assert!(text(&f, "calls").contains("--repo git.example/other/target --head feat/test"));
}

#[tokio::test]
async fn prepare_classifies_local_and_remote_history_without_fetching() {
    let f = fixture();
    let root = git(&f, &["rev-parse", "HEAD"]);
    git(&f, &["commit", "--allow-empty", "-m", "local"]);
    let local = git(&f, &["rev-parse", "HEAD"]);
    git(&f, &["checkout", "-b", "remote"]);
    git(&f, &["commit", "--allow-empty", "-m", "remote"]);
    let ahead = git(&f, &["rev-parse", "HEAD"]);
    git(&f, &["checkout", "-b", "side", &root]);
    git(&f, &["commit", "--allow-empty", "-m", "other"]);
    let side = git(&f, &["rev-parse", "HEAD"]);
    for (sha, state) in [
        (&local, "pushed"),
        (&ahead, "remote_ahead"),
        (&root, "local_ahead"),
        (&side, "diverged"),
    ] {
        set(&f, "remote", json!({"commit":{"sha":sha}}));
        let r = f
            .run(json!({"operation":"pr_prepare","head":"feat/test"}))
            .await;
        assert_eq!(
            r["head"],
            json!({"branch":"feat/test","local_sha":local,"remote_sha":sha,"state":state})
        );
    }
    set(&f, "remote", json!({"commit":{"sha":"f".repeat(40)}}));
    let r = f.run(json!({"operation":"pr_prepare"})).await;
    assert!(r["head"]["state"]["error"]
        .as_str()
        .unwrap()
        .contains("nothing fetched"));
}

#[tokio::test]
async fn prepare_clips_compare_and_case_insensitive_templates() {
    let f = fixture();
    set(
        &f,
        "root",
        json!([{"type":"dir","name":".GitHub"},{"type":"dir","name":"Docs"}]),
    );
    set(
        &f,
        "dotgithub",
        json!([{"type":"file","name":"Pull_Request_Template.MD"}]),
    );
    set(
        &f,
        "docs",
        json!([{"type":"file","name":"Contributing.md"}]),
    );
    std::fs::write(f.path("template"), "✓".repeat(3000)).unwrap();
    std::fs::write(f.path("contributing"), "guide\n".repeat(45)).unwrap();
    set(
        &f,
        "remote",
        json!({"commit":{"sha":git(&f,&["rev-parse","HEAD"])}}),
    );
    set(
        &f,
        "cmp",
        json!({"ahead_by":24,"behind_by":2,"commits":(0..24).map(|i| format!("commit {i}\n\nbody")).collect::<Vec<_>>(),"files":(1..=35).map(|i| json!({"filename":format!("f{i}"),"additions":i,"deletions":1})).collect::<Vec<_>>() }),
    );
    let r = f.run(json!({"operation":"pr_prepare"})).await;
    let c = &r["compare"];
    assert_eq!(c["ahead_by"], 24);
    assert_eq!(c["behind_by"], 2);
    assert_eq!(c["files_count"], 35);
    assert_eq!(c["commits"].as_array().unwrap().len(), 20);
    assert_eq!(c["commits"][19], "commit 19");
    assert_eq!(c["top_files"].as_array().unwrap().len(), 30);
    assert_eq!(c["top_files"][0]["path"], "f35");
    assert_eq!(c["additions"], 630);
    assert_eq!(c["deletions"], 35);
    assert!(text(&f, "calls")
        .contains("repos/org/upstream/compare/main...dev:feat%2Ftest?per_page=20&page=1"));
    let t = &r["template"];
    assert_eq!(t["pull_request"]["truncated"], true);
    assert_eq!(
        t["contributing"]["text"].as_str().unwrap().lines().count(),
        40
    );
}

#[tokio::test]
async fn prepare_preserves_partial_results_on_auth_and_branch_lookup_errors() {
    let f = fixture();
    set(&f, "unauth", json!(true));
    set(&f, "remote-error", json!(true));
    let r = f.run(json!({"operation":"pr_prepare"})).await;
    assert_eq!(r["is_error"], false);
    assert!(r["auth"]["error"]
        .as_str()
        .unwrap()
        .contains("auth_required"));
    assert!(r["head"]["remote_sha"]["error"]
        .as_str()
        .unwrap()
        .contains("503"));
    assert_eq!(r["head"]["local_sha"], git(&f, &["rev-parse", "HEAD"]));
    assert_eq!(r["template"]["contributing"]["exists"], false);
    set(&f, "repo", Value::Null);
    assert_eq!(
        f.run(json!({"operation":"pr_prepare"})).await["is_error"],
        true
    );
    f.emit("", "not logged in", 4);
    assert_eq!(
        f.run(json!({"operation":"pr_prepare"})).await["error_kind"],
        "auth_required"
    );
}
