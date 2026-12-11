//! Plan permissions in request order. No page future is polled during review.
use super::*;
use std::{collections::HashSet, future::Future};

fn single_inputs(input: &Value) -> Result<Vec<Value>> {
    anyhow::ensure!(
        input.get("url").is_none(),
        "Use either url or urls, not both"
    );
    anyhow::ensure!(
        input.get("offset").is_none(),
        "offset requires a single url"
    );
    let urls = input["urls"].as_array().context("urls must be an array")?;
    anyhow::ensure!(
        (1..=10).contains(&urls.len()),
        "urls must contain 1 to 10 addresses"
    );
    let prompt = input["prompt"]
        .as_str()
        .filter(|p| !p.trim().is_empty())
        .context("prompt required")?;
    let mut seen = HashSet::new();
    urls.iter()
        .map(|value| {
            let url = value.as_str().context("urls entries must be strings")?;
            // Fragments are not sent to the server. Leave malformed addresses to
            // per-page validation so they cannot hide other pages' answers.
            let key = reqwest::Url::parse(url)
                .map(|mut u| {
                    u.set_fragment(None);
                    u.to_string()
                })
                .unwrap_or_else(|_| url.to_owned());
            anyhow::ensure!(
                seen.insert(key),
                "urls must be distinct after normalization"
            );
            let mut single = json!({"url":url,"prompt":prompt});
            if let Some(pages) = input.get("pages") {
                single["pages"] = pages.clone();
            }
            Ok(single)
        })
        .collect()
}

#[derive(Default)]
struct Permit {
    reviewed: bool,
    plaintext: Option<(String, bool)>,
}

impl ToolLoopExecutor {
    pub(super) fn batch_may_prompt(&self, input: &Value) -> bool {
        input.get("urls").is_some()
            && single_inputs(input).map_or(true, |pages| {
                pages.iter().any(|page| {
                    crate::permissions::web_fetch::requires_local_approval(
                        page["url"].as_str().unwrap(),
                    ) || self.permission_manager.as_ref().is_some_and(|manager| {
                        !matches!(
                            self.evaluate_tool_input(manager, "WebFetch", page).result,
                            PermissionResult::Granted
                        )
                    })
                })
            })
    }

    async fn batch_with<F, Fut>(&self, input: &Value, id: &str, fetch: F) -> Result<Value>
    where
        F: Fn(Value, Permit) -> Fut,
        Fut: Future<Output = Result<Value>>,
    {
        let inputs = single_inputs(input)?;
        let share =
            (crate::performance::MODEL_TOOL_OUTPUT_BYTES - 2 * (inputs.len() - 1)) / inputs.len();
        let mut planned = Vec::with_capacity(inputs.len());
        for single in inputs {
            let permit = self.review_page(&single, id).await;
            self.ensure_permission_continuation()?;
            planned.push((single, permit));
        }
        self.recheck_member_approval()?;
        let mut jobs = Vec::new();
        for (single, permit) in planned {
            let fetch = &fetch;
            jobs.push(async move {
                let url = single["url"].as_str().unwrap().to_owned();
                let permit =
                    permit.and_then(|p| match self.permission_hard_denial("WebFetch", &single) {
                        Some(reason) => Err(anyhow!(reason)),
                        None => Ok(p),
                    });
                let body = match permit {
                    Err(error) => format!("Denied: {error:#}"),
                    Ok(permit) => match fetch(single, permit).await {
                        Err(error) => format!("Error: {error:#}"),
                        Ok(mut value) => {
                            // Keep final redirect destinations, warnings and pagination.
                            if value["url"] == url {
                                value.as_object_mut().unwrap().remove("url");
                            }
                            model_tool_output("WebFetch", &value.to_string())
                        }
                    },
                };
                let mut section = format!("URL: {url}\n{body}");
                if section.len() > share {
                    const CUT: &str = "\n[cut to this URL's output budget]";
                    section.truncate(section.floor_char_boundary(share - CUT.len()));
                    section.push_str(CUT);
                }
                section
            });
        }
        let sections: Vec<_> = futures::stream::iter(jobs).buffered(4).collect().await;
        Ok(json!({"result":sections.join("\n\n")}))
    }

    async fn review_page(&self, input: &Value, id: &str) -> Result<Permit> {
        let url = crate::tools::http_url(input["url"].as_str().unwrap())?;
        if let Some(reason) = self.permission_hard_denial("WebFetch", input) {
            anyhow::bail!("{reason}");
        }
        let ask = match self.check_permission_with("WebFetch", input, id).await {
            PermissionResult::Denied(reason) => anyhow::bail!("{reason}"),
            PermissionResult::RequiresConfirmation(_) => true,
            PermissionResult::Granted => false,
        };
        if url.scheme() == "http" {
            let saved = self
                .http_grant(&url.origin().ascii_serialization())?
                .is_some();
            let scope = self
                .review_plaintext(input, id, &url, saved, None, ask)
                .await?;
            return Ok(Permit {
                plaintext: Some(scope),
                reviewed: false,
            });
        }
        if ask {
            let actual = self
                .request_tool_approval_with("WebFetch", input, id)
                .await?;
            anyhow::ensure!(
                actual == *input,
                "Batch approval requires the original single-page input"
            );
        }
        Ok(Permit {
            reviewed: ask,
            ..Default::default()
        })
    }

    async fn fetch_reviewed(&self, input: Value, permit: Permit, cwd: &str) -> Result<Value> {
        if let Some((origin, false)) = &permit.plaintext {
            anyhow::ensure!(
                self.http_grant(origin)?.is_some(),
                "Plaintext grant revoked"
            );
        }
        // No upgrade probe can precede review. Use the approved transport
        // with its exact-request or same-origin redirect restriction.
        let scope = permit
            .plaintext
            .as_ref()
            .map(|(s, exact)| (s.as_str(), *exact));
        let fetch = Box::pin(self.fetch_page_attempt(&input, scope, true));
        crate::tools::path_scope::with_permissions(
            self.permission_manager.clone(),
            crate::tools::path_scope::approved_auto_call(
                "WebFetch",
                &input,
                cwd,
                permit.reviewed,
                fetch,
            ),
        )
        .await
    }

    pub(super) fn run_web_fetch_batch<'a>(
        &'a self,
        input: &'a Value,
        id: &'a str,
        cwd: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<Value>> {
        use futures::FutureExt;
        self.batch_with(input, id, move |input, permit| {
            self.fetch_reviewed(input, permit, cwd).boxed()
        })
        .boxed()
    }
}

#[cfg(test)]
mod tests;
