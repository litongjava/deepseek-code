//! Shared, read-only resolution for PR preparation, approval and creation.
use super::*;
use std::time::Instant;

#[derive(Debug, thiserror::Error)]
#[error("gh is not signed in for this host: run gh auth login")]
pub(super) struct AuthRequired;

pub(super) struct Commands<'a> {
    pub gh: &'a Path,
    pub cwd: &'a str,
    deadline: Instant,
}

impl<'a> Commands<'a> {
    pub fn new(gh: &'a Path, cwd: &'a str, timeout: Duration) -> Self {
        Self {
            gh,
            cwd,
            deadline: Instant::now() + timeout,
        }
    }

    pub fn remaining(&self) -> Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .context("PR operation timed out")
    }

    pub async fn run(&self, program: &Path, args: &[&str]) -> Result<Run> {
        let args: Vec<_> = args.iter().map(|s| s.to_string()).collect();
        let run = Run {
            value: run_gh(program, self.cwd, &args, None, self.remaining()?).await?,
        };
        if program == self.gh && !run.timed_out() && run.code() == Some(4) {
            return Err(AuthRequired.into());
        }
        Ok(run)
    }

    pub async fn json(&self, args: &[&str]) -> Result<Value> {
        Ok(serde_json::from_str(output(
            &self.run(self.gh, args).await?,
        )?)?)
    }

    pub async fn current(&self) -> Result<Repo> {
        let v = self
            .json(&[
                "repo",
                "view",
                "--json",
                "nameWithOwner,isFork,parent,defaultBranchRef,url",
            ])
            .await?;
        let name = slug(&v["nameWithOwner"])?;
        let url = reqwest::Url::parse(v["url"].as_str().context("Missing repository URL")?)?;
        let host = url
            .host_str()
            .context("Missing repository host")?
            .to_owned();
        ensure!(
            url.scheme() == "https"
                && host
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.')),
            "Invalid GitHub hostname"
        );
        let fork = v["isFork"].as_bool().context("Missing isFork")?;
        let parent = &v["parent"];
        let parent = if !parent.is_null() {
            parent["nameWithOwner"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| {
                    Some(format!(
                        "{}/{}",
                        parent["owner"]["login"].as_str()?,
                        parent["name"].as_str()?
                    ))
                })
        } else {
            None
        };
        Ok(Repo {
            name,
            host,
            fork,
            parent,
            default: v["defaultBranchRef"]["name"].as_str().map(str::to_owned),
        })
    }

    pub async fn git(&self, args: &[&str]) -> Result<Run> {
        self.run(Path::new("git"), args).await
    }

    pub async fn branch(&self, input: &Value, owner: &str) -> Result<String> {
        let branch = match optional_text(input, "head")? {
            Some(head) => match head.split_once(':') {
                Some((prefix, branch)) => {
                    ensure!(
                        prefix.eq_ignore_ascii_case(owner),
                        "Head owner must match the current repository owner {owner}"
                    );
                    branch.to_owned()
                }
                None => head,
            },
            None => output(&self.git(&["symbolic-ref", "--quiet", "HEAD"]).await?)?
                .trim_end()
                .strip_prefix("refs/heads/")
                .context("HEAD is not a local branch")?
                .to_owned(),
        };
        ensure!(
            !branch.starts_with('-')
                && self
                    .git(&["check-ref-format", &format!("refs/heads/{branch}")])
                    .await?
                    .success(),
            "Invalid head branch"
        );
        Ok(branch)
    }

    pub async fn local_sha(&self, branch: &str) -> Result<String> {
        let run = self
            .git(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{branch}^{{commit}}"),
            ])
            .await?;
        Ok(output(&run)?.trim_end().to_owned())
    }
}

pub(super) fn output(run: &Run) -> Result<&str> {
    ensure!(!run.timed_out(), "Command timed out");
    ensure!(
        run.success(),
        "Command failed ({:?}): {}",
        run.code(),
        run.stderr()
    );
    ensure!(!run.truncated(), "Command output exceeded capture limit");
    Ok(run.stdout())
}

pub(super) struct Repo {
    pub name: String,
    pub host: String,
    pub fork: bool,
    pub parent: Option<String>,
    default: Option<String>,
}

fn slug(name: &Value) -> Result<String> {
    repository(&json!({"repo": name}))?.context("Missing repository name")
}

impl Repo {
    pub fn owner(&self) -> &str {
        self.name.split_once('/').unwrap().0
    }

    pub fn target(&self, explicit: Option<&str>) -> Result<String> {
        let name = match explicit {
            Some(name) => name,
            None if self.fork => self
                .parent
                .as_deref()
                .context("Fork has no visible parent")?,
            None => &self.name,
        };
        slug(&json!(name))
    }

    pub fn on_host(&self, target: &str) -> String {
        format!("{}/{target}", self.host)
    }

    pub async fn base(&self, cmd: &Commands<'_>, target: &str, input: &Value) -> Result<String> {
        if let Some(base) = optional_text(input, "base")? {
            return Ok(base);
        }
        if target.eq_ignore_ascii_case(&self.name) {
            return self.default.clone().context("No default branch");
        }
        let v = cmd
            .json(&[
                "repo",
                "view",
                &self.on_host(target),
                "--json",
                "defaultBranchRef",
            ])
            .await?;
        Ok(v["defaultBranchRef"]["name"]
            .as_str()
            .context("No target default branch")?
            .to_owned())
    }
}
