use super::*;

const REPO: &str = "octo/demo";
const PR: &str = "https://github.com/octo/demo/pull/66";
const RUN: &str = "https://github.com/octo/demo/actions/runs/123";

fn ok(text: String) -> Step {
    Step {
        stdout: text,
        stderr: String::new(),
        exit: 0,
    }
}
fn err(text: &str) -> Step {
    Step {
        stdout: String::new(),
        stderr: text.into(),
        exit: 1,
    }
}
fn input() -> Value {
    json!({"operation":"pr_status","repo":REPO,"number":66})
}
fn view(checks: Value) -> Step {
    ok(json!({"number":66,"url":PR,"state":"OPEN","isDraft":false,"headRefName":"topic","baseRefName":"main",
        "headRefOid":"abc","mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":"APPROVED","changedFiles":2,
        "additions":7,"deletions":3,"commits":[{"messageHeadline":"noise"},{}],"statusCheckRollup":checks}).to_string())
}
fn threads(resolved: &[bool], next: Option<&str>) -> Step {
    let nodes: Vec<_> = resolved.iter().map(|r| json!({"isResolved":r})).collect();
    ok(
        json!({"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":nodes,
        "pageInfo":{"hasNextPage":next.is_some(),"endCursor":next}}}}}})
        .to_string(),
    )
}
fn check(conclusion: &str, url: &str) -> Value {
    json!({"__typename":"CheckRun", "name":"unit", "workflowName":"ci", "status":"COMPLETED", "conclusion":conclusion, "detailsUrl":url})
}

#[tokio::test]
async fn failed_job_returns_clean_tail_of_500_lines() {
    let url = format!("{RUN}/job/987?check_suite_focus=true#step:3:1");
    let log: String = (1..=500)
        .map(|n| format!("unit\ttests\t2026-01-01T10:00:00.1234567Z \x1b[31mline {n}\x1b[0m\r\n"))
        .collect();
    for (requested, kept) in [(None, 40), (Some(7), 7), (Some(999), 200)] {
        let fake = Fake::new();
        fake.sequence(&[
            view(json!([check("FAILURE", &url)])),
            ok(log.clone()),
            threads(&[], None),
        ]);
        let mut input = input();
        if let Some(n) = requested {
            input["log_lines"] = json!(n);
        }
        let result = fake.run(input).await;
        let expected = ((501 - kept)..=500)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            result["checks"]["failing"][0],
            json!({"workflow":"ci","status":"COMPLETED","conclusion":"FAILURE","url":url,"name":"unit","log_tail":expected})
        );
        assert_eq!(result["checks"]["failed"], 1);
        assert_eq!(
            fake.argv_at(2),
            [
                "run",
                "view",
                "123",
                "--log-failed",
                "--job",
                "987",
                "--repo",
                REPO
            ]
        );
    }
}

#[tokio::test]
async fn oversized_log_keeps_real_utf8_suffix_within_byte_cap() {
    let fake = Fake::new();
    let log = format!(
        "{}\n{} last line\n",
        "early log\n".repeat(120_000),
        "界".repeat(4000)
    );
    fake.sequence(&[
        view(json!([check("FAILURE", RUN)])),
        ok(log),
        threads(&[], None),
    ]);
    let result = fake.run(input()).await;
    let tail = result["checks"]["failing"][0]["log_tail"].as_str().unwrap();
    assert!(tail.len() <= 8192 && tail.len() >= 8190);
    assert!(tail
        .strip_suffix(" last line")
        .unwrap()
        .chars()
        .all(|c| c == '界'));
    assert_eq!(
        fake.argv_at(2),
        ["run", "view", "123", "--log-failed", "--repo", REPO]
    );
}

#[tokio::test]
async fn external_failures_return_urls_without_log_requests() {
    let fake = Fake::new();
    let url = "https://ci.example/octo/demo/actions/runs/123";
    fake.sequence(&[
        view(json!([check("FAILURE",url), {"context":"build","state":"ERROR","targetUrl":url}])),
        threads(&[], None),
    ]);
    let result = fake.run(input()).await;
    assert_eq!(result["checks"]["failed"], 2);
    for item in result["checks"]["failing"].as_array().unwrap() {
        assert_eq!(item["url"], url);
        assert!(item.get("log_tail").is_none());
    }
    assert_eq!(fake.argv_at(2), ["api", "graphql", "--input", "-"]);
    assert_eq!(fake.invocations(), 2);
}

#[tokio::test]
async fn only_three_failed_jobs_fetch_logs() {
    let fake = Fake::new();
    let checks: Vec<_> = (1..=5)
        .map(|n| check("TIMED_OUT", &format!("{RUN}/job/{n}")))
        .collect();
    fake.sequence(&[
        view(json!(checks)),
        ok("one".into()),
        ok("two".into()),
        ok("three".into()),
        threads(&[], None),
    ]);
    let result = fake.run(input()).await;
    assert_eq!(result["checks"]["failed"], 5);
    let items = result["checks"]["failing"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    for (i, expected) in ["one", "two", "three"].into_iter().enumerate() {
        assert_eq!(fake.argv_at(i + 2)[5], (i + 1).to_string());
        assert_eq!(items[i]["log_tail"], expected);
    }
    assert!(items[3..].iter().all(|item| item.get("log_tail").is_none()));
    assert_eq!(fake.invocations(), 5);
}

#[tokio::test]
async fn log_and_review_errors_preserve_pr_status() {
    let fake = Fake::new();
    fake.sequence(&[
        view(json!([check("FAILURE", RUN)])),
        err("logs not available yet"),
        threads(&[false], Some("next")),
        err("review page unavailable"),
    ]);
    let result = fake.run(input()).await;
    assert_eq!(result["is_error"], false);
    assert_eq!(result["number"], 66);
    assert_eq!(result["checks"]["failed"], 1);
    assert!(result["checks"]["failing"][0]["log_tail"]["error"]
        .as_str()
        .unwrap()
        .contains("logs not available yet"));
    assert!(result["unresolved_threads"]["error"]
        .as_str()
        .unwrap()
        .contains("review page unavailable"));
}

#[tokio::test]
async fn initial_pr_lookup_failure_stops_followups() {
    let fake = Fake::new();
    fake.emit("", "PR not found", 1);
    let result = fake.run(input()).await;
    assert_eq!(result["is_error"], true);
    assert_eq!(fake.invocations(), 1);
}

#[tokio::test]
async fn zero_log_lines_skips_even_failed_actions_logs() {
    let fake = Fake::new();
    fake.sequence(&[view(json!([check("FAILURE", RUN)])), threads(&[], None)]);
    let mut input = input();
    input["log_lines"] = json!(0);
    let result = fake.run(input).await;
    assert_eq!(result["checks"]["failed"], 1);
    assert!(result["checks"]["failing"][0].get("log_tail").is_none());
    assert_eq!(result["unresolved_threads"], 0);
    assert_eq!(fake.invocations(), 2);
}

#[tokio::test]
async fn all_green_reports_compact_pr_and_paginated_unresolved_count() {
    let fake = Fake::new();
    fake.sequence(&[
        view(json!([check("SUCCESS",RUN),{"context":"legacy","state":"SUCCESS"}])),
        threads(&[true, false], Some("next")),
        threads(&[false], None),
    ]);
    let result = fake.run(input()).await;
    assert_eq!(
        result,
        json!({"operation":"pr_status","is_error":false,"number":66,"url":PR,"state":"open","draft":false,
        "head":"topic","base":"main","head_sha":"abc","mergeable":"MERGEABLE","merge_state":"CLEAN","review_decision":"APPROVED",
        "files":2,"additions":7,"deletions":3,"commits":2,"checks":{"passed":2,"failed":0,"pending":0,"skipped":0,"failing":[]},"unresolved_threads":2})
    );
    assert_eq!(&fake.argv()[..4], ["pr", "view", "66", "--json"]);
    assert_eq!(fake.argv()[4],"number,url,state,isDraft,headRefName,baseRefName,headRefOid,mergeable,mergeStateStatus,reviewDecision,changedFiles,additions,deletions,commits,statusCheckRollup");
    assert_eq!(&fake.argv()[5..], ["--repo", REPO]);
    assert_eq!(fake.argv_at(2), ["api", "graphql", "--input", "-"]);
    let req: Value = serde_json::from_str(&fake.stdin_at(3)).unwrap();
    assert_eq!(
        req["variables"],
        json!({"owner":"octo","name":"demo","number":66,"cursor":"next"})
    );
    assert!(!req["query"].as_str().unwrap().contains("comments"));
    assert_eq!(fake.invocations(), 3);
}

#[tokio::test]
async fn no_number_uses_current_branch_and_discovered_pr() {
    let fake = Fake::new();
    fake.sequence(&[view(json!([])), threads(&[], None)]);
    let result = fake.run(json!({"operation":"pr_status"})).await;
    assert_eq!(fake.argv().len(), 4);
    assert_eq!(&fake.argv()[..3], ["pr", "view", "--json"]);
    assert_eq!(result["unresolved_threads"], 0);
    let req: Value = serde_json::from_str(&fake.stdin_at(2)).unwrap();
    assert_eq!(
        req["variables"],
        json!({"owner":"octo","name":"demo","number":66,"cursor":null})
    );
}

#[tokio::test]
async fn pending_and_skipped_checks_are_listed_without_logs() {
    let fake = Fake::new();
    fake.sequence(&[view(json!([{"context":"vendor","state":"PENDING","targetUrl":"https://ci.test/1"},
        {"name":"build","status":"IN_PROGRESS","conclusion":"","detailsUrl":RUN},check("SKIPPED",RUN),check("NEUTRAL",RUN)])), threads(&[],None)]);
    let result = fake.run(input()).await;
    let checks = &result["checks"];
    assert_eq!(checks["pending"], 2);
    assert_eq!(checks["skipped"], 2);
    assert_eq!(checks["failed"], 0);
    assert_eq!(checks["failing"][0]["name"], "vendor");
    assert_eq!(checks["failing"][1]["status"], "IN_PROGRESS");
    assert_eq!(checks["failing"].as_array().unwrap().len(), 4);
    assert_eq!(result["unresolved_threads"], 0);
    assert_eq!(fake.invocations(), 2);
}
