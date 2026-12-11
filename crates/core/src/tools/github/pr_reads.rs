use super::pr_context::{output, Commands, Repo};
use super::*;

impl Repo {
    pub async fn protocol(&self, cmd: &Commands<'_>) -> Result<String> {
        let run = cmd
            .run(
                cmd.gh,
                &["config", "get", "git_protocol", "--host", &self.host],
            )
            .await?;
        let protocol = output(&run)?.trim();
        ensure!(
            matches!(protocol, "ssh" | "https"),
            "Unknown gh git_protocol"
        );
        Ok(protocol.to_owned())
    }

    pub async fn auth(&self, cmd: &Commands<'_>) -> Result<Value> {
        let auth = cmd
            .json(&[
                "auth",
                "status",
                "--active",
                "--hostname",
                &self.host,
                "--json",
                "hosts",
            ])
            .await
            .context("auth_required: check gh auth status")?;
        let login = auth["hosts"][&self.host]
            .as_array()
            .and_then(|accounts| {
                accounts
                    .iter()
                    .find(|a| a["active"] == true && a["state"] == "success")
            })
            .and_then(|a| a["login"].as_str())
            .context("auth_required: run gh auth login")?;
        Ok(json!({"login":login,"git_protocol":self.protocol(cmd).await?}))
    }

    pub async fn api(&self, cmd: &Commands<'_>, path: &str, options: &[&str]) -> Result<Run> {
        let mut args = vec!["api", "--hostname", &self.host, path];
        args.extend_from_slice(options);
        cmd.run(cmd.gh, &args).await
    }

    pub async fn remote_sha(&self, cmd: &Commands<'_>, branch: &str) -> Result<Option<String>> {
        let run = self
            .api(
                cmd,
                &format!("repos/{}/branches/{}", self.name, percent_encode(branch)),
                &[],
            )
            .await?;
        if not_found(&run) {
            return Ok(None);
        }
        let value: Value = serde_json::from_str(output(&run)?)?;
        let sha = value["commit"]["sha"]
            .as_str()
            .context("Missing remote commit SHA")?;
        ensure!(
            matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid remote commit SHA"
        );
        Ok(Some(sha.to_owned()))
    }

    pub async fn open_prs(
        &self,
        cmd: &Commands<'_>,
        target: &str,
        branch: &str,
        base: Option<&str>,
    ) -> Result<Vec<Value>> {
        let target = self.on_host(target);
        let mut args = vec![
            "pr",
            "list",
            "--repo",
            &target,
            "--head",
            branch,
            "--state",
            "open",
            "--json",
            "number,url,baseRefName,headRepositoryOwner",
            "--limit",
            "1000",
        ];
        if let Some(base) = base {
            args.extend(["--base", base]);
        }
        let v = cmd.json(&args).await?;
        let rows = v.as_array().context("Missing PR list")?;
        ensure!(
            rows.len() < 1000,
            "PR list may be incomplete; cannot rule out an existing PR"
        );
        let mut found = Vec::new();
        for pr in rows {
            let owner = pr["headRepositoryOwner"]["login"]
                .as_str()
                .context("Missing PR head owner")?;
            let pr_base = pr["baseRefName"].as_str().context("Missing PR base")?;
            if owner.eq_ignore_ascii_case(self.owner()) && base.is_none_or(|b| b == pr_base) {
                found.push(json!({"number":number(pr)?,"url":pr["url"].as_str().context("Missing PR URL")?,"base":pr_base,"head_owner":owner}));
            }
        }
        Ok(found)
    }
}

pub(super) fn not_found(run: &Run) -> bool {
    !run.timed_out() && run.code() == Some(1) && run.stderr().contains("HTTP 404")
}
