use super::pr_context::{output, Commands, Repo};
use super::*;
mod templates;

fn field<T: serde::Serialize>(result: &Result<T>) -> Value {
    match result {
        Ok(v) => json!(v),
        Err(e) => json!({"error":clip(&redact(&format!("{e:#}")), MAX_STDERR)}),
    }
}

pub(super) async fn read(
    gh: &Path,
    cwd: &str,
    target: Option<&str>,
    input: &Value,
    timeout: Duration,
) -> Result<Value> {
    let cmd = Commands::new(gh, cwd, timeout);
    let repo = match cmd.current().await {
        Ok(repo) => repo,
        Err(err) => {
            return Ok(failure(
                "pr_prepare",
                if err.is::<super::pr_context::AuthRequired>() {
                    "auth_required"
                } else {
                    "repository"
                },
                err.to_string(),
                json!({}),
            ))
        }
    };
    let auth = repo.auth(&cmd).await;
    let target = repo.target(target);
    let branch = cmd.branch(input, repo.owner()).await;
    let mut result = json!({"operation":"pr_prepare", "is_error":false,"auth":field(&auth),
        "repos":{"current":{"name":repo.name,"fork":repo.fork,"parent":repo.parent},"target":field(&target)},
        "head":{"branch":field(&branch)}});
    let base = match &target {
        Ok(target) => repo.base(&cmd, target, input).await,
        Err(e) => Err(anyhow::anyhow!("{e}")),
    };
    result["repos"]["base"] = field(&base);
    let remote = if let Ok(branch) = &branch {
        let local = cmd.local_sha(branch).await;
        let remote = repo.remote_sha(&cmd, branch).await;
        let state = match (&local, &remote) {
            (Ok(local), Ok(remote)) => head_state(&cmd, local, remote.as_deref()).await,
            _ => Err(anyhow::anyhow!("Cannot compare unresolved branch SHAs")),
        };
        result["head"] = json!({"branch":branch,"local_sha":field(&local),"remote_sha":field(&remote),"state":field(&state)});
        remote
    } else {
        Err(anyhow::anyhow!("No head branch"))
    };
    result["existing_prs"] = match (&target, &branch) {
        (Ok(target), Ok(branch)) => field(&repo.open_prs(&cmd, target, branch, None).await),
        _ => json!({"error":"Target or head unavailable"}),
    };
    result["compare"] = match (target.as_ref(), base.as_ref(), branch.as_ref(), remote) {
        (_, _, _, Ok(None)) => Value::Null,
        (Ok(target), Ok(base), Ok(branch), Ok(Some(_))) => {
            field(&compare(&cmd, &repo, target, base, branch).await)
        }
        _ => json!({"error":"Target, base or remote head unavailable"}),
    };
    result["template"] = match target {
        Ok(target) => field(&templates::read(&cmd, &repo, &target).await),
        Err(e) => field::<Value>(&Err(e)),
    };
    Ok(result)
}

async fn head_state(cmd: &Commands<'_>, local: &str, remote: Option<&str>) -> Result<&'static str> {
    let Some(remote) = remote else {
        return Ok("not_pushed");
    };
    if local == remote {
        return Ok("pushed");
    }
    for (a, b, state) in [
        (remote, local, "local_ahead"),
        (local, remote, "remote_ahead"),
    ] {
        let run = cmd.git(&["merge-base", "--is-ancestor", a, b]).await?;
        if run.success() {
            return Ok(state);
        }
        if run.code() != Some(1) || run.timed_out() {
            output(&run).context("Ancestry unavailable locally; nothing fetched")?;
        }
    }
    Ok("diverged")
}

async fn compare(
    cmd: &Commands<'_>,
    repo: &Repo,
    target: &str,
    base: &str,
    branch: &str,
) -> Result<Value> {
    let path = format!(
        "repos/{target}/compare/{}...{}:{}?per_page=20&page=1",
        percent_encode(base),
        repo.owner(),
        percent_encode(branch)
    );
    // Drop patches before they reach the bounded raw capture. The first API page
    // contains the file list for the entire comparison (GitHub caps it at 300).
    let run = repo.api(cmd,&path,&["--jq","{ahead_by,behind_by,commits:[.commits[].commit.message],files:[.files[]|{filename,additions,deletions}]}"]).await?;
    let v: Value = serde_json::from_str(output(&run)?)?;
    let commits = v["commits"].as_array().context("Missing commits")?;
    let files = v["files"].as_array().context("Missing files")?;
    let mut rows = Vec::new();
    let (mut additions, mut deletions) = (0u64, 0u64);
    for f in files {
        let a = f["additions"].as_u64().context("Missing additions")?;
        let d = f["deletions"].as_u64().context("Missing deletions")?;
        additions += a;
        deletions += d;
        rows.push((
            a + d,
            json!({"path":f["filename"],"additions":a,"deletions":d}),
        ));
    }
    rows.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
    let headlines = commits
        .iter()
        .take(20)
        .map(|c| {
            Ok(clip(
                c.as_str()
                    .context("Missing commit message")?
                    .lines()
                    .next()
                    .unwrap_or_default(),
                240,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(
        json!({"ahead_by":v["ahead_by"].as_u64().context("Missing ahead_by")?,"behind_by":v["behind_by"].as_u64().context("Missing behind_by")?,"commits":headlines,
        "files_count":files.len(),"files_may_be_incomplete":files.len()>=300,"top_files":rows.into_iter().take(30).map(|(_,f)|f).collect::<Vec<_>>(),"additions":additions,"deletions":deletions}),
    )
}
