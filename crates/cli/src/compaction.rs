use crate::session::Session;
use crate::{
    args::{Cli, OutputFormat},
    config,
    session::emit_json,
};
use anyhow::{Context, Result};
use deepseek_code_core::{
    cache::FileCache,
    native_engine::provider_manager::ProviderManager,
    runtime::{self, RuntimePaths, SessionStore},
    services::{
        compaction::{
            compact_on_host, CompactionResult, CompactionTracker, ContinuationHost, RetainedTokens,
            TRANSCRIPT_NOTICE,
        },
        session_worker,
    },
};
use std::sync::Arc;
use tokio::sync::Mutex;
use unicode_width::UnicodeWidthStr;

/// Compact a saved session without opening it as a frontend: opening would
/// rebind its provider and persist a resume permission mode.
pub async fn run(cli: &Cli, paths: &RuntimePaths, id: &str, instructions: &str) -> Result<()> {
    let mut interrupt = crate::signals::interrupt_scope();
    let db = paths.open_database()?;
    let shard = db.open_session(id)?;
    let _lease = shard.acquire_execution().with_context(|| {
        format!("Cannot compact session {id}: could not acquire its execution lease")
    })?;
    let store = SessionStore::new(db.clone());
    let session = store.resume(id)?;
    let workspace = store.workspace(id, &paths.data_dir.join("data/workspaces"))?;
    let context = crate::services::context(paths)?;
    let selected = config::select(
        cli,
        paths,
        session.model.as_deref(),
        session.provider.as_deref(),
    )?;
    deepseek_code_core::config::OrchestrationConfig::init_global()?;
    let manager = ProviderManager::in_memory(
        selected.providers,
        paths.layout().config_file("providers.json"),
    );
    let engine = runtime::create_engine(
        paths,
        db.clone(),
        Arc::new(Mutex::new(manager)),
        runtime::default_permissions(),
        Arc::new(FileCache::new()),
    );
    let tracker = CompactionTracker::default();
    let report = tokio::select! {
        biased;
        _ = interrupt.interrupted() => {
            let outcome = tracker.outcome().context("Compaction interrupted before it was saved; original transcript retained")?;
            let mut report = CompactionResult::from(outcome);
            report.duration_ms = tracker.elapsed_ms();
            report.save_notice(&shard.repository());
            report
        }
        result = crate::hook_progress::during(id, true, compact_on_host(
            &engine,
            &UnknownContinuation,
            &context,
            &workspace,
            id,
            &selected.provider_id,
            &selected.model,
            instructions,
            "manual",
            Some(&tracker),
        )) => result?,
    };
    crate::services::print(&report)
}

/// The next turn may come from an attached terminal, a resume or a headless
/// run, each with its own prompt and tools. This process cannot know which, so
/// the notice omits the retained context instead of guessing it.
struct UnknownContinuation;

impl ContinuationHost for UnknownContinuation {
    fn retained_tokens<'a>(
        &'a self,
        _id: &'a str,
        _provider: &'a str,
        _model: &'a str,
        _boundary: &'a str,
        _before: Option<&'a str>,
    ) -> RetainedTokens<'a> {
        Box::pin(std::future::ready(None))
    }
}

impl Session {
    pub(crate) async fn measure_continuation(
        &self,
        launch: session_worker::RequestLaunch,
        provider: &str,
        model: &str,
        boundary: &str,
        before: Option<&str>,
        terminal: bool,
    ) -> Option<u64> {
        let binding = self.binding_state();
        if binding.provider_id != provider || binding.model != model {
            return None;
        }
        self.ensure_mcp().await.ok()?;
        self.reload_plugins().await.ok()?;
        self.prepare_request_host(terminal).await.ok()?;
        let request = self.request_template(launch).await.ok()?;
        self.engine
            .retained_request_tokens(request, provider, boundary, before)
            .await
    }
}

impl ContinuationHost for Session {
    fn retained_tokens<'a>(
        &'a self,
        id: &'a str,
        provider: &'a str,
        model: &'a str,
        boundary: &'a str,
        before: Option<&'a str>,
    ) -> RetainedTokens<'a> {
        Box::pin(async move {
            if self.id != id {
                return None;
            }
            let launch = self.admitted_request_launch();
            if self.uses_worker() {
                // Only the resident host owns this terminal's tool registry.
                let worker = session_worker::current(&self.paths.data_dir, id).ok()??;
                return session_worker::call(
                    &worker,
                    &session_worker::Request::RetainedContext {
                        launch,
                        provider: provider.into(),
                        model: model.into(),
                        boundary: boundary.into(),
                        before: before.map(str::to_owned),
                    },
                )
                .await
                .ok()?
                .retained_tokens;
            }
            self.measure_continuation(launch, provider, model, boundary, before, false)
                .await
        })
    }
}

/// Persist notices for detached workers so an attaching frontend can replay them.
pub(crate) fn notice(message: &str) {
    let event = serde_json::json!({"type":"notice", "message":message});
    if !matches!(
        deepseek_code_core::services::session_worker::emit_event(&event),
        Ok(true)
    ) {
        eprintln!("{message}");
    }
}

pub(crate) fn compaction_notice(format: OutputFormat, message: &str) -> Result<()> {
    if format == OutputFormat::StreamJson {
        emit_json(&serde_json::json!({"type":"compaction_notice","message":message}))
    } else {
        if is_threshold_start(message) {
            notice(&format!("● {message}"));
        } else {
            notice(message);
        }
        Ok(())
    }
}

pub(crate) fn emit_reset(session: &str, boundary: &str, reason: &str) -> Result<()> {
    emit_json(&serde_json::json!({
        "type": "context_reset", "session_id": session, "boundary_id": boundary, "reason": reason,
    }))
}

/// Completion details shared by the manual, automatic, overflow-retry and
/// print entries: the count, the context estimate, the summary path on its own
/// line, and an export failure.
pub(crate) fn completion_details(report: &CompactionResult) -> Vec<String> {
    report.notice()
}

/// One-line-per-detail report for entries without their own layout.
pub(crate) fn completion_report(report: &CompactionResult) -> String {
    completion_details(report).join("\n")
}

pub(crate) fn emit_completion(format: OutputFormat, report: &CompactionResult) -> Result<()> {
    // Only the frontend knows the width at which the worker event will be displayed.
    let message = completion_report(report);
    if session_worker::emit_event(
        &serde_json::json!({"type":"compaction_notice", "message":message, "report":report, "summary":report.summary}),
    )? {
        return Ok(());
    }
    if format == OutputFormat::StreamJson {
        compaction_notice(format, &message)
    } else {
        eprintln!("{}", compact_output(report, terminal_width()));
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CompactionKind {
    #[default]
    Standard,
    Idle,
    End,
}

impl CompactionKind {
    fn labels(self) -> [&'static str; 2] {
        match self {
            Self::Standard => [" Conversation compacted ", " Compacted "],
            Self::Idle => [" Idle conversation compacted ", " Idle compacted "],
            Self::End => ["", ""],
        }
    }
}

/// Safe display width for a compaction rule so it never touches the final
/// terminal column and triggers unintended line wrapping.
pub(crate) fn rule_width(columns: usize) -> usize {
    columns.saturating_sub(1).max(1)
}

/// Centred compaction rule using ASCII `-` across `width` display columns so
/// East Asian ambiguous-width terminals (e.g. Windows CJK consoles) never wrap.
pub(crate) fn rule_line_for(width: usize, kind: CompactionKind) -> String {
    let label = kind
        .labels()
        .into_iter()
        .find(|label| label.width() <= width)
        .unwrap_or("");
    let remaining = width - label.width();
    let left = remaining / 2;
    format!(
        "{}{label}{}",
        "-".repeat(left),
        "-".repeat(remaining - left)
    )
}

/// ` Conversation compacted ` centred in `-` across `width` display columns.
#[cfg(test)]
pub(crate) fn rule_line(width: usize) -> String {
    rule_line_for(width, CompactionKind::Standard)
}

pub(crate) fn terminal_width() -> usize {
    compaction_columns(crate::terminal::measured_size())
}

fn compaction_columns(size: Option<(u16, u16)>) -> usize {
    size.map_or(100, |(cols, _)| usize::from(cols))
}

fn display_text(text: &str) -> String {
    crate::terminal::tool_view::plain_terminal_text(text)
        .replace('\r', "")
        .replace('\t', "    ")
        .chars()
        .filter(|ch| !ch.is_control() || *ch == '\n')
        .collect()
}

/// Shared physical rows for this command and every readable boundary replay.
pub(crate) fn boundary_rows(
    report: Option<&CompactionResult>,
    summary: &str,
    columns: usize,
) -> Vec<crate::terminal::change_view::Line> {
    boundary_rows_with_kind(report, summary, columns, CompactionKind::Standard)
}

pub(crate) fn boundary_rows_with_kind(
    report: Option<&CompactionResult>,
    summary: &str,
    columns: usize,
    kind: CompactionKind,
) -> Vec<crate::terminal::change_view::Line> {
    use crate::terminal::{change_view, markdown::wrap_styled};
    let width = rule_width(columns);
    let wrapped = |text: &str, first: &str, indent: &str| {
        let (first, indent) = if width >= 7 {
            (first, indent)
        } else {
            ("", "")
        };
        display_text(text)
            .lines()
            .flat_map(|line| wrap_styled(line, first, indent, width))
            .map(|row| change_view::styled(&row, change_view::Style::TerminalDefault))
            .collect::<Vec<_>>()
    };
    let header = report.map_or_else(
        || TRANSCRIPT_NOTICE.into(),
        |r| format!("{}. {TRANSCRIPT_NOTICE}", r.statistics()),
    );
    let mut rows = wrapped(&header, "● ", "  ");
    let path = report
        .and_then(|r| r.summary_path.as_deref())
        .unwrap_or("/history");
    rows.extend(wrapped(path, "  ⎿  ", "     "));
    if let Some(error) = report.and_then(|r| r.export_error.as_deref()) {
        rows.extend(wrapped(
            &format!("Summary export failed: {error}"),
            "     ",
            "     ",
        ));
    }
    rows.push(change_view::compaction_rule_for(width, kind));
    rows.extend(wrapped(summary, "", ""));
    rows.push(change_view::compaction_rule_for(width, CompactionKind::End));
    rows
}

pub(crate) fn is_threshold_start(message: &str) -> bool {
    message.starts_with("Auto-compacting conversation")
}

pub(crate) fn compact_output(report: &CompactionResult, width: usize) -> String {
    compact_output_with_kind(report, width, CompactionKind::Standard)
}

pub(crate) fn compact_output_with_kind(
    report: &CompactionResult,
    width: usize,
    kind: CompactionKind,
) -> String {
    crate::terminal::change_view::plain(&boundary_rows_with_kind(
        Some(report),
        report.summary.as_deref().unwrap_or_default(),
        width,
        kind,
    ))
}

#[cfg(test)]
mod tests {
    use deepseek_code_core::services::compaction::CompactionResult;

    fn report(path: Option<&str>, error: Option<&str>) -> CompactionResult {
        CompactionResult {
            message_id: "message".into(),
            summarized_messages: 2,
            warnings: Vec::new(),
            summary_path: path.map(str::to_owned),
            export_error: error.map(str::to_owned),
            context_tokens_before: Some(298_400),
            input_tokens_measured: false,
            context_tokens_after: Some(15_900),
            summary_tokens: Some(2_100),
            summary: Some("## Summary\nDetails".into()),
            duration_ms: 65_000,
        }
    }

    #[test]
    fn completion_details_use_the_shared_notice() {
        let lines = super::completion_details(&report(Some("/tmp/a b/2026.md"), None));
        assert_eq!(
            lines,
            [
                "The original transcript remains in /history.",
                "2 messages summarized;  compaction input ~298.4k → retained context ~15.9k (2.1k summary) · took 1m 5s",
                "Summary saved to:",
                "/tmp/a b/2026.md",
            ]
        );
        assert_eq!(
            super::completion_report(&report(Some("/tmp/a b/2026.md"), None)),
            lines.join("\n")
        );
        let failed = super::completion_details(&report(None, Some("read-only")));
        assert_eq!(failed.last().unwrap(), "Summary export failed: read-only");
    }

    #[test]
    fn rule_line_centres_the_label_in_the_requested_width() {
        assert_eq!(
            super::rule_line(40),
            format!("{} Conversation compacted {}", "-".repeat(8), "-".repeat(8))
        );
        assert_eq!(
            super::rule_line(100),
            format!(
                "{} Conversation compacted {}",
                "-".repeat(38),
                "-".repeat(38)
            )
        );
        assert_eq!(
            super::rule_line_for(40, super::CompactionKind::Idle),
            format!(
                "{} Idle conversation compacted {}",
                "-".repeat(5),
                "-".repeat(6)
            )
        );
    }

    #[test]
    fn compact_output_orders_notice_path_rule_and_summary() {
        let output = super::compact_output(&report(Some("/tmp/a b/2026.md"), None), 180);
        assert_eq!(
            output.lines().collect::<Vec<_>>(),
            [
                "● 2 transcript records compacted;  compaction input ~298.4k → retained context ~15.9k (2.1k summary) · took 1m 5s. The original transcript remains in /history.",
                "  ⎿  /tmp/a b/2026.md",
                super::rule_line(179).as_str(),
                "## Summary",
                "Details",
                "-".repeat(179).as_str(),
            ]
        );
        let idle = super::compact_output_with_kind(
            &report(Some("/tmp/a b/2026.md"), None),
            180,
            super::CompactionKind::Idle,
        );
        assert_eq!(
            idle.lines().nth(2).unwrap(),
            super::rule_line_for(179, super::CompactionKind::Idle)
        );
    }

    #[test]
    fn native_completion_points_to_history_without_inventing_an_export() {
        let mut report = report(None, None);
        report.summarized_messages = 15;
        report.duration_ms = 25_241;
        report.context_tokens_after = None;
        report.summary = Some("Native Responses compaction completed.".into());
        let output = super::compact_output(&report, 100);
        assert_eq!(
            output.lines().collect::<Vec<_>>(),
            [
                "● 15 transcript records compacted;  took 25s. The original transcript remains in /history.",
                "  ⎿  /history",
                super::rule_line(99).as_str(),
                "Native Responses compaction completed.",
                "-".repeat(99).as_str(),
            ]
        );
        report.export_error = Some("read-only".into());
        assert!(super::compact_output(&report, 100)
            .contains("  ⎿  /history\n     Summary export failed: read-only\n"));
    }

    #[test]
    fn boundary_rows_fit_narrow_and_full_width_and_wrap_paths_with_a_prefix() {
        use unicode_width::UnicodeWidthStr;
        assert_eq!(super::compaction_columns(None), 100);
        for width in [1, 9, 20, 23, 24, 40, 100] {
            assert_eq!(super::rule_line(width).width(), width);
        }
        let path = format!("/{}", "p".repeat(112));
        let output = super::compact_output(&report(Some(&path), None), 40);
        let mut path_rows = output
            .lines()
            .skip_while(|line| !line.starts_with("  ⎿  /"))
            .take_while(|line| !line.starts_with('-'));
        assert_eq!(
            path_rows
                .by_ref()
                .map(|row| row
                    .strip_prefix("  ⎿  ")
                    .or_else(|| row.strip_prefix("     "))
                    .unwrap())
                .collect::<String>(),
            path
        );
    }

    #[test]
    fn summary_controls_are_filtered_only_for_display_and_legacy_facts_are_omitted() {
        let source = "first\x1b[31m red\x1b[0m\nsecond\x1b]0;hidden\x07\x1b[2J!\r";
        let report = report(None, None);
        for saved in [None, Some(&report)] {
            let rows = super::boundary_rows(saved, source, 100);
            let plain = crate::terminal::change_view::plain(&rows);
            assert!(plain.ends_with(&format!("first red\nsecond!\n{}", "-".repeat(99))), "{plain:?}");
            assert!(!plain.contains("hidden"));
            assert_eq!(plain.contains("transcript records compacted"), saved.is_some());
            assert!(rows.iter().flat_map(|r| &r.0).all(|s| matches!(
                s.style,
                crate::terminal::change_view::Style::TerminalDefault
            )));
        }
    }

    #[test]
    fn compaction_notices_are_retained_in_the_worker_event_log() {
        use deepseek_code_core::services::session_worker::set_event_sink;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("events.jsonl");
        std::fs::write(&path, "").unwrap();
        set_event_sink(Some(path.clone()));
        super::notice("Auto-compacting conversation");
        super::notice("Hook: expected failure");
        let report = report(Some("/test/summary.md"), None);
        super::emit_completion(crate::args::OutputFormat::StreamJson, &report).unwrap();
        set_event_sink(None);
        let events: Vec<serde_json::Value> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["type"], "notice");
        assert_eq!(events[0]["message"], "Auto-compacting conversation");
        assert_eq!(events[1]["message"], "Hook: expected failure");
        assert_eq!(events[2]["type"], "compaction_notice");
        assert_eq!(events[2]["message"], super::completion_report(&report));
        assert_eq!(events[2]["summary"], "## Summary\nDetails");
    }
}
