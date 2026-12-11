use super::pr_context::{Commands, Repo};
use super::*;

fn summary(repo: &Repo, branch: &str) -> String {
    format!("push {branch} to {} on {}", repo.name, repo.host)
}

/// Approval hosts display these exact arguments, including when head was omitted.
/// Recheck the destination on execution if the checkout or gh host changes.
pub(crate) async fn push_approval_input(cwd: &str, input: &Value) -> Result<Value> {
    let gh =
        super::super::lsp_servers::find_on_path("gh").context("Cannot preview push: gh missing")?;
    let cmd = Commands::new(&gh, cwd, Duration::from_secs(15));
    approval_input(&cmd, input).await
}

pub(super) async fn approval_input(cmd: &Commands<'_>, input: &Value) -> Result<Value> {
    let repo = cmd.current().await?;
    let branch = cmd.branch(input, repo.owner()).await?;
    let mut actual = input.clone();
    actual["approval_summary"] = json!(summary(&repo, &branch));
    actual["head"] = json!(branch);
    Ok(actual)
}

fn flag(input: &Value, key: &str) -> Result<bool> {
    input
        .get(key)
        .map(|v| {
            v.as_bool()
                .with_context(|| format!("{key} must be a boolean"))
        })
        .transpose()
        .map(|v| v.unwrap_or(false))
}

pub(super) async fn execute(
    gh: &Path,
    cwd: &str,
    target: Option<&str>,
    input: &Value,
    timeout: Duration,
) -> Result<Value> {
    let cmd = Commands::new(gh, cwd, timeout);
    let mut pushed = false;
    let result = create(&cmd, target, input, &mut pushed).await;
    let mut result = result.unwrap_or_else(|err| {
        failure(
            "pr_create",
            if err.is::<super::pr_context::AuthRequired>() {
                "auth_required"
            } else {
                "preflight"
            },
            format!("{err:#}"),
            json!({"outcome":"not_applied"}),
        )
    });
    result["pushed"] = json!(pushed);
    Ok(result)
}

async fn create(
    cmd: &Commands<'_>,
    target: Option<&str>,
    input: &Value,
    pushed: &mut bool,
) -> Result<Value> {
    let push = flag(input, "push")?;
    flag(input, "draft")?;
    let repo = cmd.current().await?;
    let target = repo.target(target)?;
    let branch = cmd.branch(input, repo.owner()).await?;
    if let Some(guard) = input.get("approval_summary") {
        ensure!(
            guard.as_str() == Some(&summary(&repo, &branch)),
            "Push destination changed; request approval again"
        );
    }
    let base = repo.base(cmd, &target, input).await?;
    ensure!(!base.is_empty(), "Missing base branch");
    if let Some(pr) = repo
        .open_prs(cmd, &target, &branch, Some(&base))
        .await?
        .first()
    {
        return Ok(json!({"outcome":"existing","number":pr["number"],"url":pr["url"]}));
    }
    let sha = cmd.local_sha(&branch).await?;
    let mut actual = input.clone();
    let qualified = input["head"].as_str().is_some_and(|s| s.contains(':'))
        || !target
            .split_once('/')
            .unwrap()
            .0
            .eq_ignore_ascii_case(repo.owner());
    actual["head"] = if qualified {
        json!(format!("{}:{branch}", repo.owner()))
    } else {
        json!(branch)
    };
    actual["base"] = json!(base);
    let target = repo.on_host(&target);
    // Reject invalid write arguments before the first side effect.
    write_arguments("pr_create", Some(&target), &actual)?;
    if push {
        let url = match repo.protocol(cmd).await?.as_str() {
            "ssh" => format!("git@{}:{}.git", repo.host, repo.name),
            _ => format!("https://{}/{}.git", repo.host, repo.name),
        };
        // A literal branch can start with '+'. A full ref on both sides can
        // never be a forced refspec, a tag, a deletion or a revision expression.
        let reference = format!("refs/heads/{branch}");
        let run = cmd
            .git(&[
                "push",
                "--no-follow-tags",
                "--recurse-submodules=no",
                "--",
                &url,
                &format!("{reference}:{reference}"),
            ])
            .await?;
        if !run.success() {
            let err = redact(run.value["stderr"].as_str().unwrap_or_default());
            let tail = &err[err.ceil_char_boundary(err.len().saturating_sub(MAX_STDERR))..];
            return Ok(failure(
                "pr_create",
                "push_failed",
                if run.timed_out() {
                    "git push timed out; check the branch before trying again"
                } else {
                    "git push failed; PR was not created"
                },
                json!({"outcome":"not_applied","stderr":tail}),
            ));
        }
        *pushed = true;
    } else {
        ensure!(
            repo.remote_sha(cmd, &branch).await?.as_deref() == Some(&sha),
            "Remote head is missing or differs from the local SHA; pass push:true or push first"
        );
    }
    let timeout = cmd.remaining()?;
    // Once handed to the write path, never report an unclassified runner error
    // as a definite preflight refusal (and never submit a second request).
    Ok(write(
        cmd.gh,
        cmd.cwd,
        "pr_create",
        Some(&target),
        &actual,
        timeout,
    )
    .await
    .unwrap_or_else(|err| {
        unknown_outcome(
            "pr_create",
            &format!("Could not confirm gh pr create: {err:#}"),
        )
    }))
}
