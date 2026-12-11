use super::*;
use std::{collections::HashSet, future::Future};

pub(super) async fn run<F, Fut>(mut input: Value, search: F) -> Result<Value>
where
    F: Fn(Value) -> Fut,
    Fut: Future<Output = Result<Value>>,
{
    anyhow::ensure!(
        input.get("query").is_none(),
        "Use either query or queries, not both"
    );
    let queries = input["queries"].take();
    input.as_object_mut().unwrap().remove("queries");
    let queries = queries.as_array().context("queries must be an array")?;
    anyhow::ensure!(
        (1..=5).contains(&queries.len()),
        "queries must contain 1 to 5 search terms"
    );
    let mut jobs = Vec::new();
    for query in queries {
        let text = query.as_str().context("queries entries must be strings")?;
        anyhow::ensure!(
            !text.trim().is_empty() && (2..=2000).contains(&text.chars().count()),
            "Each query must contain 2 to 2000 characters and not be blank"
        );
        let mut single = input.clone();
        single["query"] = query.clone();
        jobs.push(search(single));
    }
    let mut runs = futures::stream::iter(jobs).buffered(4);
    let mut groups = Vec::new();
    let mut seen = HashSet::new();
    let mut dropped = 0;
    for query in queries {
        let group = match runs.next().await.expect("one future per query") {
            Ok(mut value) => {
                if let Some(results) = value["results"].as_array_mut() {
                    results.retain(|item| {
                        item["url"].as_str().is_none_or(|url| {
                            if seen.insert(url.to_owned()) {
                                true
                            } else {
                                dropped += 1;
                                false
                            }
                        })
                    });
                }
                value
            }
            Err(error) => json!({"query":query,"error":error.to_string()}),
        };
        groups.push(group);
    }
    let failed = groups.iter().all(|g| g["error"].is_string());
    let value = json!({"groups":groups,"duplicates_dropped":dropped});
    anyhow::ensure!(
        !failed,
        "{}",
        model_tool_output("WebSearch", &value.to_string())
    );
    Ok(value)
}
