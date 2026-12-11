//! Review threads have no `gh pr` subcommand. Keep the GraphQL documents static
//! and send all variables, including reply text, in the JSON request on stdin.

use super::*;

const LIST: &str =
    "query($owner:String!, $name:String!, $number:Int!, $first:Int!, $cursor:String) {
  repository(owner:$owner, name:$name) { pullRequest(number:$number) {
    reviewThreads(first:$first, after:$cursor) {
      totalCount pageInfo { hasNextPage endCursor }
      nodes { id isResolved isOutdated path line originalLine diffSide
        comments(first:30) { totalCount nodes { author { login } body createdAt url } }
      }
    }
  } }
}";
const REPLY: &str = "mutation($id:ID!, $body:String!) {
  addPullRequestReviewThreadReply(input:{pullRequestReviewThreadId:$id, body:$body}) { comment { url } }
}";
const RESOLVE: &str = "mutation($id:ID!) {
  resolveReviewThread(input:{threadId:$id}) { thread { id isResolved } }
}";
const UNRESOLVE: &str = "mutation($id:ID!) {
  unresolveReviewThread(input:{threadId:$id}) { thread { id isResolved } }
}";

fn request(query: &str, variables: Value) -> (Vec<String>, String) {
    (
        ["api", "graphql", "--input", "-"].map(str::to_owned).into(),
        json!({"query":query,"variables":variables}).to_string(),
    )
}

fn flag(input: &Value, key: &str, default: bool) -> Result<bool> {
    input.get(key).map_or(Ok(default), |v| {
        v.as_bool()
            .with_context(|| format!("{key} must be a boolean"))
    })
}

fn graphql_data(value: &Value) -> Result<&Value> {
    if let Some(error) = value["errors"].as_array().and_then(|errors| errors.first()) {
        bail!(
            "GitHub GraphQL: {}",
            clip(
                &redact(error["message"].as_str().unwrap_or("request failed")),
                MAX_STDERR
            )
        );
    }
    value
        .get("data")
        .filter(|data| data.is_object())
        .context("Missing GitHub GraphQL data")
}

pub(super) async fn list(
    program: &Path,
    cwd: &str,
    repo: Option<&str>,
    input: &Value,
    timeout: Duration,
) -> Result<Value> {
    let number =
        i32::try_from(number(input)?).context("number exceeds the GitHub GraphQL Int range")?;
    let include_resolved = flag(input, "include_resolved", false)?;
    let cursor = optional_text(input, "cursor")?;
    let discovered;
    let repo = match repo {
        Some(repo) => repo,
        None => {
            let args = ["repo", "view", "--json", "nameWithOwner"].map(str::to_owned);
            let run = Run {
                value: run_gh(program, cwd, &args, None, timeout).await?,
            };
            discovered = finish_read(
                "pr_review_threads",
                run,
                |v| json!({"repo":v["nameWithOwner"]}),
            )?;
            if discovered["is_error"] == true {
                return Ok(discovered);
            }
            discovered["repo"]
                .as_str()
                .context("gh repo view returned no nameWithOwner")?
        }
    };
    let (owner, name) = repo
        .split_once('/')
        .context("Expected repository owner/name")?;
    let (args, body) = request(
        LIST,
        json!({"owner":owner,"name":name,"number":number,"first":per_page(input),"cursor":cursor}),
    );
    let run = Run {
        value: run_gh(program, cwd, &args, Some(stdin_file(&body)?), timeout).await?,
    };
    finish_read("pr_review_threads", run, |v| {
        graphql_data(v)
            .and_then(|data| project_page(data, include_resolved))
            .unwrap_or_else(|err| {
                failure(
                    "pr_review_threads",
                    "invalid_response",
                    err.to_string(),
                    json!({}),
                )
            })
    })
}

fn project_page(data: &Value, include_resolved: bool) -> Result<Value> {
    let page = &data["repository"]["pullRequest"]["reviewThreads"];
    let nodes = page["nodes"]
        .as_array()
        .context("Missing review thread nodes")?;
    let total = page["totalCount"]
        .as_u64()
        .context("Missing review thread totalCount")?;
    let info = &page["pageInfo"];
    let next = if info["hasNextPage"]
        .as_bool()
        .context("Missing hasNextPage")?
    {
        Some(
            info["endCursor"]
                .as_str()
                .context("Missing next review thread cursor")?,
        )
    } else {
        None
    };
    let mut threads = Vec::new();
    let mut unresolved = 0;
    for thread in nodes {
        let resolved = thread["isResolved"]
            .as_bool()
            .context("Missing isResolved")?;
        if !resolved {
            unresolved += 1;
        } else if !include_resolved {
            continue;
        }
        let connection = &thread["comments"];
        let comments: Vec<_> = connection["nodes"].as_array().context("Missing comment nodes")?
            .iter().map(|comment| {
                let (body, clipped) = clip_body(comment);
                json!({"author":comment["author"]["login"],"body":body,"body_truncated":clipped,"created_at":comment["createdAt"]})
            }).collect();
        let count = connection["totalCount"]
            .as_u64()
            .context("Missing comment totalCount")?;
        threads.push(json!({
            "thread_id":thread["id"].as_str().context("Missing thread ID")?, "resolved":resolved,
            "outdated":thread["isOutdated"], "path":thread["path"],
            "line":thread["line"].as_u64().or_else(||thread["originalLine"].as_u64()),
            "comments_truncated":count > comments.len() as u64, "comments":comments,
        }));
    }
    Ok(
        json!({"threads":threads,"total_count":total,"unresolved_count":unresolved,"next_cursor":next}),
    )
}

pub(super) fn mutation_arguments(
    operation: &str,
    input: &Value,
) -> Result<(Vec<String>, Option<String>)> {
    let id = required_text(input, "thread_id")?;
    let (args, body) = if operation == "pr_reply" {
        request(REPLY, json!({"id":id,"body":required_text(input,"body")?}))
    } else {
        let query = if flag(input, "resolve", true)? {
            RESOLVE
        } else {
            UNRESOLVE
        };
        request(query, json!({"id":id}))
    };
    Ok((args, Some(body)))
}

pub(super) fn mutation_result(operation: &str, input: &Value, run: Run) -> Result<Value> {
    let mut result = finish_read(operation, run, |v| {
        graphql_data(v).and_then(|data| {
            if operation == "pr_reply" {
                let url = data["addPullRequestReviewThreadReply"]["comment"]["url"].as_str()
                    .filter(|url| !url.is_empty()).context("No URL for the new review comment")?;
                Ok(json!({"outcome":"succeeded","url":url}))
            } else {
                let resolve = flag(input,"resolve",true)?;
                let thread = &data[if resolve {"resolveReviewThread"} else {"unresolveReviewThread"}]["thread"];
                ensure!(thread["id"] == input["thread_id"] && thread["isResolved"] == resolve,
                    "GitHub did not confirm the requested thread and resolved state");
                Ok(json!({"outcome":"succeeded","thread_id":thread["id"],"resolved":thread["isResolved"]}))
            }
        }).unwrap_or_else(|err| failure(operation, "invalid_response", err.to_string(), json!({})))
    })?;
    // gh exited successfully: an unusable response is not proof the write failed.
    if result["is_error"] == true {
        result["outcome"] = json!("unknown");
    }
    Ok(result)
}
