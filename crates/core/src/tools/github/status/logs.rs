use super::*;
use regex::Regex;
use std::sync::LazyLock;

const MAX_LOG_BYTES: usize = 8 * 1024;

/// Only interpret canonical Actions URLs on the PR's host and repository.
/// The URL itself is never opened; only decimal IDs become gh arguments.
pub(super) fn actions_args(pr: &reqwest::Url, repo: &str, details: &str) -> Option<Vec<String>> {
    let url = reqwest::Url::parse(details).ok()?;
    if url.origin() != pr.origin() || !matches!(url.scheme(), "https" | "http") {
        return None;
    }
    let parts: Vec<_> = url
        .path()
        .trim_end_matches('/')
        .trim_start_matches('/')
        .split('/')
        .collect();
    let [owner, name, "actions", "runs", run, rest @ ..] = parts.as_slice() else {
        return None;
    };
    let id = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !repo.eq_ignore_ascii_case(&format!("{owner}/{name}")) || !id(run) {
        return None;
    }
    let mut args = ["run", "view", run, "--log-failed"]
        .map(str::to_owned)
        .to_vec();
    match rest {
        [] => (),
        ["job", job] if id(job) => args.extend(["--job", *job].map(str::to_owned)),
        _ => return None,
    }
    args.extend(["--repo", repo].map(str::to_owned));
    Some(args)
}

pub(super) async fn fetch(
    program: &Path,
    cwd: &str,
    args: &[String],
    lines: usize,
    deadline: Instant,
) -> Result<String> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .context("Log lookup timed out")?;
    let run = Run {
        value: run_gh(program, cwd, args, None, remaining).await?,
    };
    ensure!(!run.timed_out(), "Log lookup timed out");
    ensure!(run.success(), "gh run view failed: {}", run.stderr().trim());
    let mut text = run.stdout();
    ensure!(!text.trim().is_empty(), "No failed-step log available");
    if run.value["stdout_truncated"] == true {
        // run_raw keeps the last half of its byte budget. Stay strictly inside
        // that suffix, never treating the capture marker or header as log lines.
        text = suffix(text, MAX_RESPONSE_BYTES / 4);
    }
    let mut tail: Vec<_> = text.lines().rev().take(lines).map(clean_line).collect();
    tail.reverse();
    Ok(suffix(&tail.join("\n"), MAX_LOG_BYTES).to_owned())
}

fn suffix(text: &str, bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn clean_line(line: &str) -> String {
    static ANSI: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-_])").unwrap()
    });
    // gh prefixes each message with job<TAB>step<TAB>timestamp; bare
    // timestamps also occur. Leave timestamps inside a message alone.
    static PREFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:[^\t]*\t[^\t]*\t)?\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?Z[ \t]?")
            .unwrap()
    });
    let plain = ANSI.replace_all(line, "");
    redact(&PREFIX.replace(&plain, ""))
}
