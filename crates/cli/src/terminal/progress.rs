//! Ephemeral activity output. Only the event consumer writes to the terminal;
//! the timer never races the editor or response stream.
use super::change_view::{FINISHED_MARKER, RUNNING_MARKER};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{self, IsTerminal, Write};
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthStr;

const TIPS: &[&str] = &[
    "Tip: /help lists commands.",
    "Tip: /rename names this session.",
    "Tip: /context shows active history size.",
    "Tip: /compact frees context.",
];

pub struct TurnProgress {
    workspace: Option<std::path::PathBuf>,
    enabled: bool,
    hook_only: bool,
    color: bool,
    visible: bool,
    visible_rows: usize,
    rendered_lines: Vec<String>,
    rendered_size: (u16, u16),
    permission_mode: String,
    activity: String,
    hook_activity: Option<String>,
    phase: &'static str,
    started: Instant,
    activity_started: Instant,
    line_open: bool,
    usage: ReportedUsage,
    tools: HashMap<String, Instant>,
    tool_titles: HashMap<String, String>,
    /// The input seen at start, retained so a completion without input keeps
    /// the call's command/path label.
    inputs: HashMap<String, Value>,
    numbers: HashMap<String, usize>,
    finished_tools: HashMap<String, (String, Value, String, bool)>,
    agents: HashMap<String, Instant>,
}

impl TurnProgress {
    pub fn new(interactive_text: bool) -> Self {
        Self::with_activity(interactive_text, "Waiting for response", false)
    }

    pub fn for_hook(interactive_text: bool, activity: &str) -> Self {
        Self::with_activity(interactive_text, activity, true)
    }

    fn with_activity(interactive_text: bool, activity: &str, hook_only: bool) -> Self {
        let enabled = interactive_text
            && !crate::terminal::screen_reader()
            && io::stdin().is_terminal()
            && io::stdout().is_terminal()
            && io::stderr().is_terminal()
            && std::env::var("TERM").as_deref() != Ok("dumb");
        let mut progress = Self {
            workspace: None,
            enabled,
            hook_only,
            color: colors_enabled(enabled, std::env::var_os("NO_COLOR").is_some()),
            visible: false,
            visible_rows: 0,
            rendered_lines: Vec::new(),
            rendered_size: (0, 0),
            permission_mode: "ask".into(),
            activity: String::new(),
            hook_activity: None,
            phase: "",
            started: Instant::now(),
            activity_started: Instant::now(),
            line_open: false,
            usage: ReportedUsage::default(),
            tools: HashMap::new(),
            tool_titles: HashMap::new(),
            inputs: HashMap::new(),
            numbers: HashMap::new(),
            finished_tools: HashMap::new(),
            agents: HashMap::new(),
        };
        progress.set_activity(activity);
        progress
    }

    pub fn set_activity(&mut self, activity: &str) {
        self.set_status(activity, "");
    }

    pub fn hook_activity(&mut self, message: Option<String>) {
        self.hook_activity = message;
        self.tick();
    }

    pub fn set_workspace(&mut self, workspace: &std::path::Path) {
        self.workspace = Some(workspace.to_owned());
    }

    pub fn set_permission_mode(&mut self, mode: &str) {
        self.permission_mode = mode.into();
        self.tick();
    }

    pub fn thinking(&mut self) {
        self.set_status("Sketching", " thinking");
    }

    pub fn reported_usage(&mut self, value: &Value) {
        self.usage.update(value);
        if self.visible {
            self.tick();
        }
    }

    pub fn restore_numbers(&mut self, numbers: HashMap<String, usize>) { self.numbers = numbers; }

    pub fn tool_started(&mut self, id: &str, name: &str, input: &Value) {
        self.tool_started_named(id, name, input, None);
    }
    pub fn tool_started_named(&mut self, id: &str, name: &str, input: &Value, title: Option<&str>) {
        let richer = input.as_object().is_none_or(|fields| !fields.is_empty());
        if richer || !self.inputs.contains_key(id) {
            self.inputs.insert(id.to_owned(), input.clone());
        }
        if self.tools.contains_key(id) || self.finished_tools.contains_key(id) {
            return;
        }
        self.tools.insert(id.into(), Instant::now());
        let next = self.numbers.values().copied().max().unwrap_or(0) + 1;
        let number = *self.numbers.entry(id.to_owned()).or_insert(next);
        if let Some(title) = title { self.tool_titles.insert(id.into(), title.into()); }
        let preview = if title.is_some() || show_call_arguments(name) {
            super::tool_view::display_label(name, input, self.workspace.as_deref(), title)
        } else {
            tool_preview_in_workspace(name, input, self.workspace.as_deref())
        };
        self.notice_with_wrap(
            &format!("{RUNNING_MARKER}#{number} {preview}"),
            super::tool_view::mcp_call(name, input).is_some(),
        );
        let label = if let Some(activity) = super::tool_view::task_output_activity(name, input) {
            activity.to_owned()
        } else if name == "Agent" {
            format!("Running subagent: {name}")
        } else if name == deepseek_code_core::tools::TOOL_LOAD_NAME {
            format!("Working: {preview}")
        } else {
            format!("Working: {name}")
        };
        self.set_activity(&label);
    }

    #[cfg(test)]
    pub fn tool_finished(
        &mut self,
        id: &str,
        name: &str,
        input: &Value,
        output: &str,
        failed: bool,
    ) {
        self.tool_finished_with_duration(id, name, input, output, failed, None);
    }

    pub fn tool_finished_with_duration(
        &mut self,
        id: &str,
        name: &str,
        input: &Value,
        output: &str,
        failed: bool,
        body_duration: Option<Duration>,
    ) {
        // A mirrored/legacy completion may omit the input; use the start input
        // for both deduplication and the label so it never prints twice or bare.
        let effective_input = if input.as_object().is_none_or(|fields| fields.is_empty()) {
            self.inputs.get(id).cloned().unwrap_or_else(|| input.clone())
        } else {
            input.clone()
        };
        // The pipeline can mirror ToolUseDone with PipelineToolResult. Each
        // unique tool call gets one completion line and retains its timing.
        if self.finished_tools.get(id).is_some_and(|previous| {
            previous.0 == name
                && previous.1 == effective_input
                && previous.2 == output
                && previous.3 == failed
        }) {
            return;
        }
        self.finished_tools.insert(
            id.into(),
            (name.into(), effective_input.clone(), output.into(), failed),
        );
        let start = self.tools.remove(id);
        let elapsed = body_duration.or_else(|| start.map(|start| start.elapsed()));
        let next = self.numbers.values().copied().max().unwrap_or(0) + 1;
        let number = format!("#{} ", self.numbers.entry(id.to_owned()).or_insert(next));
        let summary_prefix = if let Some(call) = super::tool_view::mcp_call(name, &effective_input)
        {
            self.notice_with_wrap(&format!("{FINISHED_MARKER}{number}{call}"), true);
            "  "
        } else {
            FINISHED_MARKER
        };
        let title = self.tool_titles.get(id).map(String::as_str);
        let label = (title.is_some() || show_call_arguments(name)).then(|| {
            super::tool_view::display_label(
                name,
                &effective_input,
                self.workspace.as_deref(),
                title,
            )
        });
        self.notice(&format!("{summary_prefix}{number}{}", tool_result_summary(label.as_deref().unwrap_or(name), output, failed, elapsed).trim_start()));
        self.set_activity("Working");
    }
    pub fn agent_progress(&mut self, id: &str, agent_type: &str, status: &str, tool: Option<&str>) {
        if status == "started" {
            self.agents.insert(id.into(), Instant::now());
        }
        let mut label = format!(
            "Agent {} [{}] · {}",
            single_line(agent_type),
            clipped(&single_line(id), 12),
            single_line(status)
        );
        if let Some(tool) = tool {
            label.push_str(&format!(" · {}", single_line(tool)));
        }
        if matches!(status, "completed" | "failed" | "cancelled") {
            if let Some(start) = self.agents.remove(id) {
                label.push_str(&format!(" · {:.1}s", start.elapsed().as_secs_f64()));
            }
        }
        self.notice(&format!("  ↳ {label}"));
        if matches!(status, "completed" | "failed" | "cancelled") {
            self.set_activity("Working");
        } else {
            self.set_activity(&label);
        }
    }

    fn notice(&mut self, message: &str) {
        self.notice_with_wrap(message, false);
    }

    fn notice_with_wrap(&mut self, message: &str, wrap: bool) {
        self.clear();
        if !self.enabled {
            return;
        }
        if self.line_open {
            eprintln!();
            self.line_open = false;
        }
        let (width, _) = crate::terminal::size();
        let width = width as usize;
        for row in notice_rows(message, width.saturating_sub(1), wrap) {
            eprintln!("{row}");
        }
    }

    fn set_status(&mut self, activity: &str, phase: &'static str) {
        if self.visible && self.activity == activity && self.phase == phase {
            return;
        }
        if self.activity != activity || self.phase != phase {
            self.activity_started = Instant::now();
        }
        self.activity = activity.chars().filter(|c| !c.is_control()).collect();
        self.phase = phase;
        if self.enabled {
            if self.line_open {
                eprintln!();
                self.line_open = false;
            }
            self.draw();
        }
    }

    pub fn tick(&mut self) {
        if self.visible {
            self.draw();
        }
    }

    fn draw(&mut self) {
        if !self.enabled {
            return;
        }
        let seconds = self.started.elapsed().as_secs();
        let tip = TIPS[(seconds / 12) as usize % TIPS.len()];
        let seconds = if self.phase.is_empty() {
            seconds
        } else {
            self.activity_started.elapsed().as_secs()
        };
        // Keep the cursor on the last frame row. Timer updates repaint only
        // changed rows, without line feeds that would scroll the viewport.
        let (width, height) = crate::terminal::size();
        let size = (width, height);
        let width = width as usize;
        let activity = status_activity(
            self.hook_activity.as_deref().unwrap_or(&self.activity),
            width.saturating_sub(1),
        );
        let mut status = format!(
            "{activity} ({seconds}s{})",
            if self.hook_activity.is_some() {
                ""
            } else {
                self.phase
            }
        );
        if let Some(usage) = self.usage.summary() {
            status.push_str(&format!(" · {usage}"));
        }
        let status = styled(
            &clipped(&status, width.saturating_sub(1)),
            self.color,
            crate::terminal::style::activity(),
        );
        let tip = styled(
            &clipped(&format!("  \u{23bf}  {tip}"), width.saturating_sub(1)),
            self.color,
            crate::terminal::style::muted_ansi(),
        );
        let mut lines = if self.hook_only { vec![status] } else { activity_frame(
            status,
            tip,
            &self.permission_mode,
            width.saturating_sub(1),
            height as usize,
            self.color,
        ) };
        let output = if self.visible {
            // Resize invalidates the cached row contents. Reuse only the rows
            // already reserved and still in the viewport; never add new rows
            // during a refresh. The next fresh frame can use the larger size.
            let rows = self.visible_rows.min(usize::from(height).max(1));
            lines.truncate(rows);
            lines.resize(rows, String::new());
            refresh_frame(&self.rendered_lines, &lines, self.rendered_size != size)
        } else {
            format!("\x1b[?25l\r{}\x1b[?25h", lines.join("\r\n"))
        };
        write_frame(&output);
        self.visible_rows = lines.len();
        self.rendered_lines = lines;
        self.rendered_size = size;
        self.visible = true;
    }

    pub fn clear(&mut self) {
        if self.visible {
            let height = crate::terminal::size().1;
            let rows = self.visible_rows.min(usize::from(height).max(1));
            let mut output = String::from("\x1b[?25l\r\x1b[2K");
            for _ in 1..rows {
                output.push_str("\x1b[1A\r\x1b[2K");
            }
            output.push_str("\x1b[?25h");
            write_frame(&output);
            self.visible = false;
            self.visible_rows = 0;
            self.rendered_lines.clear();
        }
    }

    pub fn before_text(&mut self, text: &str) {
        self.clear();
        if !text.is_empty() {
            self.line_open = !text.ends_with('\n');
        }
    }

    pub fn finish(&mut self, error: Option<&str>) {
        self.clear();
        if self.enabled {
            let elapsed = self.started.elapsed();
            let time = chrono::Local::now().format("%-I:%M %p").to_string();
            let line = format!(
                "{}{}",
                footer(elapsed, error, &time),
                self.usage.metrics_suffix(elapsed)
            );
            eprintln!("{}", styled(&line, self.color, "90"));
            if let Some(usage) = self.usage.summary() {
                eprintln!(
                    "{}",
                    styled(&format!("{usage} (not a turn total)"), self.color, "90")
                );
            }
        }
    }
}

// Build one update before acquiring the output lock. In particular, do not
// flush an empty/cleared frame before the replacement contents are ready.
fn write_frame(output: &str) {
    if output.is_empty() {
        return;
    }
    let mut stderr = crate::terminal_output::stderr_locked();
    let _ = stderr.write_all(output.as_bytes());
    let _ = stderr.flush();
}

fn refresh_frame(previous: &[String], next: &[String], force: bool) -> String {
    let mut output = String::new();
    for (row, line) in next.iter().enumerate() {
        if !force && previous.get(row) == Some(line) {
            continue;
        }
        if output.is_empty() {
            output.push_str("\x1b[?25l");
        }
        let distance = next.len() - row - 1;
        output.push('\r');
        if distance > 0 {
            output.push_str(&format!("\x1b[{distance}A"));
        }
        output.push_str(line);
        // Erase only the old tail, after writing the replacement text.
        output.push_str("\x1b[K");
        if distance > 0 {
            output.push_str(&format!("\x1b[{distance}B"));
        }
    }
    if !output.is_empty() {
        output.push_str("\r\x1b[?25h");
    }
    output
}

fn activity_frame(
    status: String,
    tip: String,
    mode: &str,
    width: usize,
    height: usize,
    color: bool,
) -> Vec<String> {
    // A compact fallback avoids scrolling a whole screen on very short terminals.
    if height < 10 {
        let mut lines = vec![status, tip];
        lines.truncate(height.max(1));
        return lines;
    }
    let rule = styled(&"─".repeat(width), color, "90");
    let footer = clipped(
        &format!("  {mode} mode · Ctrl+C interrupt · input after response"),
        width,
    );
    vec![
        String::new(),
        status,
        tip,
        String::new(),
        rule.clone(),
        clipped("› ", width),
        rule,
        styled(&footer, color, "90"),
    ]
}

#[derive(Default)]
pub(crate) struct ReportedUsage {
    input: Option<u64>,
    output: Option<u64>,
    cache_read: Option<u64>,
    completed_input: u64,
    completed_output: u64,
    completed_cache_read: u64,
    has_cache_metric: bool,
}

impl ReportedUsage {
    fn flush_current(&mut self) {
        self.completed_input = self
            .completed_input
            .saturating_add(self.input.take().unwrap_or(0));
        self.completed_output = self
            .completed_output
            .saturating_add(self.output.take().unwrap_or(0));
        self.completed_cache_read = self
            .completed_cache_read
            .saturating_add(self.cache_read.take().unwrap_or(0));
    }

    pub(crate) fn update(&mut self, value: &Value) {
        // Anthropic sends partial usage updates; OpenAI sends prompt/completion.
        // Flush the previous request when a new request's counters reset.
        let next_input = value["input_including_cache"].as_u64();
        let next_output = value["output"].as_u64();
        let next_cache_read = value["cache_read"]
            .as_u64()
            .or_else(|| value["cache_read_input_tokens"].as_u64())
            .or_else(|| value["prompt_tokens_details"]["cached_tokens"].as_u64());
        let output_reset = match (self.output, next_output) {
            (Some(prev), Some(curr)) => curr < prev,
            (Some(prev), None) => prev > 0 && next_input.is_some(),
            _ => false,
        };
        if output_reset {
            self.flush_current();
        }
        if let Some(input) = next_input {
            self.input = Some(input);
        }
        if let Some(output) = next_output {
            self.output = Some(output);
        }
        if let Some(cache_read) = next_cache_read {
            self.cache_read = Some(cache_read);
            self.has_cache_metric = true;
        } else if next_input.is_some() && value["input_uncached"].as_u64().is_some() {
            self.has_cache_metric = true;
        }
    }

    pub(crate) fn output(&self) -> Option<u64> {
        self.output
    }

    pub(crate) fn total_output(&self) -> u64 {
        self.completed_output
            .saturating_add(self.output.unwrap_or(0))
    }

    pub(crate) fn total_input(&self) -> u64 {
        self.completed_input
            .saturating_add(self.input.unwrap_or(0))
    }

    pub(crate) fn total_cache_read(&self) -> u64 {
        self.completed_cache_read
            .saturating_add(self.cache_read.unwrap_or(0))
    }

    /// Format ` · 133.5 tok/s · cache 91%` for the step completion footer.
    pub(crate) fn metrics_suffix(&self, elapsed: Duration) -> String {
        let mut parts = Vec::new();
        let output = self.total_output();
        let secs = elapsed.as_secs_f64();
        if output > 0 && secs > 0.0 {
            parts.push(format!("{:.1} tok/s", output as f64 / secs));
        }
        let input = self.total_input();
        if input > 0 && self.has_cache_metric {
            let pct = ((self.total_cache_read() as f64 / input as f64) * 100.0)
                .clamp(0.0, 100.0)
                .round() as u64;
            parts.push(format!("cache {pct}%"));
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(" \u{b7} {}", parts.join(" \u{b7} "))
        }
    }

    pub(crate) fn summary(&self) -> Option<String> {
        if self.input.is_none() && self.output.is_none() {
            return None;
        }
        Some(format!(
            "Latest reported tokens: {} in / {} out",
            self.input
                .map(|value| value.to_string())
                .unwrap_or_else(|| "?".into()),
            self.output
                .map(|value| value.to_string())
                .unwrap_or_else(|| "?".into())
        ))
    }
}

fn notice_rows(message: &str, width: usize, wrap: bool) -> Vec<String> {
    if wrap {
        super::tool_view::wrap_call(message, width)
    } else {
        let line = single_line(message);
        if let Some((number, label)) = line
            .strip_prefix(RUNNING_MARKER)
            .and_then(|notice| notice.strip_prefix('#'))
            .and_then(|notice| notice.split_once(' '))
        {
            if let Some(fitted) =
                fit_tool_load_with_prefix(&format!("{RUNNING_MARKER}#{number} "), label, width)
            {
                return vec![fitted];
            }
        }
        vec![clipped(&line, width)]
    }
}

fn fit_tool_load_with_prefix(prefix: &str, label: &str, width: usize) -> Option<String> {
    let fitted = super::tool_view::fit_tool_load_label(label, width.checked_sub(prefix.width())?)?;
    Some(format!("{prefix}{fitted}"))
}

/// The activity line only shows free-form text when it starts with `Running`;
/// other values fall back to the spinner verb. OCR stages are free-form, so
/// they need this prefix to replace the verb instead of disappearing.
pub fn running_activity(message: &str) -> String {
    let message = message.trim();
    if message.is_empty() {
        "Working".into()
    } else if message.starts_with("Running") {
        message.to_owned()
    } else {
        format!("Running {message}")
    }
}

fn status_activity(activity: &str, width: usize) -> String {
    if let Some(label) = activity.strip_prefix("Working: ") {
        if let Some(fitted) = fit_tool_load_with_prefix("* Working: ", label, width)
            .or_else(|| fit_tool_load_with_prefix("* ", label, width))
            .or_else(|| super::tool_view::fit_tool_load_label(label, width))
        {
            return fitted;
        }
    }
    format!("* {activity}")
}

pub(super) fn single_line(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
pub(crate) fn tool_preview(name: &str, input: &Value) -> String {
    tool_preview_in_workspace(name, input, None)
}

fn show_call_arguments(name: &str) -> bool {
    matches!(name, "Bash" | "Grep" | "Glob" | "WebSearch" | "WebFetch")
}

/// The name the reference CLI shows for a tool.
pub(crate) fn display_name(name: &str) -> &str {
    match name {
        "WebFetch" => "Fetch",
        "WebSearch" => "Web Search",
        _ => name,
    }
}

/// `description | code or filepath`: a Python call should say what it is for
/// and what it runs. Flatten the full code into a single line (like Bash/SSH)
/// so the terminal renderer clips it to the viewport width with `(click to expand)`
/// and reveals the full multi-line script when expanded.
fn python_preview(input: &Value) -> Option<String> {
    let description = input["description"]
        .as_str()
        .map(single_line)
        .filter(|description| !description.is_empty());
    let detail = input["save_name"]
        .as_str()
        .map(single_line)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            input["code"]
                .as_str()
                .map(single_line)
                .filter(|code| !code.is_empty())
        });
    match (description, detail) {
        (Some(description), Some(detail)) => Some(format!("{description} | {detail}")),
        (Some(description), None) => Some(description),
        (None, Some(detail)) => Some(detail),
        (None, None) => None,
    }
}

pub(crate) fn tool_preview_in_workspace(name: &str, input: &Value, workspace: Option<&std::path::Path>) -> String {
    if name == "Restart" {
        return super::tool_view::restart_label(input);
    }
    if name == deepseek_code_core::tools::TOOL_LOAD_NAME {
        return tool_load_label(input, 80);
    }
    if let Some(label) = super::tool_view::mcp_call(name, input) { return label; }
    if let Some(label) = super::tool_view::batch_label(name, input, workspace, false) {
        return label;
    }
    let name = single_line(name);
    let preview = if name == "WebFetch" {
        input["url"].as_str().map(single_line)
    } else if name == "WebSearch" {
        input["query"].as_str().map(|query| format!("\"{}\"", single_line(query)))
    } else if name == "ContextSearch" {
        let mut parts = Vec::new();
        if let Some(query) = input["query"]
            .as_str()
            .map(single_line)
            .filter(|s| !s.is_empty())
        {
            parts.push(query);
        }
        if let Some(scope) = input["scope"]
            .as_str()
            .map(single_line)
            .filter(|s| !s.is_empty())
        {
            parts.push(scope);
        }
        if let Some(limit) = input["limit"].as_u64() {
            parts.push(limit.to_string());
        }
        (!parts.is_empty()).then(|| parts.join(","))
    } else if name == "Python" {
        python_preview(input)
    } else if name == "CompactContext" {
        input["keep"]
            .as_str()
            .map(single_line)
            .filter(|keep| !keep.is_empty())
    } else if name == "cua_js" {
        input["code"]
            .as_str()
            .map(single_line)
            .filter(|code| !code.is_empty())
    } else if name == "SSH" && input["command"].is_null() {
        // Managing connections: `save test`.
        let words: Vec<_> = ["action", "name"]
            .iter()
            .filter_map(|key| input[*key].as_str().map(single_line))
            .collect();
        (!words.is_empty()).then(|| words.join(" "))
    } else if name == "ImNotify" {
        let mut parts = Vec::new();
        if let Some(action) = input["action"].as_str().map(single_line).filter(|s| !s.is_empty()) {
            parts.push(action);
        }
        if let Some(ch) = input["channel"].as_str().map(single_line).filter(|s| !s.is_empty()) {
            parts.push(ch);
        }
        if let Some(acc) = input["account_id"].as_str().map(single_line).filter(|s| !s.is_empty()) {
            parts.push(acc);
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    } else if matches!(name.as_str(), "Bash" | "PowerShell" | "SSH") {
        input["command"].as_str().map(|cmd| {
            format!("{}{}", super::tool_view::command_prefix(&name, input), single_line(cmd))
        })
    } else {
        ["file_path", "path", "pattern", "agent_type", "operation", "prompt"]
            .iter()
            .find_map(|key| input[*key].as_str().map(|value| {
                if matches!(*key, "file_path" | "path") {
                    super::display_path::label(value, workspace)
                } else {
                    value.to_owned()
                }
            }))
            .map(|value| single_line(&value))
    };
    let name = display_name(&name);
    match preview {
        Some(preview) if !preview.is_empty() => format!("{name}: {preview}"),
        _ => name.to_owned(),
    }
}

pub(super) fn tool_load_label(input: &Value, arg_width: usize) -> String {
    let mut names = input["names"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(single_line)
        .filter(|name| !name.is_empty());
    let mut preview = names.by_ref().take(5).collect::<Vec<_>>().join(", ");
    if names.next().is_some() {
        preview.push_str(", …");
    }
    super::tool_view::fit_tool_load_label(
        &format!("ToolLoad({preview})"),
        arg_width + "ToolLoad()".len(),
    )
    .expect("ToolLoad preview has parentheses and room for an ellipsis")
}

pub(crate) fn tool_result_summary(
    name: &str,
    output: &str,
    failed: bool,
    elapsed: Option<Duration>,
) -> String {
    let status = if failed { "error" } else { "done" };
    let elapsed = elapsed
        .map(|value| format!(" · {:.1}s", value.as_secs_f64()))
        .unwrap_or_default();
    let mut result = format!("  {} · {status}{elapsed}", single_line(name));
    // Review findings are reported only through this tool, so show them in full.
    if name == "ReportFindings" && !failed {
        if let Some(content) = serde_json::from_str::<Value>(output).ok().and_then(|value| value["content"].as_str().map(str::to_owned)) {
            for line in content.lines() { result.push_str(&format!("\n    {line}")); }
        }
    }
    if name == "Agent" {
        if let Ok(value) = serde_json::from_str::<Value>(output) {
            if let Some(id) = value["session_id"].as_str() {
                result.push_str(&format!(" · session {}", clipped(&single_line(id), 50)));
            }
        }
    }
    result
}

impl Drop for TurnProgress {
    fn drop(&mut self) {
        self.clear();
    }
}

fn footer(elapsed: Duration, error: Option<&str>, time: &str) -> String {
    let status = match error {
        None => "done",
        Some(message)
            if {
                let lower = message.to_ascii_lowercase();
                lower.contains("interrupted") || lower.contains("cancelled")
            } =>
        {
            "interrupted"
        }
        Some(_) => "failed",
    };
    format!("✻ Worked for {} · {status} {time}", human_duration(elapsed))
}

pub(crate) fn human_duration(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds >= 3600 {
        format!(
            "{}h {}m {}s",
            seconds / 3600,
            seconds % 3600 / 60,
            seconds % 60
        )
    } else if seconds >= 60 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

fn colors_enabled(interactive_terminal: bool, no_color_present: bool) -> bool {
    interactive_terminal && !no_color_present
}

fn styled(text: &str, color: bool, code: &str) -> String {
    if color {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.into()
    }
}

fn clipped(text: &str, width: usize) -> String {
    super::input::editor::clip_cells(text, width).to_owned()
}

#[cfg(test)]
mod tests {
    #[test]
    fn ocr_activity_is_prefixed_so_the_status_line_shows_it() {
        assert_eq!(
            super::running_activity("Local OCR: detecting text 1/2"),
            "Running Local OCR: detecting text 1/2"
        );
        assert_eq!(
            super::running_activity("Running local OCR"),
            "Running local OCR"
        );
        assert_eq!(super::running_activity("  "), "Working");
    }

    #[test]
    fn tool_load_fallback_activity_shows_the_requested_names() {
        let mut progress = super::TurnProgress::new(false);
        progress.tool_started(
            "load",
            "ToolLoad",
            &serde_json::json!({"names":["Read","Grep"]}),
        );
        assert_eq!(progress.activity, "Working: ToolLoad(Read, Grep)");
    }

    #[test]
    fn tool_load_labels_show_names_and_bound_long_lists() {
        let input = serde_json::json!({"names": ["Read", "Grep"]});
        assert_eq!(
            super::tool_preview("ToolLoad", &input),
            "ToolLoad(Read, Grep)"
        );
        assert_eq!(
            super::super::tool_view::label("ToolLoad", &input, None),
            "ToolLoad(Read, Grep)"
        );
        let many =
            serde_json::json!({"names": ["Read", "Grep", "Glob", "Edit", "TaskGet", "ListDir"]});
        assert_eq!(
            super::tool_preview("ToolLoad", &many),
            "ToolLoad(Read, Grep, Glob, Edit, TaskGet, …)"
        );
        let long = serde_json::json!({"names": ["X".repeat(500)]});
        assert!(super::tool_preview("ToolLoad", &long).ends_with("…)"));
    }

    #[test]
    fn workspace_preview_changes_labels_only() {
        let workspace = std::env::temp_dir().join("preview workspace");
        let path = workspace.join("src").join("中文 file.rs");
        let input = serde_json::json!({"file_path":path});
        let original = input.clone();
        assert_eq!(super::tool_preview_in_workspace("Read", &input, Some(&workspace)), "Read: src/中文 file.rs");
        assert_eq!(input, original);
        let command = serde_json::json!({"command":format!("cat {}", path.display())});
        assert_eq!(super::tool_preview_in_workspace("Bash", &command, Some(&workspace)), super::tool_preview("Bash", &command));
        let external = serde_json::json!({"path":workspace.with_file_name("other").join("x.rs")});
        assert_eq!(super::tool_preview_in_workspace("Read", &external, Some(&workspace)), super::tool_preview("Read", &external));
    }
    use super::*;

    #[test]
    fn timer_refresh_only_repaints_status_without_scrolling_or_erasing_borders() {
        let previous = activity_frame("Sketching (1s)".into(), "Tip".into(), "ask", 60, 24, true);
        let mut next = previous.clone();
        next[1] = "Sketching (2s)".into();
        assert_eq!(
            refresh_frame(&previous, &next, false),
            "\x1b[?25l\r\x1b[6ASketching (2s)\x1b[K\x1b[6B\r\x1b[?25h"
        );
        let output = refresh_frame(&previous, &next, false);
        assert!(!output.contains('\n'));
        assert!(!output.contains("─"));
        assert!(!output.contains("\x1b[2K"));
        assert_eq!(refresh_frame(&next, &next, false), "");
    }

    #[test]
    fn shortened_status_erases_old_tail_after_replacement_and_restores_cursor() {
        let previous = vec!["Working on a long command".into(), "Tip".into()];
        let next = vec!["Done".into(), "Tip".into()];
        assert_eq!(
            refresh_frame(&previous, &next, false),
            "\x1b[?25l\r\x1b[1ADone\x1b[K\x1b[1B\r\x1b[?25h"
        );
    }

    #[test]
    fn resize_refresh_uses_only_reserved_visible_rows_and_no_line_feeds() {
        let previous = activity_frame("Working".into(), "Tip".into(), "ask", 60, 24, false);
        let next = activity_frame("Working".into(), "Tip".into(), "ask", 20, 2, false);
        let update = refresh_frame(&previous, &next, true);
        assert_eq!(update.matches("\x1b[K").count(), 2);
        assert!(!update.contains('\n'));
        assert!(!update.contains("\x1b[7A"));
        let tiny = activity_frame("W".into(), "T".into(), "ask", 1, 1, false);
        assert_eq!(tiny.len(), 1);
        assert!(!refresh_frame(&next, &tiny, true).contains("\x1b[1A"));
    }

    #[test]
    fn activity_layout_separates_prompt_status_tip_and_input_area() {
        let lines = activity_frame(
            "Sketching".into(),
            "  \u{23bf}  Tip: /help".into(),
            "plan",
            60,
            24,
            false,
        );
        assert_eq!(lines.len(), 8);
        assert_eq!(lines[0], "");
        assert_eq!(lines[1], "Sketching");
        assert!(lines[2].starts_with("  \u{23bf}  Tip:"));
        assert_eq!(lines[3], "");
        assert_eq!(lines[4], lines[6]);
        assert_eq!(lines[5], "› ");
        assert!(lines[7].contains("plan mode"));
        assert!(lines.iter().all(|line| !line.contains('\u{1b}')));
        assert_eq!(
            activity_frame("Working".into(), "Tip".into(), "ask", 20, 5, false).len(),
            2
        );
    }

    #[test]
    fn footer_never_reports_failures_as_success() {
        let duration = Duration::from_secs(2);
        assert_eq!(
            footer(duration, None, "5:51 PM"),
            "✻ Worked for 2s · done 5:51 PM"
        );
        assert!(footer(duration, Some("Interrupted"), "5:51 PM").contains("· interrupted"));
        assert!(
            footer(duration, Some("Turn stopped: cancelled"), "5:51 PM").contains("· interrupted")
        );
        assert!(footer(duration, Some("network failed"), "5:51 PM").contains("· failed"));
    }

    #[test]
    fn disabled_progress_stays_silent_through_all_states() {
        let mut progress = TurnProgress::new(false);
        progress.set_activity("Thinking");
        progress.tick();
        assert!(!progress.visible);
        progress.before_text("response");
        progress.set_activity("Working: Read");
        progress.finish(None);
        assert!(!progress.visible);
    }

    #[test]
    fn duration_formats_real_seconds_minutes_and_hours() {
        for (seconds, expected) in [
            (0, "0s"),
            (59, "59s"),
            (60, "1m 0s"),
            (368, "6m 8s"),
            (3599, "59m 59s"),
            (3600, "1h 0m 0s"),
            (3601, "1h 0m 1s"),
            (64909, "18h 1m 49s"),
        ] {
            assert_eq!(human_duration(Duration::from_secs(seconds)), expected);
        }
        assert_eq!(
            footer(Duration::from_secs(368), None, "6:06 PM"),
            "✻ Worked for 6m 8s · done 6:06 PM"
        );
    }

    #[test]
    fn no_color_and_redirected_output_disable_sgr_styling() {
        for (terminal, no_color) in [(false, false), (false, true), (true, true)] {
            let rendered = styled("footer", colors_enabled(terminal, no_color), "90");
            assert_eq!(rendered, "footer");
            assert!(!rendered.contains('\u{1b}'));
        }
        assert_eq!(
            styled("footer", colors_enabled(true, false), "90"),
            "\x1b[90mfooter\x1b[0m"
        );
    }

    #[test]
    fn status_never_wraps_on_narrow_or_unicode_terminals() {
        assert_eq!(clipped("Working: 搜索", 11), "Working: 搜");
        assert_eq!(clipped("Tip", 0), "");
    }

    #[test]
    fn tool_load_progress_clips_at_grapheme_boundaries() {
        for grapheme in ["界", "✈️", "👩🏽‍💻", "e\u{301}"] {
            let input = serde_json::json!({"names": [grapheme.repeat(90)]});
            let label = super::tool_load_label(&input, 80);
            let notice = format!("○ #1 {label}");
            for width in [1, 8, 16, 17, 32, 64] {
                let rows = super::notice_rows(&notice, width, false);
                assert_eq!(rows.len(), 1);
                assert!(rows[0].width() <= width, "{width}: {}", rows[0]);
                if width >= 16 {
                    let count = (width - 16) / grapheme.width();
                    assert_eq!(
                        rows[0],
                        format!("○ #1 ToolLoad({}…)", grapheme.repeat(count))
                    );
                }
            }
        }
    }

    #[test]
    fn narrow_fallback_activity_prioritizes_complete_tool_load_label() {
        let activity = "Working: ToolLoad(Read, Grep)";
        for (width, expected) in [
            (11, "ToolLoad(…)"),
            (13, "* ToolLoad(…)"),
            (19, "* ToolLoad(Read…)"),
            (22, "* Working: ToolLoad(…)"),
            (64, "* Working: ToolLoad(Read, Grep)"),
        ] {
            let row = status_activity(activity, width);
            assert_eq!(row, expected);
            assert!(row.width() <= width);
        }
        assert_eq!(status_activity("Working: Read", 19), "* Working: Read");
    }

    #[test]
    fn streamed_unicode_and_newlines_track_output_boundaries() {
        let mut progress = TurnProgress::new(false);
        progress.before_text("你好");
        assert!(progress.line_open);
        progress.before_text("");
        assert!(progress.line_open);
        progress.before_text("世界\n");
        assert!(!progress.line_open);
        progress.before_text("🙂");
        assert!(progress.line_open);
    }

    #[test]
    fn thinking_phase_is_cleared_when_tool_work_begins() {
        let mut progress = TurnProgress::new(false);
        progress.thinking();
        assert_eq!(progress.activity, "Sketching");
        assert_eq!(progress.phase, " thinking");
        progress.set_activity("Working: Read");
        assert_eq!(progress.phase, "");
    }

    #[test]
    fn usage_accepts_both_stream_and_result_measurements_without_summing_updates() {
        let mut usage = ReportedUsage::default();
        assert!(usage.summary().is_none());
        usage.update(
            &serde_json::json!({"input_tokens": 10, "input_including_cache": 42, "output":0}),
        );
        usage.update(&serde_json::json!({"output":12}));
        usage.update(&serde_json::json!({"output":12}));
        assert_eq!(
            usage.summary().unwrap(),
            "Latest reported tokens: 42 in / 12 out"
        );
        usage.update(&serde_json::json!({"input_including_cache":81, "output":17}));
        assert_eq!(
            usage.summary().unwrap(),
            "Latest reported tokens: 81 in / 17 out"
        );
        usage.update(&serde_json::json!({"input_tokens": -4, "output_tokens": "unknown"}));
        assert_eq!(usage.input, Some(81));
        assert_eq!(usage.output, Some(17));
    }

    #[test]
    fn tool_previews_are_bounded_single_lines_and_show_actual_bash_command() {
        assert_eq!(
            tool_preview(
                "Bash",
                &serde_json::json!({"command": "cargo test\n --locked"})
            ),
            "Bash: cargo test --locked"
        );
        assert_eq!(
            tool_preview(
                "Bash",
                &serde_json::json!({"command": "curl -H 'Authorization: Bearer abc'"})
            ),
            "Bash: curl -H 'Authorization: Bearer abc'"
        );
        let preview = tool_preview(
            "Read",
            &serde_json::json!({"file_path": "你好\u{1b}[2J\nfile"}),
        );
        assert!(!preview.contains('\u{1b}'));
        assert!(!preview.contains('\n'));
        assert_eq!(
            tool_preview(
                "Agent",
                &serde_json::json!({"prompt": "private task", "agent_type": "general"})
            ),
            "Agent: general"
        );
        assert_eq!(
            tool_preview(
                "CompactContext",
                &serde_json::json!({"keep": "Keep pending migration\nand tests"})
            ),
            "CompactContext: Keep pending migration and tests"
        );
        assert_eq!(
            super::super::tool_view::label(
                "CompactContext",
                &serde_json::json!({"keep": "Keep pending migration\nand tests"}),
                None,
            ),
            "CompactContext(Keep pending migration and tests)"
        );
        assert_eq!(
            tool_preview(
                "Python",
                &serde_json::json!({"code": "print(1)\nprint(2)", "description": "Inspect data"})
            ),
            "Python: Inspect data | print(1) print(2)"
        );
        assert_eq!(
            tool_preview(
                "Python",
                &serde_json::json!({"code": "print(1)", "save_name": "python/script/001.py"})
            ),
            "Python: python/script/001.py"
        );
        assert_eq!(
            tool_preview(
                "Python",
                &serde_json::json!({"code": "print(1)", "description": "Inspect data", "save_name": "python/script/001.py"})
            ),
            "Python: Inspect data | python/script/001.py"
        );
        assert_eq!(
            tool_preview("Python", &serde_json::json!({"code": "print(1)"})),
            "Python: print(1)"
        );
        assert_eq!(
            tool_preview(
                "Python",
                &serde_json::json!({
                    "description": "Sample cpu_usage 8 times to verify no false zeros",
                    "code": "import importlib.util, time\n\nvals = []"
                })
            ),
            "Python: Sample cpu_usage 8 times to verify no false zeros | import importlib.util, time vals = []"
        );
        assert_eq!(
            tool_preview("Python", &serde_json::json!({"code": "\n\n"})),
            "Python"
        );
    }

    #[test]
    fn tool_results_report_real_outcome_and_known_child_id_without_dumping_body() {
        let output = r#"{"session_id":"child-42","status":"completed","result":"large body"}"#;
        assert_eq!(
            tool_result_summary("Agent", output, false, Some(Duration::from_millis(1500))),
            "  Agent · done · 1.5s · session child-42"
        );
        assert_eq!(
            tool_result_summary("Bash", "secret command output", true, None),
            "  Bash · error"
        );
    }

    #[test]
    fn tool_lifecycle_is_silent_when_noninteractive_and_releases_timing_state() {
        let mut progress = TurnProgress::new(false);
        progress.tool_started("one", "Bash", &serde_json::json!({"command": "echo hi"}));
        assert_eq!(progress.tools.len(), 1);
        assert!(!progress.visible);
        progress.tool_finished("one", "Bash", &serde_json::json!({"command":"echo hi"}), "hi", false);
        assert!(progress.tools.is_empty());
        assert!(!progress.visible);
    }

    #[test]
    fn fallback_keeps_started_calls_above_streamed_text_and_prints_effective_input() {
        const CHILD: &str = "DCL_TEST_FALLBACK_MARKERS";
        if std::env::var_os(CHILD).is_some() {
            let mut progress = TurnProgress::new(false);
            progress.enabled = true;
            let mcp = "mcp__fixture__probe";
            let original = serde_json::json!({"q": "original"});
            let effective = serde_json::json!({"q": "effective"});
            progress.tool_started("mcp", mcp, &original);
            progress.before_text("Streamed text\n");
            eprintln!("Streamed text");
            progress.tool_finished("mcp", mcp, &effective, "ok", false);
            progress.tool_started(
                "bash",
                "Bash",
                &serde_json::json!({"command": "pwd", "description": "Show cwd"}),
            );
            progress.tool_finished("bash", "Bash", &serde_json::Value::Null, "ok", false);
            progress.clear();
            return;
        }

        // Capture the real fallback writes and replay the status-frame erases.
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(CHILD, "1")
            // Match the 100x40 vt100 parser even when the host console is wider.
            .env("DCL_TEST_GOLDEN_TRANSCRIPT", "1")
            .output()
            .unwrap();
        assert!(child.status.success());
        let output = String::from_utf8(child.stderr)
            .unwrap()
            .replace('\n', "\r\n");
        let mut terminal = vt100::Parser::new(40, 100, 0);
        terminal.process(output.as_bytes());
        let screen = terminal.screen().contents();
        let rows: Vec<_> = screen.lines().collect();
        let start = rows
            .iter()
            .position(|row| *row == r#"○ #1 mcp__fixture__probe({"q":"original"})"#)
            .unwrap();
        assert_eq!(rows[start + 1], "Streamed text");
        assert_eq!(
            rows[start + 2],
            r#"● #1 mcp__fixture__probe({"q":"effective"})"#
        );
        assert_eq!(screen.matches("● #1").count(), 1);
        assert!(screen.contains("○ #2 Bash(Show cwd,pwd)"), "{screen}");
        assert!(
            screen.contains("● #2 Bash(Show cwd,pwd) · done"),
            "{screen}"
        );
    }

    #[test]
    fn nested_agents_have_separate_lifetimes() {
        let mut progress = TurnProgress::new(false);
        progress.agent_progress("parent", "general", "started", None);
        progress.agent_progress("child", "reviewer", "started", None);
        progress.agent_progress("child", "reviewer", "running", Some("Read"));
        assert_eq!(progress.agents.len(), 2);
        progress.agent_progress("child", "reviewer", "completed", None);
        assert!(progress.agents.contains_key("parent"));
        assert!(!progress.agents.contains_key("child"));
        progress.agent_progress("parent", "general", "failed", None);
        assert!(progress.agents.is_empty());
        assert!(!progress.visible);
    }

    #[test]
    fn mirrored_tool_events_do_not_repeat_completion_or_reset_current_activity() {
        let mut progress = TurnProgress::new(false);
        let input = serde_json::json!({"file_path": "README.md"});
        progress.tool_started("read-1", "Read", &input);
        let started = progress.tools["read-1"];
        progress.tool_started("read-1", "Read", &input);
        assert_eq!(progress.tools["read-1"], started);
        progress.tool_finished("read-1", "Read", &input, "content", false);
        progress.tool_started("read-2", "Read", &input);
        progress.tool_finished("read-1", "Read", &input, "content", false);
        assert_eq!(progress.activity, "Working: Read");
        assert_eq!(progress.finished_tools.len(), 1);
        assert!(progress.tools.contains_key("read-2"));
        progress.tool_started("read-1", "Read", &input);
        assert!(!progress.tools.contains_key("read-1"));
    }
    #[test]
    fn changed_completion_preserves_latest_input_and_one_tool_count_in_fallback() {
        let mut progress = TurnProgress::new(false);
        let old = serde_json::json!({"file_path":"a.txt"});
        let revised = serde_json::json!({"file_path":"b.txt"});
        progress.tool_started("one", "Read", &old);
        progress.tool_finished("one", "Read", &old, "old", false);
        progress.tool_finished("one", "Other", &revised, "changed", true);
        assert_eq!(progress.finished_tools.len(), 1);
        assert_eq!(progress.finished_tools["one"], ("Other".into(), revised.clone(), "changed".into(), true));
        assert!(progress.tools.is_empty());
        progress.set_activity("Another task");
        progress.tool_finished("one", "Other", &revised, "changed", true);
        assert_eq!(progress.activity, "Another task");
    }

    #[test]
    fn missing_input_completion_keeps_the_start_input_and_does_not_repeat() {
        let mut progress = TurnProgress::new(false);
        let input = serde_json::json!({"command":"printf 'RICH'"});
        progress.tool_started("inv-1", "Bash", &input);
        progress.tool_finished("inv-1", "Bash", &serde_json::json!({}), "RICH", false);
        assert_eq!(progress.finished_tools.len(), 1);
        assert_eq!(progress.finished_tools["inv-1"].1, input);
        // A later mirrored completion with the missing input is the same call.
        progress.tool_finished("inv-1", "Bash", &serde_json::json!({}), "RICH", false);
        assert_eq!(progress.finished_tools.len(), 1);
        assert_eq!(progress.finished_tools["inv-1"].1, input);
    }

    #[test]
    fn distinct_occurrence_identities_get_distinct_numbers() {
        let mut progress = TurnProgress::new(false);
        for (index, id) in ["inv-scope-1", "inv-scope-2", "inv-scope-3"].iter().enumerate() {
            progress.tool_started(id, "Bash", &serde_json::json!({"command":format!("printf '{index}'")}));
            progress.tool_finished(id, "Bash", &serde_json::json!({"command":format!("printf '{index}'")}), "ok", false);
        }
        assert_eq!(progress.numbers["inv-scope-1"], 1);
        assert_eq!(progress.numbers["inv-scope-2"], 2);
        assert_eq!(progress.numbers["inv-scope-3"], 3);
        assert_eq!(progress.finished_tools.len(), 3);
    }

    #[test]
    fn reported_usage_metrics_suffix_formats_tok_per_sec_and_cache_percent() {
        let mut usage = ReportedUsage::default();
        assert_eq!(usage.metrics_suffix(Duration::from_secs(10)), "");
        usage.update(&serde_json::json!({
            "input_including_cache": 1000,
            "cache_read": 910,
            "output": 1335,
        }));
        assert_eq!(
            usage.metrics_suffix(Duration::from_secs(10)),
            " \u{b7} 133.5 tok/s \u{b7} cache 91%"
        );
        // Second request in the same turn resets output and accumulates.
        usage.update(&serde_json::json!({
            "input_including_cache": 1000,
            "cache_read": 890,
            "output": 665,
        }));
        assert_eq!(usage.total_output(), 2000);
        assert_eq!(usage.total_input(), 2000);
        assert_eq!(usage.total_cache_read(), 1800);
        assert_eq!(
            usage.metrics_suffix(Duration::from_secs(10)),
            " \u{b7} 200.0 tok/s \u{b7} cache 90%"
        );
    }

}

#[cfg(test)]
mod mcp_notice_tests {
    use super::*;

    #[test]
    fn fallback_wraps_full_mcp_name_and_all_arguments() {
        let input = serde_json::json!({"query": "中文🦀".repeat(150), "secondary": [1, false], "z": "tail"});
        let preview = tool_preview("mcp__docs__search", &input);
        for width in [20, 79] {
            let rows = notice_rows(&preview, width, true);
            let text = rows.concat();
            assert!(rows.len() > 1);
            assert!(text.contains(&format!("mcp__docs__search({input})")));
            assert!(rows
                .iter()
                .all(|row| unicode_width::UnicodeWidthStr::width(row.as_str()) <= width));
        }
    }
}
