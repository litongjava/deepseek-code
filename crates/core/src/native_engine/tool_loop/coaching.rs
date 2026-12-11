//! Reminders that steer the model away from wasteful tool calls.
use super::*;

pub(super) fn is_foreground_bash_call(name: &str, input: &Value) -> bool {
    name == "Bash" && input["run_in_background"] != true && input["detach"] != true
}

pub(super) fn count_foreground_bash_calls(calls: &[PendingToolCall]) -> usize {
    calls
        .iter()
        .filter(|call| is_foreground_bash_call(&call.name, &call.input))
        .count()
}

/// Whether a call is a foreground `Bash` that only reads or searches files.
pub(super) fn is_read_only_bash_call(name: &str, input: &Value) -> bool {
    is_foreground_bash_call(name, input)
        && input["command"]
            .as_str()
            .is_some_and(crate::tools::is_pure_shell_read_or_search)
}

/// Ways the model can read and search files other than one shell command per
/// turn; the shell coaching notices only name the ones it can actually use.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct ReadAlternatives {
    /// The `Read`, `Grep` and `Glob` tools are enabled or loadable.
    pub(super) tools: bool,
    /// `dc-read`, `rg` and `dc-glob` are available inside the shell.
    pub(super) shell: bool,
}

impl ReadAlternatives {
    fn phrase(self) -> Option<&'static str> {
        match (self.tools, self.shell) {
            (true, true) => Some(
                "use parallel `Read`/`Grep`/`Glob` calls, or chain `dc-read`/`rg`/`dc-glob` in one Bash call",
            ),
            (true, false) => Some("use parallel `Read`/`Grep`/`Glob` calls"),
            (false, true) => Some("chain `dc-read`/`rg`/`dc-glob` in one Bash call"),
            (false, false) => None,
        }
    }
}

/// The shape of one tool-calling turn's foreground shell work, recorded by the
/// tool loop and turned into at most one shell coaching notice.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct ShellTurn {
    /// Tool calls in the turn, of any kind.
    pub(super) calls: usize,
    pub(super) foreground_bash: usize,
    /// Foreground `Bash` calls that only read or search files.
    pub(super) read_only_bash: usize,
    pub(super) alternatives: ReadAlternatives,
}

impl ShellTurn {
    /// `alternatives` is only consulted when a read-only command ran, the
    /// only case whose notices name them.
    pub(super) fn of(
        calls: &[PendingToolCall],
        alternatives: impl FnOnce() -> ReadAlternatives,
    ) -> Self {
        let read_only_bash = calls
            .iter()
            .filter(|call| is_read_only_bash_call(&call.name, &call.input))
            .count();
        Self {
            calls: calls.len(),
            foreground_bash: count_foreground_bash_calls(calls),
            read_only_bash,
            alternatives: if read_only_bash > 0 {
                alternatives()
            } else {
                ReadAlternatives::default()
            },
        }
    }

    fn single_read_only_bash(&self) -> bool {
        self.calls == 1 && self.read_only_bash == 1
    }
}

/// Consecutive turns, each only one read-only foreground `Bash`, before the
/// serial notice. Fewer would flag ordinary look-then-act sequences.
const SERIAL_READ_ONLY_TURNS: usize = 3;

const BASH_BATCH_COACHING_TEXT: &str = "\
This turn split shell work across several Bash calls, which run one after another anyway. Chain related commands in one Bash call (`&&` stops at the first failure, `;` keeps going).";

fn format_serial_read_only_coaching(alternatives: ReadAlternatives) -> String {
    let how = alternatives
        .phrase()
        .unwrap_or("chain them in one Bash call with `&&`");
    format!(
        "Several read-only shell commands ran one per turn. When the next reads are already known, issue them together: {how}. A command that needs the previous output can stay a separate call."
    )
}

fn format_read_only_coaching(alternatives: ReadAlternatives) -> Option<String> {
    let how = alternatives.phrase()?;
    Some(format!(
        "Bash was used only to read or search files (cat/sed/grep/find). For that, {how}."
    ))
}

fn missing_command_name(line: &str) -> Option<&str> {
    let line = line.trim();
    let name = line.strip_prefix("error: command not found: ")
        .or_else(|| line.strip_prefix("command not found: "))
        .or_else(|| line.strip_suffix(": command not found")?.rsplit_once(": ").map(|(_, name)| name))?;
    // Interpolate only plain program names from untrusted stderr.
    (!name.is_empty() && name.len() <= 255 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))).then_some(name)
}

/// Number of subsequent tool-using turns to skip after emitting an ephemeral
/// `<system-reminder>` Bash coaching message for a given category.
const BASH_COACHING_COOLDOWN_TURNS: usize = 4;

const FOREGROUND_SLEEP_COACHING_TEXT: &str = "\
Do NOT poll with foreground `sleep` or `for`/`while` wait loops.\n\
- Start long-running services that must survive across calls (dev server, backend, browser/local daemon) with `Bash` `detach: true`.\n\
- For finite long commands, use `Bash` `run_in_background: true` and continue other work or end your turn — you will be notified automatically on completion (only call non-blocking `TaskGet` if you need intermediate output or suspect a stall).";

const INLINE_PYTHON_COACHING_TEXT: &str = "\
Prefer the dedicated `Python` tool over `Bash` heredocs (`python - <<'EOF'`) or `python -c` for inline Python snippets and data inspection. If `Python` is on-demand, load it first with `ToolLoad({\"names\":[\"Python\"]})`.";

const WRAPPED_POWERSHELL_COACHING_TEXT: &str = "\
You are invoking `powershell`/`pwsh` inside the Bash shell. Pass `shell: \"powershell\"` (or `\"pwsh\"`) directly on the `Bash` tool and write native PowerShell in `command` without a `powershell -NoProfile -Command` wrapper or Unix pipes:\n\
- Bad:  `shell: \"bash\"` with `powershell -NoProfile -Command \"Get-Process\" 2>&1 | head -40`\n\
- Good: `shell: \"powershell\"` with `Get-Process | Select-Object -First 40`";

const NESTED_POWERSHELL_COACHING_TEXT: &str = "\
`shell` is already set to `\"powershell\"`/`\"pwsh\"`, so `command` runs directly in PowerShell. Do NOT wrap it in `powershell -NoProfile -Command \"...\"` or pipe to Unix `head`: strip the outer `powershell ... -Command` wrapper and use native PowerShell (e.g. `Get-Process | Select-Object -First 40`).";

const REDUNDANT_POWERSHELL_UTF8_COACHING_TEXT: &str = "\
PowerShell already configures UTF-8 input/output encoding (`$OutputEncoding`, `[Console]::InputEncoding`, `[Console]::OutputEncoding`, `$PSDefaultParameterValues['*:Encoding'] = 'utf8'`) automatically before every command. Do NOT prepend `[Console]::OutputEncoding = [Text.Encoding]::UTF8;` or `$OutputEncoding = ...` — write the command directly.";

const STANDALONE_GREP_COACHING_TEXT: &str = "\
Prefer the dedicated `Grep` tool over standalone `Bash` `grep` calls: `Grep` runs in parallel in one turn, respects `.gitignore` automatically (much faster), and supports `glob` (e.g. `\"*.ts *.vue *.json\"`, space-separated), `output_mode`, and `head_limit`.";

const MULTI_SINGLE_READ_COACHING_TEXT: &str = "\
Read multiple files in a single `Read` call using `files` instead of issuing multiple single-file `Read` calls, e.g. `Read({\"files\":[{\"file_path\":\"a.ts\",\"offset\":1,\"limit\":120},{\"file_path\":\"b.ts\"}]})`.";

const MULTI_SINGLE_GREP_COACHING_TEXT: &str =
    "Put independent searches in one `Grep` call using `searches`; results are grouped in request order.";

#[derive(Debug, Default)]
struct BatchReminder {
    consecutive: usize,
    cooldown: usize,
}

impl BatchReminder {
    fn triggered(&mut self, calls: usize) -> bool {
        self.consecutive = if calls == 1 { self.consecutive + 1 } else { 0 };
        let triggered = calls >= 2 || self.consecutive == 3;
        if triggered {
            self.consecutive = 0;
        }
        if self.cooldown > 0 {
            self.cooldown -= 1;
            return false;
        }
        if triggered {
            self.cooldown = BASH_COACHING_COOLDOWN_TURNS;
        }
        triggered
    }
}

const MULTI_SAME_FILE_EDIT_COACHING_TEXT: &str = "\
Combine multiple changes to the same file into a single `Edit` call using `edits` instead of issuing separate `Edit` calls, e.g. `Edit({\"file_path\":\"a.vue\",\"edits\":[{\"old_string\":\"...\",\"new_string\":\"...\"},{\"old_string\":\"...\",\"new_string\":\"...\"}]})`.";

#[derive(Debug, Default)]
pub(super) struct BashCoachingState {
    missing_commands: std::collections::HashSet<String>,
    redundant_cd_cooldown: usize,
    foreground_sleep_cooldown: usize,
    inline_python_count: usize,
    inline_python_cooldown: usize,
    wrapped_powershell_count: usize,
    wrapped_powershell_cooldown: usize,
    nested_powershell_pending: bool,
    nested_powershell_cooldown: usize,
    redundant_ps_utf8_pending: bool,
    redundant_ps_utf8_cooldown: usize,
    standalone_grep_count: usize,
    standalone_grep_cooldown: usize,
    read_batch: BatchReminder,
    grep_batch: BatchReminder,
    single_greps: usize,
    last_single_edit_target: Option<String>,
    multi_same_file_edit_cooldown: usize,
    db_cli_cooldown: usize,
    shell_turn_pending: Option<ShellTurn>,
    consecutive_read_only_bash_turns: usize,
    serial_bash_cooldown: usize,
    batch_bash_cooldown: usize,
    read_only_bash_count: usize,
    read_only_bash_cooldown: usize,
}

impl BashCoachingState {
    /// Only a failed shell result's stderr, never its command or stdout,
    /// can produce an installation reminder.
    pub(super) fn append_missing_command_notice(
        &mut self,
        error: &str,
        session: Option<&crate::db::session_store::SessionDb>,
        output: &mut String,
    ) {
        if !error.contains("command not found") {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(error) else { return };
        let Some(stderr) = value["stderr"].as_str() else { return };
        for name in stderr.lines().filter_map(missing_command_name) {
            // Use the shell that actually ran this call, not the session default:
            // an explicit external shell has no access to Brush's built-in rg.
            if name == "rg" && value["shell"] == "brush" {
                continue;
            }
            if !self.missing_commands.insert(name.to_owned()) {
                continue;
            }
            if let Some(session) = session {
                use crate::db::session_store::settings::MISSING_COMMAND_NOTICES;
                let first = session.write(|w| {
                    let mut seen = w.setting(MISSING_COMMAND_NOTICES)?.unwrap_or_default();
                    let first = seen.insert(name.to_owned());
                    if first {
                        w.set_setting(MISSING_COMMAND_NOTICES, &seen)?;
                    }
                    Ok(first)
                });
                if matches!(first, Ok(false)) {
                    continue;
                }
            }
            output.push_str(&format!("\n<system-reminder>{name} is not installed. Install it first (user-local, no sudo), then rerun; do not retry the same command before installing.</system-reminder>"));
        }
    }

    pub(super) fn reset(&mut self) {
        self.redundant_cd_cooldown = 0;
        self.foreground_sleep_cooldown = 0;
        self.inline_python_count = 0;
        self.inline_python_cooldown = 0;
        self.wrapped_powershell_count = 0;
        self.wrapped_powershell_cooldown = 0;
        self.nested_powershell_pending = false;
        self.nested_powershell_cooldown = 0;
        self.redundant_ps_utf8_pending = false;
        self.redundant_ps_utf8_cooldown = 0;
        self.standalone_grep_count = 0;
        self.standalone_grep_cooldown = 0;
        self.read_batch = BatchReminder::default();
        self.grep_batch = BatchReminder::default();
        self.single_greps = 0;
        self.last_single_edit_target = None;
        self.multi_same_file_edit_cooldown = 0;
        self.db_cli_cooldown = 0;
        self.shell_turn_pending = None;
        self.consecutive_read_only_bash_turns = 0;
        self.serial_bash_cooldown = 0;
        self.batch_bash_cooldown = 0;
        self.read_only_bash_count = 0;
        self.read_only_bash_cooldown = 0;
    }

    /// Records this turn's foreground shell work for the next
    /// [`Self::build_turn_reminder`].
    pub(super) fn observe_shell_turn(&mut self, turn: ShellTurn) {
        self.shell_turn_pending = Some(turn);
    }

    pub(super) fn observe_grep_turn(&mut self, calls: &[PendingToolCall]) {
        let singles = calls
            .iter()
            .filter(|call| {
                call.name == "Grep"
                    && call.input["pattern"].is_string()
                    && call.input.get("searches").is_none()
            })
            .count();
        // A mixed turn can trigger the same-response notice, but it breaks
        // the streak of consecutive single-search requests.
        self.single_greps = if singles == 1 && calls.len() != 1 {
            0
        } else {
            singles
        };
    }

    pub(super) fn observe_nested_powershell(&mut self) {
        self.nested_powershell_pending = true;
    }

    pub(super) fn observe_redundant_powershell_utf8(&mut self) {
        self.redundant_ps_utf8_pending = true;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_turn_reminder(
        &mut self,
        redundant_cd_cwd: Option<&str>,
        foreground_sleep_detected: bool,
        inline_python_calls: usize,
        python_tool_available: bool,
        wrapped_powershell_calls: usize,
        standalone_grep_calls: usize,
        grep_tool_available: bool,
        single_file_read_calls: usize,
        single_hunk_edit_targets: &[String],
        db_cli_tool: Option<&str>,
    ) -> Option<String> {
        let mut notices = Vec::new();

        if self.redundant_cd_cooldown > 0 {
            self.redundant_cd_cooldown -= 1;
        } else if let Some(cwd) = redundant_cd_cwd.filter(|cwd| !cwd.is_empty()) {
            notices.push(format_redundant_cd_coaching(cwd));
            self.redundant_cd_cooldown = BASH_COACHING_COOLDOWN_TURNS;
        }

        if self.foreground_sleep_cooldown > 0 {
            self.foreground_sleep_cooldown -= 1;
        } else if foreground_sleep_detected {
            notices.push(FOREGROUND_SLEEP_COACHING_TEXT.to_owned());
            self.foreground_sleep_cooldown = BASH_COACHING_COOLDOWN_TURNS;
        }

        let effective_python_calls = if python_tool_available {
            inline_python_calls
        } else {
            0
        };
        if effective_python_calls > 0 {
            self.inline_python_count = self
                .inline_python_count
                .saturating_add(effective_python_calls);
        }
        if self.inline_python_cooldown > 0 {
            self.inline_python_cooldown -= 1;
        } else if effective_python_calls > 0 && self.inline_python_count >= 2 {
            notices.push(INLINE_PYTHON_COACHING_TEXT.to_owned());
            self.inline_python_cooldown = BASH_COACHING_COOLDOWN_TURNS;
        }

        if wrapped_powershell_calls > 0 {
            self.wrapped_powershell_count = self
                .wrapped_powershell_count
                .saturating_add(wrapped_powershell_calls);
        }
        if self.wrapped_powershell_cooldown > 0 {
            self.wrapped_powershell_cooldown -= 1;
        } else if wrapped_powershell_calls > 0 && self.wrapped_powershell_count >= 2 {
            notices.push(WRAPPED_POWERSHELL_COACHING_TEXT.to_owned());
            self.wrapped_powershell_cooldown = BASH_COACHING_COOLDOWN_TURNS;
        }

        let nested_powershell_detected =
            std::mem::take(&mut self.nested_powershell_pending);
        if self.nested_powershell_cooldown > 0 {
            self.nested_powershell_cooldown -= 1;
        } else if nested_powershell_detected {
            notices.push(NESTED_POWERSHELL_COACHING_TEXT.to_owned());
            self.nested_powershell_cooldown = BASH_COACHING_COOLDOWN_TURNS;
        }

        let redundant_ps_utf8_detected =
            std::mem::take(&mut self.redundant_ps_utf8_pending);
        if self.redundant_ps_utf8_cooldown > 0 {
            self.redundant_ps_utf8_cooldown -= 1;
        } else if redundant_ps_utf8_detected {
            notices.push(REDUNDANT_POWERSHELL_UTF8_COACHING_TEXT.to_owned());
            self.redundant_ps_utf8_cooldown = BASH_COACHING_COOLDOWN_TURNS;
        }

        let effective_grep_calls = if grep_tool_available {
            standalone_grep_calls
        } else {
            0
        };
        if effective_grep_calls > 0 {
            self.standalone_grep_count = self
                .standalone_grep_count
                .saturating_add(effective_grep_calls);
        }
        if self.standalone_grep_cooldown > 0 {
            self.standalone_grep_cooldown -= 1;
        } else if effective_grep_calls > 0 && self.standalone_grep_count >= 2 {
            notices.push(STANDALONE_GREP_COACHING_TEXT.to_owned());
            self.standalone_grep_cooldown = BASH_COACHING_COOLDOWN_TURNS;
        }

        let grep_noticed = notices
            .last()
            .is_some_and(|notice| notice == STANDALONE_GREP_COACHING_TEXT);
        if let Some(notice) = self.shell_turn_notice(grep_noticed) {
            notices.push(notice);
        }

        if self.read_batch.triggered(single_file_read_calls) {
            notices.push(MULTI_SINGLE_READ_COACHING_TEXT.to_owned());
        }
        if self
            .grep_batch
            .triggered(std::mem::take(&mut self.single_greps))
        {
            notices.push(MULTI_SINGLE_GREP_COACHING_TEXT.to_owned());
        }

        let mut seen_edit_targets = std::collections::HashSet::new();
        let duplicate_in_turn = single_hunk_edit_targets
            .iter()
            .any(|target| !seen_edit_targets.insert(target.as_str()));
        let repeated_across_turns = !duplicate_in_turn
            && single_hunk_edit_targets.len() == 1
            && self
                .last_single_edit_target
                .as_deref()
                .is_some_and(|prev| prev == single_hunk_edit_targets[0]);
        let multi_same_file_edit_triggered = duplicate_in_turn || repeated_across_turns;
        if single_hunk_edit_targets.len() == 1 && !multi_same_file_edit_triggered {
            self.last_single_edit_target = Some(single_hunk_edit_targets[0].clone());
        } else {
            self.last_single_edit_target = None;
        }
        if self.multi_same_file_edit_cooldown > 0 {
            self.multi_same_file_edit_cooldown -= 1;
        } else if multi_same_file_edit_triggered {
            notices.push(MULTI_SAME_FILE_EDIT_COACHING_TEXT.to_owned());
            self.multi_same_file_edit_cooldown = BASH_COACHING_COOLDOWN_TURNS;
        }

        if self.db_cli_cooldown > 0 {
            self.db_cli_cooldown -= 1;
        } else if let Some(tool_name) = db_cli_tool {
            notices.push(format_db_cli_coaching(tool_name));
            self.db_cli_cooldown = BASH_COACHING_COOLDOWN_TURNS;
        }

        if notices.is_empty() {
            None
        } else {
            Some(format!(
                "<system-reminder>\n{}\n</system-reminder>",
                notices.join("\n\n")
            ))
        }
    }

    /// At most one notice about how the turn's shell work was split: serial
    /// read-only turns first, then several Bash calls in one turn, then a lone
    /// read-only command (skipped when the `Grep` notice already covers it).
    fn shell_turn_notice(&mut self, grep_noticed: bool) -> Option<String> {
        let turn = self.shell_turn_pending.take().unwrap_or_default();
        if turn.single_read_only_bash() {
            self.consecutive_read_only_bash_turns += 1;
        } else {
            self.consecutive_read_only_bash_turns = 0;
        }
        self.read_only_bash_count = self
            .read_only_bash_count
            .saturating_add(turn.read_only_bash);
        let serial = self.consecutive_read_only_bash_turns >= SERIAL_READ_ONLY_TURNS;
        let batch = turn.foreground_bash >= 2;
        let read_only = turn.read_only_bash > 0 && self.read_only_bash_count >= 2;
        // Like the other categories: a cooling-down category skips this turn.
        fn ready(cooldown: &mut usize) -> bool {
            if *cooldown > 0 {
                *cooldown -= 1;
                false
            } else {
                true
            }
        }
        let serial_ready = ready(&mut self.serial_bash_cooldown);
        let batch_ready = ready(&mut self.batch_bash_cooldown);
        let read_only_ready = ready(&mut self.read_only_bash_cooldown);
        if serial && serial_ready {
            self.consecutive_read_only_bash_turns = 0;
            self.serial_bash_cooldown = BASH_COACHING_COOLDOWN_TURNS;
            return Some(format_serial_read_only_coaching(turn.alternatives));
        }
        if batch && batch_ready {
            self.batch_bash_cooldown = BASH_COACHING_COOLDOWN_TURNS;
            return Some(BASH_BATCH_COACHING_TEXT.to_owned());
        }
        if read_only && !grep_noticed && read_only_ready {
            let notice = format_read_only_coaching(turn.alternatives)?;
            self.read_only_bash_cooldown = BASH_COACHING_COOLDOWN_TURNS;
            return Some(notice);
        }
        None
    }
}

pub(super) fn has_redundant_powershell_utf8_prefix(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    lower.contains("[console]::outputencoding")
        || lower.contains("[console]::inputencoding")
        || lower.contains("$outputencoding")
}

pub(super) fn is_single_file_read_call(name: &str, input: &Value) -> bool {
    if name != "Read" {
        return false;
    }
    if input
        .get("files")
        .and_then(Value::as_array)
        .is_some_and(|files| !files.is_empty())
    {
        return false;
    }
    input
        .get("file_path")
        .and_then(Value::as_str)
        .is_some_and(|path| !path.trim().is_empty())
}

pub(super) fn single_hunk_edit_target(name: &str, input: &Value) -> Option<String> {
    if name != "Edit" {
        return None;
    }
    if input
        .get("edits")
        .and_then(Value::as_array)
        .is_some_and(|edits| !edits.is_empty())
    {
        return None;
    }
    let path = input
        .get("file_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())?;
    let normalized = path.replace('\\', "/");
    #[cfg(windows)]
    let normalized = normalized.to_ascii_lowercase();
    Some(normalized)
}

fn format_db_cli_coaching(tool_name: &str) -> String {
    match tool_name {
        "SQLite" => "\
Prefer the dedicated `SQLite` tool over invoking `sqlite3` in `Bash`: load it with `ToolLoad({\"names\":[\"SQLite\"]})`, then run queries directly with `SQLite({\"path\":\"...\",\"sql\":\"...\"})` (or save a reusable profile with `action: \"save\"` and query by `name`). Supports `skip_column_names` and `filter`."
            .to_owned(),
        "SSH" => "\
Prefer the dedicated `SSH` tool over invoking `ssh` in `Bash`: load it with `ToolLoad({\"names\":[\"SSH\"]})`, save the connection once with `SSH({\"action\":\"save\",\"name\":\"<profile>\",\"host\":\"...\",\"username\":\"...\"})` (add `password` only when key login is not set up), then run `SSH({\"name\":\"<profile>\",\"command\":\"...\"})`. The command needs no local quoting."
            .to_owned(),
        _ => format!(
            "Prefer the dedicated `{tool_name}` tool over invoking the database CLI in `Bash`: load it with `ToolLoad({{\"names\":[\"{tool_name}\"]}})`, save the connection profile once with `action: \"save\"` (avoids repeating host/user/password and CLI warning noise), then query with `{tool_name}({{\"name\":\"<profile>\",\"sql\":\"...\"}})`. Supports `filter` for line filtering."
        ),
    }
}

fn format_redundant_cd_coaching(cwd: &str) -> String {
    format!(
        "Your foreground Bash shell is ALREADY in `{cwd}` (reported via `cwd` in the previous output). Do NOT prepend `cd {cwd} &&` on subsequent commands — run commands directly."
    )
}

pub(super) fn is_deepseek_v4_1_model(model: &str) -> bool {
    let bare = model
        .rsplit_once("::")
        .map_or(model, |(_, name)| name)
        .rsplit_once('/')
        .map_or_else(|| model.rsplit_once("::").map_or(model, |(_, name)| name), |(_, name)| name)
        .trim()
        .to_ascii_lowercase();
    bare.starts_with("deepseek-v4.1")
}

pub(super) fn extract_switched_cwd(raw_output: &str) -> Option<String> {
    let trimmed = raw_output.trim_start();
    let trimmed = trimmed.strip_prefix("Error:").map_or(trimmed, str::trim_start);
    let value = serde_json::Deserializer::from_str(trimmed)
        .into_iter::<Value>()
        .next()?
        .ok()?;
    if value.get("cwd_changed").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let cwd = value.get("cwd").and_then(Value::as_str)?.trim();
    (!cwd.is_empty()).then(|| cwd.to_owned())
}

pub(super) fn build_cwd_switch_reminder(cwd: &str) -> String {
    format!(
        "<system-reminder>\nThe current working directory has been switched to: {cwd} and has taken effect for subsequent foreground Bash calls. Do not repeat `cd` into it. Note: background Bash tasks (`run_in_background: true`) still start in the workspace root.\n</system-reminder>"
    )
}

#[cfg(test)]
mod bash_coaching_tests {
    use super::{
        detect_standalone_db_cli_tool, format_db_cli_coaching, format_redundant_cd_coaching,
        has_foreground_sleep_command, has_nested_powershell_command,
        has_wrapped_powershell_command, is_foreground_bash_call, is_single_file_read_call,
        is_standalone_grep_command, is_standalone_inline_python_command, single_hunk_edit_target,
        BashCoachingState, BASH_COACHING_COOLDOWN_TURNS, FOREGROUND_SLEEP_COACHING_TEXT,
        INLINE_PYTHON_COACHING_TEXT, MULTI_SAME_FILE_EDIT_COACHING_TEXT,
        MULTI_SINGLE_READ_COACHING_TEXT, STANDALONE_GREP_COACHING_TEXT,
        NESTED_POWERSHELL_COACHING_TEXT, WRAPPED_POWERSHELL_COACHING_TEXT,
    };
    use serde_json::json;

    fn shell_call(command: &str) -> super::PendingToolCall {
        super::PendingToolCall {
            provider_id: "p".into(),
            id: "i".into(),
            name: "Bash".into(),
            input: json!({"command": command}),
            concurrent: false,
        }
    }

    const BOTH: super::ReadAlternatives = super::ReadAlternatives {
        tools: true,
        shell: true,
    };

    /// Records one turn of calls and returns that turn's reminder.
    fn shell_turn(
        state: &mut BashCoachingState,
        calls: &[super::PendingToolCall],
        alternatives: super::ReadAlternatives,
    ) -> Option<String> {
        state.observe_shell_turn(super::ShellTurn::of(calls, || alternatives));
        state.build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &[], None)
    }

    #[test]
    fn serial_notice_needs_three_read_only_turns_and_names_dc_tools() {
        let mut state = BashCoachingState::default();
        let read = [shell_call("grep -n foo src/a.rs")];
        // A look-then-act pair is not flagged: the action is not read-only.
        assert_eq!(shell_turn(&mut state, &read, BOTH), None);
        assert_eq!(
            shell_turn(&mut state, &[shell_call("xcrun devicectl list")], BOTH),
            None
        );
        // The second read-only call gets the lone read-only notice.
        let lone = shell_turn(&mut state, &read, BOTH).unwrap();
        assert!(
            lone.contains("Bash was used only to read or search files"),
            "{lone}"
        );
        assert_eq!(shell_turn(&mut state, &read, BOTH), None);
        // The third read-only turn in a row gets the serial notice.
        let serial = shell_turn(&mut state, &read, BOTH).unwrap();
        assert_eq!(
            serial,
            "<system-reminder>\nSeveral read-only shell commands ran one per turn. When the next reads are already known, issue them together: use parallel `Read`/`Grep`/`Glob` calls, or chain `dc-read`/`rg`/`dc-glob` in one Bash call. A command that needs the previous output can stay a separate call.\n</system-reminder>"
        );
        // The serial streak restarts after the notice and cools down.
        for _ in 0..2 {
            assert_eq!(shell_turn(&mut state, &read, BOTH), None);
        }
    }

    #[test]
    fn shell_notices_name_only_available_alternatives() {
        let read = [shell_call("cat a.rs")];
        let notice = |alternatives| {
            let mut state = BashCoachingState::default();
            shell_turn(&mut state, &read, alternatives);
            shell_turn(&mut state, &read, alternatives)
        };
        let tools_only = notice(super::ReadAlternatives {
            tools: true,
            shell: false,
        })
        .unwrap();
        assert!(
            tools_only.contains("use parallel `Read`/`Grep`/`Glob` calls."),
            "{tools_only}"
        );
        assert!(!tools_only.contains("dc-read"), "{tools_only}");
        let shell_only = notice(super::ReadAlternatives {
            tools: false,
            shell: true,
        })
        .unwrap();
        assert!(
            shell_only.contains("chain `dc-read`/`rg`/`dc-glob` in one Bash call."),
            "{shell_only}"
        );
        assert!(!shell_only.contains("`Read`"), "{shell_only}");
        // With neither, the lone read-only notice has nothing to suggest.
        assert_eq!(notice(super::ReadAlternatives::default()), None);

        let mut state = BashCoachingState::default();
        let read = [shell_call("ls src")];
        for _ in 0..2 {
            shell_turn(&mut state, &read, super::ReadAlternatives::default());
        }
        let serial = shell_turn(&mut state, &read, super::ReadAlternatives::default()).unwrap();
        assert!(
            serial.contains("chain them in one Bash call with `&&`"),
            "{serial}"
        );
    }

    #[test]
    fn several_bash_calls_in_one_turn_get_the_batch_notice_once() {
        let mut state = BashCoachingState::default();
        let pair = [shell_call("cargo build"), shell_call("cargo test")];
        let batch = shell_turn(&mut state, &pair, BOTH).unwrap();
        assert_eq!(
            batch,
            "<system-reminder>\nThis turn split shell work across several Bash calls, which run one after another anyway. Chain related commands in one Bash call (`&&` stops at the first failure, `;` keeps going).\n</system-reminder>"
        );
        assert_eq!(shell_turn(&mut state, &pair, BOTH), None);
        // Background and detached calls are not foreground shell work.
        let mut state = BashCoachingState::default();
        let mut background = shell_call("npm run dev");
        background.input["run_in_background"] = json!(true);
        assert_eq!(
            shell_turn(&mut state, &[shell_call("cargo build"), background], BOTH),
            None
        );
    }

    #[test]
    fn grep_notice_replaces_the_read_only_notice() {
        let mut state = BashCoachingState::default();
        let grep = [shell_call("grep -rn foo src")];
        state.observe_shell_turn(super::ShellTurn::of(&grep, || BOTH));
        state.build_turn_reminder(None, false, 0, false, 0, 1, true, 0, &[], None);
        state.observe_shell_turn(super::ShellTurn::of(&grep, || BOTH));
        let reminder = state
            .build_turn_reminder(None, false, 0, false, 0, 1, true, 0, &[], None)
            .unwrap();
        assert!(
            reminder.contains(STANDALONE_GREP_COACHING_TEXT),
            "{reminder}"
        );
        assert!(!reminder.contains("Bash was used only"), "{reminder}");
    }

    #[test]
    fn alternatives_are_only_looked_up_for_read_only_turns() {
        let looked_up = std::cell::Cell::new(false);
        super::ShellTurn::of(&[shell_call("cargo test")], || {
            looked_up.set(true);
            BOTH
        });
        assert!(!looked_up.get());
        super::ShellTurn::of(&[shell_call("head -5 a.rs")], || {
            looked_up.set(true);
            BOTH
        });
        assert!(looked_up.get());
    }

    #[test]
    fn redundant_cd_coaching_formats_exact_reminder() {
        let mut state = BashCoachingState::default();
        let reminder = state
            .build_turn_reminder(Some("/workspace/app"), false, 0, false, 0, 0, false, 0, &[], None)
            .expect("redundant cd reminder");
        assert_eq!(
            reminder,
            "<system-reminder>\nYour foreground Bash shell is ALREADY in `/workspace/app` (reported via `cwd` in the previous output). Do NOT prepend `cd /workspace/app &&` on subsequent commands — run commands directly.\n</system-reminder>"
        );
        assert_eq!(
            format_redundant_cd_coaching("/workspace/app"),
            "Your foreground Bash shell is ALREADY in `/workspace/app` (reported via `cwd` in the previous output). Do NOT prepend `cd /workspace/app &&` on subsequent commands — run commands directly."
        );
    }

    #[test]
    fn foreground_sleep_coaching_detects_wait_loops_without_false_positives() {
        let should_trigger = |input: serde_json::Value| {
            is_foreground_bash_call("Bash", &input)
                && input["command"]
                    .as_str()
                    .is_some_and(has_foreground_sleep_command)
        };

        // True positives
        assert!(should_trigger(json!({"command": "sleep 5"})));
        assert!(should_trigger(
            json!({"command": "sleep 25 && tail -n 50 server.log"})
        ));
        assert!(should_trigger(
            json!({"command": "for i in $(seq 1 10); do sleep 1; done"})
        ));
        assert!(should_trigger(
            json!({"command": "while ! curl -sf http://localhost:3000; do sleep $INTERVAL; done"})
        ));
        assert!(should_trigger(
            json!({"command": "FOO=1 /bin/sleep 0.5 && echo done"})
        ));

        // False positives: quoted text, other commands, comments, substrings, background/detach
        assert!(!should_trigger(json!({"command": "echo \"sleep 5\""})));
        assert!(!should_trigger(json!({"command": "echo 'sleep 5'"})));
        assert!(!should_trigger(json!({"command": "echo sleep 5"})));
        assert!(!should_trigger(json!({"command": "grep sleep file.rs"})));
        assert!(!should_trigger(
            json!({"command": "asleep 5 && sleeper 10"})
        ));
        assert!(!should_trigger(
            json!({"command": "# sleep 5\necho ok # sleep 10"})
        ));
        assert!(!should_trigger(json!({"command": "sleep --help"})));
        assert!(!should_trigger(
            json!({"command": "sleep 25 && tail -n 50 server.log", "run_in_background": true})
        ));
        assert!(!should_trigger(
            json!({"command": "for i in $(seq 1 10); do sleep 1; done", "detach": true})
        ));
    }

    #[test]
    fn inline_python_coaching_triggers_on_second_standalone_call_when_python_available() {
        // Standalone inline python invocations (with optional leading `cd ... &&`)
        assert!(is_standalone_inline_python_command(
            "python -c \"import json; print(1 | 2)\""
        ));
        assert!(is_standalone_inline_python_command(
            "cd /repo && python3 -c 'print(42)'"
        ));
        assert!(is_standalone_inline_python_command("py -3 -c \"print(1)\""));
        assert!(is_standalone_inline_python_command(
            "cd /repo && python - <<'EOF'\nimport json\nprint(1 | 2)\nEOF"
        ));

        // Non-standalone / non-inline commands must not match
        assert!(!is_standalone_inline_python_command(
            "curl -s http://localhost:8080/api | python -c \"import sys; print(sys.stdin.read())\""
        ));
        assert!(!is_standalone_inline_python_command(
            "python -c \"print(1)\" | grep 1"
        ));
        assert!(!is_standalone_inline_python_command(
            "python -c \"print(1)\" && echo done"
        ));
        assert!(!is_standalone_inline_python_command(
            "python - <<'EOF'\nprint(1)\nEOF\necho done"
        ));
        assert!(!is_standalone_inline_python_command("python3 script.py"));
        assert!(!is_standalone_inline_python_command("python3 -m pytest"));
        assert!(!is_standalone_inline_python_command(
            "echo \"python -c 'print(1)'\""
        ));

        // Unavailable Python tool never triggers (even across repeated calls)
        let mut unavailable_state = BashCoachingState::default();
        assert_eq!(
            unavailable_state.build_turn_reminder(None, false, 1, false, 0, 0, false, 0, &[], None),
            None
        );
        assert_eq!(
            unavailable_state.build_turn_reminder(None, false, 1, false, 0, 0, false, 0, &[], None),
            None
        );

        // Available Python tool: 1st occurrence does not trigger; 2nd triggers; then 4-turn cooldown
        let mut state = BashCoachingState::default();
        assert_eq!(
            state.build_turn_reminder(None, false, 1, true, 0, 0, false, 0, &[], None),
            None
        );
        let second = state
            .build_turn_reminder(None, false, 1, true, 0, 0, false, 0, &[], None)
            .expect("inline python reminder on 2nd occurrence");
        assert_eq!(
            second,
            format!("<system-reminder>\n{INLINE_PYTHON_COACHING_TEXT}\n</system-reminder>")
        );
        for _ in 0..BASH_COACHING_COOLDOWN_TURNS {
            assert_eq!(
                state.build_turn_reminder(None, false, 1, true, 0, 0, false, 0, &[], None),
                None
            );
        }
        assert!(state
            .build_turn_reminder(None, false, 1, true, 0, 0, false, 0, &[], None)
            .is_some());
    }

    #[test]
    fn wrapped_powershell_coaching_triggers_on_second_call_without_false_positives() {
        let bash_input = json!({"command": "placeholder"});
        let ps_input = json!({"shell": "powershell", "command": "placeholder"});

        // True positives: powershell/pwsh -Command wrapped inside default bash
        assert!(has_wrapped_powershell_command(
            &bash_input,
            "powershell -NoProfile -Command \"Get-Process miwang\""
        ));
        assert!(has_wrapped_powershell_command(
            &bash_input,
            "mkdir -p .devlogs/shots && powershell.exe -NoProfile -Command \"Add-Type ...\""
        ));
        assert!(has_wrapped_powershell_command(
            &bash_input,
            "cd /repo && pwsh -c 'Write-Output 1'"
        ));

        // False positives: explicit shell: powershell, -File, quoted text, grep
        assert!(!has_wrapped_powershell_command(
            &ps_input,
            "powershell -NoProfile -Command \"Get-Process\""
        ));
        assert!(!has_wrapped_powershell_command(
            &bash_input,
            "powershell -NoProfile -File scripts/build.ps1"
        ));
        assert!(!has_wrapped_powershell_command(
            &bash_input,
            "echo \"powershell -Command Get-Date\""
        ));
        assert!(!has_wrapped_powershell_command(
            &bash_input,
            "grep powershell README.md"
        ));

        // 1st occurrence does not trigger; 2nd triggers; then 4-turn cooldown
        let mut state = BashCoachingState::default();
        assert_eq!(
            state.build_turn_reminder(None, false, 0, false, 1, 0, false, 0, &[], None),
            None
        );
        let second = state
            .build_turn_reminder(None, false, 0, false, 1, 0, false, 0, &[], None)
            .expect("wrapped powershell reminder on 2nd occurrence");
        assert_eq!(
            second,
            format!("<system-reminder>\n{WRAPPED_POWERSHELL_COACHING_TEXT}\n</system-reminder>")
        );
        for _ in 0..BASH_COACHING_COOLDOWN_TURNS {
            assert_eq!(
                state.build_turn_reminder(None, false, 0, false, 1, 0, false, 0, &[], None),
                None
            );
        }
        assert!(state
            .build_turn_reminder(None, false, 0, false, 1, 0, false, 0, &[], None)
            .is_some());
    }

    #[test]
    fn nested_powershell_coaching_triggers_immediately_when_shell_is_powershell() {
        let bash_input = json!({"command": "placeholder"});
        let ps_input = json!({"shell": "powershell", "command": "placeholder"});
        let pwsh_input = json!({"shell": "pwsh", "command": "placeholder"});

        assert!(has_nested_powershell_command(
            &ps_input,
            "powershell -NoProfile -Command \"Get-Process\" 2>&1 | head -40"
        ));
        assert!(has_nested_powershell_command(
            &pwsh_input,
            "pwsh -c 'Get-Date'"
        ));
        assert!(!has_nested_powershell_command(
            &ps_input,
            "Get-Process | Select-Object -First 40"
        ));
        assert!(!has_nested_powershell_command(
            &bash_input,
            "powershell -NoProfile -Command \"Get-Process\""
        ));

        let mut state = BashCoachingState::default();
        state.observe_nested_powershell();
        let first = state
            .build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &[], None)
            .expect("nested powershell reminder should trigger on first occurrence");
        assert_eq!(
            first,
            format!("<system-reminder>\n{NESTED_POWERSHELL_COACHING_TEXT}\n</system-reminder>")
        );
        for _ in 0..BASH_COACHING_COOLDOWN_TURNS {
            state.observe_nested_powershell();
            assert_eq!(
                state.build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &[], None),
                None
            );
        }
        state.observe_nested_powershell();
        assert!(state
            .build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &[], None)
            .is_some());
    }

    #[test]
    fn standalone_grep_coaching_triggers_on_second_call_without_false_positives() {
        // True positives
        assert!(is_standalone_grep_command(
            "grep -rn \"foo\" src | head -20"
        ));
        assert!(is_standalone_grep_command(
            "grep -rln \"bar\" HuLa --include=*.ts --include=*.json --exclude-dir=node_modules | head -20"
        ));
        assert!(is_standalone_grep_command(
            "cd HuLa && grep -rni \"baz\" src/file.sql | head -20"
        ));
        assert!(is_standalone_grep_command("rg -n \"qux\" src"));
        assert!(is_standalone_grep_command(
            "egrep -rn \"foo|bar\" src 2>/dev/null | tail -n 10"
        ));
        assert!(is_standalone_grep_command("grep -rn \"a > b\" src"));
        assert!(is_standalone_grep_command("grep -e \"foo\" -e \"bar\" src"));

        // False positives: loops, non-head/tail pipes, multi-path, chaining, unsupported flags, non-grep
        assert!(!is_standalone_grep_command(
            "for f in a b; do grep foo $f; done"
        ));
        assert!(!is_standalone_grep_command(
            "grep -rn foo src | grep -vi bar"
        ));
        assert!(!is_standalone_grep_command("grep -rn foo a.vue b.vue"));
        assert!(!is_standalone_grep_command("grep -rn foo src; ls src"));
        assert!(!is_standalone_grep_command(
            "grep -rn foo src && biome check"
        ));
        assert!(!is_standalone_grep_command("grep -rnv foo src"));
        assert!(!is_standalone_grep_command("grep -f patterns.txt src"));
        assert!(!is_standalone_grep_command("echo \"grep foo bar\""));
        assert!(!is_standalone_grep_command("grep -rn foo src | wc -l"));
        assert!(!is_standalone_grep_command(
            "grep -rn foo src | head -20 | tail -5"
        ));
        assert!(!is_standalone_grep_command("grep --invert-match foo src"));
        assert!(!is_standalone_grep_command("grep -L foo src"));
        assert!(!is_standalone_grep_command("grep -P \"foo(?=bar)\" src"));
        assert!(!is_standalone_grep_command("grep -z foo src"));
        assert!(!is_standalone_grep_command("grep -q foo src"));
        assert!(!is_standalone_grep_command("grep -rn foo src > out.txt"));
        assert!(!is_standalone_grep_command("grep -rn foo src || true"));
        assert!(!is_standalone_grep_command("grep -rn foo src\nls src"));

        // Unavailable Grep tool never triggers (even across repeated calls)
        let mut unavailable_state = BashCoachingState::default();
        assert_eq!(
            unavailable_state.build_turn_reminder(None, false, 0, false, 0, 1, false, 0, &[], None),
            None
        );
        assert_eq!(
            unavailable_state.build_turn_reminder(None, false, 0, false, 0, 1, false, 0, &[], None),
            None
        );

        // Available Grep tool: 1st occurrence does not trigger; 2nd triggers; then 4-turn cooldown
        let mut state = BashCoachingState::default();
        assert_eq!(
            state.build_turn_reminder(None, false, 0, false, 0, 1, true, 0, &[], None),
            None
        );
        let second = state
            .build_turn_reminder(None, false, 0, false, 0, 1, true, 0, &[], None)
            .expect("standalone grep reminder on 2nd occurrence");
        assert_eq!(
            second,
            format!("<system-reminder>\n{STANDALONE_GREP_COACHING_TEXT}\n</system-reminder>")
        );
        for _ in 0..BASH_COACHING_COOLDOWN_TURNS {
            assert_eq!(
                state.build_turn_reminder(None, false, 0, false, 0, 1, true, 0, &[], None),
                None
            );
        }
        assert!(state
            .build_turn_reminder(None, false, 0, false, 0, 1, true, 0, &[], None)
            .is_some());
    }

    #[test]
    fn bash_coaching_combines_notices_and_enforces_per_category_cooldown() {
        assert_eq!(BASH_COACHING_COOLDOWN_TURNS, 4);
        let mut state = BashCoachingState::default();

        // Both triggers in the same turn merge into one <system-reminder>.
        let combined = state
            .build_turn_reminder(Some("/repo"), true, 0, false, 0, 0, false, 0, &[], None)
            .expect("combined reminder");
        let expected = format!(
            "<system-reminder>\n{}\n\n{}\n</system-reminder>",
            format_redundant_cd_coaching("/repo"),
            FOREGROUND_SLEEP_COACHING_TEXT
        );
        assert_eq!(combined, expected);
        assert_eq!(combined.matches("<system-reminder>").count(), 1);
        assert_eq!(combined.matches("</system-reminder>").count(), 1);

        // Next 4 turns are cooled down for both categories.
        for _ in 0..BASH_COACHING_COOLDOWN_TURNS {
            assert_eq!(
                state.build_turn_reminder(Some("/repo"), true, 0, false, 0, 0, false, 0, &[], None),
                None
            );
        }

        // Turn 5: only redundant_cd triggers -> arms only redundant_cd cooldown.
        let cd_only = state
            .build_turn_reminder(Some("/repo"), false, 0, false, 0, 0, false, 0, &[], None)
            .expect("cd reminder after cooldown");
        assert!(cd_only.contains("ALREADY in `/repo`"));
        assert!(!cd_only.contains("Do NOT poll with foreground `sleep`"));

        // Next turn: redundant_cd is suppressed, but foreground_sleep fires independently.
        let sleep_only = state
            .build_turn_reminder(Some("/repo"), true, 0, false, 0, 0, false, 0, &[], None)
            .expect("independent sleep reminder");
        assert!(!sleep_only.contains("ALREADY in `/repo`"));
        assert!(sleep_only.contains(FOREGROUND_SLEEP_COACHING_TEXT));

        // Reset (e.g. on compaction) clears all cooldowns immediately.
        state.reset();
        let dup_edits = vec!["src/a.vue".to_owned(), "src/a.vue".to_owned()];
        let all_eight = state
            .build_turn_reminder(
                Some("/repo"),
                true,
                2,
                true,
                2,
                2,
                true,
                2,
                &dup_edits,
                Some("MySQL"),
            )
            .expect("all eight notices merged");
        assert!(all_eight.contains("ALREADY in `/repo`"));
        assert!(all_eight.contains(FOREGROUND_SLEEP_COACHING_TEXT));
        assert!(all_eight.contains(INLINE_PYTHON_COACHING_TEXT));
        assert!(all_eight.contains(WRAPPED_POWERSHELL_COACHING_TEXT));
        assert!(all_eight.contains(STANDALONE_GREP_COACHING_TEXT));
        assert!(all_eight.contains(MULTI_SINGLE_READ_COACHING_TEXT));
        assert!(all_eight.contains(MULTI_SAME_FILE_EDIT_COACHING_TEXT));
        assert!(all_eight.contains(&format_db_cli_coaching("MySQL")));
        assert_eq!(all_eight.matches("<system-reminder>").count(), 1);
    }

    #[test]
    fn grep_batch_coaching_groups_singles_and_observes_cooldown() {
        let mut state = BashCoachingState::default();
        let mut turn = |inputs: &[serde_json::Value]| {
            let calls: Vec<_> = inputs
                .iter()
                .map(|input| super::PendingToolCall {
                    name: if input.get("command").is_some() { "Bash" } else { "Grep" }.into(),
                    input: input.clone(),
                    ..shell_call("")
                })
                .collect();
            state.observe_grep_turn(&calls);
            state.build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &[], None)
        };
        let one = [json!({"pattern":"x"})];
        let two = [one[0].clone(), json!({"pattern":"y"})];
        let batched = [json!({"searches": two})];
        let notice = Some(format!(
            "<system-reminder>\n{}\n</system-reminder>",
            super::MULTI_SINGLE_GREP_COACHING_TEXT
        ));
        assert_eq!(turn(&two), notice);
        for _ in 0..BASH_COACHING_COOLDOWN_TURNS {
            assert_eq!(turn(&two), None);
        }
        assert_eq!(turn(&one), None);
        assert_eq!(turn(&one), None);
        assert_eq!(turn(&batched), None);
        assert_eq!(turn(&one), None);
        assert_eq!(turn(&[one[0].clone(), json!({"command":"pwd"})]), None);
        assert_eq!(turn(&one), None);
        assert_eq!(turn(&one), None);
        assert_eq!(turn(&one), notice);
    }

    #[test]
    fn multi_single_read_coaching_triggers_for_parallel_and_consecutive_single_reads() {
        assert!(is_single_file_read_call(
            "Read",
            &json!({"file_path": "src/a.ts", "offset": 1, "limit": 100})
        ));
        assert!(!is_single_file_read_call(
            "Read",
            &json!({"files": [{"file_path": "src/a.ts"}, {"file_path": "src/b.ts"}]})
        ));
        assert!(!is_single_file_read_call("Bash", &json!({"command": "ls"})));

        // Parallel single-file Read calls in one turn (>= 2) trigger immediately with cooldown.
        let mut state = BashCoachingState::default();
        let reminder = state
            .build_turn_reminder(None, false, 0, false, 0, 0, false, 2, &[], None)
            .expect("reminder for >=2 single-file Read calls in one turn");
        assert_eq!(
            reminder,
            format!("<system-reminder>\n{MULTI_SINGLE_READ_COACHING_TEXT}\n</system-reminder>")
        );
        for _ in 0..BASH_COACHING_COOLDOWN_TURNS {
            assert_eq!(
                state.build_turn_reminder(None, false, 0, false, 0, 0, false, 3, &[], None),
                None
            );
        }
        assert!(state
            .build_turn_reminder(None, false, 0, false, 0, 0, false, 2, &[], None)
            .is_some());

        // Consecutive single-file Read turns trigger on the 3rd consecutive turn, and reset on non-Read turn.
        let mut streak_state = BashCoachingState::default();
        assert_eq!(
            streak_state.build_turn_reminder(None, false, 0, false, 0, 0, false, 1, &[], None),
            None
        );
        assert_eq!(
            streak_state.build_turn_reminder(None, false, 0, false, 0, 0, false, 1, &[], None),
            None
        );
        // Break streak with 0 single-file Read calls
        assert_eq!(
            streak_state.build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &[], None),
            None
        );
        assert_eq!(
            streak_state.build_turn_reminder(None, false, 0, false, 0, 0, false, 1, &[], None),
            None
        );
        assert_eq!(
            streak_state.build_turn_reminder(None, false, 0, false, 0, 0, false, 1, &[], None),
            None
        );
        let third = streak_state
            .build_turn_reminder(None, false, 0, false, 0, 0, false, 1, &[], None)
            .expect("reminder on 3rd consecutive single-file Read turn");
        assert!(third.contains(MULTI_SINGLE_READ_COACHING_TEXT));
    }

    #[test]
    fn multi_same_file_edit_coaching_triggers_for_same_turn_and_consecutive_turns() {
        assert!(single_hunk_edit_target(
            "Edit",
            &json!({"file_path": "src/NoticeList.vue", "old_string": "a", "new_string": "b"})
        )
        .is_some());
        assert!(single_hunk_edit_target(
            "Edit",
            &json!({"file_path": "src/NoticeList.vue", "edits": [{"old_string": "a", "new_string": "b"}]})
        )
        .is_none());
        assert!(single_hunk_edit_target("Write", &json!({"file_path": "src/a.vue"})).is_none());

        // Multiple single-hunk Edit calls to the same file in one turn trigger immediately.
        let mut state = BashCoachingState::default();
        let same_file = vec![
            "src/noticelist.vue".to_owned(),
            "src/noticelist.vue".to_owned(),
        ];
        let reminder = state
            .build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &same_file, None)
            .expect("reminder for multiple single-hunk Edit calls to same file");
        assert_eq!(
            reminder,
            format!("<system-reminder>\n{MULTI_SAME_FILE_EDIT_COACHING_TEXT}\n</system-reminder>")
        );
        for _ in 0..BASH_COACHING_COOLDOWN_TURNS {
            assert_eq!(
                state.build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &same_file, None),
                None
            );
        }
        assert!(state
            .build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &same_file, None)
            .is_some());

        // Parallel single-hunk edits to DIFFERENT files do not trigger.
        let mut diff_state = BashCoachingState::default();
        let diff_files = vec!["src/a.vue".to_owned(), "src/b.vue".to_owned()];
        assert_eq!(
            diff_state.build_turn_reminder(
                None,
                false,
                0,
                false,
                0,
                0,
                false,
                0,
                &diff_files,
                None
            ),
            None
        );

        // Consecutive turns editing the exact same file trigger on the 2nd turn.
        let one_file = vec!["src/noticelist.vue".to_owned()];
        assert_eq!(
            diff_state.build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &one_file, None),
            None
        );
        let second_turn = diff_state
            .build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &one_file, None)
            .expect("reminder on 2nd consecutive single-hunk Edit to same file");
        assert!(second_turn.contains(MULTI_SAME_FILE_EDIT_COACHING_TEXT));
    }

    #[test]
    fn db_cli_coaching_triggers_on_zero_or_single_pipe_and_skips_multi_pipe() {
        // Zero pipes
        assert_eq!(
            detect_standalone_db_cli_tool("mysql -h 127.0.0.1 -u root -e \"SELECT 1\""),
            Some("MySQL")
        );
        assert_eq!(
            detect_standalone_db_cli_tool("PGPASSWORD=secret psql -h localhost -U postgres -c 'SELECT 1'"),
            Some("Postgres")
        );
        assert_eq!(
            detect_standalone_db_cli_tool("cd temp && sqlite3 app.db \"SELECT * FROM users\""),
            Some("SQLite")
        );

        // Single pipe (including quoted Windows path + `2>&1 | grep -v Warning`) triggers!
        assert_eq!(
            detect_standalone_db_cli_tool(
                "\"D:/Program Files/MySQL/MySQL Server 8.4/bin/mysql\" -h 192.168.31.97 -P 13306 -u luohuo_im_01 -pPASS -N -e \"SELECT id FROM im_announcements LIMIT 3;\" 2>&1 | grep -v Warning"
            ),
            Some("MySQL")
        );
        assert_eq!(
            detect_standalone_db_cli_tool("psql -U pg -c 'SELECT 1' | head -20"),
            Some("Postgres")
        );

        // Multi-pipe (>= 2 pipes) does NOT trigger!
        assert_eq!(
            detect_standalone_db_cli_tool(
                "mysql -h 127.0.0.1 -e 'SELECT 1' 2>&1 | grep -v Warning | wc -l"
            ),
            None
        );
        assert_eq!(
            detect_standalone_db_cli_tool("sqlite3 app.db 'SELECT 1' | awk '{print $1}' | sort"),
            None
        );

        // Non-standalone / quoted / unrelated commands do NOT trigger
        assert_eq!(detect_standalone_db_cli_tool("echo \"mysql -h 127.0.0.1\""), None);
        assert_eq!(
            detect_standalone_db_cli_tool("mysql -e 'SELECT 1' && echo done"),
            None
        );

        // ssh with a remote command, not tunnels, terminals or plain logins
        for command in [
            "ssh -o BatchMode=yes root@10.0.0.1 'docker ps | head -3; echo ---; id' 2>&1",
            "ssh -p2222 -i ~/.ssh/id host uptime | head",
        ] {
            assert_eq!(detect_standalone_db_cli_tool(command), Some("SSH"), "{command}");
        }
        for command in ["ssh host", "ssh -N -L 1:h:2 host", "ssh -fN host x", "ssh -t host top", "ssh -V"] {
            assert_eq!(detect_standalone_db_cli_tool(command), None, "{command}");
        }
        assert!(format_db_cli_coaching("SSH").contains("ToolLoad({\"names\":[\"SSH\"]})"));

        // Cooldown enforcement
        let mut state = BashCoachingState::default();
        let first = state
            .build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &[], Some("MySQL"))
            .expect("first DB CLI reminder");
        assert!(first.contains("ToolLoad({\"names\":[\"MySQL\"]})"));
        for _ in 0..BASH_COACHING_COOLDOWN_TURNS {
            assert_eq!(
                state.build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &[], Some("MySQL")),
                None
            );
        }
        assert!(state
            .build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &[], Some("Postgres"))
            .is_some());
    }

    #[test]
    fn redundant_powershell_utf8_prefix_triggers_immediately_and_respects_cooldown() {
        assert!(super::has_redundant_powershell_utf8_prefix(
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8; Get-Process"
        ));
        assert!(super::has_redundant_powershell_utf8_prefix(
            "$OutputEncoding = [System.Text.UTF8Encoding]::new($false); ls"
        ));
        assert!(!super::has_redundant_powershell_utf8_prefix(
            "Get-Process | Select-Object -First 5"
        ));

        let mut state = BashCoachingState::default();
        state.observe_redundant_powershell_utf8();
        let reminder = state
            .build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &[], None)
            .expect("first redundant PowerShell UTF-8 prefix should trigger reminder");
        assert!(reminder.starts_with("<system-reminder>\n"));
        assert!(reminder.contains("[Console]::OutputEncoding"));
        assert!(reminder.contains("automatically"));

        for _ in 0..BASH_COACHING_COOLDOWN_TURNS {
            state.observe_redundant_powershell_utf8();
            assert_eq!(
                state.build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &[], None),
                None
            );
        }
        state.observe_redundant_powershell_utf8();
        assert!(state
            .build_turn_reminder(None, false, 0, false, 0, 0, false, 0, &[], None)
            .is_some());
    }
}
