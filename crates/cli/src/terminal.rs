//! CLI Module - Command line interface
//!
//! Provides CLI-specific functionality: input handling, output rendering,
//! initialization, and main entry point orchestration.

use serde::{Deserialize, Serialize};

static SCREEN_READER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Last completion status, retained for per-message persistence after the turn.
pub static TURN_COMPLETION: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
pub fn configure_accessibility(enabled: bool) {
    SCREEN_READER.store(enabled, std::sync::atomic::Ordering::Relaxed);
}
/// A draft put aside with ctrl+s, shared by the prompt and the input during
/// a turn; `true` once a prompt was sent and it should come back.
pub static STASH: std::sync::Mutex<(Option<String>, bool)> = std::sync::Mutex::new((None, false));
/// Text removed by Ctrl+U or Ctrl+K, pasted back by Ctrl+Y anywhere.
pub static KILLED: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// A draft for the next prompt, such as the message a rewind went back before.
pub static NEXT_DRAFT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Lines sent in the current session, recalled with Up. The prompt and the
/// input during a turn share them, so a line sent in one is found in the other.
static SENT_LINES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub fn sent_lines() -> Vec<String> {
    SENT_LINES.lock().unwrap_or_else(|error| error.into_inner()).clone()
}
pub fn set_sent_lines(lines: Vec<String>) {
    *SENT_LINES.lock().unwrap_or_else(|error| error.into_inner()) = lines;
}
pub fn remember_line(text: &str) {
    let mut lines = SENT_LINES.lock().unwrap_or_else(|error| error.into_inner());
    if !text.trim().is_empty() && lines.last().is_none_or(|last| last != text) {
        lines.push(text.to_owned());
    }
}

pub fn stash() -> std::sync::MutexGuard<'static, (Option<String>, bool)> {
    STASH.lock().unwrap_or_else(|error| error.into_inner())
}
pub fn killed() -> std::sync::MutexGuard<'static, String> {
    KILLED.lock().unwrap_or_else(|error| error.into_inner())
}

/// The screen row a finished turn's transcript ends on while its input box
/// stays on the bottom rows for the prompt that follows.
static HANDOFF: std::sync::Mutex<Option<u16>> = std::sync::Mutex::new(None);

/// Records a finished turn's input box left on screen for the next prompt.
pub fn hand_off(row: u16) {
    *HANDOFF.lock().unwrap_or_else(|error| error.into_inner()) = Some(row);
}
/// The prompt or the next turn redraws the input box in place.
pub fn take_handoff() -> Option<u16> {
    HANDOFF.lock().unwrap_or_else(|error| error.into_inner()).take()
}
/// Removes a handed-over input box before other output follows the turn.
pub fn release_handoff() {
    use std::io::{IsTerminal, Write};
    if let Some(row) = take_handoff() {
        let mut out = crate::terminal_output::stderr();
        if std::io::stderr().is_terminal() {
            let _ = write!(out, "\x1b[{};1H\x1b[J", row + 1);
            let _ = out.flush();
        }
    }
}

/// The cursor position reported by the terminal, or `NotConnected` when this
/// process is not driving it in raw mode. `crossterm::cursor::position` switches
/// `/dev/tty` into raw mode itself: from a background process group the kernel
/// answers with `SIGTTOU` and stops the process, which leaves a test runner
/// waiting forever, and without a terminal it waits for a report that never
/// arrives. Callers keep their own fallbacks for the missing row.
pub(crate) fn cursor_position() -> std::io::Result<(u16, u16)> {
    // Windows reports `Err` instead of `Ok(false)` when the handle is not a
    // console, so a failure to query raw mode means "not raw" on both platforms.
    let raw = crossterm::terminal::is_raw_mode_enabled().unwrap_or(false);
    cursor_position_when(raw)
}

/// The cursor row, or `fallback` when the terminal does not report it in
/// time (a busy, remote or multiplexed terminal can answer late). Drawing goes
/// on from the guess and the next full draw places the frame again, instead
/// of the prompt failing and ending the session.
pub(crate) fn cursor_row_or(fallback: u16) -> u16 {
    cursor_position().map_or(fallback, |(_, row)| row)
}

fn cursor_position_when(raw: bool) -> std::io::Result<(u16, u16)> {
    if !raw {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotConnected,
            "the cursor position needs the terminal in raw mode",
        ));
    }
    crossterm::cursor::position().map_err(crate::terminal_output::stdout_error)
}

/// Terminal columns and rows. A pty without a winsize (`script` creates one by
/// default) answers `TIOCGWINSZ` with `0x0`; that is as unusable as a missing
/// terminal, so callers get the documented 80×24 defaults instead of a zero
/// wrapping width.
pub(crate) fn size() -> (u16, u16) {
    measured_size().unwrap_or((80, 24))
}

pub(crate) fn measured_size() -> Option<(u16, u16)> {
    #[cfg(test)]
    if std::env::var_os("DCL_TEST_GOLDEN_TRANSCRIPT").is_some() {
        return Some((100, 40));
    }
    crossterm::terminal::size()
        .ok()
        .filter(|&(cols, rows)| cols > 0 && rows > 0)
}

/// Lines a mouse wheel notch scrolls in the transcript pager (/scroll-speed).
pub static SCROLL_SPEED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

/// Keep one fifth of the viewport visible when paging through text.
pub(super) fn page_step(viewport: usize) -> usize {
    (viewport.saturating_mul(4) / 5).max(1)
}

/// When this process started, for the session's wall-clock time in /cost.
pub static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Whether Ctrl+T shows the extra checklist at the idle, writable prompt.
pub static TODOS_VISIBLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) mod todos;

/// The todo list rows shown by ctrl+t: `☒` done, `☐` open; the item in
/// progress is marked as selected.
pub fn todo_rows(todos: &[(String, String)], width: usize) -> Vec<(String, bool, bool)> {
    if todos.is_empty() {
        return vec![("  No todos yet".to_owned(), true, false)];
    }
    todos
        .iter()
        .take(12)
        .map(|(content, status)| {
            let done = status == "completed";
            let marker = if done { "\u{2612}" } else { "\u{2610}" };
            let text: String = format!("  {marker} {content}").chars().filter(|ch| !ch.is_control()).collect();
            (crate::terminal::input::editor::clipped(&text, width), done, status == "in_progress")
        })
        .collect()
}

pub fn screen_reader() -> bool {
    SCREEN_READER.load(std::sync::atomic::Ordering::Relaxed)
}
/// A path with the home directory shortened to `~`, for display.
pub fn home_path(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    let display = deepseek_code_core::fs::display_paths(&raw);
    let path = std::path::Path::new(display.as_ref());
    match dirs::home_dir().and_then(|home| path.strip_prefix(home).ok().map(std::path::Path::to_path_buf)) {
        Some(relative) if relative.as_os_str().is_empty() => "~".to_owned(),
        Some(relative) => format!("~{}{}", std::path::MAIN_SEPARATOR, relative.display()),
        None => display.into_owned(),
    }
}

/// The startup header, as in the reference CLI: product and version, the
/// model, and the workspace with the home directory shortened to `~`.
pub fn banner(model: &str, workspace: &std::path::Path) -> String {
    let path = home_path(workspace);
    let model: String = model.chars().filter(|ch| !ch.is_control()).collect();
    let path: String = path.chars().filter(|ch| !ch.is_control()).collect();
    let title = format!("DeepSeek Code v{}", env!("CARGO_PKG_VERSION"));
    if screen_reader() || std::env::var_os("NO_COLOR").is_some() {
        return format!("{title}\n{model}\n{path}\n");
    }
    use crossterm::style::{Attribute, ResetColor, SetAttribute, SetForegroundColor};
    let accent = SetForegroundColor(style::accent());
    let muted = SetForegroundColor(style::muted());
    format!(
        " {accent}\u{273b}{ResetColor} {}{title}{}\n   {muted}{model} \u{b7} /help for commands{ResetColor}\n   {muted}{path}{ResetColor}\n",
        SetAttribute(Attribute::Bold),
        SetAttribute(Attribute::Reset),
    )
}

/// Startup reminder message shown when independent web search is missing any
/// required field (`base_url`, `model`, or `api_key`).
pub const WEB_SEARCH_STARTUP_REMINDER: &str =
    "Web search not configured \u{b7} run /search-config to set up DeepSeek, OpenAI, or Anthropic";

/// Wraps a comma-separated list of names into lines of at most `max_width`
/// characters, prefixing the first line with `first_prefix` and continuation
/// lines with `cont_prefix`.
fn wrap_comma_names(
    names: &[String],
    first_prefix: &str,
    cont_prefix: &str,
    max_width: usize,
) -> Vec<String> {
    let limit = max_width.max(first_prefix.len() + 12);
    let mut lines = Vec::new();
    let mut current = String::new();
    for (idx, raw) in names.iter().enumerate() {
        let name: String = raw.chars().filter(|ch| !ch.is_control()).collect();
        if name.is_empty() {
            continue;
        }
        let sep = if idx + 1 < names.len() { ", " } else { "" };
        let token = format!("{name}{sep}");
        let prefix = if lines.is_empty() {
            first_prefix
        } else {
            cont_prefix
        };
        if current.is_empty() {
            current.push_str(prefix);
            current.push_str(&token);
        } else if current.chars().count() + token.chars().count() <= limit {
            current.push_str(&token);
        } else {
            lines.push(current.trim_end().to_owned());
            current = format!("{cont_prefix}{token}");
        }
    }
    if !current.is_empty() {
        lines.push(current.trim_end().to_owned());
    }
    lines
}

/// Formats the startup MCP and Skills summary printed below the welcome banner
/// and above `System Reminder`. Always displays both counts using symmetrical
/// singular/plural labels (`1 mcp loaded` / `0 mcps loaded` / `2 mcps loaded`,
/// `1 skill loaded` / `0 skills loaded` / `8 skills loaded`) and lists all
/// loaded names comma-separated with automatic line wrapping.
pub fn startup_loaded_summary(mcps: &[String], skills: &[String], width: usize) -> String {
    let mcp_heading = if mcps.len() == 1 {
        "1 mcp loaded".to_owned()
    } else {
        format!("{} mcps loaded", mcps.len())
    };
    let skill_heading = if skills.len() == 1 {
        "1 skill loaded".to_owned()
    } else {
        format!("{} skills loaded", skills.len())
    };
    let plain = screen_reader() || std::env::var_os("NO_COLOR").is_some();
    let format_section = |heading: &str, items: &[String]| -> String {
        if plain {
            let mut out = format!("{heading}\n");
            for line in wrap_comma_names(items, "- ", "  ", width) {
                out.push_str(&line);
                out.push('\n');
            }
            return out;
        }
        use crossterm::style::{Attribute, ResetColor, SetAttribute, SetForegroundColor};
        let muted = SetForegroundColor(style::muted());
        let mut out = format!(
            " {}{heading}{}\n",
            SetAttribute(Attribute::Bold),
            SetAttribute(Attribute::Reset),
        );
        for line in wrap_comma_names(items, " - ", "   ", width) {
            out.push_str(&format!("{muted}{line}{ResetColor}\n"));
        }
        out
    };
    format!(
        "{}\n{}",
        format_section(&mcp_heading, mcps),
        format_section(&skill_heading, skills),
    )
}

/// Formats one or more startup `System Reminder` bullet lines printed below
/// the interactive welcome banner.
pub fn startup_system_reminder(items: &[&str]) -> Option<String> {
    let items: Vec<&str> = items
        .iter()
        .copied()
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .collect();
    if items.is_empty() {
        return None;
    }
    if screen_reader() || std::env::var_os("NO_COLOR").is_some() {
        let mut out = String::from("System Reminder\n");
        for item in items {
            out.push_str("- ");
            out.push_str(item);
            out.push('\n');
        }
        return Some(out);
    }
    use crossterm::style::{Attribute, ResetColor, SetAttribute, SetForegroundColor};
    let accent = SetForegroundColor(style::accent());
    let muted = SetForegroundColor(style::muted());
    let mut out = format!(
        " {accent}{}System Reminder{}{ResetColor}\n",
        SetAttribute(Attribute::Bold),
        SetAttribute(Attribute::Reset),
    );
    for item in items {
        out.push_str(&format!(" {muted}- {item}{ResetColor}\n"));
    }
    Some(out)
}

/// Returns the startup `System Reminder` block when web search is missing any
/// of `base_url`, `model`, or `api_key`.
pub fn web_search_startup_reminder(
    search: &deepseek_code_core::config::DeepSeekSearchConfig,
) -> Option<String> {
    (!search.is_configured())
        .then(|| startup_system_reminder(&[WEB_SEARCH_STARTUP_REMINDER]))
        .flatten()
}

/// The startup `System Reminder` block: the web search reminder when it is
/// not configured, and a warning when the sandbox cannot run here.
pub fn startup_reminder(
    search: &deepseek_code_core::config::DeepSeekSearchConfig,
    sandbox_warning: Option<String>,
) -> Option<String> {
    let mut items = Vec::new();
    if !search.is_configured() {
        items.push(WEB_SEARCH_STARTUP_REMINDER.to_owned());
    }
    items.extend(sandbox_warning);
    startup_system_reminder(&items.iter().map(String::as_str).collect::<Vec<_>>())
}

/// The input prompt marker: the reference CLI's `❯`, or `>` for screen
/// readers and dumb terminals.
pub fn prompt_glyph() -> &'static str {
    if screen_reader() || std::env::var("TERM").as_deref() == Ok("dumb") {
        ">"
    } else {
        "\u{276f}"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliConfig {
    pub verbose: bool,
    pub quiet: bool,
    pub output_format: OutputFormat,
    pub no_color: bool,
}

impl Default for CliConfig {
    fn default() -> Self {
        Self {
            verbose: false,
            quiet: false,
            output_format: OutputFormat::Pretty,
            no_color: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum OutputFormat {
    Pretty,
    Compact,
    Json,
    Markdown,
}

pub mod input;
pub mod progress;
pub mod prompt_display;
pub mod live;
pub(crate) mod subagents;
pub(crate) mod agent_transcript;
pub(crate) mod paste_input;
pub mod change_view;
pub mod question_menu;
pub mod tool_view;
pub mod transcript_pager;
pub mod title;
pub mod picker;
pub mod plan_view;
pub mod tips;
pub mod markdown;
pub mod vim;
mod display_path;
mod file_review;
pub(crate) mod scrollback;
mod corner_badge;
pub(crate) mod mouse_selection;
mod pinned_prompt;
pub(crate) mod presentation;
pub mod style;
pub mod status_bar;
pub mod statusline_picker;
pub(crate) mod shortcuts;
pub mod screen_mode;

/// Assemble prompts without creating another stdin reader. Explicit multiline
/// mode treats slash commands as literal text until /end or /cancel.
pub mod prompt {
    #[derive(Debug, PartialEq)]
    pub enum Input {
        Pending,
        Cancelled,
        Command(String),
        Prompt(String),
    }

    #[derive(Default)]
    pub struct Composer {
        lines: Vec<String>,
        multiline: bool,
    }

    impl Composer {
        pub fn is_pending(&self) -> bool {
            self.multiline || !self.lines.is_empty()
        }

        pub fn cancel(&mut self) {
            self.lines.clear();
            self.multiline = false;
        }

        pub fn push(&mut self, line: String) -> Input {
            if self.is_pending() && line.trim() == "/cancel" {
                self.cancel();
                return Input::Cancelled;
            }
            if self.multiline {
                if line.trim() == "/end" {
                    self.multiline = false;
                    return Input::Prompt(std::mem::take(&mut self.lines).join("\n"));
                }
                self.lines.push(line);
                return Input::Pending;
            }
            if !self.is_pending() && line.trim() == "/multiline" {
                self.multiline = true;
                return Input::Pending;
            }
            // An odd number of trailing backslashes continues the prompt;
            // pairs remain literal so Windows paths can be entered unchanged.
            let trailing = line.chars().rev().take_while(|c| *c == '\\').count();
            if trailing % 2 == 1 {
                self.lines.push(line[..line.len() - 1].to_owned());
                return Input::Pending;
            }
            if !self.lines.is_empty() {
                self.lines.push(line);
                return Input::Prompt(std::mem::take(&mut self.lines).join("\n"));
            }
            Input::Command(line)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn multiline_preserves_whitespace_and_literal_commands() {
            let mut composer = Composer::default();
            assert_eq!(composer.push("/multiline".into()), Input::Pending);
            for line in ["  code  ", "", "/exit"] {
                assert_eq!(composer.push(line.into()), Input::Pending);
            }
            assert_eq!(
                composer.push("/end".into()),
                Input::Prompt("  code  \n\n/exit".into())
            );
            assert!(!composer.is_pending());
        }

        #[test]
        fn continuation_and_cancellation_reset_state() {
            let mut composer = Composer::default();
            assert_eq!(composer.push("first\\".into()), Input::Pending);
            assert_eq!(
                composer.push("second".into()),
                Input::Prompt("first\nsecond".into())
            );
            assert_eq!(composer.push("discard\\".into()), Input::Pending);
            assert_eq!(composer.push("/cancel".into()), Input::Cancelled);
            assert_eq!(
                composer.push("hello".into()),
                Input::Command("hello".into())
            );
            composer.push("/multiline".into());
            composer.cancel();
            assert!(!composer.is_pending());
        }

        #[test]
        fn double_backslash_is_literal() {
            let mut composer = Composer::default();
            assert_eq!(
                composer.push("path\\\\".into()),
                Input::Command("path\\\\".into())
            );
        }
    }
}

pub mod render {
    use super::OutputFormat;

    pub struct Renderer {
        format: OutputFormat,
        no_color: bool,
    }

    impl Default for Renderer {
        fn default() -> Self {
            Self::new(OutputFormat::Pretty, false)
        }
    }

    impl Renderer {
        pub fn new(format: OutputFormat, no_color: bool) -> Self {
            Self { format, no_color }
        }

        pub fn render(&self, content: &str) -> String {
            match self.format {
                OutputFormat::Json => self.render_json(content),
                OutputFormat::Compact | OutputFormat::Markdown => content.to_string(),
                _ => self.render_pretty(content),
            }
        }

        fn render_pretty(&self, content: &str) -> String {
            if self.no_color {
                content.to_string()
            } else {
                format!("\x1b[1;34m{}\x1b[0m", content)
            }
        }

        fn render_json(&self, content: &str) -> String {
            serde_json::to_string_pretty(&serde_json::json!({
                "output": content
            }))
            .unwrap_or_else(|_| content.to_string())
        }
    }
}

pub mod init {
    use std::path::Path;

    pub fn ensure_directories(base_path: &Path) -> std::io::Result<()> {
        let dirs = [
            ".claude",
            ".claude/sessions",
            ".claude/logs",
            ".claude/plugins",
        ];

        for dir in &dirs {
            let path = base_path.join(dir);
            if !path.exists() {
                std::fs::create_dir_all(&path)?;
            }
        }

        Ok(())
    }
}

#[path = "terminal/answer_input.rs"]
mod answer_input;

/// Writes local UI output and retains the same rows for mouse selection.
/// This cache is never appended to model conversation messages.
pub(crate) fn print_recorded(text: &str) -> std::io::Result<()> {
    print_local(text, true)
}

/// Each supplied row has already been laid out at the terminal width.
pub(crate) fn print_recorded_rows(text: &str) -> std::io::Result<()> {
    print_local(text, false)
}

/// Writes a queued user prompt in the standard `❯ ...` format and retains the
/// exact rows in scrollback, matching `TerminalInput::frontend_prompt`.
pub(crate) fn print_recorded_prompt(text: &str) -> std::io::Result<()> {
    use std::io::{IsTerminal, Write};
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        return Ok(());
    }
    release_handoff();
    let mut history = scrollback::Scrollback::handoff();
    let mut out = crate::terminal_output::stderr_locked();
    prompt_display::write_recorded(
        &mut out,
        &mut history,
        text,
        size().0.saturating_sub(1) as usize,
        crossterm::terminal::is_raw_mode_enabled().unwrap_or(false),
    )?;
    out.flush()
}

fn print_local(text: &str, wrap: bool) -> std::io::Result<()> {
    use std::io::Write;
    let text = deepseek_code_core::fs::display_paths(text);
    release_handoff();
    let mut history = scrollback::Scrollback::take();
    let mut out = crate::terminal_output::stderr_locked();
    // A console probe can fail when stderr is redirected; plain lines remain
    // readable, so only the newline choice changes.
    let raw = crossterm::terminal::is_raw_mode_enabled().unwrap_or(false);
    let newline = if raw { "\r\n" } else { "\n" };
    let width = (size().0.saturating_sub(1) as usize).max(1);
    for row in text.lines() {
        if !wrap || row.is_empty() {
            writeln_recorded(&mut out, &mut history, row, newline)?;
        } else {
            for wrapped in history.push_flow(row, "", "", width) {
                write!(out, "{wrapped}{newline}")?;
            }
        }
    }
    out.flush()?;
    history.save();
    Ok(())
}

/// Serialize clipboard controls with the renderer's complete frames. In
/// particular, never let formatting an OSC interleave with the live renderer.
pub(crate) fn write_clipboard(sequence: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut out = crate::terminal_output::stderr_locked();
    out.write_all(sequence.as_bytes())?;
    out.flush()
}

fn writeln_recorded(
    out: &mut impl std::io::Write,
    history: &mut scrollback::Scrollback,
    row: &str,
    newline: &str,
) -> std::io::Result<()> {
    write!(out, "{row}{newline}")?;
    history.push(row.to_owned(), None);
    Ok(())
}

#[cfg(test)]
mod cursor_tests {
    /// An unreadable cursor row yields the caller's guess instead of an error
    /// that would end the prompt (and the session) after a late terminal reply.
    #[test]
    fn unreadable_cursor_row_falls_back_to_the_guess() {
        if !crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
            assert_eq!(super::cursor_row_or(7), 7);
        }
    }

    /// Tests never enable raw mode; a cursor query now fails instead of
    /// switching the controlling terminal into raw mode and stopping the
    /// process from a background process group with `SIGTTOU`.
    #[test]
    fn cursor_position_is_unavailable_without_raw_mode() {
        assert_eq!(
            super::cursor_position_when(false).unwrap_err().kind(),
            std::io::ErrorKind::NotConnected
        );
        // When the test runner's host console itself is not already in raw mode,
        // verify the live wrapper rejects cursor queries without toggling raw mode.
        if !crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
            assert_eq!(
                super::cursor_position().unwrap_err().kind(),
                std::io::ErrorKind::NotConnected
            );
        }
    }
}

#[cfg(test)]
mod command_output_tests {
    #[test]
    fn output_rows_match_selection_history_including_blank_lines() {
        let mut history = super::scrollback::Scrollback::default();
        let mut output = Vec::new();
        for row in ["Language servers", "Python: pylsp", "", "TypeScript: available"] {
            super::writeln_recorded(&mut output, &mut history, row, "\r\n").unwrap();
        }
        assert_eq!(String::from_utf8(output).unwrap(), history.all().join("\r\n") + "\r\n");
        assert_eq!(history.all().len(), 4);
    }
}

#[cfg(test)]
mod startup_reminder_tests {
    use super::{web_search_startup_reminder, WEB_SEARCH_STARTUP_REMINDER};
    use deepseek_code_core::config::DeepSeekSearchConfig;

    #[test]
    fn web_search_reminder_triggers_when_url_model_or_key_is_missing() {
        let default = DeepSeekSearchConfig::default();
        let reminder = web_search_startup_reminder(&default).expect("missing api_key");
        assert!(reminder.contains("System Reminder"), "{reminder}");
        assert!(
            reminder.contains(&format!("- {WEB_SEARCH_STARTUP_REMINDER}")),
            "{reminder}"
        );

        let mut complete = default.clone();
        complete.api_key = "sk-search".into();
        assert!(web_search_startup_reminder(&complete).is_none());
        assert!(super::startup_reminder(&complete, None).is_none());
        let warned = super::startup_reminder(&complete, Some("Sandbox not active".into())).unwrap();
        assert!(warned.contains("- Sandbox not active") && !warned.contains(WEB_SEARCH_STARTUP_REMINDER));

        let mut missing_url = complete.clone();
        missing_url.base_url = "  ".into();
        assert!(web_search_startup_reminder(&missing_url).is_some());

        let mut missing_model = complete.clone();
        missing_model.model.clear();
        assert!(web_search_startup_reminder(&missing_model).is_some());
    }

    #[test]
    fn startup_loaded_summary_uses_singular_plural_and_wraps_all_names() {
        let zero = super::startup_loaded_summary(&[], &[], 80);
        assert!(zero.contains("0 mcps loaded"), "{zero}");
        assert!(zero.contains("0 skills loaded"), "{zero}");
        assert!(
            !zero.contains("- "),
            "empty lists should have no bullet line: {zero}"
        );

        let one = super::startup_loaded_summary(&["filesystem".into()], &["dc-docs".into()], 80);
        assert!(one.contains("1 mcp loaded"), "{one}");
        assert!(one.contains("- filesystem"), "{one}");
        assert!(one.contains("1 skill loaded"), "{one}");
        assert!(one.contains("- dc-docs"), "{one}");

        let many_skills: Vec<String> = (1..=8).map(|i| format!("skill-name-{i}")).collect();
        let multi = super::startup_loaded_summary(
            &["filesystem".into(), "browser".into()],
            &many_skills,
            40,
        );
        assert!(multi.contains("2 mcps loaded"), "{multi}");
        assert!(multi.contains("filesystem, browser"), "{multi}");
        assert!(multi.contains("8 skills loaded"), "{multi}");
        for name in &many_skills {
            assert!(multi.contains(name), "missing {name} in:\n{multi}");
        }
        assert!(
            multi.lines().count() > 6,
            "narrow width should wrap skills across multiple lines:\n{multi}"
        );
    }
}
