use super::*;

fn entry<'a>(rows: &'a [Value], kind: &str, names: &[&str]) -> Option<&'a str> {
    rows.iter()
        .filter(|e| e["type"] == kind)
        .filter_map(|e| e["name"].as_str())
        .find(|name| names.iter().any(|n| n.eq_ignore_ascii_case(name)))
}

async fn listing(cmd: &Commands<'_>, repo: &Repo, path: &str) -> Result<Vec<Value>> {
    let run = repo.api(cmd, path, &[]).await?;
    let rows: Vec<Value> = serde_json::from_str(output(&run)?)?;
    ensure!(rows.len() < 1000, "Directory listing may be incomplete");
    Ok(rows)
}

async fn document(
    cmd: &Commands<'_>,
    repo: &Repo,
    root: &str,
    path: &str,
    contributing: bool,
) -> Result<Value> {
    let run = repo
        .api(
            cmd,
            &format!("{root}/{path}"),
            &["-H", "Accept: application/vnd.github.raw+json"],
        )
        .await?;
    if !run.success() {
        output(&run)?;
    }
    let text = run.stdout();
    let preview = if contributing {
        text.lines().take(40).collect::<Vec<_>>().join("\n")
    } else {
        text.to_owned()
    };
    Ok(
        json!({"exists":true,"path":path,"text":clip(&preview,4096),"truncated":run.truncated() || preview.len()>4096 || contributing && text.lines().nth(40).is_some()}),
    )
}

pub(super) async fn read(cmd: &Commands<'_>, repo: &Repo, target: &str) -> Result<Value> {
    let root = format!("repos/{target}/contents");
    let rows = listing(cmd, repo, &root).await?;
    let mut paths = [None, None];
    let mut errors = [None, None];
    let files: [&[&str]; 2] = [
        &["pull_request_template.md"],
        &["contributing.md", "contributing"],
    ];
    for dir in [".github", "", "docs"] {
        if paths.iter().all(Option::is_some) {
            break;
        }
        let subrows;
        let (prefix, entries) = if dir.is_empty() {
            (String::new(), &rows)
        } else {
            let Some(name) = entry(&rows, "dir", &[dir]) else {
                continue;
            };
            match listing(cmd, repo, &format!("{root}/{name}")).await {
                Ok(r) => subrows = r,
                Err(e) => {
                    for i in 0..2 {
                        if paths[i].is_none() {
                            errors[i] = Some(json!({"error":e.to_string()}));
                        }
                    }
                    continue;
                }
            }
            (format!("{name}/"), &subrows)
        };
        for (i, names) in files.iter().enumerate() {
            if paths[i].is_none() {
                paths[i] = entry(entries, "file", names).map(|file| format!("{prefix}{file}"));
            }
        }
    }
    let mut result = json!({});
    for (i, key) in ["pull_request", "contributing"].iter().enumerate() {
        result[key] = match &paths[i] {
            Some(path) => field(&document(cmd, repo, &root, path, i == 1).await),
            None => errors[i].take().unwrap_or_else(|| json!({"exists":false})),
        };
    }
    Ok(result)
}
