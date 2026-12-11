//! One read of the PR, followed by best-effort diagnostics within the same timeout.
use super::*;
use std::time::Instant;

mod logs;

pub(super) const DEFAULT_LOG_LINES: u64 = 40;
pub(super) const MAX_LOG_LINES: u64 = 200;
const FIELDS: &str = "number,url,state,isDraft,headRefName,baseRefName,headRefOid,mergeable,mergeStateStatus,reviewDecision,changedFiles,additions,deletions,commits,statusCheckRollup";

fn field_error(err: anyhow::Error) -> Value {
    json!({"error":clip(&redact(&err.to_string()), MAX_STDERR)})
}

pub(super) async fn read(
    program: &Path,
    cwd: &str,
    repo: Option<&str>,
    input: &Value,
    timeout: Duration,
) -> Result<Value> {
    let lines = match input.get("log_lines") {
        None => DEFAULT_LOG_LINES,
        Some(v) => v
            .as_u64()
            .context("log_lines must be a non-negative integer")?
            .min(MAX_LOG_LINES),
    } as usize;
    let deadline = Instant::now() + timeout;
    let mut args = vec!["pr".to_owned(), "view".to_owned()];
    if input.get("number").is_some() {
        args.push(number(input)?.to_string());
    }
    args.extend(["--json", FIELDS].map(str::to_owned));
    if let Some(repo) = repo {
        args.extend(["--repo", repo].map(str::to_owned));
    }
    let run = Run {
        value: run_gh(program, cwd, &args, None, timeout).await?,
    };
    let mut result = finish_read("pr_status", run, |pr| {
        json!({"number":pr["number"], "url":pr["url"], "state":field_any(pr, &["state"]).to_ascii_lowercase(),
            "draft":pr["isDraft"], "head":pr["headRefName"], "base":pr["baseRefName"], "head_sha":pr["headRefOid"],
            "mergeable":pr["mergeable"], "merge_state":pr["mergeStateStatus"], "review_decision":pr["reviewDecision"],
            "files":pr["changedFiles"], "additions":pr["additions"], "deletions":pr["deletions"],
            "commits":pr["commits"].as_array().map(Vec::len), "checks":pr["statusCheckRollup"]})
    })?;
    if result["is_error"] == true {
        return Ok(result);
    }
    let number = number(&result)?;
    let pr_url = result["url"]
        .as_str()
        .and_then(|u| reqwest::Url::parse(u).ok());
    let repo_path = pr_url
        .as_ref()
        .and_then(|u| u.path().trim_start_matches('/').rsplit_once("/pull/"))
        .map(|(slug, _)| slug);
    let slug = repo.or(repo_path);
    let rollup = result["checks"].take();
    result["checks"] = checks(
        &rollup,
        program,
        cwd,
        pr_url.as_ref(),
        slug,
        lines,
        deadline,
    )
    .await
    .unwrap_or_else(field_error);
    result["unresolved_threads"] = match slug {
        Some(slug) => review_threads::unresolved_count(program, cwd, slug, number, deadline)
            .await
            .map(Value::from)
            .unwrap_or_else(field_error),
        None => json!({"error":"Cannot determine repository from PR URL"}),
    };
    Ok(result)
}

async fn checks(
    rollup: &Value,
    program: &Path,
    cwd: &str,
    pr_url: Option<&reqwest::Url>,
    repo: Option<&str>,
    lines: usize,
    deadline: Instant,
) -> Result<Value> {
    let (mut passed, mut failed, mut pending, mut skipped) = (0, 0, 0, 0);
    let mut failing = Vec::new();
    let mut fetched = 0;
    for check in rollup
        .as_array()
        .context("Missing statusCheckRollup array")?
    {
        // A StatusContext (legacy commit status) has state/context/targetUrl instead.
        let status = field_any(check, &["status", "state"]);
        let conclusion = field_any(check, &["conclusion"]);
        let outcome = if conclusion.is_empty() {
            &status
        } else {
            &conclusion
        };
        let is_failure = match outcome.as_str() {
            "SUCCESS" => {
                passed += 1;
                continue;
            }
            "SKIPPED" | "NEUTRAL" => {
                skipped += 1;
                false
            }
            "FAILURE" | "ERROR" | "TIMED_OUT" | "ACTION_REQUIRED" | "CANCELLED" | "STALE"
            | "STARTUP_FAILURE" => {
                failed += 1;
                true
            }
            _ => {
                pending += 1;
                false
            }
        };
        let url = field_any(check, &["detailsUrl", "targetUrl"]);
        let mut item = json!({"name":field_any(check, &["name","context"]), "workflow":check["workflowName"],
            "status":status, "conclusion":conclusion, "url":url});
        if is_failure && lines > 0 && fetched < 3 && check["detailsUrl"].is_string() {
            if let Some(args) = pr_url
                .zip(repo)
                .and_then(|(pr, repo)| logs::actions_args(pr, repo, &url))
            {
                fetched += 1;
                item["log_tail"] = logs::fetch(program, cwd, &args, lines, deadline)
                    .await
                    .map(Value::from)
                    .unwrap_or_else(field_error);
            }
        }
        failing.push(item);
    }
    Ok(
        json!({"passed":passed, "failed":failed, "pending":pending, "skipped":skipped, "failing":failing}),
    )
}
